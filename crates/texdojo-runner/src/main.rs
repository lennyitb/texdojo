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
use texdojo_runner::{compile, ensure_image, workspace_user, CompileSpec, Engine, Limits};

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
            EngineArg::Lualatex => Engine::LuaLatex,
            EngineArg::Xelatex => Engine::XeLatex,
            EngineArg::Pdflatex => Engine::PdfLatex,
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

    let spec = CompileSpec {
        user: args
            .user
            .clone()
            .unwrap_or_else(|| workspace_user(&args.dir)),
        workspace: args.dir,
        main_file: args.main,
        engine: args.engine.into(),
        image: args.image,
        limits: Limits {
            memory_bytes: args.memory_mb * 1024 * 1024,
            cpus: args.cpus,
            pids: args.pids,
            timeout: Duration::from_secs(args.timeout),
            ..Limits::default()
        },
    };

    eprintln!("texdojo: compiling {} in a fresh container", spec.main_file);
    let outcome = compile(&docker, &spec, |out| {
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
