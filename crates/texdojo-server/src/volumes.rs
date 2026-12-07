//! Volumes: read-only folders from someone's computer, attached to a document.
//!
//! Each document has a `volumes` folder in its data directory, mounted read-only
//! at `/volumes` in every session and build container of the document. Because
//! the folder itself is what is mounted, a volume attached later shows up in
//! containers that are already running. The editor uploads a folder as a
//! gzipped tar (`PUT`, the whole folder; `PATCH`, changed files plus a
//! `.texdojo-deleted` list), keeps it alive with heartbeats, and ejects it
//! (`DELETE`). Volumes that miss heartbeats for three minutes are ejected by
//! the server, so a crashed editor or an offline laptop doesn't leave them
//! mounted. Volumes are never committed or backed up.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path as FsPath, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::{Extension, Json};
use texdojo_api::{safe_rel_path, Volume};
use texdojo_runner::Mount;
use tracing::{info, warn};

use crate::api::{ApiResult, AppError};
use crate::auth::Caller;
use crate::{docs, SharedState};

/// Where volumes appear inside containers.
pub const TARGET: &str = "/volumes";

/// Volumes that see no upload or heartbeat for this long are ejected.
const STALE: Duration = Duration::from_secs(180);

/// The list of deleted paths inside a `PATCH` upload.
const DELETED: &str = ".texdojo-deleted";

fn root(state: &SharedState, doc: &str) -> PathBuf {
    state.cfg.doc_dir(doc).join("volumes")
}

/// The read-only `/volumes` mount for a document's containers.
pub fn mount(state: &SharedState, doc: &str) -> Result<Mount> {
    std::fs::create_dir_all(root(state, doc))?;
    Ok(Mount::ro(state.cfg.host_doc_dir(doc, "volumes"), TARGET))
}

/// Volumes a failed build's log refers to that are not attached now, e.g. after an eject.
pub fn missing_in_log(state: &SharedState, doc: &str, log: &str) -> Vec<String> {
    let base = root(state, doc);
    let mut out: Vec<String> = Vec::new();
    for (i, _) in log.match_indices("/volumes/") {
        let name: String = log[i + "/volumes/".len()..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            .collect();
        if valid_name(&name) && !base.join(&name).is_dir() && !out.contains(&name) {
            out.push(name);
        }
    }
    out
}

/// When each volume was last uploaded to or kept alive, by (document, name).
#[derive(Default)]
pub struct Seen(Mutex<HashMap<(String, String), Instant>>);

impl Seen {
    fn touch(&self, doc: &str, name: &str) {
        self.0
            .lock()
            .unwrap()
            .insert((doc.to_string(), name.to_string()), Instant::now());
    }
    fn touch_doc(&self, doc: &str, names: &[String]) {
        let mut m = self.0.lock().unwrap();
        for n in names {
            m.insert((doc.to_string(), n.clone()), Instant::now());
        }
    }
    fn forget(&self, doc: &str, name: &str) {
        self.0
            .lock()
            .unwrap()
            .remove(&(doc.to_string(), name.to_string()));
    }
    /// How long since it was seen; a volume never seen (say, after a restart) starts now.
    fn idle(&self, doc: &str, name: &str) -> Duration {
        self.0
            .lock()
            .unwrap()
            .entry((doc.to_string(), name.to_string()))
            .or_insert_with(Instant::now)
            .elapsed()
    }
}

pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_. ".contains(c))
}

/// Whether a path inside a volume is skipped (hidden files, `.git`, `node_modules`).
fn skipped(rel: &str) -> bool {
    rel.split('/')
        .any(|c| c.starts_with('.') || c == "node_modules")
}

fn names(dir: &FsPath) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut v: Vec<String> = rd
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| valid_name(n))
        .collect();
    v.sort();
    v
}

/// (files, bytes) under a folder.
fn size_of(dir: &FsPath) -> (u64, u64) {
    let mut files = 0;
    let mut bytes = 0;
    for e in walkdir::WalkDir::new(dir)
        .follow_links(false)
        .into_iter()
        .flatten()
    {
        if e.file_type().is_file() {
            files += 1;
            bytes += e.metadata().map(|m| m.len()).unwrap_or(0);
        }
    }
    (files, bytes)
}

fn write_file(dest_root: &FsPath, rel: &str, data: &[u8]) -> Result<()> {
    let dest = dest_root.join(rel);
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut cur = dest_root.to_path_buf();
            for c in parent.strip_prefix(dest_root)?.components() {
                cur.push(c);
                std::fs::set_permissions(&cur, std::fs::Permissions::from_mode(0o755))?;
            }
        }
    }
    let _ = std::fs::remove_file(&dest);
    std::fs::write(&dest, data)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o644))?;
    }
    Ok(())
}

/// Unpacks a gzipped tar into `dest` (which must exist). `budget` is how many
/// bytes it may write in all. Returns the deleted paths a `PATCH` listed.
fn unpack(body: &[u8], dest: &FsPath, budget: u64) -> Result<Vec<String>> {
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(body));
    let mut written: u64 = 0;
    let mut deleted = Vec::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.to_string_lossy().into_owned();
        let kind = entry.header().entry_type();
        if kind.is_dir() {
            continue;
        }
        if !kind.is_file() {
            bail!("{path}: only regular files can be attached");
        }
        let Some(rel) = safe_rel_path(&path) else {
            bail!("{path}: invalid path");
        };
        let rel = rel.to_string_lossy().replace('\\', "/");
        let mut data = Vec::new();
        entry.read_to_end(&mut data)?;
        if rel == DELETED {
            deleted = serde_json::from_slice(&data).context("the deleted-files list")?;
            continue;
        }
        if skipped(&rel) {
            continue;
        }
        written += data.len() as u64;
        if written > budget {
            bail!("the document's volumes would pass the size limit (TEXDOJO_VOLUME_MB)");
        }
        write_file(dest, &rel, &data)?;
    }
    Ok(deleted)
}

fn info_of(state: &SharedState, doc: &str, name: &str) -> Volume {
    let (files, bytes) = size_of(&root(state, doc).join(name));
    Volume {
        name: name.to_string(),
        files,
        bytes,
        idle_secs: state.volumes.idle(doc, name).as_secs(),
    }
}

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

/// Attaches (or replaces) a volume from a gzipped tar of the whole folder.
fn replace(state: &SharedState, doc: &str, name: &str, body: &[u8]) -> Result<()> {
    let root = root(state, doc);
    std::fs::create_dir_all(&root)?;
    let others: u64 = names(&root)
        .iter()
        .filter(|n| n.as_str() != name)
        .map(|n| size_of(&root.join(n)).1)
        .sum();
    let budget = (state.cfg.volume_mb * 1024 * 1024).saturating_sub(others);
    let tmp = root.join(format!(".incoming-{name}"));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp)?;
    if let Err(e) = unpack(body, &tmp, budget) {
        let _ = std::fs::remove_dir_all(&tmp);
        return Err(e);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
    }
    let dest = root.join(name);
    let old = root.join(format!(".old-{name}"));
    let _ = std::fs::remove_dir_all(&old);
    if dest.exists() {
        std::fs::rename(&dest, &old)?;
    }
    std::fs::rename(&tmp, &dest)?;
    let _ = std::fs::remove_dir_all(&old);
    Ok(())
}

/// Applies changed files and deletions to an attached volume.
fn patch(state: &SharedState, doc: &str, name: &str, body: &[u8]) -> Result<()> {
    let root = root(state, doc);
    let dest = root.join(name);
    if !dest.is_dir() {
        bail!("no volume {name} is attached; PUT the whole folder first");
    }
    let total: u64 = names(&root).iter().map(|n| size_of(&root.join(n)).1).sum();
    let budget = (state.cfg.volume_mb * 1024 * 1024).saturating_sub(total);
    for path in unpack(body, &dest, budget)? {
        let Some(rel) = safe_rel_path(&path) else {
            continue;
        };
        match std::fs::remove_file(dest.join(&rel)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
    }
    Ok(())
}

/// Ejects volumes that missed their heartbeats. Runs every 30 seconds.
pub async fn sweeper(state: SharedState) {
    loop {
        tokio::time::sleep(Duration::from_secs(30)).await;
        let docs_dir = state.cfg.data_dir.join("documents");
        let Ok(rd) = std::fs::read_dir(&docs_dir) else {
            continue;
        };
        for d in rd.flatten() {
            let doc = d.file_name().to_string_lossy().into_owned();
            let root = d.path().join("volumes");
            for name in names(&root) {
                if state.volumes.idle(&doc, &name) > STALE {
                    info!(doc = %doc, volume = %name, "ejecting a volume that missed its heartbeats");
                    if let Err(e) = std::fs::remove_dir_all(root.join(&name)) {
                        warn!(doc = %doc, volume = %name, "ejecting: {e}");
                    }
                    state.volumes.forget(&doc, &name);
                }
            }
        }
    }
}

// ---------------------------------------------------------------- routes

pub async fn list(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
) -> ApiResult<Json<Vec<Volume>>> {
    let doc = docs::load(&state, &c, &id).await?;
    let out = names(&root(&state, &doc.id))
        .iter()
        .map(|n| info_of(&state, &doc.id, n))
        .collect();
    Ok(Json(out))
}

pub async fn put(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path((id, name)): Path<(String, String)>,
    body: Bytes,
) -> ApiResult<Json<Volume>> {
    c.require_owner()?;
    check_name(&name)?;
    let doc = docs::load(&state, &c, &id).await?;
    let (st, d, n) = (state.clone(), doc.id.clone(), name.clone());
    tokio::task::spawn_blocking(move || replace(&st, &d, &n, &body))
        .await
        .map_err(anyhow::Error::from)?
        .map_err(|e| AppError::new(StatusCode::BAD_REQUEST, format!("{e:#}")))?;
    state.volumes.touch(&doc.id, &name);
    info!(doc = %doc.slug, volume = %name, "volume attached");
    Ok(Json(info_of(&state, &doc.id, &name)))
}

pub async fn patch_files(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path((id, name)): Path<(String, String)>,
    body: Bytes,
) -> ApiResult<Json<Volume>> {
    c.require_owner()?;
    check_name(&name)?;
    let doc = docs::load(&state, &c, &id).await?;
    let (st, d, n) = (state.clone(), doc.id.clone(), name.clone());
    tokio::task::spawn_blocking(move || patch(&st, &d, &n, &body))
        .await
        .map_err(anyhow::Error::from)?
        .map_err(|e| AppError::new(StatusCode::BAD_REQUEST, format!("{e:#}")))?;
    state.volumes.touch(&doc.id, &name);
    Ok(Json(info_of(&state, &doc.id, &name)))
}

pub async fn eject(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path((id, name)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    c.require_owner()?;
    check_name(&name)?;
    let doc = docs::load(&state, &c, &id).await?;
    let dir = root(&state, &doc.id).join(&name);
    if !dir.is_dir() {
        return Err(AppError::new(StatusCode::NOT_FOUND, "no such volume"));
    }
    tokio::task::spawn_blocking(move || std::fs::remove_dir_all(dir))
        .await
        .map_err(anyhow::Error::from)?
        .map_err(anyhow::Error::from)?;
    state.volumes.forget(&doc.id, &name);
    info!(doc = %doc.slug, volume = %name, "volume ejected");
    Ok(StatusCode::NO_CONTENT)
}

/// Keeps every volume of the document attached for another three minutes.
pub async fn heartbeat(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
) -> ApiResult<Json<Vec<Volume>>> {
    c.require_owner()?;
    let doc = docs::load(&state, &c, &id).await?;
    let all = names(&root(&state, &doc.id));
    state.volumes.touch_doc(&doc.id, &all);
    Ok(Json(
        all.iter().map(|n| info_of(&state, &doc.id, n)).collect(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn tgz(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        for (p, d) in files {
            let mut h = tar::Header::new_gnu();
            h.set_size(d.len() as u64);
            h.set_mode(0o600);
            h.set_entry_type(tar::EntryType::Regular);
            h.set_cksum();
            b.append_data(&mut h, p, *d).unwrap();
        }
        let tar = b.into_inner().unwrap();
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&tar).unwrap();
        gz.finish().unwrap()
    }

    #[test]
    fn names_and_skips() {
        assert!(valid_name("lab data") && valid_name("figs-2026"));
        assert!(!valid_name(".git") && !valid_name("a/b") && !valid_name(""));
        assert!(skipped(".git/config") && skipped("x/node_modules/y") && skipped("a/.DS_Store"));
        assert!(!skipped("plots/fig1.pdf"));
    }

    #[tokio::test]
    async fn attach_patch_and_limit() {
        let (state, _dir) = crate::test_state(|c| c.volume_mb = 1).await;
        let doc = "doc1";
        replace(
            &state,
            doc,
            "data",
            &tgz(&[
                ("a.csv", b"1,2\n"),
                ("sub/b.txt", b"b"),
                (".git/HEAD", b"x"),
            ]),
        )
        .unwrap();
        let root = root(&state, doc).join("data");
        assert_eq!(std::fs::read(root.join("a.csv")).unwrap(), b"1,2\n");
        assert!(!root.join(".git").exists());
        patch(
            &state,
            doc,
            "data",
            &tgz(&[("c.txt", b"c"), (DELETED, br#"["sub/b.txt"]"#)]),
        )
        .unwrap();
        assert!(root.join("c.txt").exists() && !root.join("sub/b.txt").exists());
        let log = "! LaTeX Error: File `/volumes/gone/x.csv' not found.\n(/volumes/data/a.csv)";
        assert_eq!(missing_in_log(&state, doc, log), vec!["gone".to_string()]);
        assert_eq!(size_of(&root), (2, 5));
        let big = vec![0u8; 2 * 1024 * 1024];
        assert!(replace(&state, doc, "big", &tgz(&[("x", &big)])).is_err());
        assert!(!root.parent().unwrap().join("big").exists());
        assert_eq!(names(root.parent().unwrap()), vec!["data".to_string()]);
    }
}
