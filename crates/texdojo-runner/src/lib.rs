//! Runs latexmk on a workspace folder inside a throwaway, hardened Docker container.
//!
//! Each compile gets a fresh container from a shared TeX image. The container
//! mounts only the workspace (read-write) and a small tmpfs; everything else
//! is read-only, offline, unprivileged and resource-limited. The container is
//! always removed when the compile ends, whether it succeeded, failed or timed out.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use bollard::container::LogOutput;
use bollard::errors::Error as DockerError;
use bollard::models::{ContainerCreateBody, HostConfig};
use bollard::query_parameters::{
    CreateImageOptionsBuilder, KillContainerOptionsBuilder, LogsOptionsBuilder,
    RemoveContainerOptionsBuilder, WaitContainerOptionsBuilder,
};
use bollard::Docker;
use futures_util::StreamExt;

/// Where the workspace is mounted inside the compile container.
pub const WORKDIR: &str = "/work";

/// TeX engine passed to latexmk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Engine {
    LuaLatex,
    XeLatex,
    PdfLatex,
}

impl Engine {
    fn latexmk_flag(self) -> &'static str {
        match self {
            Engine::LuaLatex => "-lualatex",
            Engine::XeLatex => "-xelatex",
            Engine::PdfLatex => "-pdf",
        }
    }
}

/// Resource limits for one compile container.
#[derive(Debug, Clone)]
pub struct Limits {
    /// Memory limit in bytes (swap is capped to the same value).
    pub memory_bytes: i64,
    /// CPU limit in whole or fractional CPUs.
    pub cpus: f64,
    /// Maximum number of processes in the container.
    pub pids: i64,
    /// Wall-clock limit; the container is killed when it runs out.
    pub timeout: Duration,
    /// Size of the writable /tmp tmpfs, in bytes.
    pub tmp_bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            memory_bytes: 2 * 1024 * 1024 * 1024,
            cpus: 2.0,
            pids: 256,
            timeout: Duration::from_secs(300),
            tmp_bytes: 512 * 1024 * 1024,
        }
    }
}

/// What to compile and how.
#[derive(Debug, Clone)]
pub struct CompileSpec {
    /// Host folder holding the document; mounted read-write at [`WORKDIR`].
    pub workspace: PathBuf,
    /// Main file, relative to the workspace.
    pub main_file: String,
    pub engine: Engine,
    /// TeX image, e.g. `texlive/texlive:latest`.
    pub image: String,
    /// User the compile runs as, `uid:gid`. Never root.
    pub user: String,
    pub limits: Limits,
}

/// How a compile ended.
#[derive(Debug, Clone)]
pub struct CompileOutcome {
    /// latexmk's exit code; `None` when the container was killed at the time limit.
    pub exit_code: Option<i64>,
    pub timed_out: bool,
    pub elapsed: Duration,
}

impl CompileOutcome {
    pub fn success(&self) -> bool {
        self.exit_code == Some(0)
    }
}

impl CompileSpec {
    /// The latexmk command line run inside the container.
    pub fn command(&self) -> Vec<String> {
        [
            "latexmk",
            self.engine.latexmk_flag(),
            "-interaction=nonstopmode",
            "-halt-on-error",
            "-file-line-error",
            "-synctex=1",
            // Skip latexmkrc files: they are Perl, so honoring them would amount to
            // shell escape. Shell escape itself stays at TeX Live's restricted default.
            "-norc",
        ]
        .iter()
        .map(|s| s.to_string())
        .chain(std::iter::once(self.main_file.clone()))
        .collect()
    }

    /// The container definition, with all hardening applied.
    pub fn container_config(&self) -> Result<ContainerCreateBody> {
        let workspace = self
            .workspace
            .canonicalize()
            .with_context(|| format!("workspace {} not found", self.workspace.display()))?;
        if !workspace.is_dir() {
            bail!("workspace {} is not a directory", workspace.display());
        }
        if self.user.starts_with("0:") || self.user == "0" || self.user == "root" {
            bail!("refusing to compile as root");
        }

        let tmpfs = HashMap::from([(
            "/tmp".to_string(),
            format!("rw,noexec,nosuid,nodev,size={}", self.limits.tmp_bytes),
        )]);

        let host_config = HostConfig {
            binds: Some(vec![format!("{}:{WORKDIR}:rw", workspace.display())]),
            network_mode: Some("none".into()),
            readonly_rootfs: Some(true),
            cap_drop: Some(vec!["ALL".into()]),
            security_opt: Some(vec!["no-new-privileges:true".into()]),
            memory: Some(self.limits.memory_bytes),
            memory_swap: Some(self.limits.memory_bytes),
            nano_cpus: Some((self.limits.cpus * 1e9) as i64),
            pids_limit: Some(self.limits.pids),
            tmpfs: Some(tmpfs),
            init: Some(true),
            ..Default::default()
        };

        Ok(ContainerCreateBody {
            image: Some(self.image.clone()),
            cmd: Some(self.command()),
            working_dir: Some(WORKDIR.into()),
            user: Some(self.user.clone()),
            network_disabled: Some(true),
            env: Some(vec![
                // The root filesystem is read-only, so caches go to the tmpfs.
                "HOME=/tmp".into(),
                "TEXMFVAR=/tmp/texmf-var".into(),
                "TEXMFCONFIG=/tmp/texmf-config".into(),
                "SOURCE_DATE_EPOCH=0".into(),
            ]),
            host_config: Some(host_config),
            ..Default::default()
        })
    }
}

/// Pulls `image` if the daemon does not have it yet, reporting progress lines.
pub async fn ensure_image(
    docker: &Docker,
    image: &str,
    mut progress: impl FnMut(&str),
) -> Result<()> {
    if docker
        .inspect_image(
            image,
            None::<bollard::query_parameters::InspectImageOptions>,
        )
        .await
        .is_ok()
    {
        return Ok(());
    }
    progress(&format!(
        "pulling {image} (first run only, this can take a while)"
    ));
    let opts = CreateImageOptionsBuilder::new().from_image(image).build();
    let mut stream = docker.create_image(Some(opts), None, None);
    let mut last = String::new();
    while let Some(item) = stream.next().await {
        let info = item.with_context(|| format!("pulling {image}"))?;
        if let Some(status) = info.status {
            if status != last && info.progress_detail.is_none_or(|p| p.total.is_none()) {
                progress(&status);
                last = status;
            }
        }
    }
    Ok(())
}

/// Runs one compile in a fresh container and streams its output to `on_log`.
/// The container is removed before this returns.
pub async fn compile(
    docker: &Docker,
    spec: &CompileSpec,
    mut on_log: impl FnMut(LogOutput),
) -> Result<CompileOutcome> {
    let config = spec.container_config()?;
    let created = docker
        .create_container(None, config)
        .await
        .context("creating compile container")?;
    let id = created.id;

    let result = run_and_wait(docker, &id, spec.limits.timeout, &mut on_log).await;

    let remove = RemoveContainerOptionsBuilder::new()
        .force(true)
        .v(true)
        .build();
    if let Err(e) = docker.remove_container(&id, Some(remove)).await {
        eprintln!("warning: could not remove container {id}: {e}");
    }
    result
}

async fn run_and_wait(
    docker: &Docker,
    id: &str,
    timeout: Duration,
    on_log: &mut impl FnMut(LogOutput),
) -> Result<CompileOutcome> {
    let started = Instant::now();
    docker
        .start_container(id, None)
        .await
        .context("starting compile container")?;

    let logs_opts = LogsOptionsBuilder::new()
        .follow(true)
        .stdout(true)
        .stderr(true)
        .build();
    let mut logs = docker.logs(id, Some(logs_opts));
    let wait_opts = WaitContainerOptionsBuilder::new()
        .condition("not-running")
        .build();
    let mut wait = docker.wait_container(id, Some(wait_opts));

    let work = async {
        // Drain the log stream first; it ends when the container exits.
        while let Some(chunk) = logs.next().await {
            match chunk {
                Ok(out) => on_log(out),
                Err(e) => return Err(anyhow::Error::from(e).context("reading compile log")),
            }
        }
        match wait.next().await {
            Some(Ok(resp)) => Ok(resp.status_code),
            // bollard reports a non-zero exit as an error; that is a normal outcome here.
            Some(Err(DockerError::DockerContainerWaitError { code, .. })) => Ok(code),
            Some(Err(e)) => Err(anyhow::Error::from(e).context("waiting for compile container")),
            None => bail!("container wait ended without a status"),
        }
    };

    match tokio::time::timeout(timeout, work).await {
        Ok(code) => Ok(CompileOutcome {
            exit_code: Some(code?),
            timed_out: false,
            elapsed: started.elapsed(),
        }),
        Err(_) => {
            let kill = KillContainerOptionsBuilder::new().signal("SIGKILL").build();
            let _ = docker.kill_container(id, Some(kill)).await;
            Ok(CompileOutcome {
                exit_code: None,
                timed_out: true,
                elapsed: started.elapsed(),
            })
        }
    }
}

/// `uid:gid` of the workspace owner, so files the compile writes stay owned by them.
/// Falls back to 1000:1000 when the owner is root or unknown.
pub fn workspace_user(workspace: &Path) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let Ok(meta) = std::fs::metadata(workspace) {
            if meta.uid() != 0 {
                return format!("{}:{}", meta.uid(), meta.gid());
            }
        }
    }
    let _ = workspace;
    "1000:1000".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(dir: &Path) -> CompileSpec {
        CompileSpec {
            workspace: dir.to_path_buf(),
            main_file: "main.tex".into(),
            engine: Engine::LuaLatex,
            image: "texlive/texlive:latest".into(),
            user: "1000:1000".into(),
            limits: Limits::default(),
        }
    }

    #[test]
    fn config_is_hardened() {
        let dir = std::env::temp_dir();
        let cfg = spec(&dir).container_config().unwrap();
        let host = cfg.host_config.unwrap();
        assert_eq!(host.network_mode.as_deref(), Some("none"));
        assert_eq!(cfg.network_disabled, Some(true));
        assert_eq!(host.readonly_rootfs, Some(true));
        assert_eq!(host.cap_drop, Some(vec!["ALL".to_string()]));
        assert!(host
            .security_opt
            .unwrap()
            .contains(&"no-new-privileges:true".to_string()));
        assert!(host.pids_limit.unwrap() > 0);
        assert_eq!(host.memory, host.memory_swap);
        assert_eq!(host.binds.unwrap().len(), 1);
    }

    #[test]
    fn command_has_no_shell_escape() {
        let cmd = spec(Path::new(".")).command();
        assert_eq!(cmd.first().map(String::as_str), Some("latexmk"));
        assert!(cmd.contains(&"-lualatex".to_string()));
        assert!(!cmd.iter().any(|a| a.contains("shell-escape")));
        assert_eq!(cmd.last().map(String::as_str), Some("main.tex"));
    }

    #[test]
    fn refuses_root() {
        let mut s = spec(&std::env::temp_dir());
        s.user = "0:0".into();
        assert!(s.container_config().is_err());
    }
}
