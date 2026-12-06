//! TeX dojo server.

mod api;
mod config;
mod db;
mod image;
mod workspace;

use std::collections::HashSet;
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
    /// Environments with a compile, exec or sync running.
    pub busy: Mutex<HashSet<String>>,
    /// Caps concurrent compile containers.
    pub slots: Semaphore,
    /// True while the compile image is being built.
    pub building: AtomicBool,
}

pub type SharedState = Arc<AppState>;

/// Marks an environment busy until dropped.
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
                .unwrap_or_else(|_| "info,tower_http=info".into()),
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

    let state = Arc::new(AppState {
        slots: Semaphore::new(cfg.max_concurrent.max(1)),
        cfg,
        db,
        docker,
        busy: Mutex::new(HashSet::new()),
        building: AtomicBool::new(false),
    });

    if state.cfg.token.is_none() {
        warn!("authentication is OFF (TEXDOJO_NO_AUTH); do not expose this server");
    }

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
    Ok(())
}
