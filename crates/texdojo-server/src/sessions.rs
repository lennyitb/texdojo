//! Agent sessions: a long-lived, locked-down container per (document, identity) with a
//! writable copy of the document on its own branch. Work is committed every few
//! minutes while files change, on `texdojo save`, and when the session ends; then the
//! branch fast-forwards into the main line if nothing else changed, or waits for review.
//!
//! The server never reads the agent's folder directly: it asks Docker for a tar of
//! `/work` inside the container, so a symlink there cannot point the server elsewhere.

use std::collections::HashMap;
use std::io::Read;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use axum::http::StatusCode;
use git2::Oid;
use texdojo_api::{always_ignored, safe_rel_path, IdentityKind, Session, SessionStatus};
use texdojo_runner::{Mount, RunSpec, LABEL_SESSION, WORKDIR};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tracing::{info, warn};

use crate::api::{ApiResult, AppError};
use crate::auth::Caller;
use crate::db::{self, DocRow, SessionRow};
use crate::docs::{self, with_repo};
use crate::gitrepo::{self, NewFile, MAIN, SESSION_PREFIX};
use crate::manifest::{self, Manifest};
use crate::{layers, SharedState};

/// Largest working copy a save reads.
const MAX_WORK_BYTES: usize = 1024 * 1024 * 1024;
/// Largest single file committed from a session.
const MAX_FILE_BYTES: u64 = 100 * 1024 * 1024;
/// Where the control socket's folder is mounted in the container.
pub const CTL_DIR: &str = "/run/texdojo";

/// The in-container `texdojo` helper. Perl, because every TeX Live image has it.
const HELPER: &str = r#"#!/usr/bin/perl
# texdojo: talks to the TeX dojo server from inside a session.
use strict; use warnings; use IO::Socket::UNIX;
my $sock = IO::Socket::UNIX->new(Type => SOCK_STREAM(), Peer => '/run/texdojo/ctl.sock')
  or die "texdojo: the session's control socket is not reachable: $!\n";
my @args = @ARGV ? @ARGV : ('help');
for (@args) { die "texdojo: arguments cannot contain newlines\n" if /[\n\x1f]/; }
print $sock join("\x1f", @args), "\n";
my $code = 0;
while (my $line = <$sock>) {
  if ($line =~ /^\x1eexit:(\d+)$/) { $code = $1; last; }
  print $line;
}
exit $code;
"#;

/// A running session's in-memory state.
pub struct Live {
    pub doc_id: String,
    connections: AtomicUsize,
    last_active: Mutex<Instant>,
    /// Serializes saves and the end of the session.
    pub lock: tokio::sync::Mutex<()>,
    listener: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl Live {
    pub fn touch(&self) {
        *self.last_active.lock().unwrap() = Instant::now();
    }
    fn idle_for(&self) -> Duration {
        self.last_active.lock().unwrap().elapsed()
    }
}

#[derive(Default)]
pub struct Registry {
    live: Mutex<HashMap<String, Arc<Live>>>,
}

impl Registry {
    pub fn get(&self, id: &str) -> Option<Arc<Live>> {
        self.live.lock().unwrap().get(id).cloned()
    }
    fn insert(&self, id: &str, live: Arc<Live>) {
        self.live.lock().unwrap().insert(id.to_string(), live);
    }
    fn remove(&self, id: &str) -> Option<Arc<Live>> {
        self.live.lock().unwrap().remove(id)
    }
    /// Sessions with a running container.
    fn running(&self) -> Vec<(String, Arc<Live>)> {
        self.live
            .lock()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }
}

/// Counts an open SSH connection until dropped; sessions with connections never idle out.
pub struct Connection(Arc<Live>);

impl Connection {
    pub fn new(live: Arc<Live>) -> Connection {
        live.connections.fetch_add(1, Ordering::SeqCst);
        live.touch();
        Connection(live)
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.0.connections.fetch_sub(1, Ordering::SeqCst);
        self.0.touch();
    }
}

pub fn branch_ref(id: &str) -> String {
    format!("{SESSION_PREFIX}{id}")
}

fn session_dir(state: &SharedState, doc: &str, sid: &str) -> std::path::PathBuf {
    state.cfg.doc_dir(doc).join("sessions").join(sid)
}

pub async fn to_api(state: &SharedState, s: &SessionRow) -> Session {
    let (slug, identity) = (
        db::get_document(&state.db, &s.document_id)
            .await
            .ok()
            .flatten()
            .map(|d| d.slug)
            .unwrap_or_default(),
        db::get_identity(&state.db, &s.identity_id)
            .await
            .ok()
            .flatten()
            .map(|i| i.name)
            .unwrap_or_else(|| s.identity_id.clone()),
    );
    Session {
        id: s.id.clone(),
        document: s.document_id.clone(),
        slug,
        identity,
        branch: s.branch.clone(),
        base: s.base.clone(),
        last_commit: s.last_commit.clone(),
        status: s.status(),
        started_at: s.started_at.clone(),
        last_active_at: s.last_active_at.clone(),
        ended_at: s.ended_at.clone(),
        note: s.note.clone(),
        agent: s.agent,
        last_run: if s.agent {
            sqlx::query_scalar(
                "SELECT id FROM agent_runs WHERE session_id = ? ORDER BY started_at DESC LIMIT 1",
            )
            .bind(&s.id)
            .fetch_optional(&state.db)
            .await
            .ok()
            .flatten()
        } else {
            None
        },
    }
}

/// Writes the in-container helper where session containers mount it from.
fn install_helper(state: &SharedState) -> Result<()> {
    let dir = state.cfg.data_dir.join(".texdojo").join("bin");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("texdojo");
    if std::fs::read_to_string(&path).ok().as_deref() != Some(HELPER) {
        std::fs::write(&path, HELPER)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

/// The caller's active session on `doc`, or a new one.
pub async fn open(state: &SharedState, caller: &Caller, doc: &DocRow) -> ApiResult<SessionRow> {
    open_with(state, caller, doc, false, false).await
}

/// Like `open`; an `agent` session runs Claude: its container joins the agent
/// network and mounts the harness. `fresh` opens a new session even when the
/// caller already has one open on the document (a new chat).
pub async fn open_with(
    state: &SharedState,
    caller: &Caller,
    doc: &DocRow,
    agent: bool,
    fresh: bool,
) -> ApiResult<SessionRow> {
    open_kind(state, caller, doc, agent, fresh, false).await
}

/// The caller's active MCP session on `doc`, or a new one. Like a plain session (no
/// network), but each tool call saves and merges, so it ends when idle or when room is needed.
pub async fn open_mcp(state: &SharedState, caller: &Caller, doc: &DocRow) -> ApiResult<SessionRow> {
    open_kind(state, caller, doc, false, false, true).await
}

async fn open_kind(
    state: &SharedState,
    caller: &Caller,
    doc: &DocRow,
    agent: bool,
    fresh: bool,
    mcp: bool,
) -> ApiResult<SessionRow> {
    if !fresh {
        if let Some(s) = db::active_session_for(&state.db, &doc.id, &caller.id).await? {
            if let Some(live) = state.sessions.get(&s.id) {
                live.touch();
                return Ok(s);
            }
            if s.agent && agent {
                unpark(state, &s).await?;
                return Ok(db::get_session(&state.db, &s.id).await?.unwrap_or(s));
            }
        }
    }
    make_room(state).await?;
    crate::api::require_image(state).await?;
    let sid = db::new_id()[..12].to_string();
    let branch = format!("session/{sid}");
    let bref = branch_ref(&sid);
    let (base, raw) = with_repo(state, &doc.id, move |repo| {
        let head = gitrepo::head(repo)?.context("the document has no commits")?;
        gitrepo::set_ref(repo, &bref, None, head, "session start")?;
        Ok((head, gitrepo::read_file(repo, head, manifest::FILE)?))
    })
    .await?;
    let manifest = Manifest::from_file(raw.as_deref()).unwrap_or_default();
    let image = layers::image_for(
        state,
        &manifest,
        |l| info!(target: "texdojo::layers", "{}", l.trim_end()),
    )
    .await?;

    let dir = session_dir(state, &doc.id, &sid);
    let own = docs::owner_ids(state);
    let work = dir.join("work");
    with_repo(state, &doc.id, move |repo| {
        gitrepo::export(repo, base, &work, own)
    })
    .await?;
    std::fs::create_dir_all(dir.join("ctl"))?;
    if agent {
        crate::workspace::create_dir(&dir.join("agent-home"), own)?;
    }

    let now = db::now();
    let row = SessionRow {
        id: sid.clone(),
        document_id: doc.id.clone(),
        identity_id: caller.id.clone(),
        branch,
        base: base.to_string(),
        last_commit: Some(base.to_string()),
        container_id: None,
        image: Some(image.clone()),
        status: SessionStatus::Active.as_str().into(),
        started_at: now.clone(),
        last_active_at: now,
        ended_at: None,
        note: None,
        agent,
        mcp,
    };
    db::insert_session(&state.db, &row).await?;
    if let Err(e) = start(state, &row, &image).await {
        let _ = db::session_end(
            &state.db,
            &sid,
            SessionStatus::Closed,
            &format!("failed to start: {e:#}"),
        )
        .await;
        return Err(e.into());
    }
    info!(session = %sid, doc = %doc.slug, identity = %caller.name, "session started");
    Ok(db::get_session(&state.db, &sid).await?.unwrap_or(row))
}

/// Keeps running session containers under `TEXDOJO_MAX_SESSIONS` by parking the
/// least recently used idle chat sessions (no run going, no SSH connection).
async fn make_room(state: &SharedState) -> ApiResult<()> {
    loop {
        let running = state.sessions.running();
        if running.len() < state.cfg.max_sessions.max(1) {
            return Ok(());
        }
        let mut best: Option<(String, Duration, bool)> = None;
        for (sid, live) in &running {
            if live.connections.load(Ordering::SeqCst) > 0 || state.agent_runs.has_session(sid) {
                continue;
            }
            let Some(row) = db::get_session(&state.db, sid).await? else {
                continue;
            };
            let idle = live.idle_for();
            // MCP sessions merge after every call; one idle for a minute can simply end
            let mcp = row.mcp && idle >= Duration::from_secs(60);
            if !row.agent && !mcp {
                continue;
            }
            if best.as_ref().is_none_or(|(_, b, _)| idle > *b) {
                best = Some((sid.clone(), idle, mcp));
            }
        }
        if let Some((sid, _, true)) = &best {
            end(state, sid).await?;
            continue;
        }
        let Some((sid, _, _)) = best else {
            return Err(AppError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                format!(
                    "the server already runs {} sessions (TEXDOJO_MAX_SESSIONS) and none is idle; end one first",
                    state.cfg.max_sessions
                ),
            ));
        };
        park(state, &sid).await?;
    }
}

/// Stops an idle chat session's container. Its branch, working copy and conversation stay;
/// `unpark` starts a container on them again for the chat's next run.
pub async fn park(state: &SharedState, sid: &str) -> Result<()> {
    let Some(s) = db::get_session(&state.db, sid).await? else {
        return Ok(());
    };
    let Some(live) = state.sessions.get(sid) else {
        return Ok(());
    };
    let _g = live.lock.lock().await;
    if s.container_id.is_some() {
        if let Err(e) = save(state, &s, Some("Autosave")).await {
            warn!(session = sid, "save before parking failed: {e:#}");
        }
        let _ = texdojo_runner::remove_container(
            &state.docker,
            s.container_id.as_deref().unwrap_or_default(),
        )
        .await;
    }
    if let Some(l) = state.sessions.remove(sid) {
        if let Some(h) = l.listener.lock().unwrap().take() {
            h.abort();
        }
    }
    sqlx::query("UPDATE sessions SET container_id = NULL WHERE id = ?")
        .bind(sid)
        .execute(&state.db)
        .await?;
    info!(session = sid, "parked idle chat session");
    Ok(())
}

/// Starts a parked session's container again (making room first).
pub async fn unpark(state: &SharedState, s: &SessionRow) -> ApiResult<()> {
    if state.sessions.get(&s.id).is_some() {
        return Ok(());
    }
    make_room(state).await?;
    let image = s
        .image
        .clone()
        .unwrap_or_else(|| state.cfg.tex_image.clone());
    start(state, s, &image).await?;
    info!(session = %s.id, "unparked chat session");
    Ok(())
}

/// Starts (or restarts) a session's container and control socket.
async fn start(state: &SharedState, s: &SessionRow, image: &str) -> Result<()> {
    install_helper(state)?;
    let dir = session_dir(state, &s.document_id, &s.id);
    let live = state.sessions.get(&s.id).unwrap_or_else(|| {
        Arc::new(Live {
            doc_id: s.document_id.clone(),
            connections: AtomicUsize::new(0),
            last_active: Mutex::new(Instant::now()),
            lock: tokio::sync::Mutex::new(()),
            listener: Mutex::new(None),
        })
    });
    state.sessions.insert(&s.id, live.clone());

    let sock = dir.join("ctl").join("ctl.sock");
    let _ = std::fs::remove_file(&sock);
    let listener = tokio::net::UnixListener::bind(&sock)
        .with_context(|| format!("binding {}", sock.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o666))?;
    }
    let st = state.clone();
    let sid = s.id.clone();
    let handle = tokio::spawn(async move {
        loop {
            let Ok((conn, _)) = listener.accept().await else {
                break;
            };
            let st = st.clone();
            let sid = sid.clone();
            tokio::spawn(async move {
                if let Err(e) = control(st, sid, conn).await {
                    warn!("session control connection: {e:#}");
                }
            });
        }
    });
    if let Some(old) = live.listener.lock().unwrap().replace(handle) {
        old.abort();
    }

    if let Some(old) = &s.container_id {
        let _ = texdojo_runner::remove_container(&state.docker, old).await;
    }
    let name = format!("texdojo-session-{}", s.id);
    let _ = texdojo_runner::remove_container(&state.docker, &name).await;
    let rel = format!("documents/{}/sessions/{}", s.document_id, s.id);
    let mut limits = state.cfg.session_limits.clone();
    if s.agent {
        // Claude runs in the same container as the compiles it starts
        limits.memory_bytes += state.cfg.agent.memory_mb.max(0) * 1024 * 1024;
    }
    let mut spec = RunSpec::tex(
        image,
        &state.cfg.run_user,
        limits,
        vec![
            Mount::rw(state.cfg.host_path(&format!("{rel}/work")), WORKDIR),
            Mount::ro(state.cfg.host_path(&format!("{rel}/ctl")), CTL_DIR),
            Mount::ro(
                state.cfg.host_path(".texdojo/bin/texdojo"),
                "/usr/local/bin/texdojo",
            ),
            crate::volumes::mount(state, &s.document_id)?,
            {
                let doc = db::get_document(&state.db, &s.document_id)
                    .await?
                    .context("document gone")?;
                let head = doc
                    .head
                    .as_deref()
                    .and_then(|h| git2::Oid::from_str(h).ok());
                crate::classes::mount_quiet(state, &doc, head).await?
            },
        ],
        vec!["sleep".into(), "infinity".into()],
    );
    if s.agent {
        let toolchain = crate::agent::toolchain::ensure(state).await?;
        crate::workspace::create_dir(&dir.join("agent-home"), docs::owner_ids(state))?;
        spec.mounts.push(Mount::rw(
            state.cfg.host_path(&format!("{rel}/agent-home")),
            crate::agent::AGENT_HOME,
        ));
        spec.mounts
            .push(Mount::ro(toolchain, crate::agent::TOOLCHAIN_DIR));
        spec.network_name = state.cfg.agent.network.clone();
    }
    spec.label = LABEL_SESSION.into();
    spec.labels = vec![("texdojo.session".into(), s.id.clone())];
    spec.env = vec![
        format!("TEXDOJO_SESSION={}", s.id),
        format!("TEXDOJO_BRANCH={}", s.branch),
    ];
    let id = texdojo_runner::start_detached(&state.docker, &spec, Some(&name)).await?;
    db::session_container(&state.db, &s.id, &id, image).await?;
    live.touch();
    Ok(())
}

/// Brings sessions that were active when the server stopped back up.
pub async fn recover(state: &SharedState) {
    let rows = match db::list_sessions(&state.db, None, &[SessionStatus::Active]).await {
        Ok(r) => r,
        Err(e) => {
            warn!("listing sessions: {e:#}");
            return;
        }
    };
    for s in rows {
        let work = session_dir(state, &s.document_id, &s.id).join("work");
        if !work.exists() {
            let _ =
                db::session_end(&state.db, &s.id, SessionStatus::Closed, "working copy lost").await;
            continue;
        }
        if s.agent {
            // chats stay parked until their next run starts them
            let name = format!("texdojo-session-{}", s.id);
            let _ = texdojo_runner::remove_container(&state.docker, &name).await;
            let _ = sqlx::query("UPDATE sessions SET container_id = NULL WHERE id = ?")
                .bind(&s.id)
                .execute(&state.db)
                .await;
            continue;
        }
        let image = s
            .image
            .clone()
            .unwrap_or_else(|| state.cfg.tex_image.clone());
        // The working copy is on disk, so a fresh container picks up where the old one stopped.
        match start(state, &s, &image).await {
            Ok(()) => info!(session = %s.id, "session resumed"),
            Err(e) => warn!(session = %s.id, "could not resume session: {e:#}"),
        }
    }
}

/// The active session `sid`, checked against the caller.
pub async fn load_active(
    state: &SharedState,
    caller: &Caller,
    sid: &str,
) -> ApiResult<(SessionRow, Arc<Live>)> {
    let mut s = load(state, caller, sid).await?;
    if s.status() != SessionStatus::Active {
        return Err(AppError::new(
            StatusCode::CONFLICT,
            "this session has ended",
        ));
    }
    if s.agent && state.sessions.get(sid).is_none() {
        unpark(state, &s).await?;
        s = load(state, caller, sid).await?;
    }
    let live = state
        .sessions
        .get(sid)
        .ok_or_else(|| AppError::new(StatusCode::CONFLICT, "this session is not running"))?;
    live.touch();
    let _ = db::session_touch(&state.db, sid).await;
    Ok((s, live))
}

pub async fn load(state: &SharedState, caller: &Caller, sid: &str) -> ApiResult<SessionRow> {
    let s = db::get_session(&state.db, sid)
        .await?
        .ok_or_else(|| AppError::new(StatusCode::NOT_FOUND, "no such session"))?;
    if !caller.is_owner() && s.identity_id != caller.id {
        return Err(AppError::new(StatusCode::NOT_FOUND, "no such session"));
    }
    Ok(s)
}

/// The working copy's files, read from the container as a tar.
async fn read_work(state: &SharedState, s: &SessionRow, main: &str) -> Result<WorkFiles> {
    let container = s
        .container_id
        .clone()
        .context("the session has no container")?;
    let tar =
        texdojo_runner::download_tar(&state.docker, &container, WORKDIR, MAX_WORK_BYTES).await?;
    let stem = texdojo_api::main_stem(main).to_string();
    tokio::task::spawn_blocking(move || files_from_tar(&tar, &stem)).await?
}

/// A read of `/work`: the files a save commits, and the rule for paths it never reads.
pub struct WorkFiles {
    pub files: Vec<NewFile>,
    stem: String,
    ignore: ignore::gitignore::Gitignore,
}

impl WorkFiles {
    /// True for a path the read can never hold (hidden files other than boards,
    /// `.gitignore`, build output, ignored paths). A save keeps such files from the
    /// branch as they are, so a session can't delete what it can't see.
    pub fn hides(&self, rel: &str) -> bool {
        if crate::boards::text::name_of_path(rel).is_some() {
            return false;
        }
        rel == ".gitignore"
            || rel == ".texdojoignore"
            || always_ignored(rel)
            || texdojo_api::is_build_artifact(rel, &self.stem)
            || self
                .ignore
                .matched_path_or_any_parents(std::path::Path::new("/work").join(rel), false)
                .is_ignore()
    }
}

/// Source files from a tar of `/work` (entries are prefixed with `work/`). Skips hidden
/// files (but not snippet boards), build output, ignored paths and anything that is
/// not a regular file.
pub fn files_from_tar(tar: &[u8], main_stem: &str) -> Result<WorkFiles> {
    let mut archive = tar::Archive::new(tar);
    let mut raw: Vec<(String, Vec<u8>, bool)> = Vec::new();
    let mut ignores: Vec<(String, Vec<u8>)> = Vec::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry.path()?.to_string_lossy().into_owned();
        let Some((_, rel)) = path.split_once('/') else {
            continue;
        };
        let Some(rel_path) = safe_rel_path(rel) else {
            continue;
        };
        let rel = texdojo_api::wire_path(&rel_path);
        let size = entry.header().size().unwrap_or(0);
        if rel == ".gitignore" || rel == ".texdojoignore" {
            let mut d = Vec::new();
            entry.read_to_end(&mut d)?;
            ignores.push((rel, d));
            continue;
        }
        let board = crate::boards::text::name_of_path(&rel).is_some();
        if (!board && always_ignored(&rel))
            || texdojo_api::is_build_artifact(&rel, main_stem)
            || size > MAX_FILE_BYTES
        {
            continue;
        }
        let exec = entry
            .header()
            .mode()
            .map(|m| m & 0o111 != 0)
            .unwrap_or(false);
        let mut d = Vec::new();
        entry.read_to_end(&mut d)?;
        raw.push((rel, d, exec));
    }
    let mut gi = ignore::gitignore::GitignoreBuilder::new("/work");
    for (_, data) in &ignores {
        for line in String::from_utf8_lossy(data).lines() {
            let _ = gi.add_line(None, line);
        }
    }
    let gi = gi.build()?;
    let files = raw
        .into_iter()
        .filter(|(rel, _, _)| {
            crate::boards::text::name_of_path(rel).is_some()
                || !gi
                    .matched_path_or_any_parents(std::path::Path::new("/work").join(rel), false)
                    .is_ignore()
        })
        .map(|(path, data, executable)| NewFile {
            path,
            data,
            executable,
        })
        .collect();
    Ok(WorkFiles {
        files,
        stem: main_stem.to_string(),
        ignore: gi,
    })
}

/// The tree a save commits: the work files, plus every file at `tip` the read hides.
pub fn save_tree(repo: &git2::Repository, tip: Oid, work: &WorkFiles) -> Result<Oid> {
    let mut files: Vec<NewFile> = work.files.clone();
    let seen: std::collections::HashSet<String> = files.iter().map(|f| f.path.clone()).collect();
    let tree = repo.find_commit(tip)?.tree()?;
    let mut kept: Vec<(String, Oid, bool)> = Vec::new();
    tree.walk(git2::TreeWalkMode::PreOrder, |dir, entry| {
        if entry.kind() == Some(git2::ObjectType::Blob) {
            if let Ok(name) = entry.name() {
                let path = format!("{dir}{name}");
                if !seen.contains(&path) && work.hides(&path) {
                    kept.push((path, entry.id(), entry.filemode() == 0o100755));
                }
            }
        }
        git2::TreeWalkResult::Ok
    })?;
    for (path, id, executable) in kept {
        files.push(NewFile {
            path,
            data: repo.find_blob(id)?.content().to_vec(),
            executable,
        });
    }
    gitrepo::tree_from_files(repo, &files)
}

/// Joins the lines Claude hard-wrapped in the `.tex` files it changed since `tip`
/// (see `unwrap`). Returns the files it rewrote.
fn unwrap_files(repo: &git2::Repository, tip: Oid, files: &mut [NewFile]) -> Vec<NewFile> {
    let Ok(tree) = repo.find_commit(tip).and_then(|c| c.tree()) else {
        return Vec::new();
    };
    let mut changed = Vec::new();
    for f in files.iter_mut() {
        if !crate::unwrap::handles_path(&f.path) {
            continue;
        }
        let Ok(new) = std::str::from_utf8(&f.data) else {
            continue;
        };
        let old = match tree.get_path(std::path::Path::new(&f.path)) {
            Ok(e) => match repo.find_blob(e.id()) {
                Ok(b) if b.content() == f.data.as_slice() => continue,
                Ok(b) => match String::from_utf8(b.content().to_vec()) {
                    Ok(s) => Some(s),
                    Err(_) => continue,
                },
                Err(_) => continue,
            },
            Err(_) => None,
        };
        if let Some(joined) = crate::unwrap::unwrap_tex(old.as_deref(), new) {
            f.data = joined.into_bytes();
            changed.push(f.clone());
        }
    }
    changed
}

/// Writes rewritten files into a session's /work, never through a link out of it.
fn write_back(
    dir: &std::path::Path,
    files: &[NewFile],
    owner: crate::workspace::Owner,
) -> Result<()> {
    let root = dir.canonicalize()?;
    for f in files {
        let Some(rel) = texdojo_api::safe_rel_path(&f.path) else {
            continue;
        };
        let dest = dir.join(&rel);
        let real = match dest.canonicalize() {
            Ok(r) if r.starts_with(&root) && r == root.join(&rel) && r.is_file() => r,
            _ => continue,
        };
        let tmp = real.with_file_name(format!(
            ".{}.texdojo-unwrap",
            real.file_name().and_then(|n| n.to_str()).unwrap_or("file")
        ));
        std::fs::write(&tmp, &f.data)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if f.executable { 0o755 } else { 0o644 };
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode))?;
        }
        owner.apply(&tmp);
        std::fs::rename(&tmp, &real)?;
    }
    Ok(())
}

/// Commits the working copy to the session branch if it changed. Returns the branch tip.
pub async fn save(
    state: &SharedState,
    s: &SessionRow,
    message: Option<&str>,
) -> Result<(Oid, bool)> {
    save_with(state, s, message, Vec::new(), None).await
}

/// `save`, with extra commit trailers (an agent run's `Run:` and `On-behalf-of:`).
pub async fn save_with(
    state: &SharedState,
    s: &SessionRow,
    message: Option<&str>,
    trailers: Vec<(String, String)>,
    merge_parent: Option<Oid>,
) -> Result<(Oid, bool)> {
    save_report(state, s, message, trailers, merge_parent, false)
        .await
        .map(|r| (r.tip, r.committed))
}

/// What a save did.
pub struct SaveReport {
    pub tip: Oid,
    pub committed: bool,
    /// Files whose hard-wrapped lines it joined.
    pub unwrapped: Vec<String>,
    /// With the spelling guard on: the new misspellings that kept it from committing.
    pub typos: Vec<crate::spell::guard::Typo>,
}

/// `save_with`, also naming the files whose hard-wrapped lines it joined. With
/// `spell_guard`, a change that adds misspellings to prose is not committed: the
/// report names them, and /work keeps the change.
pub async fn save_report(
    state: &SharedState,
    s: &SessionRow,
    message: Option<&str>,
    trailers: Vec<(String, String)>,
    merge_parent: Option<Oid>,
    spell_guard: bool,
) -> Result<SaveReport> {
    let doc = db::get_document(&state.db, &s.document_id)
        .await?
        .context("document gone")?;
    let mut files = read_work(state, s, &doc.main).await?;
    let identity = db::get_identity(&state.db, &s.identity_id)
        .await?
        .context("identity gone")?;
    let caller = Caller::from_row(&identity);
    // Claude's own saves (chat turns, MCP calls, agent ssh) join the lines it hard-wrapped
    let unwrap = s.agent || s.mcp || caller.kind == IdentityKind::Agent;
    let mut author = caller.author(state, Some(&s.id));
    author.trailers.extend(trailers);
    let bref = branch_ref(&s.id);
    let msg = message
        .map(str::to_string)
        .unwrap_or_else(|| "Session save".into());
    let st = state.clone();
    let (tip, committed, unwrapped, typos) = with_repo(state, &doc.id, move |repo| {
        let tip = gitrepo::ref_tip(repo, &bref)?.context("the session branch is gone")?;
        let unwrapped = if unwrap {
            unwrap_files(repo, tip, &mut files.files)
        } else {
            Vec::new()
        };
        if spell_guard {
            let typos = crate::spell::guard::files_typos(
                &st.spell,
                &st.cfg.data_dir,
                repo,
                tip,
                &files.files,
            );
            if !typos.is_empty() {
                return Ok((tip, false, unwrapped, typos));
            }
        }
        let tree = save_tree(repo, tip, &files)?;
        // a resolve turn: the commit merges main into the branch
        let parents: Vec<Oid> = std::iter::once(tip).chain(merge_parent).collect();
        if gitrepo::tree_of(repo, tip)? == tree && merge_parent.is_none() {
            return Ok((tip, false, unwrapped, Vec::new()));
        }
        Ok((
            gitrepo::commit(repo, &bref, Some(tip), &parents, tree, &author, &msg)?,
            true,
            unwrapped,
            Vec::new(),
        ))
    })
    .await?;
    {
        let mut held = state.spell.held.lock().unwrap();
        if typos.is_empty() {
            held.remove(&s.id);
        } else {
            held.insert(s.id.clone());
        }
    }
    let joined: Vec<String> = unwrapped.iter().map(|f| f.path.clone()).collect();
    if !unwrapped.is_empty() {
        // /work matches the commit again, so the next read doesn't see the wrapped lines
        let dir = session_dir(state, &s.document_id, &s.id).join("work");
        let own = docs::owner_ids(state);
        let r = tokio::task::spawn_blocking(move || write_back(&dir, &unwrapped, own)).await;
        if let Ok(Err(e)) | Err(e) = r.map_err(anyhow::Error::from) {
            warn!(session = %s.id, "writing unwrapped lines back to /work: {e:#}");
        }
    }
    if committed {
        db::session_commit(&state.db, &s.id, &tip.to_string()).await?;
    }
    Ok(SaveReport {
        tip,
        committed,
        unwrapped: joined,
        typos,
    })
}

/// New misspellings in a session's working copy since its last commit (for a chat
/// turn's agent, which is told about them before its turn may end).
pub async fn work_typos(state: &SharedState, sid: &str) -> Result<Vec<crate::spell::guard::Typo>> {
    let s = db::get_session(&state.db, sid)
        .await?
        .context("no such session")?;
    let doc = db::get_document(&state.db, &s.document_id)
        .await?
        .context("document gone")?;
    let files = read_work(state, &s, &doc.main).await?;
    let bref = branch_ref(&s.id);
    let st = state.clone();
    with_repo(state, &doc.id, move |repo| {
        let tip = gitrepo::ref_tip(repo, &bref)?.context("the session branch is gone")?;
        Ok(crate::spell::guard::files_typos(
            &st.spell,
            &st.cfg.data_dir,
            repo,
            tip,
            &files.files,
        ))
    })
    .await
}

/// Ends a session: saves, merges or flags the branch, and removes the container.
pub async fn end(state: &SharedState, sid: &str) -> Result<(SessionRow, String)> {
    let s = db::get_session(&state.db, sid)
        .await?
        .context("no such session")?;
    let live = state.sessions.get(sid);
    let _guard = match &live {
        Some(l) => Some(l.lock.lock().await),
        None => None,
    };
    if s.status() != SessionStatus::Active {
        return Ok((s, "the session had already ended".into()));
    }
    let save_err = if s.container_id.is_some() {
        save(state, &s, Some("Session end")).await.err()
    } else {
        None
    };
    if let Some(e) = &save_err {
        warn!(session = sid, "final save failed: {e:#}");
    }
    let (status, note) = merge_back(state, &s).await?;
    let note = match save_err {
        Some(e) => format!("{note} (final save failed: {e:#})"),
        None => note,
    };
    if let Some(c) = &s.container_id {
        let _ = texdojo_runner::remove_container(&state.docker, c).await;
    }
    if let Some(l) = state.sessions.remove(sid) {
        if let Some(h) = l.listener.lock().unwrap().take() {
            h.abort();
        }
    }
    db::session_end(&state.db, sid, status, &note).await?;
    let dir = session_dir(state, &s.document_id, sid);
    let _ = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(dir)).await;
    info!(session = sid, "session ended: {note}");
    let row = db::get_session(&state.db, sid)
        .await?
        .context("no such session")?;
    Ok((row, note))
}

/// Fast-forwards the main line to the session branch when the main line has not moved.
async fn merge_back(state: &SharedState, s: &SessionRow) -> Result<(SessionStatus, String)> {
    let lock = state.doc_lock(&s.document_id);
    let _g = lock.lock().await;
    let bref = branch_ref(&s.id);
    let base = Oid::from_str(&s.base)?;
    let review_always = s.agent;
    let r = with_repo(
        state,
        &s.document_id,
        move |repo| -> Result<(SessionStatus, String, Option<Oid>)> {
            let Some(tip) = gitrepo::ref_tip(repo, &bref)? else {
                return Ok((SessionStatus::Closed, "the branch was gone".into(), None));
            };
            if tip == base {
                gitrepo::delete_ref(repo, &bref)?;
                return Ok((SessionStatus::Closed, "no changes".into(), None));
            }
            if review_always {
                return Ok((
                    SessionStatus::Review,
                    "Claude's changes wait for your review".into(),
                    None,
                ));
            }
            let head = gitrepo::head(repo)?.context("no main line")?;
            if head == base || gitrepo::is_ancestor(repo, head, tip)? {
                gitrepo::set_ref(repo, MAIN, Some(head), tip, "merge session")?;
                gitrepo::delete_ref(repo, &bref)?;
                return Ok((
                    SessionStatus::Merged,
                    format!("merged into main at {}", docs::short(&tip.to_string())),
                    Some(tip),
                ));
            }
            Ok((
                SessionStatus::Review,
                "the main line changed during the session; the branch waits for review".into(),
                None,
            ))
        },
    )
    .await?;
    if let Some(tip) = r.2 {
        let who = db::get_identity(&state.db, &s.identity_id)
            .await?
            .map(|i| i.name)
            .unwrap_or_default();
        docs::after_commit(state, &s.document_id, tip, &who).await?;
    }
    Ok((r.0, r.1))
}

/// What taking a session's branch into the main line after a turn did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnMerge {
    /// Nothing new on the branch.
    Nothing,
    /// The main line now holds the turn, at `main`.
    Merged { main: Oid, fast_forward: bool },
    /// Main moved and Claude is mid-turn, so the merge waits for the turn's end.
    Deferred,
    /// The branch and the main line changed the same lines.
    Conflict(Vec<String>),
}

/// Accept edits: takes an agent session's branch into the main line after a
/// turn. Fast-forwards when main has not moved. Otherwise, when Claude is
/// `idle`, it merges and brings the session's branch and working copy up to the
/// merge, so the next turn starts from the current main line.
pub async fn merge_turn(
    state: &SharedState,
    sid: &str,
    idle: bool,
    trailers: Vec<(String, String)>,
) -> Result<TurnMerge> {
    let s = db::get_session(&state.db, sid)
        .await?
        .context("no such session")?;
    if s.status() != SessionStatus::Active {
        return Ok(TurnMerge::Nothing);
    }
    let live = state.sessions.get(sid);
    let _sg = match &live {
        Some(l) => Some(l.lock.lock().await),
        None => None,
    };
    let lock = state.doc_lock(&s.document_id);
    let _g = lock.lock().await;
    let identity = db::get_identity(&state.db, &s.identity_id)
        .await?
        .context("identity gone")?;
    let who = identity.name.clone();
    let mut author = Caller::from_row(&identity).author(state, Some(sid));
    author.trailers.extend(trailers);
    let bref = branch_ref(sid);
    let work = session_dir(state, &s.document_id, sid).join("work");
    let own = docs::owner_ids(state);
    let msg = if s.mcp {
        format!("Merge {who}'s edits (session {sid})")
    } else {
        format!("Claude: merge chat {sid}")
    };
    let r = with_repo(
        state,
        &s.document_id,
        move |repo| -> Result<(TurnMerge, Option<Oid>)> {
            let tip = gitrepo::ref_tip(repo, &bref)?.context("the session branch is gone")?;
            let head = gitrepo::head(repo)?.context("no main line")?;
            if tip == head || gitrepo::is_ancestor(repo, tip, head)? {
                return Ok((TurnMerge::Nothing, None));
            }
            if gitrepo::is_ancestor(repo, head, tip)? {
                gitrepo::set_ref(repo, MAIN, Some(head), tip, "accept turn")?;
                return Ok((
                    TurnMerge::Merged {
                        main: tip,
                        fast_forward: true,
                    },
                    Some(tip),
                ));
            }
            if !idle {
                return Ok((TurnMerge::Deferred, None));
            }
            match gitrepo::merge_trees_keep_deletes(repo, head, tip)? {
                Ok((tree, dropped)) => {
                    let msg = dropped_note(&msg, &dropped);
                    let c =
                        gitrepo::commit(repo, MAIN, Some(head), &[head, tip], tree, &author, &msg)?;
                    gitrepo::set_ref(repo, &bref, Some(tip), c, "follow main")?;
                    gitrepo::sync_dir(repo, tip, c, &work, own)?;
                    Ok((
                        TurnMerge::Merged {
                            main: c,
                            fast_forward: false,
                        },
                        Some(c),
                    ))
                }
                Err(paths) => Ok((TurnMerge::Conflict(paths), None)),
            }
        },
    )
    .await?;
    if let (TurnMerge::Merged { main, .. }, _) = &r {
        let m = main.to_string();
        sqlx::query("UPDATE sessions SET base = ?, last_commit = ? WHERE id = ?")
            .bind(&m)
            .bind(&m)
            .bind(sid)
            .execute(&state.db)
            .await?;
        docs::after_commit(state, &s.document_id, *main, &who).await?;
    }
    Ok(r.0)
}

/// A merge message that names the files whose edits were dropped because the owner
/// deleted them on main.
fn dropped_note(msg: &str, dropped: &[String]) -> String {
    if dropped.is_empty() {
        return msg.to_string();
    }
    format!(
        "{msg}\n\nDropped edits to {}: deleted on main",
        dropped.join(", ")
    )
}

/// A clash between a chat's branch and main, written out for Claude to resolve.
#[derive(Debug, Clone)]
pub struct Clash {
    /// The branch tip and main-line head that clash.
    pub tip: Oid,
    pub main: Oid,
    /// The scratch commit whose files (with conflict markers) are now in `/work`.
    pub scratch: Oid,
    pub paths: Vec<String>,
}

/// Merges main into an agent session's working copy the way `git merge` leaves a working
/// tree: clashing files get conflict markers. The branch itself does not move. None when
/// the branch and main no longer clash.
pub async fn write_clash(state: &SharedState, sid: &str) -> Result<Option<Clash>> {
    let s = db::get_session(&state.db, sid)
        .await?
        .context("no such session")?;
    let live = state.sessions.get(sid);
    let _sg = match &live {
        Some(l) => Some(l.lock.lock().await),
        None => None,
    };
    let lock = state.doc_lock(&s.document_id);
    let _g = lock.lock().await;
    let bref = branch_ref(sid);
    let work = session_dir(state, &s.document_id, sid).join("work");
    let own = docs::owner_ids(state);
    with_repo(
        state,
        &s.document_id,
        move |repo| -> Result<Option<Clash>> {
            let tip = gitrepo::ref_tip(repo, &bref)?.context("the session branch is gone")?;
            let main = gitrepo::head(repo)?.context("no main line")?;
            let (tree, paths) = gitrepo::conflict_tree(repo, tip, main)?;
            if paths.is_empty() {
                return Ok(None);
            }
            let scratch =
                gitrepo::scratch_commit(repo, tree, &[tip, main], "Clash with main (scratch)")?;
            gitrepo::sync_dir(repo, tip, scratch, &work, own)?;
            Ok(Some(Clash {
                tip,
                main,
                scratch,
                paths,
            }))
        },
    )
    .await
}

/// Puts an agent session's working copy back from `from`'s files to `to`'s.
pub async fn reset_work(state: &SharedState, sid: &str, from: Oid, to: Oid) -> Result<()> {
    let s = db::get_session(&state.db, sid)
        .await?
        .context("no such session")?;
    let live = state.sessions.get(sid);
    let _sg = match &live {
        Some(l) => Some(l.lock.lock().await),
        None => None,
    };
    let work = session_dir(state, &s.document_id, sid).join("work");
    let own = docs::owner_ids(state);
    with_repo(state, &s.document_id, move |repo| {
        gitrepo::sync_dir(repo, from, to, &work, own)
    })
    .await?;
    Ok(())
}

/// Which of `paths` in an agent session's working copy still hold conflict markers.
pub async fn marked_paths(state: &SharedState, sid: &str, paths: &[String]) -> Result<Vec<String>> {
    let s = db::get_session(&state.db, sid)
        .await?
        .context("no such session")?;
    let dir = session_dir(state, &s.document_id, sid).join("work");
    let paths = paths.to_vec();
    tokio::task::spawn_blocking(move || {
        paths
            .into_iter()
            .filter(|p| {
                // Claude controls /work: never follow a link out of it
                let Ok(root) = dir.canonicalize() else {
                    return false;
                };
                match dir.join(p).canonicalize() {
                    Ok(real) if real.starts_with(&root) && real.is_file() => std::fs::read(real)
                        .map(|d| gitrepo::has_conflict_markers(&d))
                        .unwrap_or(false),
                    _ => false,
                }
            })
            .collect()
    })
    .await
    .map_err(Into::into)
}

/// After main changed under an idle agent session whose branch it already holds
/// (say, a turn was undone), moves the branch and working copy to main.
pub async fn follow_main(state: &SharedState, sid: &str) -> Result<bool> {
    let Some(s) = db::get_session(&state.db, sid).await? else {
        return Ok(false);
    };
    if s.status() != SessionStatus::Active {
        return Ok(false);
    }
    let live = state.sessions.get(sid);
    let _sg = match &live {
        Some(l) => Some(l.lock.lock().await),
        None => None,
    };
    let bref = branch_ref(sid);
    let work = session_dir(state, &s.document_id, sid).join("work");
    let own = docs::owner_ids(state);
    let moved = with_repo(state, &s.document_id, move |repo| -> Result<Option<Oid>> {
        let tip = gitrepo::ref_tip(repo, &bref)?.context("the session branch is gone")?;
        let head = gitrepo::head(repo)?.context("no main line")?;
        if tip == head || !gitrepo::is_ancestor(repo, tip, head)? {
            return Ok(None);
        }
        gitrepo::set_ref(repo, &bref, Some(tip), head, "follow main")?;
        gitrepo::sync_dir(repo, tip, head, &work, own)?;
        Ok(Some(head))
    })
    .await?;
    if let Some(h) = moved {
        let m = h.to_string();
        sqlx::query("UPDATE sessions SET base = ?, last_commit = ? WHERE id = ?")
            .bind(&m)
            .bind(&m)
            .bind(sid)
            .execute(&state.db)
            .await?;
    }
    Ok(moved.is_some())
}

/// Owner review: merges a flagged branch into the main line (three-way), or reports conflicts.
pub async fn merge_review(
    state: &SharedState,
    caller: &Caller,
    sid: &str,
) -> ApiResult<(SessionRow, String)> {
    caller.require_owner()?;
    let s = load(state, caller, sid).await?;
    if s.status() != SessionStatus::Review {
        return Err(AppError::new(
            StatusCode::CONFLICT,
            "only sessions waiting for review can be merged",
        ));
    }
    let lock = state.doc_lock(&s.document_id);
    let _g = lock.lock().await;
    let bref = branch_ref(&s.id);
    let author = caller.author(state, None);
    let agent = db::get_identity(&state.db, &s.identity_id)
        .await?
        .map(|i| i.name)
        .unwrap_or_default();
    let msg = format!("Merge session {} by {agent}", s.id);
    let r = with_repo(
        state,
        &s.document_id,
        move |repo| -> Result<std::result::Result<Oid, Vec<String>>> {
            let tip = gitrepo::ref_tip(repo, &bref)?.context("the session branch is gone")?;
            let head = gitrepo::head(repo)?.context("no main line")?;
            if gitrepo::is_ancestor(repo, head, tip)? {
                gitrepo::set_ref(repo, MAIN, Some(head), tip, "merge session")?;
                gitrepo::delete_ref(repo, &bref)?;
                return Ok(Ok(tip));
            }
            match gitrepo::merge_trees(repo, head, tip)? {
                Ok(tree) => {
                    let c =
                        gitrepo::commit(repo, MAIN, Some(head), &[head, tip], tree, &author, &msg)?;
                    gitrepo::delete_ref(repo, &bref)?;
                    Ok(Ok(c))
                }
                Err(paths) => Ok(Err(paths)),
            }
        },
    )
    .await?;
    match r {
        Ok(c) => {
            docs::after_commit(state, &s.document_id, c, &caller.name).await?;
            let note = format!("merged into main at {}", docs::short(&c.to_string()));
            db::session_end(&state.db, sid, SessionStatus::Merged, &note).await?;
            Ok((db::get_session(&state.db, sid).await?.unwrap_or(s), note))
        }
        Err(paths) => Err(AppError::new(
            StatusCode::CONFLICT,
            format!(
                "the branch conflicts with the main line in: {}. Fetch both with `texdojo diff main {}` and fix it by hand",
                paths.join(", "),
                s.branch
            ),
        )),
    }
}

/// Owner review: drops a flagged branch.
pub async fn discard(state: &SharedState, caller: &Caller, sid: &str) -> ApiResult<SessionRow> {
    caller.require_owner()?;
    let s = load(state, caller, sid).await?;
    if s.status() != SessionStatus::Review {
        return Err(AppError::new(
            StatusCode::CONFLICT,
            "only sessions waiting for review can be discarded",
        ));
    }
    let bref = branch_ref(&s.id);
    with_repo(state, &s.document_id, move |repo| {
        gitrepo::delete_ref(repo, &bref)
    })
    .await?;
    db::session_end(
        &state.db,
        sid,
        SessionStatus::Closed,
        "discarded after review",
    )
    .await?;
    Ok(db::get_session(&state.db, sid).await?.unwrap_or(s))
}

/// Rebuilds the session's package layer from its working copy's `texdojo.toml` and
/// restarts the container on it.
pub async fn deps_apply(
    state: &SharedState,
    sid: &str,
    mut on_line: impl FnMut(&str) + Send,
) -> Result<String> {
    let s = db::get_session(&state.db, sid)
        .await?
        .context("no such session")?;
    save(state, &s, Some("Update texdojo.toml")).await?;
    let bref = branch_ref(sid);
    let raw = with_repo(state, &s.document_id, move |repo| {
        let tip = gitrepo::ref_tip(repo, &bref)?.context("the session branch is gone")?;
        gitrepo::read_file(repo, tip, manifest::FILE)
    })
    .await?;
    let manifest = Manifest::from_file(raw.as_deref())?;
    let image = layers::image_for(state, &manifest, |l| on_line(l)).await?;
    Ok(image)
}

/// Restarts a session's container on `image` (after `deps apply`). Boxed, because
/// `start` spawns the control handler that calls this.
pub fn restart_on(
    state: SharedState,
    sid: String,
    image: String,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>> {
    Box::pin(async move {
        let s = db::get_session(&state.db, &sid)
            .await?
            .context("no such session")?;
        start(&state, &s, &image).await
    })
}

/// One command from the in-container helper.
async fn control(state: SharedState, sid: String, conn: tokio::net::UnixStream) -> Result<()> {
    let (r, mut w) = conn.into_split();
    let mut line = String::new();
    BufReader::new(r).read_line(&mut line).await?;
    let args: Vec<String> = line
        .trim_end_matches('\n')
        .split('\x1f')
        .map(String::from)
        .collect();
    let live = state.sessions.get(&sid).context("session not running")?;
    live.touch();
    let _ = db::session_touch(&state.db, &sid).await;
    let mut out = String::new();
    let mut code = 0;
    let mut restart: Option<String> = None;
    let mut end_after = false;
    match args.first().map(String::as_str).unwrap_or("help") {
        "save" => {
            let msg = match (args.get(1).map(String::as_str), args.get(2)) {
                (Some("-m"), Some(m)) => Some(m.clone()),
                _ => None,
            };
            let s = db::get_session(&state.db, &sid)
                .await?
                .context("no such session")?;
            let _g = live.lock.lock().await;
            match save(&state, &s, msg.as_deref()).await {
                Ok((tip, true)) => out.push_str(&format!(
                    "saved {} on {}\n",
                    docs::short(&tip.to_string()),
                    s.branch
                )),
                Ok((_, false)) => out.push_str("nothing changed since the last save\n"),
                Err(e) => {
                    out.push_str(&format!("texdojo: save failed: {e:#}\n"));
                    code = 1;
                }
            }
        }
        "build" => {
            let s = db::get_session(&state.db, &sid)
                .await?
                .context("no such session")?;
            let saved = {
                let _g = live.lock.lock().await;
                save(&state, &s, Some("Build check")).await
            };
            let no_wait = args.iter().any(|a| a == "--no-wait");
            match saved {
                Ok((tip, _)) if no_wait => {
                    let by = crate::activity::By::session(&state, &s).await.notifying();
                    let (st, s2) = (state.clone(), s.clone());
                    tokio::spawn(async move {
                        let _ = build_check(&st, &s2, tip, by).await;
                    });
                    out.push_str(&format!(
                        "started the build of {}; the person's preview shows it as it runs. \
                         `texdojo view` waits for it; if it fails, TeX dojo tells you.\n",
                        docs::short(&tip.to_string())
                    ));
                }
                Ok((tip, _)) => {
                    let by = crate::activity::By::session(&state, &s).await;
                    let (text, ok) = build_check(&state, &s, tip, by).await;
                    out.push_str(&text);
                    if !ok {
                        code = 1;
                    }
                }
                Err(e) => {
                    out.push_str(&format!("texdojo: saving the working copy failed: {e:#}\n"));
                    code = 1;
                }
            }
        }
        "view" => {
            let s = db::get_session(&state.db, &sid)
                .await?
                .context("no such session")?;
            let (text, c) = view_command(&state, &s, &live, &args[1..]).await;
            out.push_str(&text);
            code = c;
        }
        "where" => {
            let s = db::get_session(&state.db, &sid)
                .await?
                .context("no such session")?;
            let (text, c) = where_command(&state, &s, &live, &args[1..]).await;
            out.push_str(&text);
            code = c;
        }
        "board" if args.get(1).map(String::as_str) == Some("view") => {
            let s = db::get_session(&state.db, &sid)
                .await?
                .context("no such session")?;
            let (text, c) = board_view_command(&state, &s, &live, &args[2..]).await;
            out.push_str(&text);
            code = c;
        }
        "board" => {
            let s = db::get_session(&state.db, &sid)
                .await?
                .context("no such session")?;
            let work = session_dir(&state, &s.document_id, &s.id).join("work");
            let (text, c) = board_command(&state, &s, &live, &work, &args[1..]).await;
            out.push_str(&text);
            code = c;
        }
        "status" => {
            let s = db::get_session(&state.db, &sid)
                .await?
                .context("no such session")?;
            let doc = db::get_document(&state.db, &s.document_id)
                .await?
                .context("document gone")?;
            out.push_str(&format!(
                "session {} on {} (branch {})\nstarted from {}; last save {}\n",
                s.id,
                doc.slug,
                s.branch,
                docs::short(&s.base),
                s.last_commit.as_deref().map(docs::short).unwrap_or("none")
            ));
            if doc.head.as_deref() != Some(s.base.as_str()) {
                out.push_str("the main line has changed since this session started; ending it will flag the branch for review\n");
            } else {
                out.push_str("ending the session merges the branch into the main line\n");
            }
        }
        "deps" if args.get(1).map(String::as_str) == Some("apply") => {
            let _g = live.lock.lock().await;
            let mut log = String::new();
            match deps_apply(&state, &sid, |l| log.push_str(l)).await {
                Ok(image) => {
                    out.push_str(&log);
                    out.push_str(
                        "the session restarts on the new image in a few seconds; reconnect then\n",
                    );
                    restart = Some(image);
                }
                Err(e) => {
                    out.push_str(&log);
                    out.push_str(&format!("texdojo: {e:#}\n"));
                    code = 1;
                }
            }
        }
        "end" => {
            out.push_str(
                "ending the session: saving, then merging or flagging the branch for review\n",
            );
            end_after = true;
        }
        _ => {
            out.push_str(
                "texdojo commands in a session:\n  \
                 texdojo build [--no-wait]   save, then compile on the server exactly as the PDF the person sees\n  \
                 texdojo view [page...]      render pages of your last build to /run/texdojo/view/ (open them with Read)\n  \
                 texdojo view main.tex:412   render the page a line (or \\label, \"figure 3\") landed on\n  \
                 texdojo where [target]      say which page a line, range, \\label, figure or table is on; alone, list figures and tables\n  \
                 texdojo save [-m message]   commit the working copy to the session branch\n  \
                 texdojo status              show the session and whether the main line moved\n  \
                 texdojo deps apply          rebuild packages from texdojo.toml and restart\n  \
                 texdojo board help          snippet boards: try variants of a figure without touching the document\n  \
                 texdojo end                 end the session and merge (or flag) the branch\n\
                 Compile with: latexmk -lualatex main.tex\n",
            );
        }
    }
    out.push_str(&format!("\x1eexit:{code}\n"));
    let _ = w.write_all(out.as_bytes()).await;
    let _ = w.shutdown().await;
    drop(w);
    if let Some(image) = restart {
        let st = state.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            if let Err(e) = restart_on(st, sid.clone(), image).await {
                warn!(session = %sid, "restart after deps apply failed: {e:#}");
            }
        });
    } else if end_after {
        let st = state.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            if let Err(e) = end(&st, &sid).await {
                warn!(session = %sid, "ending session failed: {e:#}");
            }
        });
    }
    Ok(())
}

/// `texdojo build` in a session: compiles `commit` with the server's real build (its own
/// container and limits, the PDF the person sees), and reports the result and errors.
/// The full log goes to the session's control folder, read-only at /run/texdojo/build.log.
pub async fn build_check(
    state: &SharedState,
    s: &SessionRow,
    commit: Oid,
    by: crate::activity::By,
) -> (String, bool) {
    let Ok(Some(doc)) = db::get_document(&state.db, &s.document_id).await else {
        return ("texdojo: the document is gone\n".into(), false);
    };
    let started = Instant::now();
    let mut rx = loop {
        match crate::builds::spawn_commit(state.clone(), doc.clone(), commit, by.clone()).await {
            Ok(rx) => break rx,
            Err(e)
                if e.status() == StatusCode::CONFLICT
                    && started.elapsed() < Duration::from_secs(600) =>
            {
                // another build of this document is running: wait for it
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            Err(e) => {
                return (
                    format!("texdojo: the build could not start: {}\n", e.message()),
                    false,
                )
            }
        }
    };
    let mut output = String::new();
    let mut result: Option<(Option<i64>, bool, u64)> = None;
    let mut error: Option<String> = None;
    while let Some(ev) = rx.recv().await {
        match ev {
            texdojo_api::Event::Log { text, .. } => output.push_str(&text),
            texdojo_api::Event::Done {
                exit_code,
                timed_out,
                elapsed_ms,
            } => result = Some((exit_code, timed_out, elapsed_ms)),
            texdojo_api::Event::Error { message } => error = Some(message),
            texdojo_api::Event::Started { .. } => {}
        }
    }
    let stem = texdojo_api::main_stem(&doc.main).to_string();
    let log = crate::workspace::read_file(
        &state.cfg.doc_dir(&doc.id).join("build"),
        &format!("{stem}.log"),
    )
    .ok()
    .flatten()
    .map(|b| String::from_utf8_lossy(&b).into_owned())
    .unwrap_or_default();
    let ctl = session_dir(state, &s.document_id, &s.id).join("ctl");
    let _ = std::fs::write(
        ctl.join("build.log"),
        if log.is_empty() { &output } else { &log },
    );
    let _ = std::fs::write(ctl.join("build-output.txt"), &output);
    let short = docs::short(&commit.to_string()).to_string();
    let (ok, mut text) = match (result, error) {
        (_, Some(e)) => (false, format!("build of {short}: error: {e}\n")),
        (Some((Some(0), _, ms)), _) => (
            true,
            format!("build of {short}: ok in {:.0} s\n", ms as f64 / 1000.0),
        ),
        (Some((_, true, ms)), _) => (
            false,
            format!(
                "build of {short}: timed out after {:.0} s\n",
                ms as f64 / 1000.0
            ),
        ),
        (Some((code, _, ms)), _) => (
            false,
            format!(
                "build of {short}: failed (exit {}) after {:.0} s\n",
                code.map(|c| c.to_string()).unwrap_or_else(|| "?".into()),
                ms as f64 / 1000.0
            ),
        ),
        (None, None) => (false, format!("build of {short}: ended without a result\n")),
    };
    if ok {
        if let Some(moved) = crate::locate::after_build(state, &doc, commit).await {
            text.push_str(&moved);
        }
    }
    let errors = log_errors(&log);
    if !errors.is_empty() {
        text.push_str("errors from the log:\n");
        text.push_str(&errors);
    } else if !ok {
        // no TeX error lines: show the end of the build output (killed, missing files…)
        let tail: Vec<&str> = output.lines().rev().take(25).collect();
        text.push_str("end of the build output:\n");
        for l in tail.into_iter().rev() {
            text.push_str(l);
            text.push('\n');
        }
    }
    text.push_str(
        "full log: /run/texdojo/build.log (build output: /run/texdojo/build-output.txt)\n",
    );
    (text, ok)
}

/// TeX error lines (`! …`) with the few lines after each, at most 12 errors.
fn log_errors(log: &str) -> String {
    let lines: Vec<&str> = log.lines().collect();
    let mut out = String::new();
    let mut n = 0;
    let mut i = 0;
    while i < lines.len() && n < 12 {
        if crate::activity::error_line(lines[i]).is_some() {
            n += 1;
            for l in &lines[i..(i + 4).min(lines.len())] {
                out.push_str("  ");
                out.push_str(l);
                out.push('\n');
            }
            i += 4;
        } else {
            i += 1;
        }
    }
    out
}

/// Saves active sessions on a timer and ends idle ones.
pub async fn housekeeping(state: SharedState) {
    let mut last_save = Instant::now();
    loop {
        tokio::time::sleep(Duration::from_secs(60)).await;
        let save_now = last_save.elapsed() >= state.cfg.session_save_every;
        if save_now {
            last_save = Instant::now();
        }
        let rows = match db::list_sessions(&state.db, None, &[SessionStatus::Active]).await {
            Ok(r) => r,
            Err(_) => continue,
        };
        for s in rows {
            let Some(live) = state.sessions.get(&s.id) else {
                continue;
            };
            if live.connections.load(Ordering::SeqCst) == 0
                && live.idle_for() >= state.cfg.session_idle
            {
                if s.agent {
                    // a chat can go on later: stop its container, keep the session
                    if !state.agent_runs.has_session(&s.id) {
                        if let Err(e) = park(&state, &s.id).await {
                            warn!(session = %s.id, "parking idle chat failed: {e:#}");
                        }
                    }
                    continue;
                }
                if let Err(e) = end(&state, &s.id).await {
                    warn!(session = %s.id, "ending idle session failed: {e:#}");
                }
                continue;
            }
            if let Some(c) = &s.container_id {
                if !texdojo_runner::is_running(&state.docker, c).await {
                    let image = s
                        .image
                        .clone()
                        .unwrap_or_else(|| state.cfg.tex_image.clone());
                    warn!(session = %s.id, "session container stopped; restarting it");
                    let _ = start(&state, &s, &image).await;
                    continue;
                }
            }
            if save_now {
                let _g = live.lock.lock().await;
                match save(&state, &s, Some("Autosave")).await {
                    Ok((tip, true)) => {
                        info!(session = %s.id, "autosaved {}", docs::short(&tip.to_string()))
                    }
                    Ok(_) => {}
                    Err(e) => warn!(session = %s.id, "autosave failed: {e:#}"),
                }
            }
        }
    }
}

/// Re-packs an uploaded tar.gz for `/work`: regular files only, safe paths, owned by the
/// session user.
pub fn repack_upload(body: &[u8], uid: u64, gid: u64) -> Result<(Vec<u8>, usize)> {
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(body));
    let mut b = tar::Builder::new(Vec::new());
    let mut n = 0;
    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.to_string_lossy().into_owned();
        if entry.header().entry_type().is_dir() {
            continue;
        }
        if !entry.header().entry_type().is_file() {
            bail!("{path}: only regular files can be uploaded");
        }
        let Some(rel) = safe_rel_path(&path) else {
            bail!("{path}: invalid path");
        };
        let mut data = Vec::new();
        entry.read_to_end(&mut data)?;
        let mut h = tar::Header::new_gnu();
        h.set_size(data.len() as u64);
        h.set_mode(0o644);
        h.set_uid(uid);
        h.set_gid(gid);
        h.set_mtime(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_secs(),
        );
        h.set_entry_type(tar::EntryType::Regular);
        b.append_data(&mut h, rel, &data[..])?;
        n += 1;
    }
    Ok((b.into_inner()?, n))
}

const BOARD_HELP: &str = "texdojo board: snippet boards, files of \\snippet{title} variants in .snippets/ that build with the document's preamble\n  \
texdojo board ls                              list the boards\n  \
texdojo board new [name] --from <label>       a board linked to the figure with that \\label (first variant: Original)\n  \
texdojo board new [name] --line N [--end M] [--file f]   ...or the figure around line N, or exactly lines N-M\n  \
texdojo board new <name>                      an empty board\n  \
texdojo board build <name>                    save, then build the board; prints each snippet's page and errors\n  \
texdojo board promote <name> <snippet> [--force]   put a variant (title or number) into the linked figure\n  \
texdojo board view <name> [snippet] [--dpi N]  render a snippet (title, number or current) to /run/texdojo/view/; open it with Read\n";

/// `texdojo board ...` in a session: works on the working copy at `work`.
async fn board_command(
    state: &SharedState,
    s: &SessionRow,
    live: &Arc<Live>,
    work: &std::path::Path,
    args: &[String],
) -> (String, i32) {
    use crate::boards::{self, text};
    let read = |p: &str| -> Option<String> {
        crate::workspace::read_file(work, p)
            .ok()
            .flatten()
            .map(|b| String::from_utf8_lossy(&b).into_owned())
    };
    let existing = || -> Vec<String> {
        std::fs::read_dir(work.join(texdojo_api::BOARDS_DIR))
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .filter_map(|e| {
                        let n = e.file_name().to_string_lossy().into_owned();
                        let n = n.strip_suffix(".tex")?.to_string();
                        text::valid_name(&n).then_some(n)
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    let flag = |name: &str| -> Option<String> {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1).cloned())
    };
    let positional: Vec<&String> = {
        let mut v = Vec::new();
        let mut i = 1;
        while i < args.len() {
            if args[i].starts_with("--") {
                i += if args[i] == "--force" { 1 } else { 2 };
                continue;
            }
            v.push(&args[i]);
            i += 1;
        }
        v
    };
    let Ok(Some(doc)) = db::get_document(&state.db, &s.document_id).await else {
        return ("texdojo: the document is gone\n".into(), 1);
    };
    let own = docs::owner_ids(state);
    let write = |p: &str, t: &str| -> Result<()> {
        let dest = crate::workspace::resolve(work, p)?;
        if let Some(parent) = dest.parent() {
            if !parent.exists() {
                std::fs::create_dir_all(parent)?;
                own.apply(parent);
            }
        }
        std::fs::write(&dest, t)?;
        own.apply(&dest);
        Ok(())
    };
    match args.first().map(String::as_str).unwrap_or("help") {
        "ls" | "list" => {
            let mut out = String::new();
            let mut names = existing();
            names.sort();
            for n in &names {
                let b = boards::board_of(n, &read(&text::board_path(n)).unwrap_or_default());
                let link = b
                    .link
                    .map(|l| format!(" -> {} in {}", l.label.unwrap_or(l.env), l.file))
                    .unwrap_or_default();
                out.push_str(&format!("{n}{link}: {}\n", b.snippets.join(" | ")));
            }
            if names.is_empty() {
                out.push_str("no boards yet; texdojo board new --from <label> makes one\n");
            }
            (out, 0)
        }
        "new" => {
            let req = texdojo_api::NewBoard {
                name: positional.first().map(|s| s.to_string()),
                label: flag("--from"),
                line: flag("--line").and_then(|v| v.parse().ok()),
                end_line: flag("--end").and_then(|v| v.parse().ok()),
                file: flag("--file"),
                empty: false,
            };
            match boards::plan_new(&doc.main, &req, &existing(), read) {
                Err(m) => (format!("texdojo: {m}\n"), 1),
                Ok((name, t)) => match write(&text::board_path(&name), &t) {
                    Ok(()) => (
                        format!(
                            "made {} (board {name}); add \\snippet{{title}} variants, then texdojo board build {name}\n",
                            text::board_path(&name)
                        ),
                        0,
                    ),
                    Err(e) => (format!("texdojo: {e:#}\n"), 1),
                },
            }
        }
        "build" => {
            let Some(name) = positional.first() else {
                return ("usage: texdojo board build <name>\n".into(), 1);
            };
            let saved = {
                let _g = live.lock.lock().await;
                save(state, s, Some("Board check")).await
            };
            let tip = match saved {
                Ok((tip, _)) => tip,
                Err(e) => {
                    return (
                        format!("texdojo: saving the working copy failed: {e:#}\n"),
                        1,
                    )
                }
            };
            match boards::build_waiting(state, &doc, name, tip).await {
                Err(m) => (format!("texdojo: {m}\n"), 1),
                Ok((ok, output)) => {
                    match (ok, boards::build::kept(state, &doc.id, name, Some(&tip.to_string()))) {
                        (true, Some((b, _))) => (
                            format!(
                                "board {name} built from {}:\n{}the person sees the pages in the editor's board view\n",
                                docs::short(&tip.to_string()),
                                boards::summary(name, &b)
                            ),
                            0,
                        ),
                        _ => (
                            format!(
                                "board {name} did not build. End of the output:\n{}\n",
                                boards::tail(&output, 30)
                            ),
                            1,
                        ),
                    }
                }
            }
        }
        "promote" => {
            let (Some(name), Some(which)) = (positional.first(), positional.get(1)) else {
                return (
                    "usage: texdojo board promote <name> <snippet> [--force]\n".into(),
                    1,
                );
            };
            let force = args.iter().any(|a| a == "--force");
            let Some(board) = read(&text::board_path(name)) else {
                return (format!("texdojo: there is no board {name}\n"), 1);
            };
            match boards::plan_promote(name, &board, which, force, read) {
                Err(boards::PromoteError::Bad(m)) | Err(boards::PromoteError::Drift(m)) => {
                    (format!("texdojo: {m}\n"), 1)
                }
                Ok((changes, message)) => {
                    for c in &changes {
                        if let Err(e) = write(&c.path, &c.text) {
                            return (format!("texdojo: {e:#}\n"), 1);
                        }
                    }
                    (format!("{message}\n"), 0)
                }
            }
        }
        _ => (BOARD_HELP.to_string(), 0),
    }
}

/// Pages asked for on a `texdojo view` line: numbers and ranges ("3", "2-4"), at most 8.
fn parse_pages(args: &[String]) -> std::result::Result<(Vec<u32>, i64), String> {
    let mut pages = Vec::new();
    let mut dpi = 110;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--dpi" {
            dpi = args
                .get(i + 1)
                .and_then(|d| d.parse().ok())
                .ok_or("--dpi needs a number")?;
            i += 2;
            continue;
        }
        if let Some((x, y)) = a.split_once('-') {
            let (x, y): (u32, u32) = (
                x.parse().map_err(|_| format!("not a page range: {a}"))?,
                y.parse().map_err(|_| format!("not a page range: {a}"))?,
            );
            if x == 0 || y < x {
                return Err(format!("not a page range: {a}"));
            }
            pages.extend(x..=y.min(x + 20));
        } else {
            let p: u32 = a.parse().map_err(|_| format!("not a page number: {a}"))?;
            if p == 0 {
                return Err("pages count from 1".into());
            }
            pages.push(p);
        }
        i += 1;
    }
    if pages.is_empty() {
        pages.push(1);
    }
    pages.dedup();
    if pages.len() > 8 {
        return Err("at most 8 pages at a time".into());
    }
    Ok((pages, dpi.clamp(50, 200)))
}

/// `texdojo view` arguments: page numbers and ranges (with --dpi) apart from a lookup
/// target ("main.tex:412", a label, "figure 3").
fn split_view_args(args: &[String]) -> (Vec<String>, Option<String>) {
    let mut pages = Vec::new();
    let mut target: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--dpi" {
            pages.push(a.clone());
            if let Some(d) = args.get(i + 1) {
                pages.push(d.clone());
            }
            i += 2;
            continue;
        }
        let pagey = !a.is_empty() && a.chars().all(|c| c.is_ascii_digit() || c == '-');
        let after_kind = target.last().is_some_and(|t| {
            matches!(
                t.to_lowercase().trim_end_matches('.'),
                "figure" | "fig" | "table" | "tab"
            )
        });
        if pagey && !after_kind {
            pages.push(a.clone());
        } else {
            target.push(a.clone());
        }
        i += 1;
    }
    let target = (!target.is_empty()).then(|| target.join(" "));
    (pages, target)
}

/// `texdojo where [target]`: which page a line, range, label, figure or table of this
/// session's work is on, in its latest build; alone, every figure and table.
async fn where_command(
    state: &SharedState,
    s: &SessionRow,
    live: &Arc<Live>,
    args: &[String],
) -> (String, i32) {
    let target = args.join(" ");
    let target = target.trim();
    let r: Result<crate::locate::Answer> = async {
        let w = session_work(state, s, live).await?;
        crate::mcp::tools::lookup(state, &w, (!target.is_empty()).then_some(target)).await
    }
    .await;
    match r {
        Ok(a) => {
            let failed = !target.is_empty() && a.page.is_none();
            (format!("{}\n", a.text.trim_end()), i32::from(failed))
        }
        Err(e) => (format!("texdojo: {e:#}\n"), 1),
    }
}

/// Where `texdojo view` writes its images, on the host and in the container.
fn view_dir(state: &SharedState, s: &SessionRow) -> Result<std::path::PathBuf> {
    let d = session_dir(state, &s.document_id, &s.id)
        .join("ctl")
        .join("view");
    std::fs::create_dir_all(&d)?;
    Ok(d)
}

async fn session_work(
    state: &SharedState,
    s: &SessionRow,
    live: &Arc<Live>,
) -> Result<crate::mcp::tools::Work> {
    let doc = db::get_document(&state.db, &s.document_id)
        .await?
        .context("the document is gone")?;
    Ok(crate::mcp::tools::Work {
        doc,
        s: s.clone(),
        live: live.clone(),
        container: s
            .container_id
            .clone()
            .context("the session has no container")?,
    })
}

/// `texdojo view [page...] [--dpi N]`: renders pages of this session's latest build (or
/// main's, before the session built) for Claude's Read tool, and tells the editor which
/// page Claude is looking at. Waits for a build of this work that is still running.
async fn view_command(
    state: &SharedState,
    s: &SessionRow,
    live: &Arc<Live>,
    args: &[String],
) -> (String, i32) {
    let (page_args, target) = split_view_args(args);
    let (mut pages, dpi) = match parse_pages(&page_args) {
        Ok(p) => p,
        Err(e) => {
            return (
                format!(
                    "texdojo: {e}\nusage: texdojo view [page|from-to ...] [--dpi 50-200]\n       \
                     texdojo view main.tex:412 | <label> | figure 3 [--dpi 50-200]\n"
                ),
                2,
            )
        }
    };
    let r: Result<String> = async {
        let w = session_work(state, s, live).await?;
        let bref = branch_ref(&s.id);
        let tips: Vec<Oid> = with_repo(state, &s.document_id, move |repo| {
            let mut v = Vec::new();
            if let Some(t) = gitrepo::ref_tip(repo, &bref)? {
                v.push(t);
            }
            if let Some(h) = gitrepo::head(repo)? {
                v.push(h);
            }
            Ok(v)
        })
        .await?;
        let mut out = String::new();
        if crate::activity::wait_for_builds(state, &s.document_id, &tips).await {
            out.push_str("(waited for the build of your work to finish)\n");
        }
        let Some(b) = crate::activity::pick_build(state, &s.document_id, tips).await else {
            anyhow::bail!("there is no built PDF of your work yet; run `texdojo build` first");
        };
        let pdf = tokio::fs::read(
            state
                .cfg
                .doc_dir(&s.document_id)
                .join(b.pdf_path.as_deref().unwrap_or_default()),
        )
        .await
        .context("that build's PDF is no longer kept; run `texdojo build`")?;
        if let Some(t) = &target {
            let a = crate::mcp::tools::lookup_in(state, &w, &b, Some(t)).await?;
            match a.page {
                Some(p) => {
                    pages = vec![p];
                    out.push_str(&a.text);
                    out.push('\n');
                }
                None => anyhow::bail!("{}", a.text),
            }
        }
        let dir = view_dir(state, s)?;
        let short = docs::short(&b.commit_sha).to_string();
        out.push_str(&format!("from the build of {short} ({}):\n", b.started_at));
        let by = crate::activity::By::session(state, s).await;
        let mut shown = None;
        for p in &pages {
            match crate::mcp::tools::render(state, &w, pdf.clone(), *p as i64, dpi).await? {
                Ok(png) => {
                    let name = format!("page-{p}.png");
                    std::fs::write(dir.join(&name), &png)?;
                    out.push_str(&format!("  page {p}: {CTL_DIR}/view/{name}\n"));
                    shown = Some(*p);
                }
                Err(m) => out.push_str(&format!(
                    "  page {p}: {}\n",
                    if [
                        "Wrong page range",
                        "first page",
                        "greater than the number of pages",
                        "out of range"
                    ]
                    .iter()
                    .any(|k| m.contains(k))
                    {
                        "the PDF has fewer pages".to_string()
                    } else {
                        m
                    }
                )),
            }
        }
        if let Some(p) = shown {
            crate::events::viewed(
                state,
                &s.document_id,
                by.public,
                Some(b.commit_sha.clone()),
                Some(p),
                None,
            );
            out.push_str("Open the images with Read to see them.\n");
        } else {
            anyhow::bail!("{out}no page rendered");
        }
        Ok(out)
    }
    .await;
    match r {
        Ok(t) => (t, 0),
        Err(e) => (format!("texdojo: {e:#}\n"), 1),
    }
}

/// `texdojo board view <name> [snippet] [--dpi N]`: one snippet of a board's latest build
/// as an image for Read.
async fn board_view_command(
    state: &SharedState,
    s: &SessionRow,
    live: &Arc<Live>,
    args: &[String],
) -> (String, i32) {
    let mut dpi = 150;
    let mut pos = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--dpi" {
            dpi = args.get(i + 1).and_then(|d| d.parse().ok()).unwrap_or(150);
            i += 2;
        } else {
            pos.push(args[i].clone());
            i += 1;
        }
    }
    let Some(name) = pos.first().cloned() else {
        return (
            "usage: texdojo board view <name> [snippet title|number|current] [--dpi N]\n".into(),
            2,
        );
    };
    let which = pos
        .get(1..)
        .map(|v| v.join(" "))
        .filter(|w| !w.is_empty())
        .unwrap_or_else(|| "1".into());
    let r: Result<String> = async {
        let w = session_work(state, s, live).await?;
        let Some((built, path)) = crate::boards::build::kept(state, &s.document_id, &name, None)
        else {
            anyhow::bail!("board {name} has no build yet; run `texdojo board build {name}`");
        };
        let sn = crate::mcp::tools::pick_snippet(&built, &which)
            .map_err(|e| anyhow::anyhow!("{e}\n{}", crate::boards::summary(&name, &built)))?
            .clone();
        let Some(page) = sn.page else {
            anyhow::bail!(
                "snippet {which:?} made no page; its errors:\n{}",
                crate::boards::summary(&name, &built)
            );
        };
        let pdf = tokio::fs::read(&path)
            .await
            .context("the board's PDF is no longer kept; build it again")?;
        let png = match crate::mcp::tools::render(state, &w, pdf, page as i64, dpi.clamp(50, 200))
            .await?
        {
            Ok(p) => p,
            Err(m) => anyhow::bail!(m),
        };
        let title = if sn.current {
            "Current".to_string()
        } else if sn.title.is_empty() {
            format!("snippet {page}")
        } else {
            sn.title.clone()
        };
        let file = format!("{name}-{page}.png");
        std::fs::write(view_dir(state, s)?.join(&file), &png)?;
        let by = crate::activity::By::session(state, s).await;
        crate::events::viewed(
            state,
            &s.document_id,
            by.public,
            Some(built.commit.clone()),
            None,
            Some((name.clone(), title.clone())),
        );
        Ok(format!(
            "\"{title}\" from board {name} (built from {}): {CTL_DIR}/view/{file}\nOpen it with Read to see it.\n",
            docs::short(&built.commit)
        ))
    }
    .await;
    match r {
        Ok(t) => (t, 0),
        Err(e) => (format!("texdojo: {e:#}\n"), 1),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn view_targets() {
        let v = |a: &[&str]| {
            super::split_view_args(&a.iter().map(|s| s.to_string()).collect::<Vec<_>>())
        };
        assert_eq!(v(&["3", "5-6"]), (vec!["3".into(), "5-6".into()], None));
        assert_eq!(v(&["main.tex:412"]), (vec![], Some("main.tex:412".into())));
        assert_eq!(
            v(&["figure", "3", "--dpi", "150"]),
            (vec!["--dpi".into(), "150".into()], Some("figure 3".into()))
        );
        assert_eq!(v(&["fig:gain"]), (vec![], Some("fig:gain".into())));
    }

    #[test]
    fn view_pages() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(super::parse_pages(&a(&[])).unwrap(), (vec![1], 110));
        assert_eq!(
            super::parse_pages(&a(&["2-4", "7", "--dpi", "80"])).unwrap(),
            (vec![2, 3, 4, 7], 80)
        );
        assert!(super::parse_pages(&a(&["0"])).is_err());
        assert!(super::parse_pages(&a(&["1-9"])).is_err());
        assert_eq!(super::parse_pages(&a(&["--dpi", "900"])).unwrap().1, 200);
    }

    use super::*;

    fn tar_of(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        for (p, d) in files {
            let mut h = tar::Header::new_gnu();
            h.set_size(d.len() as u64);
            h.set_mode(0o644);
            h.set_entry_type(tar::EntryType::Regular);
            h.set_cksum();
            b.append_data(&mut h, p, *d).unwrap();
        }
        b.into_inner().unwrap()
    }

    #[test]
    fn work_tar_filtering() {
        let t = tar_of(&[
            ("work/main.tex", b"x"),
            ("work/main.pdf", b"pdf"),
            ("work/main.aux", b"aux"),
            ("work/.hidden", b"h"),
            ("work/figs/a.pdf", b"fig"),
            ("work/notes.txt", b"n"),
            ("work/.gitignore", b"notes.txt\n"),
            ("work/__pycache__/x.pyc", b"c"),
        ]);
        let files = files_from_tar(&t, "main").unwrap();
        let names: Vec<_> = files.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(names, ["main.tex", "figs/a.pdf"]);
        assert!(files.hides(".hidden") && files.hides("notes.txt") && files.hides(".gitignore"));
        assert!(!files.hides("main.tex") && !files.hides(".snippets/sweep.tex"));
    }

    #[test]
    fn saves_keep_hidden_files_and_boards() {
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init_bare(dir.path()).unwrap();
        let f = |p: &str, d: &[u8]| NewFile {
            path: p.into(),
            data: d.to_vec(),
            executable: false,
        };
        let tree = gitrepo::tree_from_files(
            &repo,
            &[
                f("main.tex", b"old"),
                f("gone.tex", b"g"),
                f(".gitignore", b"notes.txt\n"),
                f(".texdojo/comments.json", b"[]"),
                f(".snippets/old.tex", b"o"),
                f("notes.txt", b"n"),
            ],
        )
        .unwrap();
        let sig = git2::Signature::now("t", "t@example.com").unwrap();
        let tip = repo
            .commit(
                None,
                &sig,
                &sig,
                "base",
                &repo.find_tree(tree).unwrap(),
                &[],
            )
            .unwrap();
        // the session edited main.tex, deleted gone.tex and the old board, made a new one
        let t = tar_of(&[
            ("work/main.tex", b"new"),
            ("work/.gitignore", b"notes.txt\n"),
            ("work/.snippets/new.tex", b"b"),
            ("work/.texdojo/comments.json", b"[]"),
        ]);
        let work = files_from_tar(&t, "main").unwrap();
        let out = save_tree(&repo, tip, &work).unwrap();
        let c = repo
            .commit(None, &sig, &sig, "save", &repo.find_tree(out).unwrap(), &[])
            .unwrap();
        let names: Vec<String> = gitrepo::list_files(&repo, Some(c))
            .unwrap()
            .into_keys()
            .collect();
        assert_eq!(
            names,
            [
                ".gitignore",
                ".snippets/new.tex",
                ".texdojo/comments.json",
                "main.tex",
                "notes.txt"
            ]
        );
    }

    #[test]
    fn repack_rejects_traversal() {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        {
            let mut b = tar::Builder::new(&mut gz);
            let mut h = tar::Header::new_gnu();
            h.set_size(1);
            h.set_entry_type(tar::EntryType::Regular);
            h.as_gnu_mut().unwrap().name[..9].copy_from_slice(b"../escape");
            h.set_cksum();
            b.append(&h, &b"x"[..]).unwrap();
            b.finish().unwrap();
        }
        let body = gz.finish().unwrap();
        assert!(repack_upload(&body, 1000, 1000).is_err());
    }
}
