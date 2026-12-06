//! Milestone 1 spike: compile a local folder with latexmk in a hardened container.
//!
//!     texdojo-spike path/to/doc --main main.tex

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, Result};
use bollard::container::LogOutput;
use bollard::Docker;
use clap::{Parser, ValueEnum};
use texdojo_runner::{
    compile_command, ensure_image, run as run_container, workspace_user, Engine, Limits, Mount,
    RunSpec, BUILDDIR, WORKDIR,
};

#[derive(Parser, Debug)]
#[command(
    version,
    about = "Compile a LaTeX folder in a throwaway, hardened Docker container"
)]
struct Args {
    /// Folder holding the document. Build output is written back into it.
    dir: PathBuf,
    /// Main .tex file, relative to DIR.
    #[arg(short, long, default_value = "main.tex")]
    main: String,
    /// TeX engine.
    #[arg(short, long, value_enum, default_value_t = EngineArg::Lualatex)]
    engine: EngineArg,
    /// TeX image to compile in.
    #[arg(long, default_value = "texlive/texlive:latest", env = "TEXDOJO_IMAGE")]
    image: String,
    /// Memory limit in MiB.
    #[arg(long, default_value_t = 2048)]
    memory_mb: i64,
    /// CPU limit.
    #[arg(long, default_value_t = 2.0)]
    cpus: f64,
    /// Process limit.
    #[arg(long, default_value_t = 256)]
    pids: i64,
    /// Wall-clock limit in seconds.
    #[arg(long, default_value_t = 300)]
    timeout: u64,
    /// Run as this uid:gid (default: owner of DIR).
    #[arg(long)]
    user: Option<String>,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum EngineArg {
    Lualatex,
    Xelatex,
    Pdflatex,
}

impl From<EngineArg> for Engine {
    fn from(e: EngineArg) -> Self {
        match e {
            EngineArg::Lualatex => Engine::Lualatex,
            EngineArg::Xelatex => Engine::Xelatex,
            EngineArg::Pdflatex => Engine::Pdflatex,
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("texdojo: {e:#}");
            ExitCode::from(2)
        }
    }
}

async fn run() -> Result<ExitCode> {
    let args = Args::parse();
    let docker = Docker::connect_with_local_defaults().context("connecting to Docker")?;
    docker
        .ping()
        .await
        .context("Docker is not reachable; is the daemon running?")?;

    ensure_image(&docker, &args.image, |line| eprintln!("texdojo: {line}")).await?;

    let dir = args
        .dir
        .canonicalize()
        .with_context(|| format!("{} not found", args.dir.display()))?;
    let host = dir.to_string_lossy().into_owned();
    let spec = RunSpec::tex(
        &args.image,
        &args.user.clone().unwrap_or_else(|| workspace_user(&dir)),
        Limits {
            memory_bytes: args.memory_mb * 1024 * 1024,
            cpus: args.cpus,
            pids: args.pids,
            timeout: Duration::from_secs(args.timeout),
            ..Limits::default()
        },
        // Build output goes next to the sources, as with a local latexmk.
        vec![Mount::rw(&host, WORKDIR), Mount::rw(&host, BUILDDIR)],
        compile_command(args.engine.into(), &args.main, false, false),
    );

    eprintln!("texdojo: compiling {} in a fresh container", args.main);
    let outcome = run_container(&docker, &spec, |out| {
        let (mut sink, bytes): (Box<dyn Write>, _) = match out {
            LogOutput::StdErr { message } => (Box::new(std::io::stderr()), message),
            LogOutput::StdOut { message } | LogOutput::Console { message } => {
                (Box::new(std::io::stdout()), message)
            }
            LogOutput::StdIn { .. } => return,
        };
        let _ = sink.write_all(&bytes);
        let _ = sink.flush();
    })
    .await?;

    let secs = outcome.elapsed.as_secs_f64();
    if outcome.timed_out {
        eprintln!("texdojo: killed after {secs:.1}s (time limit)");
        return Ok(ExitCode::from(124));
    }
    let code = outcome.exit_code.unwrap_or(1);
    if outcome.success() {
        eprintln!("texdojo: done in {secs:.1}s");
    } else {
        eprintln!("texdojo: latexmk exited with {code} after {secs:.1}s");
    }
    Ok(ExitCode::from(code.clamp(0, 255) as u8))
}
