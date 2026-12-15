//! `texdojo`: work on TeX dojo documents from your editor and shell.

mod client;
mod project;

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use reqwest::{Method, StatusCode};
use serde::{Deserialize, Serialize};
use texdojo_api::{
    always_ignored, main_stem, AddKey, AgentCredential, AgentRun, BackupStatus, Build,
    BuildRequest, CreateDocument, CreateIdentity, CredentialCheck, CredentialKind, DepsStatus,
    Document, EndResult, Engine, ExecRequest, FileList, Health, Identity, IdentityCreated,
    ImageInfo, PackageUsage, RestoreRequest, RunMessage, SaveResult, Session, SetCredential,
    SshKey, StartRun, SyncHeader, SyncResult, TagRequest, UpdateDocument, UpdateIdentity, Version,
    WhoAmI,
};

use crate::client::{is_not_found, is_status, Client};
use crate::project::State;

#[derive(Parser)]
#[command(
    name = "texdojo",
    version,
    about = "Work on TeX dojo documents: versioned LaTeX documents compiled in throwaway containers"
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
    /// Show who the token belongs to.
    Whoami,
    /// Create a document. In a folder with .tex files, uploads them; otherwise starts from a template.
    New {
        /// Friendly name, shown in lists and used for exported PDFs (default: the folder's name).
        title: Option<String>,
        /// Short path name (a-z, 0-9, -); suggested by Claude, or made from the title, when left out.
        #[arg(long)]
        slug: Option<String>,
        /// `article`, `snippets` (equations and figures, each its own small page), `empty`, or a document to copy.
        #[arg(long)]
        template: Option<String>,
        #[arg(short, long, value_enum)]
        engine: Option<EngineArg>,
        /// Main file (default main.tex).
        #[arg(long)]
        main: Option<String>,
        #[arg(long = "tag")]
        tags: Vec<String>,
        /// Folder to link (default: the current one).
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// List documents.
    Ls {
        /// Search titles and slugs.
        #[arg(short, long)]
        query: Option<String>,
        #[arg(long)]
        tag: Option<String>,
        /// Only documents last edited by this author.
        #[arg(long)]
        editor: Option<String>,
        #[arg(long)]
        archived: bool,
    },
    /// Show a document.
    Show { doc: Option<String> },
    /// Download a document into a new folder.
    Clone {
        doc: String,
        dir: Option<PathBuf>,
        /// A version other than the head (read-only copy; not linked).
        #[arg(long)]
        rev: Option<String>,
    },
    /// Upload changed files as one new version.
    #[command(alias = "sync")]
    Push {
        #[command(flatten)]
        doc: DocArgs,
        /// Version message.
        #[arg(short, long)]
        message: Option<String>,
    },
    /// Bring server changes into this folder. Files changed on both sides are kept and
    /// the server's copy is written next to them as `<file>.theirs`.
    Pull {
        #[arg(long)]
        root: Option<PathBuf>,
    },
    /// Push, compile remotely and download the PDF, log and SyncTeX.
    Build(BuildArgs),
    /// Version history.
    Log {
        doc: Option<String>,
        /// Only versions by this author (you, or an agent's name).
        #[arg(long)]
        author: Option<String>,
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
    },
    /// Text diff between two versions (default: the head and its parent).
    Diff {
        from: Option<String>,
        to: Option<String>,
        #[arg(long)]
        doc: Option<String>,
    },
    /// Name a version, e.g. `texdojo tag submitted`.
    Tag {
        name: String,
        /// Version to tag (default: the head).
        rev: Option<String>,
        #[arg(long)]
        doc: Option<String>,
    },
    /// Make a new version with an old version's files (history is never rewritten).
    Restore {
        rev: String,
        #[arg(long)]
        doc: Option<String>,
    },
    /// Download the PDF of a version (the head by default) and open it.
    Open {
        #[arg(long)]
        rev: Option<String>,
        #[arg(long)]
        doc: Option<String>,
        /// Only download; don't open a viewer.
        #[arg(long)]
        no_open: bool,
    },
    /// Recent builds.
    Builds { doc: Option<String> },
    /// Run an allowed TeX tool against the head, e.g. `texdojo exec kpsewhich lennylab.cls`.
    Exec {
        #[arg(long)]
        doc: Option<String>,
        /// Program and arguments.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        cmd: Vec<String>,
    },
    /// Print the paste-ready SSH line for a document.
    Connect { doc: Option<String> },
    /// Add `<slug>.texdojo` host entries to ~/.ssh/config (all documents by default).
    SshConfig {
        doc: Option<String>,
        /// Print the entries instead of writing them.
        #[arg(long)]
        print: bool,
    },
    /// Approve the shell escape a document's texdojo.toml asks for.
    Approve {
        doc: Option<String>,
        /// Withdraw the approval.
        #[arg(long)]
        revoke: bool,
    },
    /// The document's extra packages (texdojo.toml).
    Deps {
        #[command(subcommand)]
        cmd: DepsCmd,
    },
    /// Which extra packages documents use (candidates for the base image).
    Packages,
    /// SSH keys: yours, or an agent's.
    Key {
        #[command(subcommand)]
        cmd: KeyCmd,
    },
    /// Agents: named identities with their own token, keys and documents.
    Agent {
        #[command(subcommand)]
        cmd: AgentCmd,
    },
    /// MCP connections: Claude apps connected to this server's MCP endpoint.
    Mcp {
        #[command(subcommand)]
        cmd: McpCmd,
    },
    /// Talk to Claude about a document. `texdojo chat "Tighten the abstract"`
    /// starts an agent run in the linked document's agent session and follows it.
    /// Each turn merges into main (pull to get it); with `--manual` turns wait on
    /// the session branch for review (`texdojo review`).
    #[command(args_conflicts_with_subcommands = true)]
    Chat {
        #[command(subcommand)]
        cmd: Option<ChatCmd>,
        /// What to ask.
        prompt: Vec<String>,
        /// Document (default: the one linked to this folder).
        #[arg(long)]
        doc: Option<String>,
        #[arg(long)]
        model: Option<String>,
        /// Continue in this agent session (`new` starts a fresh one).
        #[arg(long)]
        session: Option<String>,
        /// Effort: low, medium, high, xhigh or max.
        #[arg(long)]
        effort: Option<String>,
        /// Keep Claude's turns on its branch for review instead of merging each into main.
        #[arg(long)]
        manual: bool,
        /// Start the run and return without following it.
        #[arg(long)]
        detach: bool,
    },
    /// Agent sessions.
    Session {
        #[command(subcommand)]
        cmd: SessionCmd,
    },
    /// Snippet boards: `.snippets/<name>.tex` files of `\snippet{title}` variants that
    /// build with the document's own preamble, to try versions of a figure side by side.
    Board {
        #[command(subcommand)]
        cmd: BoardCmd,
    },
    /// Document classes: class documents, their specimens, GitHub links and the
    /// documents that use them.
    Class {
        #[command(subcommand)]
        cmd: Option<ClassCmd>,
    },
    /// Session branches waiting for review.
    Review {
        #[command(subcommand)]
        cmd: Option<ReviewCmd>,
    },
    /// Snapshots and the git mirror.
    Backup {
        #[command(subcommand)]
        cmd: BackupCmd,
    },
    /// Change a document's friendly name, its short path name (--slug), or both.
    Rename {
        /// New friendly name.
        title: Option<String>,
        /// New short path name (a-z, 0-9, -). SSH logins and links use the new one.
        #[arg(long)]
        slug: Option<String>,
        /// The document (default: this folder's).
        #[arg(long)]
        doc: Option<String>,
    },
    /// Hide a document from the list (or bring it back with --undo).
    Archive {
        doc: Option<String>,
        #[arg(long)]
        undo: bool,
    },
    /// Delete an archived document and its history for good.
    Rm {
        doc: String,
        /// Must repeat the document's slug.
        #[arg(long)]
        confirm: String,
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
enum ChatCmd {
    /// Follow a run (from the start, or after event N).
    Attach {
        run: String,
        #[arg(long)]
        after: Option<u64>,
    },
    /// Send a message to a running run; it joins Claude's current turn.
    Say { run: String, text: Vec<String> },
    /// Stop Claude's current turn; the run waits for your next message.
    Interrupt { run: String },
    /// End a run (what Claude changed so far is committed).
    Stop { run: String },
    /// Recent runs (of one document with --doc).
    Ls {
        #[arg(long)]
        doc: Option<String>,
    },
}

#[derive(Subcommand)]
enum ClassesCmd {
    /// Pull the class repos again and rebuild the image's top layer.
    Sync,
}

#[derive(Subcommand)]
enum DepsCmd {
    /// Show the head's packages and whether their layer is built.
    Status { doc: Option<String> },
    /// Build the package layer for the head's texdojo.toml now.
    Apply { doc: Option<String> },
}

#[derive(Subcommand)]
enum KeyCmd {
    /// Register a public key (default ~/.ssh/id_ed25519.pub) for you or an agent.
    Add {
        file: Option<PathBuf>,
        #[arg(long)]
        agent: Option<String>,
    },
    Ls,
    Rm {
        fingerprint: String,
    },
}

#[derive(Subcommand)]
enum McpCmd {
    /// The endpoint URL to add as a connector, and the Claude Code command.
    Url,
    /// Connected apps, with their names and when they were last used.
    Ls,
    /// Cut off a connection (by id), or every connection with that name.
    Revoke { key: String },
}

#[derive(Subcommand)]
enum AgentCmd {
    /// Register an agent; prints its token once.
    Add {
        name: String,
        /// Documents it may open (slugs), or `*` for all.
        #[arg(long = "doc", required = true)]
        docs: Vec<String>,
        /// Its SSH public key file.
        #[arg(long)]
        key: Option<PathBuf>,
    },
    Ls,
    /// Change the documents an agent may open.
    Scope {
        name: String,
        #[arg(long = "doc", required = true)]
        docs: Vec<String>,
    },
    /// Issue a new token (the old one stops working).
    Token {
        name: String,
    },
    Rm {
        name: String,
    },
    /// Store your Claude credential on the server, for agent runs. Paste a token
    /// from `claude setup-token` (subscription) or a Console API key; it is read
    /// from stdin, checked with a tiny request, and stored encrypted.
    Login {
        /// The credential is a Console API key (detected from its prefix otherwise).
        #[arg(long)]
        api_key: bool,
        /// Store it without the check request.
        #[arg(long)]
        no_verify: bool,
    },
    /// Remove your stored Claude credential.
    Logout,
    /// Show which Claude credential is stored, and check that it still works.
    Credential {
        /// Also send a tiny request to check it.
        #[arg(long)]
        test: bool,
    },
    /// Claude usage by person, document and model.
    Usage {
        /// How far back: a number of days (`7d`) or an RFC 3339 time.
        #[arg(long, default_value = "30d")]
        since: String,
    },
}

#[derive(Subcommand)]
enum SessionCmd {
    /// List sessions (active ones by default).
    Ls {
        #[arg(long)]
        all: bool,
    },
    /// Open (or reuse) your session on a document.
    Open { doc: Option<String> },
    /// Commit a session's working copy now.
    Save {
        id: String,
        #[arg(short, long)]
        message: Option<String>,
    },
    /// Run a command in a session's container.
    Exec {
        id: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        cmd: Vec<String>,
    },
    /// End a session: save, then merge (or flag for review).
    End { id: String },
}

#[derive(Subcommand)]
enum ClassCmd {
    /// List class documents.
    Ls,
    /// Make a class document (NAME.cls, test.tex, texdojo.toml, CLASS.md).
    New {
        name: String,
        /// article (default), blank, or a class to copy.
        #[arg(long)]
        from: Option<String>,
        /// Also make a private GitHub repo and keep it in sync.
        #[arg(long)]
        github: bool,
    },
    /// Import a class from a GitHub repo (owner/name or URL) and keep it in sync.
    Link {
        repo: String,
        #[arg(long)]
        name: Option<String>,
    },
    /// Build specimens of a class; --pdf DIR saves them.
    Specimens {
        name: String,
        /// Specimens (default: the class's list).
        #[arg(long, value_delimiter = ',')]
        only: Vec<String>,
        /// Variants (default base; `all` for every one).
        #[arg(long, value_delimiter = ',')]
        variants: Vec<String>,
        #[arg(long)]
        pdf: Option<PathBuf>,
    },
    /// Make a document use a class (pins today's commit unless REF is live).
    Use {
        name: String,
        #[arg(long = "ref")]
        r#ref: Option<String>,
        /// Leave \documentclass alone.
        #[arg(long)]
        keep_documentclass: bool,
        #[arg(long)]
        doc: Option<String>,
    },
    /// Move a document's class pins to the newest commit of their refs.
    Update {
        name: Option<String>,
        #[arg(long)]
        doc: Option<String>,
    },
    /// Tag a release vX.Y of a class.
    Release { name: String, version: String },
    /// Sync a class with GitHub now.
    Sync { name: String },
}

#[derive(Subcommand)]
enum BoardCmd {
    /// List the document's boards.
    Ls {
        #[arg(long)]
        doc: Option<String>,
    },
    /// Make a board: linked to a figure (--from <label>, or --line N [--end M]) or empty.
    New {
        name: Option<String>,
        /// The \label of the figure, table or equation to vary.
        #[arg(long)]
        from: Option<String>,
        /// A line inside the figure (from 1), when it has no label.
        #[arg(long)]
        line: Option<u32>,
        /// With --line: exactly these lines instead of an environment.
        #[arg(long)]
        end: Option<u32>,
        /// With --line: the file (default: the main file).
        #[arg(long)]
        file: Option<String>,
        #[arg(long)]
        doc: Option<String>,
    },
    /// Build a board and list its snippets; --pdf saves the cropped pages.
    Build {
        name: String,
        #[arg(long)]
        pdf: Option<PathBuf>,
        #[arg(long)]
        doc: Option<String>,
    },
    /// Put a variant (title or number) into the board's linked figure.
    Promote {
        name: String,
        snippet: String,
        /// Even though the figure changed since the board was made.
        #[arg(long)]
        force: bool,
        #[arg(long)]
        doc: Option<String>,
    },
    /// Delete a board (its history keeps it).
    Rm {
        name: String,
        #[arg(long)]
        doc: Option<String>,
    },
}

#[derive(Subcommand)]
enum ReviewCmd {
    /// Branches waiting for review.
    Ls,
    /// Show what a branch changes.
    Diff { id: String },
    /// Merge a branch into the main line.
    Merge { id: String },
    /// Drop a branch.
    Discard { id: String },
}

#[derive(Subcommand)]
enum BackupCmd {
    Status,
    /// Take a snapshot now.
    Run,
    /// Restore the latest snapshot to scratch and check it.
    Drill,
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
    /// TeX engine (default: the document's, initially lualatex).
    #[arg(short, long, value_enum)]
    engine: Option<EngineArg>,
    /// Compile this version instead of pushing and compiling the head.
    #[arg(long)]
    rev: Option<String>,
    /// Version message for the push.
    #[arg(short, long)]
    message: Option<String>,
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

fn short(s: &str) -> &str {
    &s[..s.len().min(10)]
}

fn enc(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The document named on the command line, or the one linked to the current folder.
fn doc_key(c: &Client, doc: Option<&str>) -> Result<String> {
    if let Some(d) = doc {
        return Ok(d.to_string());
    }
    let cwd = std::env::current_dir()?;
    let mut dir: Option<&Path> = Some(&cwd);
    while let Some(d) = dir {
        if let Some(s) = project::load_state(d) {
            if s.server == c.base() {
                return Ok(s.doc_id);
            }
        }
        dir = d.parent();
    }
    bail!("this folder is not linked to a document; name one (see `texdojo ls`)")
}

async fn run(cli: Cli) -> Result<ExitCode> {
    match &cli.cmd {
        Cmd::Login { server, with_token } => login(server, with_token.clone()).await,
        Cmd::Whoami => {
            let w: WhoAmI = client(&cli)?.get("/whoami").await?;
            println!("{} ({:?})", w.name, w.kind);
            if let Some(ssh) = w.ssh {
                println!("ssh gateway {ssh}");
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::New {
            title,
            slug,
            template,
            engine,
            main,
            tags,
            dir,
        } => {
            let c = client(&cli)?;
            let mut root = match dir {
                Some(d) => {
                    std::fs::create_dir_all(d)?;
                    d.canonicalize()?
                }
                None => std::env::current_dir()?,
            };
            // `texdojo new "Title"` in a folder without .tex files makes a
            // new folder named after the document, like `git clone`.
            let in_subdir = dir.is_none()
                && title.is_some()
                && !std::fs::read_dir(&root)?
                    .flatten()
                    .any(|e| e.path().extension().is_some_and(|x| x == "tex"));
            if project::load_state(&root).is_some_and(|s| s.server == c.base()) {
                bail!("{} is already linked to a document", root.display());
            }
            let main = main.clone().unwrap_or_else(|| "main.tex".into());
            let has_tex = std::fs::read_dir(&root)?
                .flatten()
                .any(|e| e.path().extension().is_some_and(|x| x == "tex"));
            let title = title.clone().unwrap_or_else(|| {
                root.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "Untitled".into())
            });
            let template = template
                .clone()
                .or_else(|| has_tex.then(|| "empty".to_string()));
            let d: Document = c
                .send_json(
                    Method::POST,
                    "/documents",
                    &CreateDocument {
                        title,
                        slug: slug.clone(),
                        engine: engine.map(Engine::from),
                        main: Some(main.clone()),
                        tags: tags.clone(),
                        template,
                    },
                )
                .await?;
            if in_subdir {
                root = root.join(&d.slug);
                std::fs::create_dir_all(&root)?;
            }
            let mut state = State {
                server: c.base().to_string(),
                doc_id: d.id.clone(),
                slug: d.slug.clone(),
                base: d.head.clone(),
            };
            if has_tex {
                project::save_state(&root, &state)?;
                let doc = Doc {
                    root: root.clone(),
                    main,
                };
                push(&c, &doc, &mut state, Some("Import")).await?;
            } else {
                let tgz = c
                    .get_bytes(&format!("/documents/{}/archive", d.id))
                    .await?
                    .context("no files")?;
                project::extract(&root, &tgz, None)?;
                project::save_state(&root, &state)?;
            }
            println!("created {} ({}) in {}", d.slug, d.title, root.display());
            if let Some(ssh) = &d.ssh {
                println!("connect: {ssh}");
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Ls {
            query,
            tag,
            editor,
            archived,
        } => {
            let c = client(&cli)?;
            let mut q = vec![];
            if let Some(v) = query {
                q.push(format!("q={}", enc(v)));
            }
            if let Some(v) = tag {
                q.push(format!("tag={}", enc(v)));
            }
            if let Some(v) = editor {
                q.push(format!("editor={}", enc(v)));
            }
            if *archived {
                q.push("archived=true".into());
            }
            let docs: Vec<Document> = c.get(&format!("/documents?{}", q.join("&"))).await?;
            if docs.is_empty() {
                println!("no documents");
            }
            for d in docs {
                let build = match &d.last_build {
                    Some(b) => format!("{:?}", b.status).to_lowercase(),
                    None => "never built".into(),
                };
                println!(
                    "{:<24} {:<32} {:<10} {:<12} {}{}",
                    d.slug,
                    trunc(&d.title, 32),
                    d.last_editor.clone().unwrap_or_default(),
                    build,
                    &d.updated_at[..d.updated_at.len().min(16)],
                    if d.tags.is_empty() {
                        String::new()
                    } else {
                        format!("  [{}]", d.tags.join(", "))
                    }
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Show { doc } => {
            let c = client(&cli)?;
            let key = doc_key(&c, doc.as_deref())?;
            let d: Document = c.get(&format!("/documents/{}", enc(&key))).await?;
            print_doc(&d);
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Clone { doc, dir, rev } => {
            let c = client(&cli)?;
            let d: Document = c.get(&format!("/documents/{}", enc(doc))).await?;
            let root = dir.clone().unwrap_or_else(|| PathBuf::from(&d.slug));
            if root.exists() && std::fs::read_dir(&root)?.next().is_some() {
                bail!("{} exists and is not empty", root.display());
            }
            std::fs::create_dir_all(&root)?;
            let path = match rev {
                Some(r) => format!("/documents/{}/archive?rev={}", d.id, enc(r)),
                None => format!("/documents/{}/archive", d.id),
            };
            let tgz = c.get_bytes(&path).await?.context("no files")?;
            let n = project::extract(&root, &tgz, None)?.len();
            if rev.is_none() {
                let files: FileList = c.get(&format!("/documents/{}/files", d.id)).await?;
                project::save_state(
                    &root,
                    &State {
                        server: c.base().to_string(),
                        doc_id: d.id.clone(),
                        slug: d.slug.clone(),
                        base: files.commit,
                    },
                )?;
            }
            println!("cloned {} ({n} files) into {}", d.slug, root.display());
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Push { doc, message } => {
            let c = client(&cli)?;
            let doc = Doc::resolve(doc)?;
            let mut state = ensure_doc(&c, &doc).await?;
            push(&c, &doc, &mut state, message.as_deref()).await?;
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Pull { root } => {
            let c = client(&cli)?;
            let root = match root {
                Some(r) => r.clone(),
                None => std::env::current_dir()?,
            };
            let mut state = project::load_state(&root)
                .filter(|s| s.server == c.base())
                .context("this folder is not linked to a document (see `texdojo clone`)")?;
            let conflicts = pull(&c, &root, &mut state).await?;
            Ok(if conflicts > 0 {
                ExitCode::from(1)
            } else {
                ExitCode::SUCCESS
            })
        }
        Cmd::Build(args) => build(&client(&cli)?, args).await,
        Cmd::Log { doc, author, limit } => {
            let c = client(&cli)?;
            let key = doc_key(&c, doc.as_deref())?;
            let mut path = format!("/documents/{}/versions?limit={limit}", enc(&key));
            if let Some(a) = author {
                path.push_str(&format!("&author={}", enc(a)));
            }
            let vs: Vec<Version> = c.get(&path).await?;
            for v in vs {
                let who = match &v.agent {
                    Some(a) => format!("{a} (agent)"),
                    None => v.author.clone(),
                };
                let mut flags = Vec::new();
                if !v.tags.is_empty() {
                    flags.push(format!("tag: {}", v.tags.join(", ")));
                }
                if let Some(b) = v.build {
                    flags.push(format!("build {}", format!("{b:?}").to_lowercase()));
                }
                if v.has_pdf {
                    flags.push("pdf".into());
                }
                println!(
                    "{}  {}  {:<18} {}{}",
                    short(&v.commit),
                    &v.time[..v.time.len().min(16)],
                    trunc(&who, 18),
                    v.message,
                    if flags.is_empty() {
                        String::new()
                    } else {
                        format!("  ({})", flags.join("; "))
                    }
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Diff { from, to, doc } => {
            let c = client(&cli)?;
            let key = doc_key(&c, doc.as_deref())?;
            let mut q = vec![];
            match (from, to) {
                (Some(f), None) => {
                    q.push(format!("from={}", enc(f)));
                }
                (Some(f), Some(t)) => {
                    q.push(format!("from={}", enc(f)));
                    q.push(format!("to={}", enc(t)));
                }
                _ => {}
            }
            let text = c
                .get_text(&format!("/documents/{}/diff?{}", enc(&key), q.join("&")))
                .await?;
            print!("{text}");
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Tag { name, rev, doc } => {
            let c = client(&cli)?;
            let key = doc_key(&c, doc.as_deref())?;
            let v: Version = c
                .send_json(
                    Method::POST,
                    &format!("/documents/{}/tags", enc(&key)),
                    &TagRequest {
                        name: name.clone(),
                        rev: rev.clone(),
                    },
                )
                .await?;
            println!("tagged {} as {name}", short(&v.commit));
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Restore { rev, doc } => {
            let c = client(&cli)?;
            let key = doc_key(&c, doc.as_deref())?;
            let r: SyncResult = c
                .send_json(
                    Method::POST,
                    &format!("/documents/{}/restore", enc(&key)),
                    &RestoreRequest { rev: rev.clone() },
                )
                .await?;
            println!(
                "restored {rev} as new version {}; run `texdojo pull` to update this folder",
                short(r.commit.as_deref().unwrap_or(""))
            );
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Open { rev, doc, no_open } => {
            let c = client(&cli)?;
            let key = doc_key(&c, doc.as_deref())?;
            let d: Document = c.get(&format!("/documents/{}", enc(&key))).await?;
            let path = match rev {
                Some(r) => format!("/documents/{}/pdf?rev={}", d.id, enc(r)),
                None => format!("/documents/{}/pdf", d.id),
            };
            let data = match c.get_bytes(&path).await? {
                Some(d) => d,
                None => {
                    bail!("no PDF kept for that version; compile it with `texdojo build --rev`")
                }
            };
            let base = texdojo_api::pdf_file_name(&d.title, &d.slug);
            let name = match rev {
                Some(r) => format!(
                    "{} @{}.pdf",
                    base.trim_end_matches(".pdf"),
                    r.replace('/', "_")
                ),
                None => base,
            };
            let out = std::env::temp_dir().join(name);
            project::write_atomic(&out, &data)?;
            println!("{}", out.display());
            if !no_open {
                let viewer = if cfg!(target_os = "macos") {
                    "open"
                } else {
                    "xdg-open"
                };
                let _ = std::process::Command::new(viewer).arg(&out).spawn();
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Builds { doc } => {
            let c = client(&cli)?;
            let key = doc_key(&c, doc.as_deref())?;
            let bs: Vec<Build> = c.get(&format!("/documents/{}/builds", enc(&key))).await?;
            for b in bs {
                println!(
                    "{}  {}  {:<8} {:>6.1}s  {} warning(s){}",
                    short(&b.commit),
                    &b.started_at[..b.started_at.len().min(16)],
                    format!("{:?}", b.status).to_lowercase(),
                    b.duration_ms.unwrap_or(0) as f64 / 1000.0,
                    b.warnings.unwrap_or(0),
                    if b.has_pdf { "  pdf" } else { "" }
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Exec { doc, cmd } => {
            let c = client(&cli)?;
            let key = doc_key(&c, doc.as_deref())?;
            let end = c
                .stream(
                    &format!("/documents/{}/exec", enc(&key)),
                    &ExecRequest { cmd: cmd.clone() },
                )
                .await?;
            Ok(exit_code(end.exit_code, end.timed_out))
        }
        Cmd::Connect { doc } => {
            let c = client(&cli)?;
            let key = doc_key(&c, doc.as_deref())?;
            let d: Document = c.get(&format!("/documents/{}", enc(&key))).await?;
            match d.ssh {
                Some(s) => println!("{s}"),
                None => bail!("the server has no SSH gateway configured (TEXDOJO_SSH_HOST)"),
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::SshConfig { doc, print } => ssh_config(&client(&cli)?, doc.as_deref(), *print).await,
        Cmd::Approve { doc, revoke } => {
            let c = client(&cli)?;
            let key = doc_key(&c, doc.as_deref())?;
            let d: Document = c
                .send_json(
                    Method::POST,
                    &format!("/documents/{}/approve", enc(&key)),
                    &serde_json::json!({ "approve": !revoke }),
                )
                .await?;
            println!(
                "shell escape for {}: {}",
                d.slug,
                if d.shell_escape.approved {
                    "approved"
                } else {
                    "not approved"
                }
            );
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Deps { cmd } => {
            let c = client(&cli)?;
            match cmd {
                DepsCmd::Status { doc } => {
                    let key = doc_key(&c, doc.as_deref())?;
                    let s: DepsStatus = c.get(&format!("/documents/{}/deps", enc(&key))).await?;
                    if s.packages.is_empty() {
                        println!("no extra packages; builds run on {}", s.image);
                    } else {
                        println!("packages: {}", s.packages.join(", "));
                        println!(
                            "image:    {} ({})",
                            s.image,
                            match s.size_bytes {
                                Some(b) => format!("built, packages add {} MB", b / 1_048_576),
                                None => "not built yet".into(),
                            }
                        );
                    }
                    Ok(ExitCode::SUCCESS)
                }
                DepsCmd::Apply { doc } => {
                    let key = doc_key(&c, doc.as_deref())?;
                    let end = c
                        .stream(
                            &format!("/documents/{}/deps/apply", enc(&key)),
                            &serde_json::json!({}),
                        )
                        .await?;
                    Ok(exit_code(end.exit_code, end.timed_out))
                }
            }
        }
        Cmd::Packages => {
            let u: Vec<PackageUsage> = client(&cli)?.get("/packages/usage").await?;
            if u.is_empty() {
                println!("no document declares extra packages");
            }
            for p in u {
                println!(
                    "{:<40} {} ({})",
                    p.package,
                    p.documents.len(),
                    p.documents.join(", ")
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Key { cmd } => {
            let c = client(&cli)?;
            match cmd {
                KeyCmd::Add { file, agent } => {
                    let file = match file {
                        Some(f) => f.clone(),
                        None => default_pubkey()?,
                    };
                    let line = std::fs::read_to_string(&file)
                        .with_context(|| format!("reading {}", file.display()))?;
                    let k: SshKey = c
                        .send_json(
                            Method::POST,
                            "/keys",
                            &AddKey {
                                public_key: line.trim().to_string(),
                                identity: agent.clone(),
                            },
                        )
                        .await?;
                    println!("added {} {} ({})", k.algorithm, k.fingerprint, k.comment);
                }
                KeyCmd::Ls => {
                    let ks: Vec<SshKey> = c.get("/keys").await?;
                    let ids: Vec<Identity> = c.get("/identities").await.unwrap_or_default();
                    for k in ks {
                        let who = ids
                            .iter()
                            .find(|i| i.id == k.identity)
                            .map(|i| i.name.clone())
                            .unwrap_or(k.identity.clone());
                        println!(
                            "{}  {:<12} {:<12} {}",
                            k.fingerprint, who, k.algorithm, k.comment
                        );
                    }
                }
                KeyCmd::Rm { fingerprint } => {
                    c.delete(&format!("/keys/{}", enc(fingerprint))).await?;
                    println!("removed {fingerprint}");
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Agent { cmd } => agent(&client(&cli)?, cmd).await,
        Cmd::Mcp { cmd } => {
            let c = client(&cli)?;
            match cmd {
                McpCmd::Url => {
                    let url = format!("{}/mcp", c.base().trim_end_matches('/'));
                    println!("{url}");
                    println!();
                    println!(
                        "claude.ai: Settings > Connectors > Add custom connector, paste the URL,"
                    );
                    println!("then approve it with your owner token on the page that opens.");
                    println!(
                        "Claude Code: claude mcp add --transport http --scope user texdojo {url}"
                    );
                }
                McpCmd::Ls => {
                    let rows: Vec<serde_json::Value> = c.get("/mcp/connections").await?;
                    if rows.is_empty() {
                        println!("no connections yet (texdojo mcp url shows how to add one)");
                    }
                    let s = |v: &serde_json::Value, k: &str| {
                        v.get(k).and_then(|x| x.as_str()).unwrap_or("-").to_string()
                    };
                    for r in rows {
                        let state = if r.get("revoked_at").is_some_and(|x| !x.is_null()) {
                            "revoked".to_string()
                        } else {
                            format!("last used {}", s(&r, "last_used_at"))
                        };
                        println!(
                            "{}  {:<16} {:<20} since {}  {}",
                            s(&r, "id"),
                            s(&r, "identity"),
                            s(&r, "client"),
                            s(&r, "created_at"),
                            state
                        );
                    }
                }
                McpCmd::Revoke { key } => {
                    let r: serde_json::Value = c
                        .send_json(
                            Method::DELETE,
                            &format!("/mcp/connections/{}", enc(key)),
                            &(),
                        )
                        .await?;
                    println!(
                        "revoked {} connection(s)",
                        r.get("revoked").and_then(|v| v.as_u64()).unwrap_or(0)
                    );
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Chat {
            cmd,
            prompt,
            doc,
            model,
            session,
            effort,
            manual,
            detach,
        } => {
            let c = client(&cli)?;
            match cmd {
                Some(cmd) => chat_cmd(&c, cmd).await,
                None => {
                    let text = prompt.join(" ");
                    if text.trim().is_empty() {
                        bail!("say what Claude should do: texdojo chat \"...\"");
                    }
                    let key = doc_key(&c, doc.as_deref())?;
                    let run: AgentRun = c
                        .send_json(
                            Method::POST,
                            &format!("/documents/{}/agent/runs", enc(&key)),
                            &StartRun {
                                prompt: text,
                                model: model.clone(),
                                session: session.clone(),
                                limits: None,
                                effort: effort.clone(),
                                accept: Some(if *manual {
                                    texdojo_api::AcceptMode::Manual
                                } else {
                                    texdojo_api::AcceptMode::Auto
                                }),
                            },
                        )
                        .await?;
                    eprintln!(
                        "texdojo: run {} in session {} ({}); stop it with `texdojo chat stop {}`",
                        run.id, run.session, run.model, run.id
                    );
                    if *detach {
                        println!("{}", run.id);
                        return Ok(ExitCode::SUCCESS);
                    }
                    follow_run(&c, &run.id, None).await
                }
            }
        }
        Cmd::Session { cmd } => session(&client(&cli)?, cmd).await,
        Cmd::Board { cmd } => board(&client(&cli)?, cmd).await,
        Cmd::Class { cmd } => class(&client(&cli)?, cmd.as_ref().unwrap_or(&ClassCmd::Ls)).await,
        Cmd::Review { cmd } => review(&client(&cli)?, cmd.as_ref().unwrap_or(&ReviewCmd::Ls)).await,
        Cmd::Backup { cmd } => {
            let c = client(&cli)?;
            match cmd {
                BackupCmd::Status => {
                    let s: BackupStatus = c.get("/backups/status").await?;
                    print_backup(&s);
                    Ok(if s.warnings.is_empty() {
                        ExitCode::SUCCESS
                    } else {
                        ExitCode::from(1)
                    })
                }
                BackupCmd::Run => {
                    let end = c.stream("/backups/run", &serde_json::json!({})).await?;
                    Ok(exit_code(end.exit_code, end.timed_out))
                }
                BackupCmd::Drill => {
                    let end = c.stream("/backups/drill", &serde_json::json!({})).await?;
                    Ok(exit_code(end.exit_code, end.timed_out))
                }
            }
        }
        Cmd::Rename { title, slug, doc } => {
            if title.is_none() && slug.is_none() {
                bail!("give a new name, --slug, or both");
            }
            let c = client(&cli)?;
            let key = doc_key(&c, doc.as_deref())?;
            let d: Document = c
                .send_json(
                    Method::PATCH,
                    &format!("/documents/{}", enc(&key)),
                    &UpdateDocument {
                        title: title.clone(),
                        slug: slug.clone(),
                        ..Default::default()
                    },
                )
                .await?;
            println!("{}  {}", d.slug, d.title);
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Archive { doc, undo } => {
            let c = client(&cli)?;
            let key = doc_key(&c, doc.as_deref())?;
            let d: Document = c
                .send_json(
                    Method::PATCH,
                    &format!("/documents/{}", enc(&key)),
                    &UpdateDocument {
                        archived: Some(!undo),
                        ..Default::default()
                    },
                )
                .await?;
            println!(
                "{} {}",
                d.slug,
                if d.archived {
                    "archived"
                } else {
                    "restored to the list"
                }
            );
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Rm { doc, confirm } => {
            let c = client(&cli)?;
            match c
                .delete(&format!("/documents/{}?confirm={}", enc(doc), enc(confirm)))
                .await
            {
                Ok(()) => println!("deleted {doc}"),
                Err(e) if is_not_found(&e) => println!("{doc} was already gone"),
                Err(e) => return Err(e),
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
            let w: WhoAmI = c.get("/whoami").await?;
            println!("you      {} ({:?})", w.name, w.kind);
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
            if let Some(ssh) = w.ssh {
                println!("ssh      {ssh}");
            }
            if let Ok(b) = c.get::<BackupStatus>("/backups/status").await {
                println!(
                    "backups  {}",
                    if b.warnings.is_empty() {
                        format!(
                            "ok, last snapshot {}",
                            b.last_snapshot_at.unwrap_or_else(|| "never".into())
                        )
                    } else {
                        b.warnings.join("; ")
                    }
                );
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn trunc(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(n.saturating_sub(1)).collect();
        t.push('…');
        t
    }
}

fn print_doc(d: &Document) {
    println!("{}  {}", d.slug, d.title);
    println!("id        {}", d.id);
    println!("main      {} ({})", d.main, d.engine.as_str());
    println!(
        "head      {}",
        d.head.as_deref().map(short).unwrap_or("none")
    );
    if !d.tags.is_empty() {
        println!("tags      {}", d.tags.join(", "));
    }
    println!(
        "edited    {} by {}",
        d.updated_at,
        d.last_editor.clone().unwrap_or_default()
    );
    if let Some(b) = &d.last_build {
        println!(
            "build     {} at {} ({})",
            format!("{:?}", b.status).to_lowercase(),
            short(&b.commit),
            b.started_at
        );
    }
    if let Some(b) = &d.last_good_build {
        println!("last good {} ({})", short(&b.commit), b.started_at);
    }
    if !d.packages.is_empty() {
        println!("packages  {}", d.packages.join(", "));
    }
    if d.shell_escape.requested {
        println!(
            "shell escape requested, {}",
            if d.shell_escape.approved {
                "approved"
            } else {
                "not approved (texdojo approve)"
            }
        );
    }
    if let Some(s) = &d.ssh {
        println!("connect   {s}");
    }
    if d.archived {
        println!("archived");
    }
}

fn print_backup(s: &BackupStatus) {
    println!(
        "snapshots  {}",
        if s.snapshots_enabled {
            s.repository.clone().unwrap_or_default()
        } else {
            "off".into()
        }
    );
    if let Some(t) = &s.last_snapshot_at {
        println!("last ok    {t}");
    }
    if let Some(r) = &s.last_run {
        println!(
            "last run   {} {} {}",
            r.started_at,
            if r.ok { "ok" } else { "FAILED" },
            r.message.lines().last().unwrap_or("")
        );
    }
    if let Some(r) = &s.last_drill {
        println!(
            "last drill {} {} {}",
            r.started_at,
            if r.ok { "ok" } else { "FAILED" },
            r.message.lines().last().unwrap_or("")
        );
    }
    if let Some(n) = &s.next_run_at {
        println!("next       {n}");
    }
    if s.mirror_enabled {
        for m in &s.mirror {
            println!(
                "mirror     {:<24} {}{}",
                m.document,
                if m.pushed == m.head {
                    "up to date"
                } else {
                    "behind"
                },
                m.last_error
                    .as_deref()
                    .map(|e| format!(" ({e})"))
                    .unwrap_or_default()
            );
        }
    }
    for w in &s.warnings {
        println!("warning    {w}");
    }
}

fn default_pubkey() -> Result<PathBuf> {
    let home = dirs::home_dir().context("no home folder")?;
    for name in ["id_ed25519.pub", "id_ecdsa.pub", "id_rsa.pub"] {
        let p = home.join(".ssh").join(name);
        if p.exists() {
            return Ok(p);
        }
    }
    bail!("no public key in ~/.ssh; pass the file")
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
    let w: WhoAmI = c.get("/whoami").await.context("checking the token")?;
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
    println!(
        "logged in to {} as {}; saved to {}",
        c.base(),
        w.name,
        path.display()
    );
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

    fn title(&self) -> String {
        self.root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "doc".into())
    }
}

/// Finds this folder's document, creating one if there is none (or it is gone).
async fn ensure_doc(c: &Client, doc: &Doc) -> Result<State> {
    if let Some(state) = project::load_state(&doc.root).filter(|s| s.server == c.base()) {
        match c
            .get::<Document>(&format!("/documents/{}", state.doc_id))
            .await
        {
            Ok(d) => {
                // Folders from before documents had slugs: remember it now.
                let mut state = state;
                if state.slug != d.slug {
                    state.slug = d.slug;
                    project::save_state(&doc.root, &state)?;
                }
                return Ok(state);
            }
            Err(e) if is_not_found(&e) => {
                eprintln!(
                    "texdojo: document {} is gone; creating a new one",
                    state.doc_id
                )
            }
            Err(e) => return Err(e),
        }
    }
    let d: Document = c
        .send_json(
            Method::POST,
            "/documents",
            &CreateDocument {
                title: doc.title(),
                main: Some(doc.main.clone()),
                template: Some("empty".into()),
                ..Default::default()
            },
        )
        .await?;
    let state = State {
        server: c.base().to_string(),
        doc_id: d.id.clone(),
        slug: d.slug.clone(),
        base: d.head.clone(),
    };
    project::save_state(&doc.root, &state)?;
    eprintln!(
        "texdojo: created document {} for {}",
        d.slug,
        doc.root.display()
    );
    Ok(state)
}

/// Uploads changed and deleted files as one version. Refuses if the server moved on.
async fn push(c: &Client, doc: &Doc, state: &mut State, message: Option<&str>) -> Result<()> {
    let stem = main_stem(&doc.main).to_string();
    let root = doc.root.clone();
    let local: BTreeMap<String, String> =
        tokio::task::spawn_blocking(move || project::scan(&root, &stem)).await??;
    let remote: FileList = c.get(&format!("/documents/{}/files", state.doc_id)).await?;
    if state.base.is_none() {
        // A folder linked before documents had versions: it was the copy in use.
        state.base = remote.commit.clone();
    }
    if state.base != remote.commit {
        bail!(
            "the document changed on the server (now at {}, this folder is at {}); run `texdojo pull` first",
            remote.commit.as_deref().map(short).unwrap_or("nothing"),
            state.base.as_deref().map(short).unwrap_or("nothing")
        );
    }
    let changed: Vec<String> = local
        .iter()
        .filter(|(p, h)| remote.files.get(*p) != Some(*h))
        .map(|(p, _)| p.clone())
        .collect();
    // Delete only files that are really gone here, not ones this folder ignores.
    let gone: Vec<String> = remote
        .files
        .keys()
        .filter(|p| !local.contains_key(*p) && !always_ignored(p) && !doc.root.join(p).exists())
        .cloned()
        .collect();
    if changed.is_empty() && gone.is_empty() {
        eprintln!(
            "texdojo: up to date at {}",
            state.base.as_deref().map(short).unwrap_or("-")
        );
        project::save_state(&doc.root, state)?;
        return Ok(());
    }
    let header = SyncHeader {
        base: state.base.clone(),
        delete: gone.clone(),
        message: message.map(str::to_string),
        ..Default::default()
    };
    let root = doc.root.clone();
    let paths = changed.clone();
    let tgz =
        tokio::task::spawn_blocking(move || project::tarball(&root, &paths, &header)).await??;
    let r: SyncResult = match c
        .put_bytes(&format!("/documents/{}/files", state.doc_id), tgz)
        .await
    {
        Ok(r) => r,
        Err(e) if is_status(&e, StatusCode::CONFLICT) => {
            return Err(e.context("the document changed on the server; run `texdojo pull` first"))
        }
        Err(e) => return Err(e),
    };
    state.base = r.commit.clone();
    project::save_state(&doc.root, state)?;
    eprintln!(
        "texdojo: saved {} ({} changed, {} removed)",
        r.commit.as_deref().map(short).unwrap_or("-"),
        r.written,
        r.deleted
    );
    Ok(())
}

/// Brings server changes into the folder. Returns how many files conflicted.
async fn pull(c: &Client, root: &Path, state: &mut State) -> Result<usize> {
    let d: Document = c.get(&format!("/documents/{}", state.doc_id)).await?;
    let head: FileList = c.get(&format!("/documents/{}/files", state.doc_id)).await?;
    if head.commit == state.base {
        eprintln!("texdojo: already up to date");
        return Ok(0);
    }
    let base: FileList = match &state.base {
        Some(b) => c
            .get(&format!("/documents/{}/files?rev={b}", state.doc_id))
            .await
            .unwrap_or_default(),
        None => FileList::default(),
    };
    let stem = main_stem(&d.main).to_string();
    let r = root.to_path_buf();
    let local: BTreeMap<String, String> =
        tokio::task::spawn_blocking(move || project::scan(&r, &stem)).await??;

    let paths: BTreeSet<&String> = base.files.keys().chain(head.files.keys()).collect();
    let mut fetch: HashSet<String> = HashSet::new();
    let mut remove = Vec::new();
    let mut conflicts = Vec::new();
    for p in paths {
        let (b, h, l) = (base.files.get(p), head.files.get(p), local.get(p));
        if b == h || l == h {
            continue;
        }
        let untouched_here = l == b || (l.is_none() && b.is_none() && !root.join(p).exists());
        if untouched_here {
            match h {
                Some(_) => {
                    fetch.insert(p.clone());
                }
                None => remove.push(p.clone()),
            }
        } else {
            conflicts.push(p.clone());
        }
    }
    let theirs: HashSet<String> = conflicts
        .iter()
        .filter(|p| head.files.contains_key(*p))
        .cloned()
        .collect();
    if !fetch.is_empty() || !theirs.is_empty() {
        let tgz = c
            .get_bytes(&format!(
                "/documents/{}/archive?rev={}",
                state.doc_id,
                head.commit.clone().unwrap_or_default()
            ))
            .await?
            .context("no files")?;
        project::extract(root, &tgz, Some(&fetch))?;
        // Conflicted files: keep yours, put the server's next to it.
        let tmp = tempdir_in(root)?;
        project::extract(&tmp, &tgz, Some(&theirs))?;
        for p in &theirs {
            let data = std::fs::read(tmp.join(p))?;
            project::write_file(root, &format!("{p}.theirs"), &data)?;
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }
    for p in &remove {
        let _ = std::fs::remove_file(root.join(p));
    }
    state.base = head.commit.clone();
    project::save_state(root, state)?;
    eprintln!(
        "texdojo: updated to {} ({} file(s) updated, {} removed)",
        head.commit.as_deref().map(short).unwrap_or("-"),
        fetch.len(),
        remove.len()
    );
    for p in &conflicts {
        if theirs.contains(p) {
            eprintln!(
                "texdojo: conflict in {p}: kept yours, the server's version is in {p}.theirs"
            );
        } else {
            eprintln!(
                "texdojo: conflict in {p}: you changed it, the server deleted it; kept yours"
            );
        }
    }
    if !conflicts.is_empty() {
        eprintln!("texdojo: resolve the conflicts, then `texdojo push`");
    }
    Ok(conflicts.len())
}

fn tempdir_in(root: &Path) -> Result<PathBuf> {
    let p = root
        .join(project::STATE_DIR)
        .join(format!("pull-{}", std::process::id()));
    std::fs::create_dir_all(&p)?;
    Ok(p)
}

async fn build(c: &Client, args: &BuildArgs) -> Result<ExitCode> {
    let doc = Doc::resolve(&args.doc)?;
    let mut state = ensure_doc(c, &doc).await?;
    if args.rev.is_none() {
        push(c, &doc, &mut state, args.message.as_deref()).await?;
    }
    let req = BuildRequest {
        rev: args.rev.clone(),
        main: Some(doc.main.clone()),
        engine: args.engine.map(Engine::from),
    };
    let end = c
        .stream(&format!("/documents/{}/builds", state.doc_id), &req)
        .await?;
    if !args.no_download && args.rev.is_none() {
        download_outputs(c, &doc, &state.doc_id).await?;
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
async fn download_outputs(c: &Client, doc: &Doc, doc_id: &str) -> Result<()> {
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
            .get_bytes(&format!("/documents/{doc_id}/output/{name}"))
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

async fn ssh_config(c: &Client, doc: Option<&str>, print: bool) -> Result<ExitCode> {
    let docs: Vec<Document> = match doc {
        Some(d) => vec![c.get(&format!("/documents/{}", enc(d))).await?],
        None => c.get("/documents").await?,
    };
    let mut entries = String::new();
    for d in &docs {
        let Some(line) = &d.ssh else {
            bail!("the server has no SSH gateway configured (TEXDOJO_SSH_HOST)");
        };
        // `ssh -p PORT slug@host` or `ssh slug@host`
        let parts: Vec<&str> = line.split_whitespace().collect();
        let port = parts
            .iter()
            .position(|p| *p == "-p")
            .and_then(|i| parts.get(i + 1))
            .copied()
            .unwrap_or("22");
        let target = parts.last().copied().unwrap_or("");
        let (user, host) = target.split_once('@').unwrap_or((&d.slug, target));
        entries.push_str(&format!(
            "Host {}.texdojo\n    HostName {host}\n    Port {port}\n    User {user}\n\n",
            d.slug
        ));
    }
    if print {
        print!("{entries}");
        return Ok(ExitCode::SUCCESS);
    }
    let path = dirs::home_dir()
        .context("no home folder")?
        .join(".ssh")
        .join("config");
    std::fs::create_dir_all(path.parent().unwrap())?;
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    const BEGIN: &str = "# >>> texdojo >>>";
    const END: &str = "# <<< texdojo <<<";
    let block = format!("{BEGIN}\n{entries}{END}\n");
    let updated = match (existing.find(BEGIN), existing.find(END)) {
        (Some(a), Some(b)) if b > a => {
            let mut s = existing[..a].to_string();
            s.push_str(&block);
            s.push_str(existing[b + END.len()..].trim_start_matches('\n'));
            s
        }
        _ => {
            let mut s = existing.clone();
            if !s.is_empty() && !s.ends_with("\n\n") {
                s.push('\n');
            }
            s.push_str(&block);
            s
        }
    };
    std::fs::write(&path, updated)?;
    println!(
        "wrote {} host entr{} to {} (e.g. `ssh {}.texdojo`)",
        docs.len(),
        if docs.len() == 1 { "y" } else { "ies" },
        path.display(),
        docs.first().map(|d| d.slug.as_str()).unwrap_or("doc")
    );
    Ok(ExitCode::SUCCESS)
}

async fn agent(c: &Client, cmd: &AgentCmd) -> Result<ExitCode> {
    match cmd {
        AgentCmd::Add { name, docs, key } => {
            let ssh_key = match key {
                Some(k) => Some(std::fs::read_to_string(k)?.trim().to_string()),
                None => None,
            };
            let r: IdentityCreated = c
                .send_json(
                    Method::POST,
                    "/identities",
                    &CreateIdentity {
                        name: name.clone(),
                        documents: docs.clone(),
                        ssh_key,
                    },
                )
                .await?;
            println!("agent {} can open: {}", r.identity.name, docs.join(", "));
            println!("token (shown once): {}", r.token);
        }
        AgentCmd::Ls => {
            let ids: Vec<Identity> = c.get("/identities").await?;
            // Scopes are stored as document ids; show slugs.
            let mut docs: Vec<Document> = c.get("/documents").await.unwrap_or_default();
            docs.extend(
                c.get::<Vec<Document>>("/documents?archived=true")
                    .await
                    .unwrap_or_default(),
            );
            let slug = |id: &String| {
                docs.iter()
                    .find(|d| &d.id == id)
                    .map(|d| d.slug.clone())
                    .unwrap_or_else(|| id.clone())
            };
            for i in ids {
                println!(
                    "{:<16} {:<6} docs: {:<30} keys: {}",
                    i.name,
                    format!("{:?}", i.kind).to_lowercase(),
                    i.documents.iter().map(slug).collect::<Vec<_>>().join(","),
                    i.keys.len()
                );
            }
        }
        AgentCmd::Scope { name, docs } => {
            let i: Identity = c
                .send_json(
                    Method::PATCH,
                    &format!("/identities/{}", enc(name)),
                    &UpdateIdentity {
                        documents: Some(docs.clone()),
                    },
                )
                .await?;
            println!("{} can open: {}", i.name, i.documents.join(", "));
        }
        AgentCmd::Token { name } => {
            let r: IdentityCreated = c
                .post_empty(&format!("/identities/{}/token", enc(name)))
                .await?;
            println!(
                "new token for {} (shown once): {}",
                r.identity.name, r.token
            );
        }
        AgentCmd::Rm { name } => {
            c.delete(&format!("/identities/{}", enc(name))).await?;
            println!("removed {name}");
        }
        AgentCmd::Login { api_key, no_verify } => {
            let secret = read_secret(if *api_key {
                "Claude Console API key: "
            } else {
                "Token from `claude setup-token` (or a Console API key): "
            })?;
            let cred: AgentCredential = c
                .send_json(
                    Method::PUT,
                    "/agent/credentials",
                    &SetCredential {
                        secret,
                        kind: api_key.then_some(CredentialKind::ApiKey),
                        verify: Some(!no_verify),
                    },
                )
                .await?;
            println!(
                "stored {} ({})",
                cred_kind(&cred),
                cred.hint.unwrap_or_default()
            );
        }
        AgentCmd::Logout => {
            c.delete("/agent/credentials").await?;
            println!("removed your Claude credential");
        }
        AgentCmd::Credential { test } => {
            let cred: AgentCredential = c.get("/agent/credentials").await?;
            if !cred.configured {
                println!("no Claude credential stored; run `texdojo agent login`");
                return Ok(ExitCode::from(1));
            }
            println!(
                "{} {}  stored {}  last used {}",
                cred_kind(&cred),
                cred.hint.clone().unwrap_or_default(),
                cred.created_at.as_deref().unwrap_or("?"),
                cred.last_used_at.as_deref().unwrap_or("never")
            );
            if *test {
                let r: CredentialCheck = c.post_empty("/agent/credentials/test").await?;
                println!("{}: {}", if r.ok { "ok" } else { "FAILED" }, r.message);
                if !r.ok {
                    return Ok(ExitCode::from(1));
                }
            }
        }
        AgentCmd::Usage { since } => {
            let r: texdojo_api::UsageReport =
                c.get(&format!("/agent/usage?since={}", enc(since))).await?;
            let line = |name: &str, runs: u64, u: &texdojo_api::RunUsage| {
                println!(
                    "{name:<28} {runs:>5} runs {:>6} calls {:>10} in {:>9} out {:>11} cached  ${:.2}",
                    u.calls,
                    u.input_tokens + u.cache_write_tokens,
                    u.output_tokens,
                    u.cache_read_tokens,
                    u.cost_usd
                )
            };
            println!("since {}", r.since);
            line("total", r.runs, &r.total);
            for (title, groups) in [
                ("by person", &r.by_requester),
                ("by document", &r.by_document),
                ("by model", &r.by_model),
            ] {
                if groups.is_empty() {
                    continue;
                }
                println!("\n{title}");
                for g in groups {
                    line(&format!("  {}", g.name), g.runs, &g.usage);
                }
            }
            println!("\ncost is at API prices, whatever the credential");
        }
    }
    Ok(ExitCode::SUCCESS)
}

async fn chat_cmd(c: &Client, cmd: &ChatCmd) -> Result<ExitCode> {
    match cmd {
        ChatCmd::Attach { run, after } => follow_run(c, run, *after).await,
        ChatCmd::Say { run, text } => {
            let r: serde_json::Value = c
                .send_json(
                    Method::POST,
                    &format!("/agent/runs/{}/messages", enc(run)),
                    &RunMessage {
                        text: text.join(" "),
                    },
                )
                .await?;
            println!(
                "{}",
                if r["queued"] == true {
                    "sent; Claude will read it during its current turn"
                } else {
                    "sent"
                }
            );
            Ok(ExitCode::SUCCESS)
        }
        ChatCmd::Interrupt { run } => {
            c.post_unit(&format!("/agent/runs/{}/interrupt", enc(run)))
                .await?;
            println!("interrupted; send the next message with `texdojo chat say {run} ...`");
            Ok(ExitCode::SUCCESS)
        }
        ChatCmd::Stop { run } => {
            c.post_unit(&format!("/agent/runs/{}/stop", enc(run)))
                .await?;
            println!("stopping {run}");
            Ok(ExitCode::SUCCESS)
        }
        ChatCmd::Ls { doc } => {
            let path = match doc {
                Some(d) => format!("/agent/runs?document={}", enc(d)),
                None => "/agent/runs".into(),
            };
            let runs: Vec<AgentRun> = c.get(&path).await?;
            for r in runs {
                println!(
                    "{}  {:<16} {:<11} {:>3} turns  ${:<7.3} {}  {}",
                    r.id,
                    r.slug,
                    r.status.as_str(),
                    r.turns,
                    r.usage.cost_usd,
                    &r.started_at[..r.started_at.len().min(16)],
                    first_words(&r.prompt, 50)
                );
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn first_words(s: &str, max: usize) -> String {
    let line = s.lines().next().unwrap_or("");
    if line.chars().count() <= max {
        line.to_string()
    } else {
        format!("{}…", line.chars().take(max).collect::<String>())
    }
}

/// Prints a run's events as a readable conversation until it ends.
async fn follow_run(c: &Client, run: &str, after: Option<u64>) -> Result<ExitCode> {
    use std::io::Write as _;
    let path = match after {
        Some(a) => format!("/agent/runs/{}/events?after={a}", enc(run)),
        None => format!("/agent/runs/{}/events", enc(run)),
    };
    let mut status = String::new();
    c.follow(&path, |v| {
        let mut out = std::io::stdout();
        match v["type"].as_str().unwrap_or("") {
            "sdk" => print_sdk(&v["message"]),
            "user" => {
                let _ = writeln!(out, "\n> {}\n", v["text"].as_str().unwrap_or(""));
            }
            "commit" => eprintln!(
                "  · committed {} on {}",
                short(v["commit"].as_str().unwrap_or("")),
                v["branch"].as_str().unwrap_or("")
            ),
            "merge" => match v["status"].as_str().unwrap_or("") {
                "merged" => eprintln!(
                    "  · merged into main at {}",
                    short(v["main"].as_str().unwrap_or(""))
                ),
                "conflict" => eprintln!(
                    "  · conflicts with main in {}; the chat waits for review",
                    v["paths"]
                        .as_array()
                        .map(|a| a
                            .iter()
                            .filter_map(|p| p.as_str())
                            .collect::<Vec<_>>()
                            .join(", "))
                        .unwrap_or_default()
                ),
                "deferred" => {}
                s => eprintln!("  · merge: {s} {}", v["message"].as_str().unwrap_or("")),
            },
            "build" => match v["status"].as_str().unwrap_or("") {
                "started" => {}
                s => eprintln!(
                    "  · build of {}: {s}{}",
                    short(v["commit"].as_str().unwrap_or("")),
                    v["message"]
                        .as_str()
                        .map(|m| format!(" ({m})"))
                        .unwrap_or_default()
                ),
            },
            "limit" => eprintln!(
                "texdojo: the run reached its {} limit",
                v["limit"].as_str().unwrap_or("?")
            ),
            "error" => eprintln!("texdojo: {}", v["message"].as_str().unwrap_or("")),
            "usage" => {
                status = format!(
                    "{} calls, {} output tokens, ≈${:.3} at API prices",
                    v["calls"],
                    v["output_tokens"],
                    v["cost_usd"].as_f64().unwrap_or(0.0)
                );
            }
            "done" => {
                let usage = if status.is_empty() {
                    String::new()
                } else {
                    format!(" ({status})")
                };
                eprintln!(
                    "texdojo: run {}{usage}.",
                    v["status"].as_str().unwrap_or("?")
                );
                status = v["status"].as_str().unwrap_or("").to_string();
                return false;
            }
            _ => {}
        }
        true
    })
    .await?;
    Ok(if status == "done" || status == "stopped" {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    })
}

/// Prints Claude's text and a one-line summary of each tool call.
fn print_sdk(m: &serde_json::Value) {
    use std::io::Write as _;
    let mut out = std::io::stdout();
    if m["type"] != "assistant" {
        return;
    }
    for block in m["message"]["content"].as_array().into_iter().flatten() {
        match block["type"].as_str() {
            Some("text") => {
                let _ = writeln!(out, "{}", block["text"].as_str().unwrap_or(""));
            }
            Some("tool_use") => {
                let input = &block["input"];
                let what = ["command", "file_path", "pattern", "query", "description"]
                    .iter()
                    .find_map(|k| input[*k].as_str())
                    .unwrap_or("");
                eprintln!(
                    "  › {} {}",
                    block["name"].as_str().unwrap_or("tool"),
                    first_words(what, 100)
                );
            }
            _ => {}
        }
    }
    let _ = out.flush();
}

fn cred_kind(c: &AgentCredential) -> &'static str {
    match c.kind {
        Some(CredentialKind::Oauth) => "subscription token",
        Some(CredentialKind::ApiKey) => "API key",
        None => "credential",
    }
}

/// Reads a secret from stdin: hidden at a terminal, else the first line.
fn read_secret(prompt: &str) -> Result<String> {
    use std::io::IsTerminal;
    let s = if std::io::stdin().is_terminal() {
        rpassword::prompt_password(prompt)?
    } else {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        line
    };
    let s = s.trim().to_string();
    if s.is_empty() {
        anyhow::bail!("no credential given");
    }
    Ok(s)
}

fn print_session(s: &Session) {
    println!(
        "{}  {:<20} {:<12} {:<8} started {}{}",
        s.id,
        s.slug,
        s.identity,
        format!("{:?}", s.status).to_lowercase(),
        &s.started_at[..s.started_at.len().min(16)],
        s.note
            .as_deref()
            .map(|n| format!("  ({n})"))
            .unwrap_or_default()
    );
}

async fn session(c: &Client, cmd: &SessionCmd) -> Result<ExitCode> {
    match cmd {
        SessionCmd::Ls { all } => {
            let path = if *all {
                "/sessions".to_string()
            } else {
                "/sessions?status=active,review".to_string()
            };
            let ss: Vec<Session> = c.get(&path).await?;
            if ss.is_empty() {
                println!("no sessions");
            }
            for s in &ss {
                print_session(s);
            }
        }
        SessionCmd::Open { doc } => {
            let key = doc_key(c, doc.as_deref())?;
            let s: Session = c
                .post_empty(&format!("/documents/{}/sessions", enc(&key)))
                .await?;
            print_session(&s);
        }
        SessionCmd::Save { id, message } => {
            let r: SaveResult = c
                .send_json(
                    Method::POST,
                    &format!("/sessions/{}/save", enc(id)),
                    &serde_json::json!({ "message": message }),
                )
                .await?;
            println!(
                "{} {}",
                if r.committed { "saved" } else { "unchanged at" },
                r.commit.as_deref().map(short).unwrap_or("-")
            );
        }
        SessionCmd::Exec { id, cmd } => {
            let end = c
                .stream(
                    &format!("/sessions/{}/exec", enc(id)),
                    &ExecRequest { cmd: cmd.clone() },
                )
                .await?;
            return Ok(exit_code(end.exit_code, end.timed_out));
        }
        SessionCmd::End { id } => {
            let r: EndResult = c.post_empty(&format!("/sessions/{}/end", enc(id))).await?;
            println!("{}: {}", r.session.id, r.outcome);
        }
    }
    Ok(ExitCode::SUCCESS)
}

async fn review(c: &Client, cmd: &ReviewCmd) -> Result<ExitCode> {
    match cmd {
        ReviewCmd::Ls => {
            let ss: Vec<Session> = c.get("/sessions?status=review").await?;
            if ss.is_empty() {
                println!("nothing waits for review");
            }
            for s in &ss {
                print_session(s);
            }
        }
        ReviewCmd::Diff { id } => {
            let s: Session = c.get(&format!("/sessions/{}", enc(id))).await?;
            let text = c
                .get_text(&format!(
                    "/documents/{}/diff?from={}&to={}",
                    s.document,
                    enc(&s.base),
                    enc(&s.branch)
                ))
                .await?;
            print!("{text}");
        }
        ReviewCmd::Merge { id } => {
            let r: EndResult = c
                .post_empty(&format!("/sessions/{}/merge", enc(id)))
                .await?;
            println!("{}: {}", r.session.id, r.outcome);
        }
        ReviewCmd::Discard { id } => {
            let r: EndResult = c
                .post_empty(&format!("/sessions/{}/discard", enc(id)))
                .await?;
            println!("{}: {}", r.session.id, r.outcome);
        }
    }
    Ok(ExitCode::SUCCESS)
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

async fn class(c: &Client, cmd: &ClassCmd) -> Result<ExitCode> {
    use texdojo_api::{
        ClassInfo, CreateClass, DocClass, GithubLink, LinkClass, ReleaseClass, SetClass,
        SpecimenBuildRequest, SpecimenResult, UpdateClasses,
    };
    let show = |i: &ClassInfo| {
        let gh = i
            .github
            .as_ref()
            .map(|g| format!("  github {} ({})", g.repo, g.state))
            .unwrap_or_default();
        let rel = i
            .releases
            .first()
            .map(|r| format!("  {r}"))
            .unwrap_or_default();
        println!(
            "{:<20} {}{rel}{gh}  used by {}",
            i.name,
            i.head.as_deref().map(short).unwrap_or("-"),
            i.used_by.len()
        );
    };
    let doc_list = |cs: &[DocClass]| {
        for d in cs {
            println!(
                "{} = {}{}",
                d.name,
                d.r#ref,
                d.commit
                    .as_deref()
                    .map(|x| format!(" ({})", short(x)))
                    .unwrap_or_default()
            );
        }
    };
    match cmd {
        ClassCmd::Ls => {
            let all: Vec<ClassInfo> = c.get("/classes").await?;
            if all.is_empty() {
                println!("no classes; `texdojo class new NAME` makes one");
            }
            all.iter().for_each(show);
        }
        ClassCmd::New { name, from, github } => {
            let i: ClassInfo = c
                .send_json(
                    Method::POST,
                    "/classes",
                    &CreateClass {
                        name: name.clone(),
                        title: None,
                        from: from.clone(),
                        github: *github,
                    },
                )
                .await?;
            show(&i);
            if let Some(GithubLink {
                detail: Some(d), ..
            }) = &i.github
            {
                eprintln!("texdojo: GitHub: {d}");
            }
        }
        ClassCmd::Link { repo, name } => {
            let i: ClassInfo = c
                .send_json(
                    Method::POST,
                    "/classes/link",
                    &LinkClass {
                        url: repo.clone(),
                        name: name.clone(),
                    },
                )
                .await?;
            show(&i);
        }
        ClassCmd::Specimens {
            name,
            only,
            variants,
            pdf,
        } => {
            let rs: Vec<SpecimenResult> = c
                .send_json(
                    Method::POST,
                    &format!("/classes/{}/specimens/build", enc(name)),
                    &SpecimenBuildRequest {
                        specimens: only.clone(),
                        variants: variants.clone(),
                        commit: None,
                    },
                )
                .await?;
            let mut failed = false;
            for r in &rs {
                failed |= !r.ok;
                println!(
                    "{:<18} {:<10} {:>6} {:>3} pp {:>5.1}s  {} errors, {} warnings, {} boxes",
                    r.specimen,
                    r.variant,
                    if r.ok { "ok" } else { "FAILED" },
                    r.pages,
                    r.seconds,
                    r.errors.len(),
                    r.warnings.len(),
                    r.boxes.len()
                );
                for e in &r.skipped {
                    println!(
                        "    skipped {}: {}",
                        e.at.as_deref().unwrap_or("?"),
                        e.message
                    );
                }
                for e in &r.errors {
                    println!("    {}: {}", e.at.as_deref().unwrap_or("?"), e.message);
                }
                if let Some(dir) = pdf {
                    std::fs::create_dir_all(dir)?;
                    if let Some(b) = c
                        .get_bytes(&format!(
                            "/classes/{}/specimens/{}/{}/pdf",
                            enc(name),
                            enc(&r.variant),
                            enc(&r.specimen)
                        ))
                        .await?
                    {
                        std::fs::write(dir.join(format!("{}-{}.pdf", r.specimen, r.variant)), b)?;
                    }
                }
            }
            if failed {
                return Ok(ExitCode::FAILURE);
            }
        }
        ClassCmd::Use {
            name,
            r#ref,
            keep_documentclass,
            doc,
        } => {
            let key = doc_key(c, doc.as_deref())?;
            let cs: Vec<DocClass> = c
                .send_json(
                    Method::POST,
                    &format!("/documents/{}/classes", enc(&key)),
                    &SetClass {
                        name: name.clone(),
                        r#ref: r#ref.clone(),
                        documentclass: !keep_documentclass,
                    },
                )
                .await?;
            doc_list(&cs);
            eprintln!(
                "texdojo: committed on the server; `texdojo pull` brings it into this folder"
            );
        }
        ClassCmd::Update { name, doc } => {
            let key = doc_key(c, doc.as_deref())?;
            let cs: Vec<DocClass> = c
                .send_json(
                    Method::POST,
                    &format!("/documents/{}/classes/update", enc(&key)),
                    &UpdateClasses { name: name.clone() },
                )
                .await?;
            doc_list(&cs);
        }
        ClassCmd::Release { name, version } => {
            let i: ClassInfo = c
                .send_json(
                    Method::POST,
                    &format!("/classes/{}/release", enc(name)),
                    &ReleaseClass {
                        version: version.clone(),
                        commit: None,
                        note: None,
                    },
                )
                .await?;
            show(&i);
        }
        ClassCmd::Sync { name } => {
            let g: GithubLink = c
                .post_empty(&format!("/classes/{}/github/sync", enc(name)))
                .await?;
            println!(
                "{} {}{}",
                g.repo,
                g.state,
                g.detail.map(|d| format!(": {d}")).unwrap_or_default()
            );
        }
    }
    Ok(ExitCode::SUCCESS)
}

async fn board(c: &Client, cmd: &BoardCmd) -> Result<ExitCode> {
    use texdojo_api::{Board, BoardCreated, NewBoard, PromoteRequest, PromoteResult, SnippetBuild};
    let pull_hint =
        || eprintln!("texdojo: committed on the server; `texdojo pull` brings it into this folder");
    match cmd {
        BoardCmd::Ls { doc } => {
            let key = doc_key(c, doc.as_deref())?;
            let bs: Vec<Board> = c.get(&format!("/documents/{}/boards", enc(&key))).await?;
            if bs.is_empty() {
                println!("no boards; `texdojo board new --from <label>` makes one");
            }
            for b in bs {
                let link = b
                    .link
                    .map(|l| format!(" -> {} in {}", l.label.unwrap_or(l.env), l.file))
                    .unwrap_or_default();
                println!("{}{link}: {}", b.name, b.snippets.join(" | "));
            }
        }
        BoardCmd::New {
            name,
            from,
            line,
            end,
            file,
            doc,
        } => {
            let key = doc_key(c, doc.as_deref())?;
            let r: BoardCreated = c
                .send_json(
                    Method::POST,
                    &format!("/documents/{}/boards", enc(&key)),
                    &NewBoard {
                        name: name.clone(),
                        label: from.clone(),
                        line: *line,
                        end_line: *end,
                        file: file.clone(),
                        empty: false,
                    },
                )
                .await?;
            println!("made {} (board {})", r.board.path, r.board.name);
            pull_hint();
        }
        BoardCmd::Build { name, pdf, doc } => {
            let key = doc_key(c, doc.as_deref())?;
            let end = c
                .stream(
                    &format!("/documents/{}/boards/{}/build", enc(&key), enc(name)),
                    &serde_json::json!({}),
                )
                .await?;
            if end.exit_code != Some(0) {
                eprintln!("texdojo: board {name} did not build");
                return Ok(ExitCode::FAILURE);
            }
            let b: SnippetBuild = c
                .get(&format!(
                    "/documents/{}/boards/{}/build",
                    enc(&key),
                    enc(name)
                ))
                .await?;
            let mut n = 0;
            for s in &b.snippets {
                let label = if s.current {
                    "Current".to_string()
                } else {
                    n += 1;
                    format!(
                        "{n}. {}",
                        if s.title.is_empty() {
                            "(untitled)"
                        } else {
                            &s.title
                        }
                    )
                };
                let size = s
                    .bbox
                    .map(|b| format!(" {:.0} x {:.0} pt", b[2] - b[0], b[3] - b[1]))
                    .unwrap_or_default();
                println!(
                    "{label}:{size}{}",
                    if s.errors.is_empty() { "" } else { " (errors)" }
                );
                for e in &s.errors {
                    println!("    {}:{}: {}", e.file, e.line, e.message);
                }
            }
            for e in &b.errors {
                println!("{}:{}: {}", e.file, e.line, e.message);
            }
            for note in &b.notes {
                println!("note: {note}");
            }
            if let Some(p) = pdf {
                if let Some(bytes) = c
                    .get_bytes(&format!(
                        "/documents/{}/boards/{}/pdf",
                        enc(&key),
                        enc(name)
                    ))
                    .await?
                {
                    std::fs::write(p, bytes)?;
                    println!("saved {}", p.display());
                }
            }
        }
        BoardCmd::Promote {
            name,
            snippet,
            force,
            doc,
        } => {
            let key = doc_key(c, doc.as_deref())?;
            let r: PromoteResult = c
                .send_json(
                    Method::POST,
                    &format!("/documents/{}/boards/{}/promote", enc(&key), enc(name)),
                    &PromoteRequest {
                        snippet: snippet.clone(),
                        force: *force,
                        dry_run: false,
                    },
                )
                .await?;
            println!("{}", r.message);
            pull_hint();
        }
        BoardCmd::Rm { name, doc } => {
            let key = doc_key(c, doc.as_deref())?;
            c.delete(&format!("/documents/{}/boards/{}", enc(&key), enc(name)))
                .await?;
            println!("deleted board {name}");
            pull_hint();
        }
    }
    Ok(ExitCode::SUCCESS)
}
