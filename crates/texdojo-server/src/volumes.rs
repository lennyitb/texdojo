//! Volumes: folders on someone's computer, attached read-only to a document as a
//! network drive.
//!
//! Nothing is copied when a folder is attached. The editor holds a connection open
//! (`GET .../volumes/{name}/serve`, ndjson) and the server sends it requests on it:
//! what is at a path (`stat`), what a folder holds (`list`), and a range of a file's
//! bytes (`read`). The editor answers each with a `POST .../answers/{rid}`. The
//! server's FUSE filesystem (`volfs`) turns file operations under `/volumes` in a
//! document's containers into those requests, so a folder of any size attaches at
//! once and only what is read crosses the network. Blocks that were read are kept
//! in memory (`TEXDOJO_VOLUME_CACHE_MB`) for as long as the file's size and
//! modification time stay the same; what a path holds is trusted for a second.
//!
//! A volume stays attached while its connection is up. When the connection drops
//! (a laptop sleeps, the network blips) requests fail until the editor reconnects;
//! after three minutes without one the volume is ejected. Volumes are never
//! committed or backed up.

use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::{Deserialize, Serialize};
use texdojo_api::Volume;
use texdojo_runner::Mount;
use tokio::sync::{mpsc, oneshot};
use tracing::info;

use crate::api::{ApiResult, AppError};
use crate::auth::Caller;
use crate::{docs, SharedState};

/// Where volumes appear inside containers.
pub const TARGET: &str = "/volumes";

/// A volume whose editor has been gone this long is ejected.
const STALE: Duration = Duration::from_secs(180);

/// How long a request waits for the editor's answer.
const WAIT: Duration = Duration::from_secs(30);

/// How long what a path holds is trusted before the editor is asked again.
pub const FRESH: Duration = Duration::from_secs(1);

/// Files are read and cached in blocks of this many bytes.
pub const BLOCK: u64 = 1 << 20;

/// Keepalive lines on the serve stream, well inside proxies' read timeouts.
const KEEPALIVE: Duration = Duration::from_secs(20);

/// The read-only `/volumes` mount for a document's containers: the document's folder
/// in the volume filesystem, or an empty folder where that filesystem isn't mounted.
pub fn mount(state: &SharedState, doc: &str) -> anyhow::Result<Mount> {
    if state.volumes.mounted() {
        return Ok(Mount::ro(
            state.cfg.host_path(&format!("{}/{doc}", crate::volfs::DIR)),
            TARGET,
        ));
    }
    std::fs::create_dir_all(state.cfg.doc_dir(doc).join("volumes"))?;
    Ok(Mount::ro(state.cfg.host_doc_dir(doc, "volumes"), TARGET))
}

/// Volumes a failed build's log refers to that are not attached now, e.g. after an eject.
pub fn missing_in_log(state: &SharedState, doc: &str, log: &str) -> Vec<String> {
    let attached = state.volumes.names(doc);
    let mut out: Vec<String> = Vec::new();
    for (i, _) in log.match_indices("/volumes/") {
        let name: String = log[i + "/volumes/".len()..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            .collect();
        if valid_name(&name) && !attached.contains(&name) && !out.contains(&name) {
            out.push(name);
        }
    }
    out
}

pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_. ".contains(c))
}

/// Whether a name inside a volume is left out (hidden files, `node_modules`).
pub fn skipped(name: &str) -> bool {
    name.starts_with('.') || name == "node_modules"
}

// ---------------------------------------------------------------- the hub

/// What the editor says is at a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stat {
    pub dir: bool,
    pub size: u64,
    /// Modification time, milliseconds since 1970.
    pub mtime: u64,
}

impl Stat {
    pub fn modified(&self) -> SystemTime {
        UNIX_EPOCH + Duration::from_millis(self.mtime)
    }
}

#[derive(Debug, Clone, Deserialize)]
struct WireStat {
    kind: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    mtime: f64,
}

impl WireStat {
    fn stat(&self) -> Stat {
        Stat {
            dir: self.kind == "dir",
            size: self.size,
            mtime: self.mtime.max(0.0) as u64,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
struct WireEntry {
    name: String,
    #[serde(flatten)]
    stat: WireStat,
}

#[derive(Debug, Deserialize)]
struct WireList {
    entries: Vec<WireEntry>,
}

/// Why a request failed, as an errno.
pub type Errno = i32;

/// One editor connection serving a volume.
struct Link {
    /// Which connection this is; a reconnect replaces it.
    conn: u64,
    tx: Option<mpsc::UnboundedSender<Bytes>>,
    /// When it last connected or dropped.
    since: Instant,
}

type Pending = HashMap<u64, (String, String, oneshot::Sender<Result<Bytes, Errno>>)>;

/// Cached blocks of files, oldest first out.
#[derive(Default)]
struct Blocks {
    map: HashMap<BlockKey, Bytes>,
    order: VecDeque<BlockKey>,
    bytes: u64,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct BlockKey {
    doc: String,
    vol: String,
    path: String,
    size: u64,
    mtime: u64,
    index: u64,
}

/// When a path was last asked about, and what was there.
type Seen = (Instant, Option<Stat>);

/// Every attached volume, and the requests waiting on editors.
pub struct Hub {
    links: Mutex<HashMap<(String, String), Link>>,
    pending: Mutex<Pending>,
    next: AtomicU64,
    stats: Mutex<HashMap<(String, String, String), Seen>>,
    blocks: Mutex<Blocks>,
    cache_bytes: AtomicU64,
    mounted: std::sync::atomic::AtomicBool,
}

impl Default for Hub {
    fn default() -> Self {
        Hub {
            links: Default::default(),
            pending: Default::default(),
            next: AtomicU64::new(1),
            stats: Default::default(),
            blocks: Default::default(),
            cache_bytes: AtomicU64::new(256 << 20),
            mounted: Default::default(),
        }
    }
}

#[derive(Serialize)]
struct Ask<'a> {
    id: u64,
    op: &'a str,
    path: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    offset: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    length: Option<u64>,
}

fn line(v: &impl Serialize) -> Bytes {
    let mut b = serde_json::to_vec(v).unwrap_or_default();
    b.push(b'\n');
    Bytes::from(b)
}

impl Hub {
    pub fn set_cache_mb(&self, mb: u64) {
        self.cache_bytes.store(mb << 20, Ordering::Relaxed);
    }

    pub fn set_mounted(&self) {
        self.mounted.store(true, Ordering::Relaxed);
    }

    pub fn mounted(&self) -> bool {
        self.mounted.load(Ordering::Relaxed)
    }

    /// The document's attached volumes, sorted.
    pub fn names(&self, doc: &str) -> Vec<String> {
        let mut v: Vec<String> = self
            .links
            .lock()
            .unwrap()
            .keys()
            .filter(|(d, _)| d == doc)
            .map(|(_, n)| n.clone())
            .collect();
        v.sort();
        v
    }

    pub fn attached(&self, doc: &str, name: &str) -> bool {
        self.links
            .lock()
            .unwrap()
            .contains_key(&(doc.to_string(), name.to_string()))
    }

    fn info(&self, doc: &str, name: &str) -> Option<Volume> {
        let links = self.links.lock().unwrap();
        let l = links.get(&(doc.to_string(), name.to_string()))?;
        Some(Volume {
            name: name.to_string(),
            connected: l.tx.is_some(),
            idle_secs: if l.tx.is_some() {
                0
            } else {
                l.since.elapsed().as_secs()
            },
        })
    }

    /// A new connection for the volume; it replaces any earlier one.
    fn connect(&self, doc: &str, name: &str) -> (u64, mpsc::UnboundedReceiver<Bytes>) {
        let conn = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::unbounded_channel();
        self.links.lock().unwrap().insert(
            (doc.to_string(), name.to_string()),
            Link {
                conn,
                tx: Some(tx),
                since: Instant::now(),
            },
        );
        self.forget_cached(doc, name);
        (conn, rx)
    }

    /// The connection `conn` went away; the volume waits for a reconnect.
    fn dropped(&self, doc: &str, name: &str, conn: u64) {
        let mut links = self.links.lock().unwrap();
        if let Some(l) = links.get_mut(&(doc.to_string(), name.to_string())) {
            if l.conn == conn {
                l.tx = None;
                l.since = Instant::now();
                drop(links);
                self.fail_pending(doc, name);
            }
        }
    }

    /// Ends every editor's stream (the server is stopping); volumes wait for reconnects.
    pub fn close_all(&self) {
        let mut links = self.links.lock().unwrap();
        for l in links.values_mut() {
            l.tx = None;
            l.since = Instant::now();
        }
        drop(links);
        for (_, (_, _, tx)) in self.pending.lock().unwrap().drain() {
            let _ = tx.send(Err(libc_errno::EIO));
        }
    }

    pub fn eject(&self, doc: &str, name: &str) -> bool {
        let gone = self
            .links
            .lock()
            .unwrap()
            .remove(&(doc.to_string(), name.to_string()))
            .is_some();
        self.fail_pending(doc, name);
        self.forget_cached(doc, name);
        gone
    }

    fn fail_pending(&self, doc: &str, name: &str) {
        let mut p = self.pending.lock().unwrap();
        let ids: Vec<u64> = p
            .iter()
            .filter(|(_, (d, n, _))| d == doc && n == name)
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            if let Some((_, _, tx)) = p.remove(&id) {
                let _ = tx.send(Err(libc_errno::EIO));
            }
        }
    }

    fn forget_cached(&self, doc: &str, name: &str) {
        self.stats
            .lock()
            .unwrap()
            .retain(|(d, n, _), _| !(d == doc && n == name));
        let mut b = self.blocks.lock().unwrap();
        let keep: Vec<BlockKey> = b
            .order
            .iter()
            .filter(|k| !(k.doc == doc && k.vol == name))
            .cloned()
            .collect();
        let gone: Vec<BlockKey> = b
            .order
            .iter()
            .filter(|k| k.doc == doc && k.vol == name)
            .cloned()
            .collect();
        for k in gone {
            if let Some(v) = b.map.remove(&k) {
                b.bytes -= v.len() as u64;
            }
        }
        b.order = keep.into();
    }

    /// Volumes whose editor has been gone too long.
    fn stale(&self) -> Vec<(String, String)> {
        self.links
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, l)| l.tx.is_none() && l.since.elapsed() > STALE)
            .map(|(k, _)| k.clone())
            .collect()
    }

    /// The editor's answer to `op` on `path`.
    async fn ask(
        &self,
        doc: &str,
        name: &str,
        op: &str,
        path: &str,
        range: Option<(u64, u64)>,
    ) -> Result<Bytes, Errno> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let links = self.links.lock().unwrap();
            let Some(link) = links.get(&(doc.to_string(), name.to_string())) else {
                return Err(libc_errno::ENOENT);
            };
            let Some(out) = &link.tx else {
                return Err(libc_errno::EIO);
            };
            self.pending
                .lock()
                .unwrap()
                .insert(id, (doc.to_string(), name.to_string(), tx));
            let ask = Ask {
                id,
                op,
                path,
                offset: range.map(|r| r.0),
                length: range.map(|r| r.1),
            };
            if out.send(line(&ask)).is_err() {
                self.pending.lock().unwrap().remove(&id);
                return Err(libc_errno::EIO);
            }
        }
        match tokio::time::timeout(WAIT, rx).await {
            Ok(Ok(r)) => r,
            _ => {
                self.pending.lock().unwrap().remove(&id);
                Err(libc_errno::EIO)
            }
        }
    }

    /// An answer from the editor.
    fn answer(&self, doc: &str, name: &str, id: u64, r: Result<Bytes, Errno>) -> bool {
        let mut p = self.pending.lock().unwrap();
        match p.get(&id) {
            Some((d, n, _)) if d == doc && n == name => {}
            _ => return false,
        }
        let (_, _, tx) = p.remove(&id).unwrap();
        tx.send(r).is_ok()
    }

    fn remember(&self, doc: &str, name: &str, path: &str, s: Option<Stat>) {
        self.stats.lock().unwrap().insert(
            (doc.to_string(), name.to_string(), path.to_string()),
            (Instant::now(), s),
        );
    }

    /// What is at `path` in the volume (`""` is its top), or `ENOENT`.
    pub async fn stat(&self, doc: &str, name: &str, path: &str) -> Result<Stat, Errno> {
        let key = (doc.to_string(), name.to_string(), path.to_string());
        if let Some((at, s)) = self.stats.lock().unwrap().get(&key) {
            if at.elapsed() < FRESH {
                return s.ok_or(libc_errno::ENOENT);
            }
        }
        match self.ask(doc, name, "stat", path, None).await {
            Ok(body) => {
                let w: WireStat = serde_json::from_slice(&body).map_err(|_| libc_errno::EIO)?;
                let s = w.stat();
                self.remember(doc, name, path, Some(s));
                Ok(s)
            }
            Err(e) => {
                if e == libc_errno::ENOENT && self.attached(doc, name) {
                    self.remember(doc, name, path, None);
                }
                Err(e)
            }
        }
    }

    /// What the folder at `path` holds, hidden files and `node_modules` left out.
    pub async fn list(
        &self,
        doc: &str,
        name: &str,
        path: &str,
    ) -> Result<Vec<(String, Stat)>, Errno> {
        let body = self.ask(doc, name, "list", path, None).await?;
        let w: WireList = serde_json::from_slice(&body).map_err(|_| libc_errno::EIO)?;
        let mut out = Vec::new();
        for e in w.entries {
            if e.name.is_empty() || e.name.contains('/') || skipped(&e.name) {
                continue;
            }
            let s = e.stat.stat();
            let p = if path.is_empty() {
                e.name.clone()
            } else {
                format!("{path}/{}", e.name)
            };
            self.remember(doc, name, &p, Some(s));
            out.push((e.name, s));
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }

    /// Up to `length` bytes of the file at `path` from `offset`, as of `stat`.
    pub async fn read(
        &self,
        doc: &str,
        name: &str,
        path: &str,
        stat: Stat,
        offset: u64,
        length: u64,
    ) -> Result<Vec<u8>, Errno> {
        let end = (offset + length).min(stat.size);
        let mut out = Vec::with_capacity(end.saturating_sub(offset) as usize);
        let mut at = offset;
        while at < end {
            let index = at / BLOCK;
            let block = self.block(doc, name, path, stat, index).await?;
            let start = (at - index * BLOCK) as usize;
            if start >= block.len() {
                break; // the file is shorter than it said
            }
            let take = ((end - at) as usize).min(block.len() - start);
            out.extend_from_slice(&block[start..start + take]);
            at += take as u64;
        }
        Ok(out)
    }

    async fn block(
        &self,
        doc: &str,
        name: &str,
        path: &str,
        stat: Stat,
        index: u64,
    ) -> Result<Bytes, Errno> {
        let key = BlockKey {
            doc: doc.to_string(),
            vol: name.to_string(),
            path: path.to_string(),
            size: stat.size,
            mtime: stat.mtime,
            index,
        };
        if let Some(b) = self.blocks.lock().unwrap().map.get(&key) {
            return Ok(b.clone());
        }
        let from = index * BLOCK;
        let len = BLOCK.min(stat.size.saturating_sub(from));
        let data = self.ask(doc, name, "read", path, Some((from, len))).await?;
        let cap = self.cache_bytes.load(Ordering::Relaxed);
        let mut b = self.blocks.lock().unwrap();
        if !b.map.contains_key(&key) && (data.len() as u64) <= cap {
            b.bytes += data.len() as u64;
            b.map.insert(key.clone(), data.clone());
            b.order.push_back(key);
            while b.bytes > cap {
                let Some(old) = b.order.pop_front() else {
                    break;
                };
                if let Some(v) = b.map.remove(&old) {
                    b.bytes -= v.len() as u64;
                }
            }
        }
        Ok(data)
    }
}

/// The errno values the volume filesystem answers with.
pub mod libc_errno {
    pub const ENOENT: i32 = 2;
    pub const EIO: i32 = 5;
    pub const EACCES: i32 = 13;
    pub const ENOTDIR: i32 = 20;
    pub const EISDIR: i32 = 21;

    pub fn parse(s: &str) -> i32 {
        match s {
            "ENOENT" => ENOENT,
            "EACCES" | "EPERM" => EACCES,
            "ENOTDIR" => ENOTDIR,
            "EISDIR" => EISDIR,
            _ => EIO,
        }
    }
}

/// Ejects volumes whose editor stayed away. Runs every 30 seconds.
pub async fn sweeper(state: SharedState) {
    loop {
        tokio::time::sleep(Duration::from_secs(30)).await;
        for (doc, name) in state.volumes.stale() {
            info!(doc = %doc, volume = %name, "ejecting a volume whose editor went away");
            state.volumes.eject(&doc, &name);
        }
    }
}

// ---------------------------------------------------------------- routes

fn check_name(name: &str) -> ApiResult<()> {
    if valid_name(name) {
        Ok(())
    } else {
        Err(AppError::new(
            StatusCode::BAD_REQUEST,
            "a volume name is up to 64 letters, digits, spaces, '-', '_' or '.', not starting with '.'",
        ))
    }
}

pub async fn list(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
) -> ApiResult<Json<Vec<Volume>>> {
    let doc = docs::load(&state, &c, &id).await?;
    let out = state
        .volumes
        .names(&doc.id)
        .iter()
        .filter_map(|n| state.volumes.info(&doc.id, n))
        .collect();
    Ok(Json(out))
}

/// Ends the stream's connection when the editor hangs up.
struct Guard {
    state: SharedState,
    doc: String,
    name: String,
    conn: u64,
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.state.volumes.dropped(&self.doc, &self.name, self.conn);
    }
}

/// `GET /documents/{id}/volumes/{name}/serve`: attaches the volume (or reconnects to
/// it) for as long as the editor keeps this stream open, and carries the server's
/// requests to it as ndjson.
pub async fn serve(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path((id, name)): Path<(String, String)>,
) -> ApiResult<Response> {
    c.require_owner()?;
    check_name(&name)?;
    if !state.volumes.mounted() {
        return Err(AppError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "this server can't attach folders: its volume filesystem isn't mounted (it needs /dev/fuse; see docs/self-hosting.md)",
        ));
    }
    let doc = docs::load(&state, &c, &id).await?;
    let fresh = !state.volumes.attached(&doc.id, &name);
    let (conn, rx) = state.volumes.connect(&doc.id, &name);
    if fresh {
        info!(doc = %doc.slug, volume = %name, "volume attached");
    }
    let hello = line(&serde_json::json!({ "op": "hello", "volume": name }));
    let guard = Guard {
        state: state.clone(),
        doc: doc.id.clone(),
        name: name.clone(),
        conn,
    };
    let stream = futures_util::stream::unfold(
        (rx, Some(hello), guard),
        |(mut rx, first, guard)| async move {
            if let Some(h) = first {
                return Some((Ok::<_, Infallible>(h), (rx, None, guard)));
            }
            match tokio::time::timeout(KEEPALIVE, rx.recv()).await {
                Ok(Some(b)) => Some((Ok(b), (rx, None, guard))),
                Ok(None) => None, // ejected or replaced
                Err(_) => Some((
                    Ok(Bytes::from_static(b"{\"op\":\"ping\"}\n")),
                    (rx, None, guard),
                )),
            }
        },
    );
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/x-ndjson"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
    Ok((headers, Body::from_stream(stream)).into_response())
}

#[derive(Deserialize)]
pub struct AnswerQuery {
    /// Set when the editor could not do it: ENOENT, EACCES, ENOTDIR, EISDIR or EIO.
    error: Option<String>,
}

/// `POST /documents/{id}/volumes/{name}/answers/{rid}`: the editor's answer to a
/// request: JSON for `stat` and `list`, the bytes for `read`, or `?error=ENOENT`.
pub async fn answer(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path((id, name, rid)): Path<(String, String, u64)>,
    Query(q): Query<AnswerQuery>,
    body: Bytes,
) -> ApiResult<StatusCode> {
    c.require_owner()?;
    let doc = docs::load(&state, &c, &id).await?;
    let r = match q.error {
        Some(e) => Err(libc_errno::parse(&e)),
        None => Ok(body),
    };
    if state.volumes.answer(&doc.id, &name, rid, r) {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(AppError::new(
            StatusCode::GONE,
            "nothing is waiting for that answer any more",
        ))
    }
}

/// The upload-the-whole-folder API that came before; editors that still use it are told to update.
pub async fn upload_gone() -> AppError {
    AppError::new(
        StatusCode::GONE,
        "folders now attach on demand: update TeX dojo editor",
    )
}

pub async fn eject(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path((id, name)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    c.require_owner()?;
    check_name(&name)?;
    let doc = docs::load(&state, &c, &id).await?;
    if !state.volumes.eject(&doc.id, &name) {
        return Err(AppError::new(StatusCode::NOT_FOUND, "no such volume"));
    }
    info!(doc = %doc.slug, volume = %name, "volume ejected");
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn names_and_skips() {
        assert!(valid_name("lab data") && valid_name("figs-2026"));
        assert!(!valid_name(".git") && !valid_name("a/b") && !valid_name(""));
        assert!(skipped(".git") && skipped("node_modules") && skipped(".DS_Store"));
        assert!(!skipped("fig1.pdf"));
    }

    /// Plays the editor: answers every request from a small in-memory folder.
    fn editor(hub: Arc<Hub>, mut rx: mpsc::UnboundedReceiver<Bytes>, reads: Arc<AtomicU64>) {
        tokio::spawn(async move {
            let file = vec![7u8; (BLOCK + 10) as usize];
            while let Some(l) = rx.recv().await {
                let v: serde_json::Value = serde_json::from_slice(&l).unwrap();
                let Some(id) = v["id"].as_u64() else { continue };
                let path = v["path"].as_str().unwrap();
                let r = match (v["op"].as_str().unwrap(), path) {
                    ("stat", "") | ("stat", "sub") => Ok(r#"{"kind":"dir","mtime":5}"#.into()),
                    ("stat", "sub/big.bin") => {
                        Ok(format!(r#"{{"kind":"file","size":{},"mtime":5}}"#, file.len()))
                    }
                    ("list", "") => Ok(r#"{"entries":[{"name":"sub","kind":"dir","mtime":5},{"name":".git","kind":"dir"}]}"#.into()),
                    ("read", "sub/big.bin") => {
                        reads.fetch_add(1, Ordering::Relaxed);
                        let o = v["offset"].as_u64().unwrap() as usize;
                        let n = v["length"].as_u64().unwrap() as usize;
                        hub.answer("d", "v", id, Ok(Bytes::copy_from_slice(&file[o..o + n])));
                        continue;
                    }
                    _ => Err(libc_errno::ENOENT),
                };
                hub.answer("d", "v", id, r.map(|s: String| Bytes::from(s)));
            }
        });
    }

    #[tokio::test]
    async fn asks_the_editor_and_caches() {
        let hub = Arc::new(Hub::default());
        assert_eq!(hub.stat("d", "v", "").await, Err(libc_errno::ENOENT));
        let (conn, rx) = hub.connect("d", "v");
        let reads = Arc::new(AtomicU64::new(0));
        editor(hub.clone(), rx, reads.clone());
        assert!(hub.stat("d", "v", "").await.unwrap().dir);
        let l = hub.list("d", "v", "").await.unwrap();
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].0, "sub");
        assert_eq!(hub.stat("d", "v", "nope").await, Err(libc_errno::ENOENT));
        let s = hub.stat("d", "v", "sub/big.bin").await.unwrap();
        let tail = hub
            .read("d", "v", "sub/big.bin", s, BLOCK - 2, 100)
            .await
            .unwrap();
        assert_eq!(tail.len(), 12);
        assert_eq!(reads.load(Ordering::Relaxed), 2);
        hub.read("d", "v", "sub/big.bin", s, 0, 4).await.unwrap();
        assert_eq!(
            reads.load(Ordering::Relaxed),
            2,
            "blocks come from the cache"
        );
        assert_eq!(hub.names("d"), vec!["v".to_string()]);
        hub.dropped("d", "v", conn);
        assert_eq!(
            hub.read("d", "v", "sub/big.bin", Stat { mtime: 6, ..s }, 0, 4)
                .await,
            Err(libc_errno::EIO)
        );
        assert!(!hub.info("d", "v").unwrap().connected);
        assert!(hub.eject("d", "v"));
        assert!(hub.names("d").is_empty());
    }
}
