//! The agent toolchain: Node, the pinned Claude Agent SDK and agentd. The server
//! image carries it (see the Dockerfile); session containers mount a copy of it
//! read-only from the data folder, because bind mounts need a path on the Docker
//! host. Each version gets its own folder, so running sessions keep theirs.

use std::path::Path;

use anyhow::{bail, Context, Result};
use tracing::info;

use crate::SharedState;

static INSTALL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The toolchain's version: the `VERSION` file the image build writes.
pub fn version(src: &Path) -> Result<String> {
    let v = std::fs::read_to_string(src.join("VERSION")).with_context(|| {
        format!(
            "the agent toolchain is missing at {} (TEXDOJO_AGENT_TOOLCHAIN); it ships in the server image",
            src.display()
        )
    })?;
    let v = v.trim().to_string();
    if v.is_empty()
        || !v
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
    {
        bail!("bad agent toolchain version {v:?}");
    }
    Ok(v)
}

/// Installs the toolchain into the data folder if needed; returns its path as
/// the Docker host sees it.
pub async fn ensure(state: &SharedState) -> Result<String> {
    let src = state.cfg.agent.toolchain.clone();
    let v = version(&src)?;
    let rel = format!(".texdojo/agent/{v}");
    let dest = state.cfg.data_dir.join(&rel);
    if dest.join(".complete").exists() {
        return Ok(state.cfg.host_path(&rel));
    }
    let _g = INSTALL.lock().await;
    if !dest.join(".complete").exists() {
        info!(version = %v, "installing the agent toolchain");
        let d = dest.clone();
        tokio::task::spawn_blocking(move || install(&src, &d)).await??;
    }
    Ok(state.cfg.host_path(&rel))
}

/// Removes installed toolchain versions other than the current one, once no
/// agent session (which may still mount an old one) is open.
pub async fn prune(state: &SharedState) -> Result<usize> {
    let open: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM sessions WHERE agent = 1 AND status = 'active'")
            .fetch_one(&state.db)
            .await?;
    if open > 0 {
        return Ok(0);
    }
    let Ok(current) = version(&state.cfg.agent.toolchain) else {
        return Ok(0);
    };
    let root = state.cfg.data_dir.join(".texdojo/agent");
    let Ok(entries) = std::fs::read_dir(&root) else {
        return Ok(0);
    };
    let mut n = 0;
    for e in entries.flatten() {
        if e.file_name().to_string_lossy() != current.as_str() && e.path().is_dir() {
            std::fs::remove_dir_all(e.path())?;
            n += 1;
        }
    }
    Ok(n)
}

fn install(src: &Path, dest: &Path) -> Result<()> {
    let tmp = dest.with_extension("partial");
    let _ = std::fs::remove_dir_all(&tmp);
    for entry in walkdir::WalkDir::new(src).follow_links(false) {
        let entry = entry?;
        let rel = entry.path().strip_prefix(src)?;
        let to = tmp.join(rel);
        let ft = entry.file_type();
        if ft.is_dir() {
            std::fs::create_dir_all(&to)?;
        } else if ft.is_symlink() {
            #[cfg(unix)]
            std::os::unix::fs::symlink(std::fs::read_link(entry.path())?, &to)?;
        } else {
            std::fs::copy(entry.path(), &to)
                .with_context(|| format!("copying {}", entry.path().display()))?;
        }
    }
    std::fs::write(tmp.join(".complete"), b"")?;
    let _ = std::fs::remove_dir_all(dest);
    std::fs::rename(&tmp, dest)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installs_a_copy_with_modes_and_links() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("src");
        std::fs::create_dir_all(src.join("node_modules/x")).unwrap();
        std::fs::write(src.join("VERSION"), "abc123\n").unwrap();
        std::fs::write(src.join("node"), "bin").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(src.join("node"), std::fs::Permissions::from_mode(0o755))
                .unwrap();
            std::os::unix::fs::symlink("../../node", src.join("node_modules/x/link")).unwrap();
        }
        assert_eq!(version(&src).unwrap(), "abc123");
        let dest = t.path().join("out/abc123");
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        install(&src, &dest).unwrap();
        assert!(dest.join(".complete").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dest.join("node"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o755);
            assert!(std::fs::symlink_metadata(dest.join("node_modules/x/link"))
                .unwrap()
                .file_type()
                .is_symlink());
        }
        std::fs::write(src.join("VERSION"), "../x").unwrap();
        assert!(version(&src).is_err());
    }
}
