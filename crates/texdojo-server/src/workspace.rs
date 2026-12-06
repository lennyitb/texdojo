//! Folders the server writes, and safe reads from folders compiles can write.
//!
//! Compile containers can write anything into a document's build folder, including
//! symlinks, so every path read from there is checked component by component and a
//! symlink anywhere along it is refused.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use texdojo_api::{safe_rel_path, wire_path};

/// Owner applied to everything the server writes, so compiles can write next to it.
#[derive(Debug, Clone, Copy)]
pub struct Owner(pub Option<(u32, u32)>);

impl Owner {
    pub fn apply(self, path: &Path) {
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

/// Reads a regular file under `root`, refusing symlinks.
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

    #[test]
    fn reads_refuse_traversal() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("main.log"), b"log").unwrap();
        assert_eq!(read_file(dir.path(), "main.log").unwrap().unwrap(), b"log");
        assert!(read_file(dir.path(), "missing.pdf").unwrap().is_none());
        assert!(read_file(dir.path(), "../etc/passwd").is_err());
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
    }
}
