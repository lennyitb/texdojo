//! TeX dojo server.

mod api;
mod auth;
mod backup;
mod builds;
mod config;
mod db;
mod docs;
mod gitrepo;
mod image;
mod layers;
mod manifest;
mod mirror;
mod sessions;
mod ssh;
mod workspace;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use bollard::Docker;
use tokio::sync::Semaphore;
use tracing::{error, info, warn};

use crate::config::Config;

pub struct AppState {
    pub cfg: Config,
    pub db: sqlx::SqlitePool,
    pub docker: Docker,
    /// Documents with a compile or exec running.
    pub busy: Mutex<HashSet<String>>,
    /// Serializes changes to each document's main line.
    doc_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Serializes builds of each package layer.
    layer_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Caps concurrent compile containers.
    pub slots: Semaphore,
    /// True while the compile image is being built.
    pub building: AtomicBool,
    /// True while a snapshot or restore drill runs.
    pub backup_running: AtomicBool,
    /// Live agent sessions.
    pub sessions: sessions::Registry,
    /// Wakes the mirror worker with a document id.
    pub mirror_tx: tokio::sync::mpsc::UnboundedSender<String>,
}

pub type SharedState = Arc<AppState>;

/// Marks a document busy until dropped.
pub struct BusyGuard {
    state: SharedState,
    id: String,
}

impl AppState {
    pub fn try_busy(self: &Arc<Self>, id: &str) -> Option<BusyGuard> {
        let mut busy = self.busy.lock().unwrap();
        if !busy.insert(id.to_string()) {
            return None;
        }
        Some(BusyGuard {
            state: self.clone(),
            id: id.to_string(),
        })
    }

    /// The lock that serializes main-line changes of a document.
    pub fn doc_lock(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.doc_locks
            .lock()
            .unwrap()
            .entry(id.to_string())
            .or_default()
            .clone()
    }

    pub fn layer_lock(&self, image: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.layer_locks
            .lock()
            .unwrap()
            .entry(image.to_string())
            .or_default()
            .clone()
    }
}

impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.state.busy.lock().unwrap().remove(&self.id);
    }
}

/// Clears the building flag when dropped.
pub struct BuildGuard(SharedState);

impl AppState {
    pub fn try_build(self: &Arc<Self>) -> Option<BuildGuard> {
        self.building
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| BuildGuard(self.clone()))
    }
}

impl Drop for BuildGuard {
    fn drop(&mut self) {
        self.0.building.store(false, Ordering::SeqCst);
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("TEXDOJO_LOG")
                .unwrap_or_else(|_| "info,tower_http=info,russh=warn".into()),
        )
        .init();

    let cfg = Config::from_env()?;
    let docker = Docker::connect_with_defaults().context("connecting to Docker")?;
    docker
        .ping()
        .await
        .context("Docker is not reachable (check DOCKER_HOST or the socket mount)")?;
    match texdojo_runner::remove_orphans(&docker).await {
        Ok(0) => {}
        Ok(n) => info!("removed {n} leftover compile container(s)"),
        Err(e) => warn!("could not check for leftover containers: {e:#}"),
    }
    let db = db::open(&cfg.data_dir.join("texdojo.db")).await?;
    db::ensure_owner(&db, &cfg.owner_name).await?;
    if let Ok(n) = db::fail_running_builds(&db).await {
        if n > 0 {
            info!("marked {n} interrupted build(s) as errors");
        }
    }

    let (mirror_tx, mirror_rx) = tokio::sync::mpsc::unbounded_channel();
    let state = Arc::new(AppState {
        slots: Semaphore::new(cfg.max_concurrent.max(1)),
        cfg,
        db,
        docker,
        busy: Mutex::new(HashSet::new()),
        doc_locks: Mutex::new(HashMap::new()),
        layer_locks: Mutex::new(HashMap::new()),
        building: AtomicBool::new(false),
        backup_running: AtomicBool::new(false),
        sessions: sessions::Registry::default(),
        mirror_tx,
    });

    if state.cfg.token.is_none() {
        warn!("authentication is OFF (TEXDOJO_NO_AUTH); do not expose this server");
    }

    docs::migrate_legacy(&state).await?;

    if state.cfg.auto_build
        && texdojo_runner::image_info(&state.docker, &state.cfg.tex_image)
            .await
            .is_none()
    {
        if let Some(guard) = state.try_build() {
            let st = state.clone();
            info!(image = %st.cfg.tex_image, "compile image missing; building it now");
            tokio::spawn(async move {
                let _guard = guard;
                match api::build_tex_image(&st, |line| {
                    let line = line.trim_end();
                    if !line.is_empty() {
                        info!(target: "texdojo::image", "{line}");
                    }
                })
                .await
                {
                    Ok(()) => info!("compile image ready"),
                    Err(e) => error!("compile image build failed: {e:#}"),
                }
            });
        }
    }

    sessions::recover(&state).await;
    tokio::spawn(sessions::housekeeping(state.clone()));
    tokio::spawn(mirror::worker(state.clone(), mirror_rx));
    tokio::spawn(backup::scheduler(state.clone()));
    tokio::spawn(layers::sweeper(state.clone()));
    if state.cfg.ssh_listen.is_some() {
        let st = state.clone();
        tokio::spawn(async move {
            if let Err(e) = ssh::serve(st).await {
                error!("SSH gateway stopped: {e:#}");
            }
        });
    }

    let app = api::router(state.clone());
    let listener = tokio::net::TcpListener::bind(&state.cfg.listen)
        .await
        .with_context(|| format!("binding {}", state.cfg.listen))?;
    info!(
        "TeX dojo listening on {} (base path {:?})",
        state.cfg.listen,
        if state.cfg.base_path.is_empty() {
            "/"
        } else {
            &state.cfg.base_path
        }
    );
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let ctrl_c = tokio::signal::ctrl_c();
            #[cfg(unix)]
            {
                let mut term =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                        .expect("installing SIGTERM handler");
                tokio::select! { _ = ctrl_c => {}, _ = term.recv() => {} }
            }
            #[cfg(not(unix))]
            let _ = ctrl_c.await;
        })
        .await?;
    // Session containers keep running across restarts; their work is saved by the timer.
    Ok(())
}
