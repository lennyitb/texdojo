//! TeX dojo server.

mod activity;
mod agent;
mod api;
mod auth;
mod backup;
mod boards;
mod builds;
mod classes;
mod config;
mod db;
mod docs;
mod events;
mod fileops;
mod gitrepo;
mod image;
mod layers;
mod locate;
mod manifest;
mod mcp;
mod mirror;
mod sessions;
mod snippets;
mod spell;
mod ssh;
mod style;
mod unwrap;
mod volfs;
mod volumes;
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
    /// Placeholder tokens of agent runs, for the model gateway.
    pub agent_grants: agent::Grants,
    /// Client for the Claude API (gateway and credential checks).
    pub agent_http: reqwest::Client,
    /// Agent runs in progress.
    pub agent_runs: agent::runs::Runs,
    /// Attached volumes and the requests waiting on their editors.
    pub volumes: Arc<volumes::Hub>,
    /// Wrong owner tokens on the MCP consent page.
    pub mcp_throttle: mcp::oauth::Throttle,
    /// Every document's change feed (main moved, build ended).
    pub doc_events: events::Bus,
    /// Warm snippet builds: engines with a preamble loaded, waiting for a body.
    pub snippet_spares: snippets::Spares,
    /// Builds asked for and running, their live logs, notes for agents.
    pub activity: activity::Activity,
    /// The spell checker (Aspell, started on first use).
    pub spell: spell::Speller,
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
    let agent_http = agent::gateway::http_client(&cfg.agent)?;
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
        agent_grants: agent::Grants::default(),
        agent_http,
        agent_runs: agent::runs::Runs::default(),
        volumes: Default::default(),
        mcp_throttle: Default::default(),
        doc_events: events::bus(),
        snippet_spares: Default::default(),
        activity: Default::default(),
        spell: Default::default(),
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

    state.volumes.set_cache_mb(state.cfg.volume_cache_mb);
    if let Err(e) = volfs::start(&state) {
        warn!("attached folders are off: {e:#}");
    }
    sessions::recover(&state).await;
    agent::runs::recover(&state).await;
    if state.cfg.agent.gateway_listen.is_some() {
        let st = state.clone();
        tokio::spawn(async move {
            if let Err(e) = agent::toolchain::ensure(&st).await {
                warn!("agent toolchain: {e:#}");
            }
        });
    }
    tokio::spawn(sessions::housekeeping(state.clone()));
    tokio::spawn(mirror::worker(state.clone(), mirror_rx));
    tokio::spawn(backup::scheduler(state.clone()));
    tokio::spawn(layers::sweeper(state.clone()));
    tokio::spawn(agent::runs::sweeper(state.clone()));
    tokio::spawn(volumes::sweeper(state.clone()));
    tokio::spawn(classes::sweeper(state.clone()));
    tokio::spawn(classes::github::worker(state.clone()));
    tokio::spawn(classes::github::migrate_baked(state.clone()));
    if state.cfg.ssh_listen.is_some() {
        let st = state.clone();
        tokio::spawn(async move {
            if let Err(e) = ssh::serve(st).await {
                error!("SSH gateway stopped: {e:#}");
            }
        });
    }

    if state.cfg.agent.gateway_listen.is_some() {
        if state.cfg.agent.secret_key.is_none() {
            warn!("TEXDOJO_SECRET_KEY is not set, so Claude credentials can't be stored and agents can't run");
        }
        let st = state.clone();
        tokio::spawn(async move {
            if let Err(e) = agent::gateway::serve(st).await {
                error!("agent model gateway stopped: {e:#}");
            }
        });
    }

    let app = api::router(state.clone());
    let shutdown_state = state.clone();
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
        .with_graceful_shutdown(async move {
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
            // editors' volume streams would hold the shutdown open; they reconnect to the next run
            shutdown_state.volumes.close_all();
        })
        .await?;
    // Session containers keep running across restarts; their work is saved by the timer.
    Ok(())
}

/// A state for tests: a fresh data folder and database, no Docker calls made.
#[cfg(test)]
pub async fn test_state(tweak: impl FnOnce(&mut Config)) -> (SharedState, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    static ENV: std::sync::Once = std::sync::Once::new();
    ENV.call_once(|| {
        let base = std::env::temp_dir().join("texdojo-test-data");
        std::env::set_var("TEXDOJO_NO_AUTH", "1");
        std::env::set_var("TEXDOJO_DATA_DIR", &base);
        std::env::set_var(
            "TEXDOJO_SECRET_KEY",
            "test-secret-key-0123456789abcdef0123456789",
        );
    });
    let mut cfg = Config::from_env().unwrap();
    cfg.data_dir = dir.path().to_path_buf();
    tweak(&mut cfg);
    let db = db::open(&dir.path().join("texdojo.db")).await.unwrap();
    db::ensure_owner(&db, &cfg.owner_name).await.unwrap();
    let (mirror_tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let agent_http = agent::gateway::http_client(&cfg.agent).unwrap();
    let state = Arc::new(AppState {
        slots: Semaphore::new(1),
        cfg,
        db,
        docker: Docker::connect_with_http("http://127.0.0.1:1", 1, bollard::API_DEFAULT_VERSION)
            .unwrap(),
        busy: Mutex::new(HashSet::new()),
        doc_locks: Mutex::new(HashMap::new()),
        layer_locks: Mutex::new(HashMap::new()),
        building: AtomicBool::new(false),
        backup_running: AtomicBool::new(false),
        sessions: sessions::Registry::default(),
        mirror_tx,
        agent_grants: agent::Grants::default(),
        agent_http,
        agent_runs: agent::runs::Runs::default(),
        volumes: Default::default(),
        mcp_throttle: Default::default(),
        doc_events: events::bus(),
        snippet_spares: Default::default(),
        activity: Default::default(),
        spell: Default::default(),
    });
    (state, dir)
}
