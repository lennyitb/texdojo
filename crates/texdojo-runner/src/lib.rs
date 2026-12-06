//! Runs latexmk on a workspace folder inside a throwaway, hardened Docker container.
//!
//! Each compile gets a fresh container from a shared TeX image. The container
//! mounts only the workspace (read-write) and a small tmpfs; everything else
//! is read-only, offline, unprivileged and resource-limited. The container is
//! always removed when the compile ends, whether it succeeded, failed or timed out.

use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use bollard::container::LogOutput;
use bollard::errors::Error as DockerError;
use bollard::models::{ContainerCreateBody, HostConfig};
use bollard::query_parameters::{
    BuildImageOptionsBuilder, CreateImageOptionsBuilder, KillContainerOptionsBuilder,
    LogsOptionsBuilder, RemoveContainerOptionsBuilder, WaitContainerOptionsBuilder,
};
use bollard::Docker;
use futures_util::StreamExt;

/// Where the workspace is mounted inside the compile container.
pub const WORKDIR: &str = "/work";

pub use texdojo_api::Engine;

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

/// One throwaway container run against a workspace.
#[derive(Debug, Clone)]
pub struct RunSpec {
    /// Workspace path as the Docker daemon sees it; mounted read-write at [`WORKDIR`].
    pub host_workspace: String,
    /// Program and arguments, run in [`WORKDIR`].
    pub cmd: Vec<String>,
    /// TeX image, e.g. `texlive/texlive:latest`.
    pub image: String,
    /// User the run happens as, `uid:gid`. Never root.
    pub user: String,
    pub limits: Limits,
}

/// Runs before every command in the container. luaotfload only reads its font
/// names database from the first *writable* cache folder, so the cache baked into
/// the image (TEXMFSYSVAR) is copied to the tmpfs first. That takes well under a
/// second and saves a full font scan (several seconds) on every compile.
const PRELUDE: &str = r#"v="${TEXMFVAR:-/tmp/texmf-var}"
s="$(kpsewhich -var-value TEXMFSYSVAR 2>/dev/null)"
mkdir -p "$v"
if [ -n "$s" ] && [ -d "$s/luatex-cache" ]; then cp -R "$s/luatex-cache" "$v/" 2>/dev/null || true; fi
exec "$@""#;

/// The latexmk command line for a compile.
///
/// `force` adds `-g`, so latexmk runs even when no source changed. Use it after
/// a compile that did not succeed: when the engine was killed (out of memory,
/// time limit) latexmk records the run as failed, and would otherwise refuse to
/// rerun until a source file changes.
pub fn compile_command(engine: Engine, main_file: &str, force: bool) -> Vec<String> {
    [
        "latexmk",
        engine.latexmk_flag(),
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
    .chain(force.then(|| "-g".to_string()))
    .chain(std::iter::once(main_file.to_string()))
    .collect()
}

/// How a compile ended.
#[derive(Debug, Clone)]
pub struct CompileOutcome {
    /// latexmk's exit code; `None` when the container was killed at the time limit.
    pub exit_code: Option<i64>,
    pub timed_out: bool,
    /// The container hit its memory limit and the kernel killed a process in it.
    pub oom_killed: bool,
    pub elapsed: Duration,
}

impl CompileOutcome {
    pub fn success(&self) -> bool {
        self.exit_code == Some(0)
    }
}

impl RunSpec {
    /// The container definition, with all hardening applied.
    pub fn container_config(&self) -> Result<ContainerCreateBody> {
        if self.host_workspace.is_empty() || self.host_workspace.contains(':') {
            bail!("invalid workspace path {:?}", self.host_workspace);
        }
        let uid = self.user.split(':').next().unwrap_or("");
        if uid.is_empty() || uid == "0" || uid == "root" {
            bail!("refusing to run as root");
        }
        if self.cmd.is_empty() {
            bail!("empty command");
        }

        let tmpfs = HashMap::from([(
            "/tmp".to_string(),
            format!("rw,noexec,nosuid,nodev,size={}", self.limits.tmp_bytes),
        )]);

        let host_config = HostConfig {
            binds: Some(vec![format!("{}:{WORKDIR}:rw", self.host_workspace)]),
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
            cmd: Some(
                ["sh", "-c", PRELUDE, "texdojo"]
                    .iter()
                    .map(|s| s.to_string())
                    .chain(self.cmd.iter().cloned())
                    .collect(),
            ),
            working_dir: Some(WORKDIR.into()),
            user: Some(self.user.clone()),
            network_disabled: Some(true),
            env: Some(vec![
                // The root filesystem is read-only, so per-run caches go to the tmpfs.
                // Caches baked into the image (TEXMFSYSVAR) are still read from there.
                "HOME=/tmp".into(),
                "TEXMFVAR=/tmp/texmf-var".into(),
                "TEXMFCONFIG=/tmp/texmf-config".into(),
                "SOURCE_DATE_EPOCH=0".into(),
                "max_print_line=10000".into(),
            ]),
            labels: Some(HashMap::from([("texdojo".to_string(), "run".to_string())])),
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

/// Runs `spec` in a fresh container and streams its output to `on_log`.
/// The container is removed before this returns.
pub async fn run(
    docker: &Docker,
    spec: &RunSpec,
    mut on_log: impl FnMut(LogOutput),
) -> Result<CompileOutcome> {
    let config = spec.container_config()?;
    let created = docker
        .create_container(None, config)
        .await
        .context("creating container")?;
    let id = created.id;

    let mut result = run_and_wait(docker, &id, spec.limits.timeout, &mut on_log).await;
    if let Ok(outcome) = result.as_mut() {
        outcome.oom_killed = docker
            .inspect_container(&id, None)
            .await
            .ok()
            .and_then(|c| c.state)
            .and_then(|st| st.oom_killed)
            .unwrap_or(false);
    }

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
            oom_killed: false,
            elapsed: started.elapsed(),
        }),
        Err(_) => {
            let kill = KillContainerOptionsBuilder::new().signal("SIGKILL").build();
            let _ = docker.kill_container(id, Some(kill)).await;
            Ok(CompileOutcome {
                exit_code: None,
                timed_out: true,
                oom_killed: false,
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

/// Builds `tag` from a tarred build context (Dockerfile at its root), reporting each
/// output line to `on_line`. Fails if the build reports an error.
pub async fn build_image(
    docker: &Docker,
    tag: &str,
    context_tar: bytes::Bytes,
    build_args: &HashMap<String, String>,
    mut on_line: impl FnMut(&str),
) -> Result<()> {
    let opts = BuildImageOptionsBuilder::new()
        .t(tag)
        .dockerfile("Dockerfile")
        .rm(true)
        .forcerm(true)
        .buildargs(build_args)
        .build();
    let mut stream = docker.build_image(opts, None, Some(bollard::body_full(context_tar)));
    while let Some(item) = stream.next().await {
        let info = item.context("building image")?;
        if let Some(detail) = info.error_detail {
            bail!(
                "image build failed: {}",
                detail.message.unwrap_or_else(|| "unknown error".into())
            );
        }
        if let Some(text) = info.stream.or(info.status) {
            on_line(&text);
        }
    }
    Ok(())
}

/// `(id, created)` of `image`, or `None` if the Docker host does not have it.
pub async fn image_info(docker: &Docker, image: &str) -> Option<(String, String)> {
    let img = docker
        .inspect_image(
            image,
            None::<bollard::query_parameters::InspectImageOptions>,
        )
        .await
        .ok()?;
    Some((img.id.unwrap_or_default(), img.created.unwrap_or_default()))
}

/// Removes containers left behind by an earlier server process (e.g. after a crash).
/// Returns how many were removed.
pub async fn remove_orphans(docker: &Docker) -> Result<usize> {
    let filters = HashMap::from([("label", vec!["texdojo=run"])]);
    let opts = bollard::query_parameters::ListContainersOptionsBuilder::new()
        .all(true)
        .filters(&filters)
        .build();
    let list = docker.list_containers(Some(opts)).await?;
    let mut n = 0;
    for c in list {
        if let Some(id) = c.id {
            let remove = RemoveContainerOptionsBuilder::new()
                .force(true)
                .v(true)
                .build();
            if docker.remove_container(&id, Some(remove)).await.is_ok() {
                n += 1;
            }
        }
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> RunSpec {
        RunSpec {
            host_workspace: "/srv/texdojo/envs/abc".into(),
            cmd: compile_command(Engine::Lualatex, "main.tex", false),
            image: "texlive/texlive:latest".into(),
            user: "1000:1000".into(),
            limits: Limits::default(),
        }
    }

    #[test]
    fn config_is_hardened() {
        let cfg = spec().container_config().unwrap();
        let host = cfg.host_config.unwrap();
        let cmd = cfg.cmd.clone().unwrap();
        assert_eq!(&cmd[..2], ["sh", "-c"]);
        assert_eq!(cmd[4], "latexmk");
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
        assert_eq!(
            host.binds.unwrap(),
            vec!["/srv/texdojo/envs/abc:/work:rw".to_string()]
        );
    }

    #[test]
    fn command_has_no_shell_escape() {
        let cmd = compile_command(Engine::Lualatex, "main.tex", false);
        assert_eq!(cmd.first().map(String::as_str), Some("latexmk"));
        assert!(cmd.contains(&"-lualatex".to_string()));
        assert!(cmd.contains(&"-norc".to_string()));
        assert!(!cmd.iter().any(|a| a.contains("shell-escape")));
        assert_eq!(cmd.last().map(String::as_str), Some("main.tex"));
        assert!(!cmd.contains(&"-g".to_string()));
    }

    #[test]
    fn forced_compile_reruns_latexmk() {
        let cmd = compile_command(Engine::Lualatex, "main.tex", true);
        assert!(cmd.contains(&"-g".to_string()));
        assert_eq!(cmd.last().map(String::as_str), Some("main.tex"));
    }

    #[test]
    fn refuses_root_and_bad_paths() {
        let mut s = spec();
        s.user = "0:0".into();
        assert!(s.container_config().is_err());
        let mut s = spec();
        s.host_workspace = "/a:/etc".into();
        assert!(s.container_config().is_err());
    }
}
