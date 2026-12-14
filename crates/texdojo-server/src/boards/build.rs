//! Building a board: the snippet documents' build (one engine run, one page per snippet,
//! ink crop, per-snippet errors, a warm spare) with the document's own preamble, in a
//! lane of its own beside the document's build, so a board edit never waits behind a
//! long report build.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use git2::Oid;
use sha2::{Digest, Sha256};
use texdojo_api::{Engine, Event, SnippetBuild, Stream};
use texdojo_runner::{CompileOutcome, Mount, RunSpec, BUILDDIR, WORKDIR};
use tokio::sync::{mpsc, Semaphore};
use tracing::{info, warn};

use super::text;
use crate::api::{ApiResult, AppError};
use crate::db::DocRow;
use crate::docs::with_repo;
use crate::snippets::{self, Spare, BBOX, END, PIPE, START, WRAPPER};
use crate::{gitrepo, manifest, SharedState};

/// Board builds server-wide at once, beside the document builds' own slots.
pub(crate) static SLOTS: Semaphore = Semaphore::const_new(1);

/// The engine's job name in a board build.
const JOB: &str = "board";
const PREAMBLE: &str = ".texdojo-board-preamble.tex";
const BODY: &str = ".texdojo-board-body.tex";
const SETUP: &str = ".texdojo-board-setup.tex";
const CURRENT: &str = ".texdojo-board-current.tex";
/// Builds kept per board.
const KEEP: usize = 3;

/// The busy key of a document's board lane.
pub fn lane(doc_id: &str) -> String {
    format!("{doc_id}#boards")
}

fn dir(state: &SharedState, doc_id: &str) -> PathBuf {
    state.cfg.doc_dir(doc_id).join("boards")
}

pub fn results_dir(state: &SharedState, doc_id: &str, name: &str) -> PathBuf {
    dir(state, doc_id).join("results").join(name)
}

// ------------------------------------------------------------------ what a build needs

/// Everything a board build at one commit is made of.
pub struct Prepared {
    pub name: String,
    pub path: String,
    pub board: String,
    /// The main file's preamble, plus the board's package lines.
    pub preamble: String,
    /// Definitions from the document body above the linked figure.
    pub setup: String,
    /// The Current tile's text: the linked figure as the document has it.
    pub current: Option<String>,
    pub width: &'static str,
    pub notes: Vec<String>,
}

/// Reads a board and the document at `commit` and works out what to build.
pub async fn prepare(
    state: &SharedState,
    doc: &DocRow,
    name: &str,
    commit: Oid,
) -> Result<Prepared> {
    let path = text::board_path(name);
    let main = doc.main.clone();
    let (p2, n2) = (path.clone(), name.to_string());
    with_repo(state, &doc.id, move |repo| {
        let read = |p: &str| -> Result<Option<String>> {
            Ok(gitrepo::read_file(repo, commit, p)?
                .map(|b| String::from_utf8_lossy(&b).into_owned()))
        };
        let board = read(&p2)?.with_context(|| format!("there is no board {n2} ({p2})"))?;
        let main_text = read(&main)?.with_context(|| format!("the main file {main} is missing"))?;
        let mut notes = Vec::new();
        let pre = text::preamble(&main_text).with_context(|| {
            format!("{main} has no \\begin{{document}}, so a board has no preamble to borrow")
        })?;
        let mut preamble = pre.to_string();
        let lifted = text::lifted_lines(&board);
        if !lifted.is_empty() {
            preamble.push_str("\n% from the board's setup\n");
            preamble.push_str(&lifted);
        }
        let link = text::parse_link(&board);
        let (mut setup, mut current, mut width) = (String::new(), None, text::width_for(None));
        if let Some(l) = &link {
            width = text::width_for(Some(&l.env));
            match read(&l.file)? {
                None => notes.push(format!(
                    "the linked file {} is gone, so there is no Current tile",
                    l.file
                )),
                Some(ft) => match text::find_region(&ft, l) {
                    None => notes.push(format!(
                        "the linked {} is no longer in {}, so there is no Current tile",
                        l.label.clone().unwrap_or_else(|| l.env.clone()),
                        l.file
                    )),
                    Some(r) => {
                        if l.file == main {
                            setup = text::body_setup(&main_text, r.begin);
                        }
                        current = match &r.input {
                            Some(inp) => read(inp)?,
                            None => Some(r.text.clone()),
                        };
                    }
                },
            }
        }
        Ok(Prepared {
            name: n2,
            path: p2,
            board,
            preamble,
            setup,
            current,
            width,
            notes,
        })
    })
    .await
}

// ------------------------------------------------------------------ the wrapper

enum Body {
    /// `\input` the body file.
    File,
    /// Read the body from the named pipe: a warm spare.
    Pipe,
}

/// The main file of a board build. It loads the document's preamble, then sets each
/// snippet in a `preview` box like a snippet document does, at the figure's width.
fn wrapper(width: &str, body: Body) -> String {
    let body = match body {
        Body::File => format!("\\input{{{BUILDDIR}/{BODY}}}"),
        Body::Pipe => format!("\\input{{{BUILDDIR}/{PIPE}}}"),
    };
    r"\input{@B@/@PREAMBLE@}
\RequirePackage{varwidth}
\RequirePackage[active,tightpage]{preview}
\setlength\PreviewBorder{4pt}
\makeatletter
\newif\ifTD@in
\def\TD@float#1{\def\@captype{#1}\par\centering}
\def\TD@marginpar{\@ifnextchar[\TD@marginpar@\TD@marginpar@@}
\def\TD@marginpar@[#1]#2{\TD@marginpar@@{#2}}
\def\TD@marginpar@@#1{\typeout{texdojo: side notes are left out of snippets}}
\def\TD@caption{\@dblarg\TD@caption@}
\def\TD@caption@[#1]#2{\par\vskip4pt{\small #2\par}}
\def\TD@close{\end{varwidth}\end{preview}\typeout{@END@}\global\TD@infalse}
\def\TD@open#1#2{%
  \ifTD@in\TD@close\fi
  \typeout{@START@#2}%
  \global\TD@intrue
  \begin{preview}%
  \renewenvironment{figure}[1][]{\TD@float{figure}}{\par}%
  \renewenvironment{figure*}[1][]{\TD@float{figure}}{\par}%
  \renewenvironment{table}[1][]{\TD@float{table}}{\par}%
  \renewenvironment{table*}[1][]{\TD@float{table}}{\par}%
  \let\marginpar\TD@marginpar
  \let\caption\TD@caption
  \begin{varwidth}{\ifx\relax#1\relax @WIDTH@\else#1\fi}%
  \ignorespaces}
\newcommand\snippet[2][]{\TD@open{#1}{\the\inputlineno}}
\newcommand\texdojoCurrent{\TD@open{}{current}}
\newcommand\texdojoClose{\ifTD@in\TD@close\fi}
\def\TD@skipopt[#1]#2{}
\makeatother
\begin{document}
\makeatletter
% the board's \usepackage lines were moved into the preamble: here they do nothing
\def\usepackage{\@ifnextchar[\TD@skipopt\@gobble}
\let\RequirePackage\usepackage
\makeatother
@BODY@
\texdojoClose
\end{document}
"
    .replace("@B@", BUILDDIR)
    .replace("@PREAMBLE@", PREAMBLE)
    .replace("@END@", END)
    .replace("@START@", START)
    .replace("@WIDTH@", width)
    .replace("@BODY@", &body)
}

/// The body: the document's definitions, the Current tile, then the board itself.
fn body(p: &Prepared) -> String {
    let mut s = String::new();
    if !p.setup.is_empty() {
        s.push_str(&format!("\\input{{{BUILDDIR}/{SETUP}}}\n"));
    }
    if p.current.is_some() {
        s.push_str(&format!(
            "\\texdojoCurrent\\input{{{BUILDDIR}/{CURRENT}}}\\texdojoClose\n"
        ));
    }
    s.push_str(&format!("\\input{{{}}}\n", p.path));
    s
}

fn write(path: &Path, text: &str, own: crate::workspace::Owner) -> Result<()> {
    std::fs::write(path, text).with_context(|| format!("writing {}", path.display()))?;
    own.apply(path);
    Ok(())
}

/// Writes the per-build files (body, setup, Current) into `out`.
fn write_body_files(out: &Path, p: &Prepared, own: crate::workspace::Owner) -> Result<()> {
    write(&out.join(BODY), &body(p), own)?;
    write(&out.join(SETUP), &p.setup, own)?;
    write(&out.join(CURRENT), p.current.as_deref().unwrap_or(""), own)?;
    Ok(())
}

/// What a warm spare's loaded preamble depends on: the image, the engine, shell escape,
/// the preamble text (with the board's package lines), the width, and every file but the
/// main file (whose body does not matter) and the boards.
async fn spare_key(
    state: &SharedState,
    doc: &DocRow,
    commit: Oid,
    image: &str,
    shell_escape: bool,
    p: &Prepared,
) -> Result<String> {
    let mut h = Sha256::new();
    h.update(image.as_bytes());
    h.update([shell_escape as u8]);
    h.update(doc.engine.as_bytes());
    h.update(p.preamble.as_bytes());
    h.update(p.width.as_bytes());
    if let Ok(plan) = crate::classes::plan_for(state, doc, commit).await {
        h.update(plan.key().as_bytes());
    }
    let main = doc.main.clone();
    let prefix = format!("{}/", texdojo_api::BOARDS_DIR);
    let h = with_repo(state, &doc.id, move |repo| {
        gitrepo::for_each_file(repo, commit, |path, data, _| {
            if path != main && !path.starts_with(&prefix) {
                h.update(path.as_bytes());
                h.update([0]);
                h.update(Sha256::digest(data));
            }
            Ok(())
        })?;
        Ok(h)
    })
    .await?;
    Ok(hex::encode(h.finalize()))
}

// ------------------------------------------------------------------ running

/// Starts a build of board `name` at `commit` and returns its events. Fails at once
/// when another board build of this document is running.
pub async fn start(
    state: SharedState,
    doc: DocRow,
    name: String,
    commit: Oid,
) -> ApiResult<mpsc::UnboundedReceiver<Event>> {
    let (_, m) =
        crate::builds::resolve_with_manifest(&state, &doc, Some(commit.to_string())).await?;
    crate::api::require_image(&state).await?;
    let busy = state.try_busy(&lane(&doc.id)).ok_or_else(|| {
        AppError::new(
            axum::http::StatusCode::CONFLICT,
            "a board of this document is building",
        )
    })?;
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let _busy = busy;
        if let Err(e) = run(&state, &doc, &name, commit, &m, &tx).await {
            warn!(doc = %doc.id, board = %name, "board build failed: {e:#}");
            let _ = tx.send(Event::Error {
                message: format!("{e:#}"),
            });
            crate::events::board_built(&state, &doc.id, &name, &commit.to_string(), false);
        }
    });
    Ok(rx)
}

fn send_log(tx: &mpsc::UnboundedSender<Event>, text: impl Into<String>) {
    let _ = tx.send(Event::Log {
        stream: Stream::Stderr,
        text: text.into(),
    });
}

async fn run(
    state: &SharedState,
    doc: &DocRow,
    name: &str,
    commit: Oid,
    manifest: &manifest::Manifest,
    tx: &mpsc::UnboundedSender<Event>,
) -> Result<()> {
    let p = prepare(state, doc, name, commit).await?;
    let image = {
        let tx = tx.clone();
        crate::layers::image_for(state, manifest, move |l| {
            let _ = tx.send(Event::Log {
                stream: Stream::Stdout,
                text: l.to_string(),
            });
        })
        .await?
    };
    let fresh = crate::db::get_document(&state.db, &doc.id)
        .await?
        .unwrap_or_else(|| doc.clone());
    let shell_escape = manifest.shell_escape && fresh.shell_escape_approved;
    let commit_s = commit.to_string();
    let _ = tx.send(Event::Started {
        build_id: format!("board:{name}"),
        commit: commit_s.clone(),
    });
    for n in &p.notes {
        send_log(tx, format!("texdojo: {n}\n"));
    }
    let permit = match SLOTS.try_acquire() {
        Ok(p) => p,
        Err(_) => {
            send_log(tx, "texdojo: waiting for another board build to finish\n");
            SLOTS.acquire().await?
        }
    };
    let key = spare_key(state, &fresh, commit, &image, shell_escape, &p).await?;
    let log_tx = tx.clone();
    let on_log = move |out| {
        if let Some(ev) = crate::api::log_event(out) {
            let _ = log_tx.send(ev);
        }
    };
    let own = crate::docs::owner_ids(state);
    let root = dir(state, &doc.id);
    let warm = run_warm(state, &fresh, commit, &key, &p, on_log.clone())
        .await
        .unwrap_or_else(|e| {
            warn!(doc = %doc.id, "warm board build: {e:#}");
            None
        });
    let (outcome, out) = match warm {
        Some(o) => (o, root.join("warm").join("out")),
        None => {
            let (snap, out) = (root.join("snap"), root.join("out"));
            if !root.exists() {
                crate::workspace::create_dir(&root, own)?;
            }
            {
                let snap = snap.clone();
                with_repo(state, &doc.id, move |repo| {
                    gitrepo::export(repo, commit, &snap, own)
                })
                .await?;
            }
            match std::fs::remove_dir_all(&out) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
            crate::workspace::create_dir(&out, own)?;
            write(&out.join(WRAPPER), &wrapper(p.width, Body::File), own)?;
            write(&out.join(PREAMBLE), &p.preamble, own)?;
            write_body_files(&out, &p, own)?;
            let classes_mount = crate::classes::mount_quiet(state, &fresh, Some(commit)).await?;
            let spec = RunSpec::tex(
                &image,
                &state.cfg.run_user,
                state.cfg.limits.clone(),
                vec![
                    Mount::ro(state.cfg.host_doc_dir(&doc.id, "boards/snap"), WORKDIR),
                    Mount::rw(state.cfg.host_doc_dir(&doc.id, "boards/out"), BUILDDIR),
                    crate::volumes::mount(state, &doc.id)?,
                    classes_mount,
                ],
                command(fresh.engine(), shell_escape),
            );
            (
                texdojo_runner::run(&state.docker, &spec, on_log).await?,
                out,
            )
        }
    };
    drop(permit);
    let ok = out.join(format!("{JOB}.pdf")).exists() && outcome.exit_code == Some(0);
    if ok {
        match record(state, &doc.id, &p, commit, &out).await {
            Ok(b) => {
                let broken = b.snippets.iter().filter(|s| !s.errors.is_empty()).count()
                    + usize::from(!b.errors.is_empty());
                if broken > 0 {
                    send_log(
                        tx,
                        format!("texdojo: {broken} snippet(s) have errors; the others built\n"),
                    );
                }
            }
            Err(e) => {
                warn!(doc = %doc.id, "recording board: {e:#}");
                send_log(
                    tx,
                    format!("texdojo: reading the board build failed: {e:#}\n"),
                );
            }
        }
    } else if outcome.oom_killed {
        send_log(tx, "texdojo: the board build ran out of memory\n");
    }
    let _ = tx.send(Event::Done {
        exit_code: outcome.exit_code,
        timed_out: outcome.timed_out,
        elapsed_ms: outcome.elapsed.as_millis() as u64,
    });
    crate::events::board_built(state, &doc.id, name, &commit_s, ok);
    if state.cfg.snippets_warm {
        let (state, doc) = (state.clone(), fresh.clone());
        tokio::spawn(async move {
            if let Err(e) = start_spare(&state, &doc, commit, &image, shell_escape, key, p).await {
                warn!(doc = %doc.id, "could not start a warm board build: {e:#}");
            }
        });
    }
    Ok(())
}

fn command(engine: Engine, shell_escape: bool) -> Vec<String> {
    vec![
        "sh".into(),
        "-c".into(),
        snippets::script(engine, JOB, shell_escape),
    ]
}

/// Reads a finished build in `out`, crops its PDF and keeps it with its snippets.
async fn record(
    state: &SharedState,
    doc_id: &str,
    p: &Prepared,
    commit: Oid,
    out: &Path,
) -> Result<SnippetBuild> {
    let read = |n: &str| {
        std::fs::read(out.join(n))
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default()
    };
    let log = read(&format!("{JOB}.log"));
    let bboxes = snippets::parse_bboxes(&read(BBOX));
    let mut built = snippets::assemble(&commit.to_string(), &p.path, &p.board, &log, &bboxes);
    // the Current tile: started with a marker that is not a line number, so it got line 0
    if let Some(c) = built.snippets.iter_mut().find(|s| s.line == 0) {
        c.current = true;
        c.title = "Current".into();
    }
    // errors in the Current tile's file belong to it, not to the board
    built.errors.retain(|e| !e.file.ends_with(CURRENT));
    built.notes = p.notes.clone();
    let pdf = std::fs::read(out.join(format!("{JOB}.pdf")))?;
    let (cropped, built) = tokio::task::spawn_blocking(move || {
        let c = snippets::crop_pdf(&pdf, &mut built);
        (c, built)
    })
    .await?;
    let dest = results_dir(state, doc_id, &p.name);
    std::fs::create_dir_all(&dest)?;
    let c = commit.to_string();
    let tmp = dest.join(format!("{c}.pdf.tmp"));
    std::fs::write(&tmp, cropped?)?;
    std::fs::rename(&tmp, dest.join(format!("{c}.pdf")))?;
    std::fs::write(dest.join(format!("{c}.json")), serde_json::to_vec(&built)?)?;
    // SyncTeX for clicks in the editor (positions on the uncropped pages: see `offset`)
    let _ = std::fs::copy(
        out.join(format!("{JOB}.synctex.gz")),
        dest.join(format!("{c}.synctex.gz")),
    );
    prune(&dest);
    Ok(built)
}

/// Keeps the newest few builds of a board.
fn prune(dest: &Path) {
    let Ok(rd) = std::fs::read_dir(dest) else {
        return;
    };
    let mut builds: Vec<(std::time::SystemTime, String)> = rd
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            let stem = n.strip_suffix(".json")?.to_string();
            Some((e.metadata().ok()?.modified().ok()?, stem))
        })
        .collect();
    builds.sort_by_key(|b| std::cmp::Reverse(b.0));
    for (_, stem) in builds.into_iter().skip(KEEP) {
        let _ = std::fs::remove_file(dest.join(format!("{stem}.json")));
        let _ = std::fs::remove_file(dest.join(format!("{stem}.pdf")));
        let _ = std::fs::remove_file(dest.join(format!("{stem}.synctex.gz")));
    }
}

/// A kept build of a board: at `commit`, or the newest. With the path of its PDF.
pub fn kept(
    state: &SharedState,
    doc_id: &str,
    name: &str,
    commit: Option<&str>,
) -> Option<(SnippetBuild, PathBuf)> {
    let dest = results_dir(state, doc_id, name);
    let stem = match commit {
        Some(c) => c.to_string(),
        None => {
            let rd = std::fs::read_dir(&dest).ok()?;
            rd.filter_map(|e| e.ok())
                .filter_map(|e| {
                    let n = e.file_name().to_string_lossy().into_owned();
                    let stem = n.strip_suffix(".json")?.to_string();
                    Some((e.metadata().ok()?.modified().ok()?, stem))
                })
                .max_by_key(|x| x.0)?
                .1
        }
    };
    let built: SnippetBuild =
        serde_json::from_slice(&std::fs::read(dest.join(format!("{stem}.json"))).ok()?).ok()?;
    Some((built, dest.join(format!("{stem}.pdf"))))
}

// ------------------------------------------------------------------ warm spare

fn spare_key_of(doc_id: &str) -> String {
    lane(doc_id)
}

/// Stops the document's board spare.
pub async fn stop_spare(state: &SharedState, doc_id: &str) {
    snippets::stop_spare(state, &spare_key_of(doc_id)).await;
}

async fn start_spare(
    state: &SharedState,
    doc: &DocRow,
    commit: Oid,
    image: &str,
    shell_escape: bool,
    key: String,
    p: Prepared,
) -> Result<()> {
    stop_spare(state, &doc.id).await;
    let warm = dir(state, &doc.id).join("warm");
    let own = crate::docs::owner_ids(state);
    let (src, out) = (warm.join("src"), warm.join("out"));
    for d in [&dir(state, &doc.id), &warm, &out] {
        if !d.exists() {
            crate::workspace::create_dir(d, own)?;
        }
    }
    {
        let src = src.clone();
        with_repo(state, &doc.id, move |repo| {
            snippets::export_in_place(repo, commit, &src, own)
        })
        .await?;
    }
    write(&out.join(WRAPPER), &wrapper(p.width, Body::Pipe), own)?;
    write(&out.join(PREAMBLE), &p.preamble, own)?;
    let pipe = out.join(PIPE);
    let _ = std::fs::remove_file(&pipe);
    let st = std::process::Command::new("mkfifo")
        .arg("-m")
        .arg("666")
        .arg(&pipe)
        .status()
        .context("running mkfifo")?;
    anyhow::ensure!(st.success(), "mkfifo failed");
    own.apply(&pipe);
    let classes_mount = crate::classes::mount_quiet(state, doc, Some(commit)).await?;
    let mut spec = RunSpec::tex(
        image,
        &state.cfg.run_user,
        state.cfg.limits.clone(),
        vec![
            Mount::ro(state.cfg.host_doc_dir(&doc.id, "boards/warm/src"), WORKDIR),
            Mount::rw(state.cfg.host_doc_dir(&doc.id, "boards/warm/out"), BUILDDIR),
            crate::volumes::mount(state, &doc.id)?,
            classes_mount,
        ],
        command(doc.engine(), shell_escape),
    );
    spec.labels
        .push(("texdojo.spare".into(), spare_key_of(&doc.id)));
    let id = texdojo_runner::start(&state.docker, &spec).await?;
    if let Some(old) = state.snippet_spares.put(
        &spare_key_of(&doc.id),
        Spare {
            container: id.clone(),
            key,
            started: Instant::now(),
        },
    ) {
        texdojo_runner::remove(&state.docker, &old.container).await;
    }
    info!(doc = %doc.id, board = %p.name, "warm board build waiting");
    let state = state.clone();
    let doc_id = doc.id.clone();
    tokio::spawn(async move {
        tokio::time::sleep(snippets::SPARE_IDLE).await;
        if state
            .snippet_spares
            .container(&spare_key_of(&doc_id))
            .as_deref()
            == Some(id.as_str())
        {
            info!(doc = %doc_id, "stopping idle warm board build");
            stop_spare(&state, &doc_id).await;
        }
    });
    Ok(())
}

/// Builds on the document's board spare when it has one with the same preamble. `None`
/// (and the spare stopped) when it does not, so the caller builds cold. The output is
/// left in the spare's `out` folder.
async fn run_warm(
    state: &SharedState,
    doc: &DocRow,
    commit: Oid,
    key: &str,
    p: &Prepared,
    on_log: impl FnMut(bollard::container::LogOutput),
) -> Result<Option<CompileOutcome>> {
    let Some(spare) = state.snippet_spares.take(&spare_key_of(&doc.id)) else {
        return Ok(None);
    };
    if spare.key != key || !texdojo_runner::is_running(&state.docker, &spare.container).await {
        texdojo_runner::remove(&state.docker, &spare.container).await;
        return Ok(None);
    }
    let warm = dir(state, &doc.id).join("warm");
    let own = crate::docs::owner_ids(state);
    {
        let src = warm.join("src");
        with_repo(state, &doc.id, move |repo| {
            snippets::export_in_place(repo, commit, &src, own)
        })
        .await?;
    }
    let out = warm.join("out");
    // not the log: the waiting engine has it open already
    for n in [format!("{JOB}.pdf"), BBOX.to_string()] {
        let _ = std::fs::remove_file(out.join(n));
    }
    write_body_files(&out, p, own)?;
    let line = format!("\\input{{{BUILDDIR}/{BODY}}}\n");
    if !feed(state, &out.join(PIPE), &line, &spare.container).await? {
        texdojo_runner::remove(&state.docker, &spare.container).await;
        return Ok(None);
    }
    let outcome = texdojo_runner::finish(
        &state.docker,
        &spare.container,
        state.cfg.limits.timeout,
        on_log,
    )
    .await?;
    info!(doc = %doc.id, board = %p.name, ms = outcome.elapsed.as_millis() as u64, "warm board build");
    Ok(Some(outcome))
}

/// Writes `line` into the spare's pipe once its engine is reading it.
async fn feed(state: &SharedState, pipe: &Path, line: &str, container: &str) -> Result<bool> {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let (p, l) = (pipe.to_path_buf(), line.to_string());
        let r = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(0o4000) // O_NONBLOCK: fail at once while nobody reads
                .open(&p)?;
            f.write_all(l.as_bytes())
        })
        .await?;
        match r {
            Ok(()) => return Ok(true),
            Err(e) if e.raw_os_error() == Some(6) => {} // ENXIO: no reader yet
            Err(e) => return Err(e.into()),
        }
        if Instant::now() > deadline || !texdojo_runner::is_running(&state.docker, container).await
        {
            return Ok(false);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrapper_borrows_the_preamble() {
        let w = wrapper("\\marginparwidth", Body::File);
        assert!(w.starts_with("\\input{/build/.texdojo-board-preamble.tex}"));
        assert!(w.contains("\\begin{varwidth}{\\ifx\\relax#1\\relax \\marginparwidth\\else#1\\fi}"));
        assert!(w.contains("\\input{/build/.texdojo-board-body.tex}"));
        assert!(w.contains("\\typeout{texdojo-snippet-start:#2}"));
        let w = wrapper("\\linewidth", Body::Pipe);
        assert!(w.contains("\\input{/build/.texdojo-go}"));
    }

    #[test]
    fn body_orders_setup_current_board() {
        let p = Prepared {
            name: "x".into(),
            path: ".snippets/x.tex".into(),
            board: String::new(),
            preamble: String::new(),
            setup: "\\def\\a{1}\n".into(),
            current: Some("y".into()),
            width: "\\linewidth",
            notes: vec![],
        };
        assert_eq!(
            body(&p),
            "\\input{/build/.texdojo-board-setup.tex}\n\
             \\texdojoCurrent\\input{/build/.texdojo-board-current.tex}\\texdojoClose\n\
             \\input{.snippets/x.tex}\n"
        );
    }
}
