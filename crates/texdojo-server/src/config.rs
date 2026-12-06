//! Server configuration, read from `TEXDOJO_*` environment variables.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use texdojo_runner::Limits;

#[derive(Debug, Clone)]
pub struct Config {
    /// Address to listen on.
    pub listen: String,
    /// Path prefix the server is mounted under, e.g. `/texdojo`; empty for none.
    pub base_path: String,
    /// Bearer token clients must send. `None` only with `TEXDOJO_NO_AUTH=1`.
    pub token: Option<String>,
    /// Where the server keeps its database and workspaces.
    pub data_dir: PathBuf,
    /// The same folder as the Docker host sees it (for bind mounts).
    pub host_data_dir: String,
    /// Font files baked into the compile image.
    pub fonts_dir: PathBuf,
    /// Optional Dockerfile to use instead of the built-in one.
    pub dockerfile: Option<PathBuf>,
    /// Tag of the locally built compile image.
    pub tex_image: String,
    /// TeX Live image the compile image builds on.
    pub base_image: String,
    /// Git URLs of class repos baked into the image.
    pub class_repos: Vec<String>,
    /// Build the compile image at startup when it is missing.
    pub auto_build: bool,
    /// `uid:gid` compiles run as.
    pub run_user: String,
    pub limits: Limits,
    pub max_concurrent: usize,
    pub max_upload_bytes: usize,
    /// Programs `POST /envs/{id}/exec` may run.
    pub exec_allow: Vec<String>,
}

const DEFAULT_EXEC_ALLOW: &str =
    "kpsewhich,texdoc,latexmk,luaotfload-tool,tlmgr,texcount,biber,bibtex,makeindex,makeglossaries,fc-list,fc-match,lualatex,pdflatex,xelatex";

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn num<T: std::str::FromStr>(name: &str, default: T) -> Result<T> {
    match var(name) {
        Some(v) => v
            .trim()
            .parse()
            .ok()
            .with_context(|| format!("{name} must be a number, got {v:?}")),
        None => Ok(default),
    }
}

fn list(v: &str) -> Vec<String> {
    v.split([',', ' ', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

impl Config {
    pub fn from_env() -> Result<Config> {
        let base_path = normalize_base_path(&var("TEXDOJO_BASE_PATH").unwrap_or_default())?;
        let token = var("TEXDOJO_TOKEN");
        let no_auth = var("TEXDOJO_NO_AUTH").is_some_and(|v| v == "1" || v == "true");
        if token.is_none() && !no_auth {
            bail!("set TEXDOJO_TOKEN (or TEXDOJO_NO_AUTH=1 for local testing)");
        }
        if let Some(t) = &token {
            if t.len() < 16 {
                bail!("TEXDOJO_TOKEN must be at least 16 characters");
            }
        }

        let data_dir = PathBuf::from(var("TEXDOJO_DATA_DIR").unwrap_or_else(|| "./data".into()));
        std::fs::create_dir_all(data_dir.join("envs"))
            .with_context(|| format!("creating {}", data_dir.display()))?;
        let data_dir = data_dir.canonicalize()?;
        let host_data_dir = var("TEXDOJO_HOST_DATA_DIR")
            .unwrap_or_else(|| data_dir.to_string_lossy().into_owned())
            .trim_end_matches('/')
            .to_string();
        let fonts_dir = var("TEXDOJO_FONTS_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| data_dir.join("fonts"));

        let memory_mb: i64 = num("TEXDOJO_MEMORY_MB", 2048)?;
        let limits = Limits {
            memory_bytes: memory_mb * 1024 * 1024,
            cpus: num("TEXDOJO_CPUS", 2.0)?,
            pids: num("TEXDOJO_PIDS", 256)?,
            timeout: Duration::from_secs(num("TEXDOJO_TIMEOUT_SECS", 300)?),
            tmp_bytes: num::<u64>("TEXDOJO_TMP_MB", 512)? * 1024 * 1024,
        };

        Ok(Config {
            listen: var("TEXDOJO_LISTEN").unwrap_or_else(|| "0.0.0.0:8080".into()),
            base_path,
            token,
            data_dir,
            host_data_dir,
            fonts_dir,
            dockerfile: var("TEXDOJO_DOCKERFILE").map(PathBuf::from),
            tex_image: var("TEXDOJO_TEX_IMAGE").unwrap_or_else(|| "texdojo-tex:local".into()),
            base_image: var("TEXDOJO_BASE_IMAGE")
                .unwrap_or_else(|| "texlive/texlive:latest".into()),
            class_repos: list(&var("TEXDOJO_CLASS_REPOS").unwrap_or_default()),
            auto_build: var("TEXDOJO_AUTO_BUILD").is_none_or(|v| v != "0" && v != "false"),
            run_user: var("TEXDOJO_RUN_USER").unwrap_or_else(|| "1000:1000".into()),
            limits,
            max_concurrent: num("TEXDOJO_MAX_CONCURRENT", 2)?,
            max_upload_bytes: num::<usize>("TEXDOJO_MAX_UPLOAD_MB", 256)? * 1024 * 1024,
            exec_allow: list(
                &var("TEXDOJO_EXEC_ALLOW").unwrap_or_else(|| DEFAULT_EXEC_ALLOW.into()),
            ),
        })
    }

    pub fn envs_dir(&self) -> PathBuf {
        self.data_dir.join("envs")
    }

    pub fn env_dir(&self, id: &str) -> PathBuf {
        self.envs_dir().join(id)
    }

    pub fn host_env_dir(&self, id: &str) -> String {
        format!("{}/envs/{id}", self.host_data_dir)
    }

    /// `(uid, gid)` of the compile user.
    pub fn run_ids(&self) -> Option<(u32, u32)> {
        let (u, g) = self.run_user.split_once(':')?;
        Some((u.parse().ok()?, g.parse().ok()?))
    }
}

/// `"texdojo/"` and `"/texdojo"` both become `"/texdojo"`; `"/"` becomes `""`.
pub fn normalize_base_path(p: &str) -> Result<String> {
    let trimmed = p.trim().trim_matches('/');
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed
        .chars()
        .any(|c| !(c.is_ascii_alphanumeric() || "-_./".contains(c)))
    {
        bail!("TEXDOJO_BASE_PATH has unexpected characters: {p:?}");
    }
    Ok(format!("/{trimmed}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_paths() {
        assert_eq!(normalize_base_path("").unwrap(), "");
        assert_eq!(normalize_base_path("/").unwrap(), "");
        assert_eq!(normalize_base_path("texdojo").unwrap(), "/texdojo");
        assert_eq!(normalize_base_path("/texdojo/").unwrap(), "/texdojo");
        assert!(normalize_base_path("/a b").is_err());
    }
}
