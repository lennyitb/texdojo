//! `texdojo`: compile LaTeX on a TeX dojo server as if it were local.

mod client;
mod project;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use texdojo_api::{
    main_stem, CompileRequest, CreateEnv, DeleteFiles, Engine, Env, ExecRequest, Health, ImageInfo,
    Manifest, SyncResult,
};

use crate::client::{is_not_found, Client};
use crate::project::State;

#[derive(Parser)]
#[command(
    name = "texdojo",
    version,
    about = "Compile LaTeX on a TeX dojo server: each document in its own throwaway container"
)]
struct Cli {
    /// Server URL, e.g. https://lenny.zone/texdojo (default: TEXDOJO_URL or the saved login).
    #[arg(long, global = true, env = "TEXDOJO_URL", hide_env_values = true)]
    url: Option<String>,
    /// Bearer token (default: TEXDOJO_TOKEN or the saved login).
    #[arg(long, global = true, env = "TEXDOJO_TOKEN", hide_env_values = true)]
    token: Option<String>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Save the server URL and token for later commands.
    Login {
        /// Server URL, e.g. https://lenny.zone/texdojo
        server: String,
        /// Bearer token; prompted for on stdin if left out.
        #[arg(long = "with-token")]
        with_token: Option<String>,
    },
    /// Sync a document, compile it remotely and download the PDF, log and SyncTeX.
    Build(BuildArgs),
    /// Upload changed files without compiling.
    Sync(DocArgs),
    /// Run an allowed TeX tool in the document's environment, e.g. `texdojo exec kpsewhich lennylab.cls`.
    Exec {
        #[command(flatten)]
        doc: DocArgs,
        /// Program and arguments.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        cmd: Vec<String>,
    },
    /// List environments on the server.
    Envs,
    /// Destroy an environment and its files on the server (default: this document's).
    Destroy {
        /// Environment id; defaults to the one for the current folder.
        id: Option<String>,
        #[arg(long)]
        root: Option<PathBuf>,
    },
    /// Rebuild the compile image with the latest class repos (and fonts).
    Classes {
        #[command(subcommand)]
        cmd: ClassesCmd,
    },
    /// Check the server and the compile image.
    Status,
}

#[derive(Subcommand)]
enum ClassesCmd {
    /// Pull the class repos again and rebuild the image's top layer.
    Sync,
}

#[derive(clap::Args, Clone)]
struct DocArgs {
    /// Main .tex file (default: the saved one, or main.tex in the current folder).
    file: Option<PathBuf>,
    /// Project root to sync (default: the main file's folder).
    #[arg(long)]
    root: Option<PathBuf>,
}

#[derive(clap::Args)]
struct BuildArgs {
    #[command(flatten)]
    doc: DocArgs,
    /// TeX engine (default: the environment's, initially lualatex).
    #[arg(short, long, value_enum)]
    engine: Option<EngineArg>,
    /// Don't download the PDF, log and SyncTeX afterwards.
    #[arg(long)]
    no_download: bool,
}

#[derive(Clone, Copy, ValueEnum)]
enum EngineArg {
    Lualatex,
    Xelatex,
    Pdflatex,
}

impl From<EngineArg> for Engine {
    fn from(e: EngineArg) -> Engine {
        match e {
            EngineArg::Lualatex => Engine::Lualatex,
            EngineArg::Xelatex => Engine::Xelatex,
            EngineArg::Pdflatex => Engine::Pdflatex,
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Login {
    url: String,
    token: String,
}

fn login_path() -> Option<PathBuf> {
    Some(dirs::config_dir()?.join("texdojo").join("login.toml"))
}

fn client(cli: &Cli) -> Result<Client> {
    let saved: Option<Login> = login_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|t| toml::from_str(&t).ok());
    let url = cli
        .url
        .clone()
        .or_else(|| saved.as_ref().map(|l| l.url.clone()))
        .context("no server set: run `texdojo login <url>` or set TEXDOJO_URL")?;
    let token = cli
        .token
        .clone()
        .or_else(|| saved.map(|l| l.token))
        .filter(|t| !t.is_empty());
    Client::new(&url, token)
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli).await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("texdojo: {e:#}");
            ExitCode::from(2)
        }
    }
}

async fn run(cli: Cli) -> Result<ExitCode> {
    match &cli.cmd {
        Cmd::Login { server, with_token } => login(server, with_token.clone()).await,
        Cmd::Build(args) => build(&client(&cli)?, args).await,
        Cmd::Sync(doc) => {
            let c = client(&cli)?;
            let doc = Doc::resolve(doc)?;
            let env = ensure_env(&c, &doc).await?;
            sync(&c, &doc, &env.id).await?;
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Exec { doc, cmd } => {
            let c = client(&cli)?;
            let doc = Doc::resolve(doc)?;
            let env = ensure_env(&c, &doc).await?;
            sync(&c, &doc, &env.id).await?;
            let end = c
                .stream(
                    &format!("/envs/{}/exec", env.id),
                    &ExecRequest { cmd: cmd.clone() },
                )
                .await?;
            Ok(exit_code(end.exit_code, end.timed_out))
        }
        Cmd::Envs => {
            let envs: Vec<Env> = client(&cli)?.get("/envs").await?;
            if envs.is_empty() {
                println!("no environments");
            }
            for e in envs {
                let last = match (e.last_compiled_at, e.last_exit_code) {
                    (Some(at), Some(0)) => format!("ok at {at}"),
                    (Some(at), Some(code)) => format!("failed ({code}) at {at}"),
                    (Some(at), None) => format!("timed out at {at}"),
                    _ => "never compiled".into(),
                };
                println!(
                    "{}  {:<24} {:<9} {:<20} {last}",
                    e.id,
                    e.name,
                    e.engine.as_str(),
                    e.main
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Destroy { id, root } => {
            let c = client(&cli)?;
            let root = match root {
                Some(r) => r.clone(),
                None => std::env::current_dir()?,
            };
            let id = match id {
                Some(id) => id.clone(),
                None => {
                    project::load_state(&root)
                        .context("no environment for this folder; pass an id (see `texdojo envs`)")?
                        .env_id
                }
            };
            match c.delete(&format!("/envs/{id}")).await {
                Ok(()) => println!("destroyed {id}"),
                Err(e) if is_not_found(&e) => println!("{id} was already gone"),
                Err(e) => return Err(e),
            }
            if project::load_state(&root).is_some_and(|s| s.env_id == id) {
                project::clear_state(&root);
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Classes {
            cmd: ClassesCmd::Sync,
        } => {
            let c = client(&cli)?;
            let end = c.stream("/classes/sync", &serde_json::json!({})).await?;
            eprintln!(
                "texdojo: image rebuilt in {:.0}s",
                end.elapsed_ms as f64 / 1000.0
            );
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Status => {
            let c = client(&cli)?;
            let h: Health = c.get("/healthz").await?;
            println!("server   {} (TeX dojo {})", c.base(), h.version);
            let img: ImageInfo = c.get("/image").await?;
            let state = if img.building {
                "building".to_string()
            } else if img.present {
                format!("ready, built {}", img.created.unwrap_or_default())
            } else {
                "missing (run `texdojo classes sync`)".to_string()
            };
            println!("image    {} ({state})", img.image);
            println!(
                "classes  {}",
                if img.class_repos.is_empty() {
                    "none".into()
                } else {
                    img.class_repos.join(", ")
                }
            );
            Ok(ExitCode::SUCCESS)
        }
    }
}

async fn login(server: &str, token: Option<String>) -> Result<ExitCode> {
    let token = match token {
        Some(t) => t,
        None => {
            eprint!("token: ");
            let mut t = String::new();
            std::io::stdin().read_line(&mut t)?;
            t.trim().to_string()
        }
    };
    let c = Client::new(server, Some(token.clone()))?;
    let _: ImageInfo = c.get("/image").await.context("checking the token")?;
    let path = login_path().context("no config folder on this system")?;
    std::fs::create_dir_all(path.parent().unwrap())?;
    let text = toml::to_string(&Login {
        url: c.base().to_string(),
        token,
    })?;
    std::fs::write(&path, text)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    }
    println!("logged in to {}; saved to {}", c.base(), path.display());
    Ok(ExitCode::SUCCESS)
}

/// A document on disk: its project root and main file.
struct Doc {
    root: PathBuf,
    main: String,
}

impl Doc {
    fn resolve(args: &DocArgs) -> Result<Doc> {
        let file = match &args.file {
            Some(f) => f.clone(),
            None => {
                let root = args.root.clone().unwrap_or(std::env::current_dir()?);
                root.join("main.tex")
            }
        };
        if file.extension().and_then(|e| e.to_str()) != Some("tex") {
            bail!("{} is not a .tex file", file.display());
        }
        let (root, main) = project::split_main(&file, args.root.as_deref())?;
        Ok(Doc { root, main })
    }

    fn name(&self) -> String {
        let folder = self
            .root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "doc".into());
        format!("{folder}/{}", self.main)
    }
}

/// Finds this document's environment, creating one if there is none (or it is gone).
async fn ensure_env(c: &Client, doc: &Doc) -> Result<Env> {
    if let Some(state) = project::load_state(&doc.root).filter(|s| s.server == c.base()) {
        match c.get::<Env>(&format!("/envs/{}", state.env_id)).await {
            Ok(env) => return Ok(env),
            Err(e) if is_not_found(&e) => {
                eprintln!(
                    "texdojo: environment {} is gone; creating a new one",
                    state.env_id
                )
            }
            Err(e) => return Err(e),
        }
    }
    let env: Env = c
        .send_json(
            Method::POST,
            "/envs",
            &CreateEnv {
                name: doc.name(),
                engine: None,
                main: Some(doc.main.clone()),
            },
        )
        .await?;
    project::save_state(
        &doc.root,
        &State {
            server: c.base().to_string(),
            env_id: env.id.clone(),
        },
    )?;
    eprintln!("texdojo: created environment {} for {}", env.id, doc.name());
    Ok(env)
}

/// Uploads changed files and removes files deleted locally.
async fn sync(c: &Client, doc: &Doc, env_id: &str) -> Result<()> {
    let stem = main_stem(&doc.main).to_string();
    let root = doc.root.clone();
    let local: BTreeMap<String, String> =
        tokio::task::spawn_blocking(move || project::scan(&root, &stem)).await??;
    let remote: Manifest = c.get(&format!("/envs/{env_id}/files")).await?;
    let stem = main_stem(&doc.main);

    let changed: Vec<String> = local
        .iter()
        .filter(|(p, h)| remote.files.get(*p) != Some(*h))
        .map(|(p, _)| p.clone())
        .collect();
    let gone: Vec<String> = remote
        .files
        .keys()
        .filter(|p| !local.contains_key(*p) && !texdojo_api::is_build_artifact(p, stem))
        .cloned()
        .collect();

    if !changed.is_empty() {
        let root = doc.root.clone();
        let paths = changed.clone();
        let tgz = tokio::task::spawn_blocking(move || project::tarball(&root, &paths)).await??;
        let r: SyncResult = c.put_bytes(&format!("/envs/{env_id}/files"), tgz).await?;
        eprintln!("texdojo: uploaded {} changed file(s)", r.written);
    }
    if !gone.is_empty() {
        let r: SyncResult = c
            .send_json(
                Method::DELETE,
                &format!("/envs/{env_id}/files"),
                &DeleteFiles { paths: gone },
            )
            .await?;
        eprintln!("texdojo: removed {} file(s) deleted locally", r.deleted);
    }
    if changed.is_empty()
        && remote
            .files
            .keys()
            .all(|p| local.contains_key(p) || texdojo_api::is_build_artifact(p, stem))
    {
        eprintln!("texdojo: files up to date");
    }
    Ok(())
}

async fn build(c: &Client, args: &BuildArgs) -> Result<ExitCode> {
    let doc = Doc::resolve(&args.doc)?;
    let env = ensure_env(c, &doc).await?;
    sync(c, &doc, &env.id).await?;

    let req = CompileRequest {
        main: Some(doc.main.clone()),
        engine: args.engine.map(Engine::from),
    };
    let end = c.stream(&format!("/envs/{}/compile", env.id), &req).await?;

    if !args.no_download {
        download_outputs(c, &doc, &env.id).await?;
    }
    let secs = end.elapsed_ms as f64 / 1000.0;
    match (end.exit_code, end.timed_out) {
        (_, true) => eprintln!("texdojo: compile killed at the time limit after {secs:.1}s"),
        (Some(0), _) => eprintln!("texdojo: built {} in {secs:.1}s", doc.main),
        (Some(code), _) => {
            eprintln!("texdojo: latexmk failed with exit code {code} after {secs:.1}s")
        }
        (None, _) => eprintln!("texdojo: compile ended without an exit code"),
    }
    Ok(exit_code(end.exit_code, end.timed_out))
}

/// Downloads `<stem>.pdf`, `.log` and `.synctex.gz` next to the main file, with
/// container paths rewritten to local ones.
async fn download_outputs(c: &Client, doc: &Doc, env_id: &str) -> Result<()> {
    let stem = main_stem(&doc.main);
    let local_dir = doc
        .root
        .join(&doc.main)
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| doc.root.clone());
    for ext in ["pdf", "log", "synctex.gz"] {
        let name = format!("{stem}.{ext}");
        let Some(data) = c
            .get_bytes(&format!("/envs/{env_id}/output/{name}"))
            .await?
        else {
            continue;
        };
        let data = match ext {
            "synctex.gz" => project::rewrite_synctex(&data, &doc.root)?,
            "log" => project::rewrite_log(&data, &doc.root),
            _ => data,
        };
        project::write_atomic(&local_dir.join(&name), &data)?;
    }
    Ok(())
}

fn exit_code(code: Option<i64>, timed_out: bool) -> ExitCode {
    if timed_out {
        return ExitCode::from(124);
    }
    match code {
        Some(c) => ExitCode::from(c.clamp(0, 255) as u8),
        None => ExitCode::from(1),
    }
}
