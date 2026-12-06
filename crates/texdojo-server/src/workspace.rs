//! Workspace files on disk: manifest, tarball sync, deletes and output reads.
//!
//! Compile containers can write anything into a workspace, including symlinks,
//! so every path the server touches is checked component by component and a
//! symlink anywhere along it is refused (reads) or replaced (writes).

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use texdojo_api::{safe_rel_path, sha256_file, wire_path, Manifest};

/// Owner applied to everything the server writes, so compiles can write next to it.
#[derive(Debug, Clone, Copy)]
pub struct Owner(pub Option<(u32, u32)>);

impl Owner {
    fn apply(self, path: &Path) {
        #[cfg(unix)]
        if let Some((uid, gid)) = self.0 {
            // Fails harmlessly when the server is not root; the files are then the server's.
            let _ = std::os::unix::fs::lchown(path, Some(uid), Some(gid));
        }
    }
}

pub fn create_dir(dir: &Path, owner: Owner) -> Result<()> {
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    owner.apply(dir);
    Ok(())
}

/// Resolves `rel` under `root`, refusing any symlink on the way.
/// The final component may be missing.
pub fn resolve(root: &Path, rel: &str) -> Result<PathBuf> {
    let Some(rel) = safe_rel_path(rel) else {
        bail!("invalid path {rel:?}");
    };
    let mut cur = root.to_path_buf();
    for c in rel.components() {
        cur.push(c);
        match fs::symlink_metadata(&cur) {
            Ok(m) if m.file_type().is_symlink() => bail!("{} is a symlink", wire_path(&rel)),
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(cur)
}

/// Every regular file in the workspace with its SHA-256. Symlinks are skipped.
pub fn manifest(root: &Path) -> Result<Manifest> {
    let mut m = Manifest::default();
    for entry in walkdir::WalkDir::new(root).follow_links(false).min_depth(1) {
        let entry = entry?;
        if !entry.file_type().is_file() {
            continue;
        }
        let rel = entry.path().strip_prefix(root)?;
        m.files.insert(wire_path(rel), sha256_file(entry.path())?);
    }
    Ok(m)
}

/// Prepares `root/rel` for writing: creates parent folders (owned by `owner`) and
/// removes any symlink or folder sitting where a parent or the file should go.
fn prepare_write(root: &Path, rel: &Path, owner: Owner) -> Result<PathBuf> {
    let mut cur = root.to_path_buf();
    let n = rel.components().count();
    for (i, c) in rel.components().enumerate() {
        cur.push(c);
        let last = i + 1 == n;
        match fs::symlink_metadata(&cur) {
            Ok(m) if m.file_type().is_symlink() => fs::remove_file(&cur)?,
            Ok(m) if last && m.is_dir() => fs::remove_dir_all(&cur)?,
            Ok(m) if !last && !m.is_dir() => fs::remove_file(&cur)?,
            Ok(_) => continue,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        if !last {
            fs::create_dir(&cur)?;
            owner.apply(&cur);
        }
    }
    Ok(cur)
}

/// Extracts a (gzipped) tarball of source files into the workspace.
/// Only regular files and folders are accepted; paths must stay inside the workspace.
pub fn extract(root: &Path, body: impl Read, owner: Owner) -> Result<usize> {
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(body));
    let mut written = 0;
    for entry in archive.entries().context("reading upload")? {
        let mut entry = entry.context("reading upload")?;
        let path = entry.path()?.to_string_lossy().into_owned();
        let kind = entry.header().entry_type();
        if kind.is_dir() {
            if let Some(rel) = safe_rel_path(path.trim_end_matches('/')) {
                let mut cur = root.to_path_buf();
                for c in rel.components() {
                    cur.push(c);
                    if fs::symlink_metadata(&cur).is_ok_and(|m| !m.is_dir()) {
                        fs::remove_file(&cur)?;
                    }
                    if !cur.exists() {
                        fs::create_dir(&cur)?;
                        owner.apply(&cur);
                    }
                }
            }
            continue;
        }
        if !kind.is_file() {
            bail!("{path}: only regular files can be uploaded");
        }
        let Some(rel) = safe_rel_path(&path) else {
            bail!("{path}: invalid path");
        };
        let dest = prepare_write(root, &rel, owner)?;
        let tmp = dest.with_file_name(format!(".texdojo-upload-{}", uuid::Uuid::new_v4().simple()));
        {
            let mut f = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)?;
            io::copy(&mut entry, &mut f)?;
        }
        owner.apply(&tmp);
        fs::rename(&tmp, &dest)?;
        written += 1;
    }
    Ok(written)
}

/// Deletes files (not folders) from the workspace; missing files are ignored.
/// Folders left empty are removed too.
pub fn delete(root: &Path, paths: &[String]) -> Result<usize> {
    let mut deleted = 0;
    for p in paths {
        let Some(rel) = safe_rel_path(p) else {
            bail!("invalid path {p:?}");
        };
        // Refuse symlinked parents; a symlink as the final component is removed itself.
        let parent_ok = rel
            .parent()
            .map(|parent| {
                parent.as_os_str().is_empty() || resolve(root, &wire_path(parent)).is_ok()
            })
            .unwrap_or(true);
        if !parent_ok {
            bail!("invalid path {p:?}");
        }
        let full = root.join(&rel);
        match fs::symlink_metadata(&full) {
            Ok(m) if m.is_dir() => continue,
            Ok(_) => {
                fs::remove_file(&full)?;
                deleted += 1;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        }
        let mut dir = full.parent().map(Path::to_path_buf);
        while let Some(d) = dir {
            if d == root || fs::remove_dir(&d).is_err() {
                break;
            }
            dir = d.parent().map(Path::to_path_buf);
        }
    }
    Ok(deleted)
}

/// Reads a regular file from the workspace, refusing symlinks.
pub fn read_file(root: &Path, rel: &str) -> Result<Option<Vec<u8>>> {
    let path = resolve(root, rel)?;
    match fs::symlink_metadata(&path) {
        Ok(m) if m.is_file() => Ok(Some(fs::read(&path)?)),
        Ok(_) => Ok(None),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;

    fn tarball(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut b = tar::Builder::new(GzEncoder::new(Vec::new(), flate2::Compression::fast()));
        for (path, data) in files {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            h.set_entry_type(tar::EntryType::Regular);
            // Bypass tar's own path checks so the server's checks are what is tested.
            h.as_gnu_mut().unwrap().name[..path.len()].copy_from_slice(path.as_bytes());
            h.set_cksum();
            b.append(&h, *data).unwrap();
        }
        b.into_inner().unwrap().finish().unwrap()
    }

    #[test]
    fn sync_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let tgz = tarball(&[("main.tex", b"hello"), ("figs/a.pdf", b"pdf")]);
        assert_eq!(extract(root, &tgz[..], Owner(None)).unwrap(), 2);
        let m = manifest(root).unwrap();
        assert_eq!(m.files.len(), 2);
        assert!(m.files.contains_key("figs/a.pdf"));
        assert_eq!(read_file(root, "main.tex").unwrap().unwrap(), b"hello");
        assert_eq!(delete(root, &["figs/a.pdf".into()]).unwrap(), 1);
        assert!(!root.join("figs").exists());
    }

    #[test]
    fn rejects_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let tgz = tarball(&[("../evil", b"x")]);
        assert!(extract(dir.path(), &tgz[..], Owner(None)).is_err());
        assert!(read_file(dir.path(), "../etc/passwd").is_err());
        assert!(delete(dir.path(), &["/etc/passwd".into()]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(outside.path().join("secret"), b"s").unwrap();
        // A compile could plant these.
        std::os::unix::fs::symlink(outside.path(), root.join("link")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("secret"), root.join("main.pdf")).unwrap();

        assert!(read_file(root, "link/secret").is_err());
        assert!(read_file(root, "main.pdf").is_err());

        let tgz = tarball(&[("link/secret", b"overwritten"), ("main.pdf", b"new")]);
        extract(root, &tgz[..], Owner(None)).unwrap();
        assert_eq!(std::fs::read(outside.path().join("secret")).unwrap(), b"s");
        assert!(root.join("link").is_dir());
        assert_eq!(std::fs::read(root.join("main.pdf")).unwrap(), b"new");
        assert!(!manifest(root).unwrap().files.is_empty());
    }
}
