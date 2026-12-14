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

/// Where the document's files are mounted inside a container.
pub const WORKDIR: &str = "/work";
/// Where a compile writes its PDF, log and aux files.
pub const BUILDDIR: &str = "/build";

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

/// A bind mount into a container.
#[derive(Debug, Clone)]
pub struct Mount {
    /// Path as the Docker daemon sees it.
    pub host: String,
    /// Path inside the container.
    pub target: String,
    pub read_only: bool,
}

impl Mount {
    pub fn ro(host: impl Into<String>, target: impl Into<String>) -> Mount {
        Mount {
            host: host.into(),
            target: target.into(),
            read_only: true,
        }
    }
    pub fn rw(host: impl Into<String>, target: impl Into<String>) -> Mount {
        Mount {
            host: host.into(),
            target: target.into(),
            read_only: false,
        }
    }
}

/// Container label values: what a container is for.
pub const LABEL_RUN: &str = "run";
pub const LABEL_SESSION: &str = "session";
pub const LABEL_BACKUP: &str = "backup";

/// One hardened container.
#[derive(Debug, Clone)]
pub struct RunSpec {
    pub mounts: Vec<Mount>,
    /// Working folder inside the container.
    pub workdir: String,
    /// Program and arguments.
    pub cmd: Vec<String>,
    /// TeX image, e.g. `texlive/texlive:latest`.
    pub image: String,
    /// User the run happens as, `uid:gid`. Never root.
    pub user: String,
    pub limits: Limits,
    /// Give the container the default bridge network. Off for anything that runs document code.
    pub network: bool,
    /// Join this (internal) Docker network instead of having none. Agent runs use it
    /// to reach the model gateway and nothing else. Ignored when `network` is set.
    pub network_name: Option<String>,
    /// Extra `KEY=value` environment entries.
    pub env: Vec<String>,
    /// Run the TeX prelude (font cache copy) before `cmd`.
    pub tex_prelude: bool,
    /// Value of the `texdojo` label.
    pub label: String,
    /// Extra labels.
    pub labels: Vec<(String, String)>,
}

impl RunSpec {
    /// A compile-style run: offline, with the TeX prelude.
    pub fn tex(
        image: &str,
        user: &str,
        limits: Limits,
        mounts: Vec<Mount>,
        cmd: Vec<String>,
    ) -> RunSpec {
        RunSpec {
            mounts,
            workdir: WORKDIR.into(),
            cmd,
            image: image.into(),
            user: user.into(),
            limits,
            network: false,
            network_name: None,
            env: Vec::new(),
            tex_prelude: true,
            label: LABEL_RUN.into(),
            labels: Vec::new(),
        }
    }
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
/// TeX code run before the main file. LaTeX's paper options (`\documentclass[landscape]`,
/// `a5paper`, a class's own default size) only set `\paperwidth` and `\paperheight`; the PDF
/// page stays the engine's default (letter or A4) unless geometry, hyperref or the class sets
/// it too, so a landscape article came out as a portrait page with its text cut off. This
/// makes the PDF page follow `\paperwidth` and `\paperheight` at `\begin{document}`, but
/// only when nothing has set the page size by then (memoir's stock size, geometry, a manual
/// `\pagewidth`), and it leaves later per-page changes alone. Plain TeX files skip it.
pub const PAPER_SIZE_PRETEX: &str = concat!(
    r"\ifdefined\AddToHook",
    r"\ifdefined\pagewidth\let\TDpw\pagewidth\let\TDph\pageheight",
    r"\else\let\TDpw\pdfpagewidth\let\TDph\pdfpageheight\fi",
    r"\edef\TDpwzero{\the\TDpw}\edef\TDphzero{\the\TDph}",
    r"\AddToHook{begindocument/end}{\ifdim\TDpw=\TDpwzero\relax\ifdim\TDph=\TDphzero\relax",
    r"\TDpw=\paperwidth\TDph=\paperheight\fi\fi}",
    r"\fi",
);

pub fn compile_command(
    engine: Engine,
    main_file: &str,
    force: bool,
    shell_escape: bool,
) -> Vec<String> {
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
    .chain(std::iter::once(format!("-outdir={BUILDDIR}")))
    .chain(std::iter::once(format!("-usepretex={PAPER_SIZE_PRETEX}")))
    .chain(force.then(|| "-g".to_string()))
    .chain(shell_escape.then(|| "-shell-escape".to_string()))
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
        for m in &self.mounts {
            if m.host.is_empty() || m.host.contains(':') || m.target.contains(':') {
                bail!("invalid mount {:?}", m.host);
            }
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
            binds: Some(
                self.mounts
                    .iter()
                    .map(|m| {
                        format!(
                            "{}:{}:{}",
                            m.host,
                            m.target,
                            if m.read_only { "ro" } else { "rw" }
                        )
                    })
                    .collect(),
            ),
            network_mode: Some(match (&self.network_name, self.network) {
                (_, true) => "bridge".into(),
                (Some(n), false) => n.clone(),
                (None, false) => "none".into(),
            }),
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

        let cmd: Vec<String> = if self.tex_prelude {
            ["sh", "-c", PRELUDE, "texdojo"]
                .iter()
                .map(|s| s.to_string())
                .chain(self.cmd.iter().cloned())
                .collect()
        } else {
            self.cmd.clone()
        };
        let mut env: Vec<String> = vec![
            // The root filesystem is read-only, so per-run caches go to the tmpfs.
            // Caches baked into the image (TEXMFSYSVAR) are still read from there.
            "HOME=/tmp".into(),
            "TEXMFVAR=/tmp/texmf-var".into(),
            "TEXMFCONFIG=/tmp/texmf-config".into(),
            "SOURCE_DATE_EPOCH=0".into(),
            "max_print_line=10000".into(),
        ];
        // Class documents mounted at /classes/<name>: TeX searches the document first,
        // then the classes, then TeX Live (the trailing colon).
        if self
            .mounts
            .iter()
            .any(|m| m.target == texdojo_api::CLASSES_DIR)
        {
            let path = format!(".:{}//:", texdojo_api::CLASSES_DIR);
            for var in ["TEXINPUTS", "BSTINPUTS", "LUAINPUTS"] {
                env.push(format!("{var}={path}"));
            }
        }
        env.extend(self.env.iter().cloned());
        let mut labels = HashMap::from([("texdojo".to_string(), self.label.clone())]);
        labels.extend(self.labels.iter().cloned());

        Ok(ContainerCreateBody {
            image: Some(self.image.clone()),
            cmd: Some(cmd),
            working_dir: Some(self.workdir.clone()),
            user: Some(self.user.clone()),
            network_disabled: Some(!self.network && self.network_name.is_none()),
            env: Some(env),
            labels: Some(labels),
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
    on_log: impl FnMut(LogOutput),
) -> Result<CompileOutcome> {
    let id = start(docker, spec).await?;
    finish(docker, &id, spec.limits.timeout, on_log).await
}

/// Creates and starts a container for `spec` and returns its id, without waiting for it.
/// A process in it can then wait for input (say, a named pipe) until [`finish`] is called.
/// The caller must end it with [`finish`] or [`remove`].
pub async fn start(docker: &Docker, spec: &RunSpec) -> Result<String> {
    let config = spec.container_config()?;
    let created = docker
        .create_container(None, config)
        .await
        .context("creating container")?;
    let id = created.id;
    if let Err(e) = docker.start_container(&id, None).await {
        remove(docker, &id).await;
        return Err(anyhow::Error::from(e).context("starting compile container"));
    }
    Ok(id)
}

/// Streams a started container's output (from its start) to `on_log`, waits for it to
/// exit (killing it after `timeout`), then removes it.
pub async fn finish(
    docker: &Docker,
    id: &str,
    timeout: Duration,
    mut on_log: impl FnMut(LogOutput),
) -> Result<CompileOutcome> {
    let mut result = run_and_wait(docker, id, timeout, &mut on_log).await;
    if let Ok(outcome) = result.as_mut() {
        outcome.oom_killed = docker
            .inspect_container(id, None)
            .await
            .ok()
            .and_then(|c| c.state)
            .and_then(|st| st.oom_killed)
            .unwrap_or(false);
    }
    remove(docker, id).await;
    result
}

/// Force-removes a container, logging (not failing) when that does not work.
pub async fn remove(docker: &Docker, id: &str) {
    let opts = RemoveContainerOptionsBuilder::new()
        .force(true)
        .v(true)
        .build();
    if let Err(e) = docker.remove_container(id, Some(opts)).await {
        if !matches!(
            e,
            DockerError::DockerResponseServerError {
                status_code: 404,
                ..
            }
        ) {
            eprintln!("warning: could not remove container {id}: {e}");
        }
    }
}

async fn run_and_wait(
    docker: &Docker,
    id: &str,
    timeout: Duration,
    on_log: &mut impl FnMut(LogOutput),
) -> Result<CompileOutcome> {
    let started = Instant::now();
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
    on_line: impl FnMut(&str),
) -> Result<()> {
    build_image_on(docker, tag, context_tar, build_args, None, false, on_line).await
}

/// Like [`build_image`], with the build's `RUN` steps attached to `network`, and
/// optionally without reusing cached steps (so a cached `apt-get update` that
/// failed earlier, or went stale, is never reused).
pub async fn build_image_on(
    docker: &Docker,
    tag: &str,
    context_tar: bytes::Bytes,
    build_args: &HashMap<String, String>,
    network: Option<&str>,
    no_cache: bool,
    mut on_line: impl FnMut(&str),
) -> Result<()> {
    let mut opts = BuildImageOptionsBuilder::new()
        .t(tag)
        .dockerfile("Dockerfile")
        .rm(true)
        .forcerm(true)
        .nocache(no_cache)
        .buildargs(build_args);
    if let Some(n) = network {
        opts = opts.networkmode(n);
    }
    let opts = opts.build();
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
    let mut n = remove_labelled(docker, "texdojo=run").await?;
    n += remove_labelled(docker, "texdojo=backup").await?;
    Ok(n)
}

/// Removes every container with `label` (`key=value`).
pub async fn remove_labelled(docker: &Docker, label: &str) -> Result<usize> {
    let filters = HashMap::from([("label", vec![label])]);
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

/// Creates and starts a long-lived container (an agent session) and returns its id.
/// Unlike [`run`], nothing waits for it or removes it.
pub async fn start_detached(docker: &Docker, spec: &RunSpec, name: Option<&str>) -> Result<String> {
    let config = spec.container_config()?;
    let opts = name.map(|n| {
        bollard::query_parameters::CreateContainerOptionsBuilder::new()
            .name(n)
            .build()
    });
    let created = docker
        .create_container(opts, config)
        .await
        .context("creating session container")?;
    if let Err(e) = docker.start_container(&created.id, None).await {
        let _ = remove_container(docker, &created.id).await;
        return Err(anyhow::Error::from(e).context("starting session container"));
    }
    Ok(created.id)
}

/// Force-removes a container; a missing one is not an error.
pub async fn remove_container(docker: &Docker, id: &str) -> Result<()> {
    let remove = RemoveContainerOptionsBuilder::new()
        .force(true)
        .v(true)
        .build();
    match docker.remove_container(id, Some(remove)).await {
        Ok(()) => Ok(()),
        Err(DockerError::DockerResponseServerError {
            status_code: 404, ..
        }) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Whether a container exists and is running.
pub async fn is_running(docker: &Docker, id: &str) -> bool {
    docker
        .inspect_container(id, None)
        .await
        .ok()
        .and_then(|c| c.state)
        .and_then(|s| s.running)
        .unwrap_or(false)
}

/// An attached `docker exec`: output stream, stdin writer, and its id for resizing.
pub struct Exec {
    pub id: String,
    pub output:
        std::pin::Pin<Box<dyn futures_util::Stream<Item = Result<LogOutput, DockerError>> + Send>>,
    pub input: std::pin::Pin<Box<dyn tokio::io::AsyncWrite + Send>>,
}

/// Starts `cmd` in a running container, attached to stdin/stdout/stderr.
pub async fn exec_attached(
    docker: &Docker,
    container: &str,
    cmd: Vec<String>,
    user: &str,
    workdir: &str,
    tty: bool,
    env: Vec<String>,
) -> Result<Exec> {
    let created = docker
        .create_exec(
            container,
            bollard::models::ExecConfig {
                attach_stdin: Some(true),
                attach_stdout: Some(true),
                attach_stderr: Some(true),
                tty: Some(tty),
                env: Some(env),
                cmd: Some(cmd),
                user: Some(user.to_string()),
                working_dir: Some(workdir.to_string()),
                ..Default::default()
            },
        )
        .await
        .context("creating exec")?;
    let started = docker
        .start_exec(
            &created.id,
            Some(bollard::exec::StartExecOptions {
                detach: false,
                tty,
                output_capacity: None,
            }),
        )
        .await
        .context("starting exec")?;
    match started {
        bollard::exec::StartExecResults::Attached { output, input } => Ok(Exec {
            id: created.id,
            output,
            input,
        }),
        bollard::exec::StartExecResults::Detached => bail!("exec started detached"),
    }
}

/// Exit code of a finished exec.
pub async fn exec_exit_code(docker: &Docker, exec_id: &str) -> Option<i64> {
    docker.inspect_exec(exec_id).await.ok()?.exit_code
}

pub async fn resize_exec(docker: &Docker, exec_id: &str, cols: u32, rows: u32) {
    let opts = bollard::query_parameters::ResizeExecOptionsBuilder::new()
        .w(cols.min(10_000) as i32)
        .h(rows.min(10_000) as i32)
        .build();
    let _ = docker.resize_exec(exec_id, opts).await;
}

/// A tar of `path` inside the container, read into memory (at most `max` bytes).
/// The Docker daemon resolves the path inside the container, so symlinks in it cannot
/// point the server at its own files.
pub async fn download_tar(
    docker: &Docker,
    container: &str,
    path: &str,
    max: usize,
) -> Result<Vec<u8>> {
    let opts = bollard::query_parameters::DownloadFromContainerOptionsBuilder::new()
        .path(path)
        .build();
    let mut stream = docker.download_from_container(container, Some(opts));
    let mut out = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("reading files from the session")?;
        out.extend_from_slice(&chunk);
        if out.len() > max {
            bail!("the working copy is larger than {} MB", max / (1024 * 1024));
        }
    }
    Ok(out)
}

/// Extracts a tar into `path` inside the container.
pub async fn upload_tar(docker: &Docker, container: &str, path: &str, tar: Vec<u8>) -> Result<()> {
    let opts = bollard::query_parameters::UploadToContainerOptionsBuilder::new()
        .path(path)
        .no_overwrite_dir_non_dir("true")
        .build();
    docker
        .upload_to_container(container, Some(opts), bollard::body_full(tar.into()))
        .await
        .context("writing files into the session")?;
    Ok(())
}

/// Size in bytes of an image, or `None` if it is missing.
pub async fn image_size(docker: &Docker, image: &str) -> Option<i64> {
    docker
        .inspect_image(
            image,
            None::<bollard::query_parameters::InspectImageOptions>,
        )
        .await
        .ok()?
        .size
}

/// Removes an image; a missing one is not an error.
pub async fn remove_image(docker: &Docker, image: &str) -> Result<()> {
    match docker
        .remove_image(
            image,
            None::<bollard::query_parameters::RemoveImageOptions>,
            None,
        )
        .await
    {
        Ok(_) => Ok(()),
        Err(DockerError::DockerResponseServerError {
            status_code: 404, ..
        }) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Ids of containers carrying `label` (`key=value`), running or not.
pub async fn list_labelled(
    docker: &Docker,
    label: &str,
) -> Result<Vec<(String, HashMap<String, String>)>> {
    let filters = HashMap::from([("label", vec![label])]);
    let opts = bollard::query_parameters::ListContainersOptionsBuilder::new()
        .all(true)
        .filters(&filters)
        .build();
    Ok(docker
        .list_containers(Some(opts))
        .await?
        .into_iter()
        .filter_map(|c| Some((c.id?, c.labels.unwrap_or_default())))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> RunSpec {
        RunSpec::tex(
            "texlive/texlive:latest",
            "1000:1000",
            Limits::default(),
            vec![
                Mount::ro("/srv/texdojo/documents/abc/snap", WORKDIR),
                Mount::rw("/srv/texdojo/documents/abc/build", BUILDDIR),
            ],
            compile_command(Engine::Lualatex, "main.tex", false, false),
        )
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
            vec![
                "/srv/texdojo/documents/abc/snap:/work:ro".to_string(),
                "/srv/texdojo/documents/abc/build:/build:rw".to_string()
            ]
        );
    }

    #[test]
    fn command_has_no_shell_escape() {
        let cmd = compile_command(Engine::Lualatex, "main.tex", false, false);
        assert_eq!(cmd.first().map(String::as_str), Some("latexmk"));
        assert!(cmd.contains(&"-outdir=/build".to_string()));
        assert!(cmd.contains(&"-lualatex".to_string()));
        assert!(cmd.contains(&"-norc".to_string()));
        assert!(!cmd.iter().any(|a| a.contains("shell-escape")));
        assert_eq!(cmd.last().map(String::as_str), Some("main.tex"));
        assert!(!cmd.contains(&"-g".to_string()));
    }

    #[test]
    fn pdf_page_follows_paper_size() {
        let cmd = compile_command(Engine::Pdflatex, "main.tex", false, false);
        let pre = cmd
            .iter()
            .find(|a| a.starts_with("-usepretex="))
            .expect("pretex");
        assert!(pre.contains(r"\TDpw=\paperwidth"));
        // braces balance, or latexmk would hand TeX a broken line
        let depth = pre.chars().try_fold(0i32, |d, c| match c {
            '{' => Some(d + 1),
            '}' => (d > 0).then(|| d - 1),
            _ => Some(d),
        });
        assert_eq!(depth, Some(0));
        assert_eq!(cmd.last().map(String::as_str), Some("main.tex"));
    }

    #[test]
    fn forced_compile_reruns_latexmk() {
        let cmd = compile_command(Engine::Lualatex, "main.tex", true, true);
        assert!(cmd.contains(&"-g".to_string()));
        assert!(cmd.contains(&"-shell-escape".to_string()));
        assert_eq!(cmd.last().map(String::as_str), Some("main.tex"));
    }

    #[test]
    fn refuses_root_and_bad_paths() {
        let mut s = spec();
        s.user = "0:0".into();
        assert!(s.container_config().is_err());
        let mut s = spec();
        s.mounts[0].host = "/a:/etc".into();
        assert!(s.container_config().is_err());
    }
}
