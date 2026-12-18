//! Snippet documents: a file of `\snippet{title}` blocks, each built as its own small,
//! cropped page in the document's real class.
//!
//! The user's files hold only the snippets (and optionally `preamble.tex`); the server
//! writes a wrapper at build time that loads the class, then sets each snippet in a
//! `preview` box (one page each) inside `varwidth`, so short snippets get a narrow page.
//! Displays still take the full width, so after the run Ghostscript measures each page's
//! ink and the build keeps those boxes in `pdfs/<commit>.snippets.json`. The PDF itself
//! stays uncropped, so SyncTeX works unchanged; the editor clips each page to its box, and
//! exports crop for real.
//!
//! One run of the engine, no latexmk: snippets have no cross-references. Loading a class
//! like lennylab is most of a run (about 4 of 5.5 s), so the server can keep a *warm
//! spare*: a container whose engine has already loaded the preamble and waits on a named
//! pipe for the body. A build then only sets the snippets (about 1 s).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use git2::Oid;
use sha2::{Digest, Sha256};
use texdojo_api::{Engine, Snippet, SnippetBuild, SnippetError};
use texdojo_runner::{CompileOutcome, Mount, RunSpec, BUILDDIR, WORKDIR};
use tracing::{info, warn};

use crate::docs::with_repo;
use crate::gitrepo;
use crate::manifest::Manifest;
use crate::SharedState;

/// The snippets file of a new snippet document.
pub const DEFAULT_FILE: &str = "snippets.tex";
/// The wrapper, in the build folder.
pub(crate) const WRAPPER: &str = ".texdojo-snippets.tex";
/// The named pipe a warm spare reads its body from, in its build folder.
pub(crate) const PIPE: &str = ".texdojo-go";
/// Ghostscript's bounding boxes, one per page.
pub(crate) const BBOX: &str = ".texdojo-bbox.txt";
/// Room around the ink when cropping, in points.
pub const CROP_MARGIN: f64 = 4.0;
/// A warm spare nobody used for this long is stopped.
pub(crate) const SPARE_IDLE: Duration = Duration::from_secs(10 * 60);
/// Log markers the wrapper writes.
pub(crate) const START: &str = "texdojo-snippet-start:";
pub(crate) const END: &str = "texdojo-snippet-end";

pub const TEMPLATE_SNIPPETS: &str = r"% Snippets: each \snippet{title} line starts one; it ends at the next.
% Each is built as its own small page. Lines before the first \snippet are
% shared setup (\newcommand, \tikzset, ...); packages go in preamble.tex.

\snippet{Euler's identity}
\[ e^{i\pi} + 1 = 0 \]

\snippet{Quadratic formula}
\[ x = \frac{-b \pm \sqrt{b^2 - 4ac}}{2a} \]
";

pub const TEMPLATE_PREAMBLE: &str = r"% Packages and settings for every snippet, loaded after the class.
% Example: \usepackage{circuitikz}
";

pub fn template_manifest(class: &str) -> String {
    format!(
        "# This is a snippet document: every \\snippet in snippets.tex is its own small page.\n\
         [snippets]\n\
         class = \"{class}\"\n\
         # options = \"11pt\"\n"
    )
}

// ------------------------------------------------------------------ wrapper

/// Where the wrapper takes the body from.
enum Body<'a> {
    /// `\input` the snippets file.
    File(&'a str),
    /// Read `\input{...}` from the named pipe: a warm spare.
    Pipe,
}

fn wrapper(class: &str, options: &str, body: Body) -> String {
    let body = match body {
        Body::File(f) => format!("\\input{{{f}}}"),
        Body::Pipe => format!("\\input{{{BUILDDIR}/{PIPE}}}"),
    };
    let opts = if options.is_empty() {
        String::new()
    } else {
        format!("[{options}]")
    };
    // `\snippet[width]{title}` closes the one before and opens a preview box. Floats and
    // side notes cannot live in a box, so inside a snippet figure/table become plain
    // groups, captions sit under their figure (a class may put them in the margin) and
    // \marginpar is dropped with a note in the log.
    format!(
        r"\IfFileExists{{{class}.cls}}{{\documentclass{opts}{{{class}}}}}{{\documentclass{opts}{{article}}\typeout{{texdojo: class {class} is not installed; using article}}}}
\IfFileExists{{preamble.tex}}{{\input{{preamble.tex}}}}{{}}
\RequirePackage{{varwidth}}
\RequirePackage[active,tightpage]{{preview}}
\setlength\PreviewBorder{{4pt}}
\makeatletter
\newif\ifTD@in
\def\TD@float#1{{\def\@captype{{#1}}\par\centering}}
\def\TD@marginpar{{\@ifnextchar[\TD@marginpar@\TD@marginpar@@}}
\def\TD@marginpar@[#1]#2{{\TD@marginpar@@{{#2}}}}
\def\TD@marginpar@@#1{{\typeout{{texdojo: side notes are left out of snippets}}}}
\def\TD@caption{{\@dblarg\TD@caption@}}
\def\TD@caption@[#1]#2{{\par\vskip4pt{{\small #2\par}}}}
\def\TD@close{{\end{{varwidth}}\end{{preview}}\typeout{{{END}}}\global\TD@infalse}}
\newcommand\snippet[2][]{{%
  \ifTD@in\TD@close\fi
  \typeout{{{START}\the\inputlineno}}%
  \global\TD@intrue
  \begin{{preview}}%
  \renewenvironment{{figure}}[1][]{{\TD@float{{figure}}}}{{\par}}%
  \renewenvironment{{figure*}}[1][]{{\TD@float{{figure}}}}{{\par}}%
  \renewenvironment{{table}}[1][]{{\TD@float{{table}}}}{{\par}}%
  \renewenvironment{{table*}}[1][]{{\TD@float{{table}}}}{{\par}}%
  \let\marginpar\TD@marginpar
  \let\caption\TD@caption
  \begin{{varwidth}}{{\ifx\relax#1\relax\ifdefined\fulltextwidth\fulltextwidth\else\linewidth\fi\else#1\fi}}%
  \ignorespaces}}
\makeatother
\begin{{document}}
{body}
\makeatletter\ifTD@in\TD@close\fi\makeatother
\end{{document}}
"
    )
}

/// The shell script a snippet build runs in its container: one engine run, then
/// Ghostscript's bounding boxes. It succeeds whenever a PDF came out, so one broken
/// snippet does not fail the build; its errors are reported per snippet instead.
pub(crate) fn script(engine: Engine, job: &str, shell_escape: bool) -> String {
    let program = match engine {
        Engine::Lualatex => "lualatex",
        Engine::Pdflatex => "pdflatex",
        Engine::Xelatex => "xelatex",
    };
    let se = if shell_escape { " -shell-escape" } else { "" };
    format!(
        "rm -f {b}/{job}.pdf {b}/{BBOX}\n\
         {program} -interaction=nonstopmode -file-line-error -synctex=1{se} \
         -output-directory={b} -jobname={job} {b}/{WRAPPER} </dev/null\n\
         rc=$?\n\
         if [ -s {b}/{job}.pdf ]; then\n\
           gs -q -dSAFER -dNOPAUSE -dBATCH -sDEVICE=bbox {b}/{job}.pdf 2>{b}/{BBOX} >/dev/null || true\n\
           exit 0\n\
         fi\n\
         exit $rc\n",
        b = BUILDDIR
    )
}

/// Class and options for a manifest's snippets.
pub(crate) fn class_of(state: &SharedState, m: &Manifest) -> (String, String) {
    let s = m.snippets.clone().unwrap_or_default();
    (
        s.class.unwrap_or_else(|| state.cfg.snippets_class.clone()),
        s.options,
    )
}

/// Writes the wrapper for a cold build (body read straight from the file) into `build_dir`
/// and returns the container command.
pub fn prepare_cold(
    state: &SharedState,
    build_dir: &Path,
    manifest: &Manifest,
    engine: Engine,
    main: &str,
    shell_escape: bool,
) -> Result<Vec<String>> {
    let (class, options) = class_of(state, manifest);
    let w = build_dir.join(WRAPPER);
    std::fs::write(&w, wrapper(&class, &options, Body::File(main)))?;
    crate::docs::owner_ids(state).apply(&w);
    Ok(command(engine, main, shell_escape))
}

fn command(engine: Engine, main: &str, shell_escape: bool) -> Vec<String> {
    vec![
        "sh".into(),
        "-c".into(),
        script(engine, texdojo_api::main_stem(main), shell_escape),
    ]
}

// ------------------------------------------------------------------ results

/// `\snippet` lines in the source: (line, title), lines from 1.
pub fn parse_source(text: &str) -> Vec<(u32, String)> {
    let mut out = Vec::new();
    for (i, raw) in text.lines().enumerate() {
        let l = raw.trim_start();
        let Some(rest) = l.strip_prefix("\\snippet") else {
            continue;
        };
        // `\snippets...` is another command
        if rest.starts_with(|c: char| c.is_ascii_alphabetic()) {
            continue;
        }
        let mut rest = rest.trim_start();
        if rest.starts_with('[') {
            match rest.find(']') {
                Some(e) => rest = rest[e + 1..].trim_start(),
                None => continue,
            }
        }
        let title = match rest.strip_prefix('{') {
            Some(r) => {
                let mut depth = 1;
                let mut end = r.len();
                for (j, c) in r.char_indices() {
                    match c {
                        '{' => depth += 1,
                        '}' => {
                            depth -= 1;
                            if depth == 0 {
                                end = j;
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                r[..end].trim().to_string()
            }
            None => String::new(),
        };
        out.push((i as u32 + 1, title));
    }
    out
}

/// Each page's ink box from Ghostscript's `bbox` output, with the crop margin.
pub fn parse_bboxes(text: &str) -> Vec<Option<[f64; 4]>> {
    text.lines()
        .filter_map(|l| l.strip_prefix("%%HiResBoundingBox:"))
        .map(|rest| {
            let v: Vec<f64> = rest
                .split_whitespace()
                .filter_map(|x| x.parse().ok())
                .collect();
            if v.len() != 4 || v[2] - v[0] <= 0.0 || v[3] - v[1] <= 0.0 {
                return None;
            }
            Some([
                v[0] - CROP_MARGIN,
                v[1] - CROP_MARGIN,
                v[2] + CROP_MARGIN,
                v[3] + CROP_MARGIN,
            ])
        })
        .collect()
}

/// `file:line: message` of a `-file-line-error` log line.
fn error_line(l: &str) -> Option<SnippetError> {
    let (file, rest) = l.split_once(':')?;
    if file.is_empty() || !file.contains('.') || file.contains(' ') {
        return None;
    }
    let (line, msg) = rest.split_once(':')?;
    let line: u32 = line.parse().ok()?;
    let file = file
        .trim_start_matches("./")
        .trim_start_matches(&format!("{WORKDIR}/"))
        .to_string();
    Some(SnippetError {
        file,
        line,
        message: msg.trim().to_string(),
    })
}

/// Puts a build's pieces together: the snippets in the source, the order the log saw them
/// in (which gives their pages) and the errors raised while each was being set.
pub fn assemble(
    commit: &str,
    main: &str,
    source: &str,
    log: &str,
    bboxes: &[Option<[f64; 4]>],
) -> SnippetBuild {
    let found = parse_source(source);
    let total = source.lines().count().max(1) as u32;
    let mut snippets: Vec<Snippet> = found
        .iter()
        .enumerate()
        .map(|(i, (line, title))| Snippet {
            line: *line,
            end_line: found.get(i + 1).map(|n| n.0 - 1).unwrap_or(total),
            title: title.clone(),
            ..Default::default()
        })
        .collect();
    let mut errors = Vec::new();
    let mut current: Option<usize> = None;
    let mut page = 0u32;
    let main_name = main.trim_start_matches("./");
    for l in log.lines() {
        if let Some(n) = l.strip_prefix(START) {
            let line: u32 = n.trim().parse().unwrap_or(0);
            current = Some(match snippets.iter().position(|s| s.line == line) {
                Some(i) => i,
                None => {
                    // made by a macro or another file: still show it
                    snippets.push(Snippet {
                        line,
                        end_line: line,
                        ..Default::default()
                    });
                    snippets.len() - 1
                }
            });
        } else if l.starts_with(END) {
            page += 1;
            if let Some(i) = current.take() {
                snippets[i].page = Some(page);
                snippets[i].bbox = bboxes.get(page as usize - 1).copied().flatten();
            }
        } else if let Some(mut e) = error_line(l) {
            if e.file.ends_with(WRAPPER) {
                e.file = "(snippet wrapper)".into();
            }
            // An error in the snippets file belongs to the snippet holding that line.
            let target = if e.file == main_name {
                snippets
                    .iter()
                    .position(|s| s.line <= e.line && e.line <= s.end_line)
            } else {
                current
            };
            match target {
                Some(i) => snippets[i].errors.push(e),
                None => errors.push(e),
            }
        }
    }
    snippets.sort_by_key(|s| s.line);
    SnippetBuild {
        commit: commit.to_string(),
        snippets,
        errors,
        notes: vec![],
    }
}

pub fn result_path(state: &SharedState, doc_id: &str, commit: &str) -> PathBuf {
    state
        .cfg
        .doc_dir(doc_id)
        .join("pdfs")
        .join(format!("{commit}.snippets.json"))
}

/// Reads a finished build's output in `build_dir` and keeps its snippet boxes next to its PDF.
pub async fn record(
    state: &SharedState,
    doc_id: &str,
    commit: Oid,
    main: &str,
    build_dir: &Path,
) -> Result<SnippetBuild> {
    let stem = texdojo_api::main_stem(main).to_string();
    let read = |name: &str| -> String {
        crate::workspace::read_file(build_dir, name)
            .ok()
            .flatten()
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default()
    };
    let log = read(&format!("{stem}.log"));
    let bboxes = parse_bboxes(&read(BBOX));
    let m = main.to_string();
    let source = with_repo(state, doc_id, move |repo| {
        gitrepo::read_file(repo, commit, &m)
    })
    .await?
    .map(|b| String::from_utf8_lossy(&b).into_owned())
    .unwrap_or_default();
    let mut built = assemble(&commit.to_string(), main, &source, &log, &bboxes);
    // Crop the kept PDF, so the preview, print and export all show snippet-sized pages.
    let pdf_path = state
        .cfg
        .doc_dir(doc_id)
        .join("pdfs")
        .join(format!("{commit}.pdf"));
    let pdf = std::fs::read(&pdf_path)?;
    let (cropped, built) = tokio::task::spawn_blocking(move || {
        let c = crop_pdf(&pdf, &mut built);
        (c, built)
    })
    .await?;
    match cropped {
        Ok(c) => {
            let tmp = pdf_path.with_extension("pdf.tmp");
            std::fs::write(&tmp, &c)?;
            std::fs::rename(&tmp, &pdf_path)?;
            // the build folder's copy too: the editor reads the latest build from there
            let _ = std::fs::write(build_dir.join(format!("{stem}.pdf")), &c);
        }
        Err(e) => warn!(doc = doc_id, "cropping snippets: {e:#}"),
    }
    let path = result_path(state, doc_id, &commit.to_string());
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p)?;
    }
    let json = serde_json::to_vec(&built)?;
    std::fs::write(&path, &json)?;
    let out = build_dir.join(format!("{stem}.snippets.json"));
    std::fs::write(&out, &json)?;
    crate::docs::owner_ids(state).apply(&out);
    Ok(built)
}

// ------------------------------------------------------------------ cropping and export

pub(crate) fn page_box(doc: &lopdf::Document, id: lopdf::ObjectId) -> Option<[f64; 4]> {
    // MediaBox may be inherited from the page tree
    let mut cur = doc.get_dictionary(id).ok()?;
    loop {
        if let Ok(a) = cur.get(b"MediaBox").and_then(|o| o.as_array()) {
            let v: Vec<f64> = a
                .iter()
                .filter_map(|o| match o {
                    lopdf::Object::Integer(i) => Some(*i as f64),
                    lopdf::Object::Real(r) => Some(*r),
                    _ => None,
                })
                .collect();
            return (v.len() == 4).then(|| [v[0], v[1], v[2], v[3]]);
        }
        let parent = cur.get(b"Parent").and_then(|o| o.as_reference()).ok()?;
        cur = doc.get_dictionary(parent).ok()?;
    }
}

/// Crops each snippet's page of `pdf` to its box and sets each snippet's `offset`.
pub fn crop_pdf(pdf: &[u8], built: &mut SnippetBuild) -> Result<Vec<u8>> {
    use lopdf::{Document, Object};
    let mut doc = Document::load_mem(pdf).context("reading the PDF")?;
    for (n, id) in doc.get_pages() {
        let Some(s) = built.snippets.iter_mut().find(|s| s.page == Some(n)) else {
            continue;
        };
        let (Some(b), Some(media)) = (s.bbox, page_box(&doc, id)) else {
            continue;
        };
        // never grow past the page
        let b = [
            b[0].max(media[0]),
            b[1].max(media[1]),
            b[2].min(media[2]),
            b[3].min(media[3]),
        ];
        let rect: Vec<Object> = b.iter().map(|v| Object::Real(*v as _)).collect();
        let dict = doc
            .get_object_mut(id)
            .and_then(Object::as_dict_mut)
            .context("PDF page")?;
        dict.set("MediaBox", Object::Array(rect.clone()));
        dict.set("CropBox", Object::Array(rect));
        s.bbox = Some(b);
        s.offset = Some([b[0] - media[0], media[3] - b[3]]);
    }
    let mut out = Vec::new();
    doc.save_to(&mut out).context("writing the PDF")?;
    Ok(out)
}

/// One page of a PDF.
pub fn page_pdf(pdf: &[u8], page: u32) -> Result<Vec<u8>> {
    let mut doc = lopdf::Document::load_mem(pdf).context("reading the PDF")?;
    let pages = doc.get_pages();
    if !pages.contains_key(&page) {
        anyhow::bail!("the PDF has no page {page}");
    }
    let drop: Vec<u32> = pages.keys().copied().filter(|n| *n != page).collect();
    doc.delete_pages(&drop);
    doc.prune_objects();
    let mut out = Vec::new();
    doc.save_to(&mut out).context("writing the PDF")?;
    Ok(out)
}

// ------------------------------------------------------------------ warm spares

/// A container whose engine has loaded a snippet document's preamble and waits on its pipe.
pub struct Spare {
    pub(crate) container: String,
    /// What the preamble was loaded from (see [`preamble_key`]).
    pub(crate) key: String,
    pub(crate) started: Instant,
}

#[derive(Default)]
pub struct Spares {
    by_doc: Mutex<HashMap<String, Spare>>,
}

impl Spares {
    pub(crate) fn take(&self, doc: &str) -> Option<Spare> {
        self.by_doc.lock().unwrap().remove(doc)
    }
    pub(crate) fn put(&self, doc: &str, s: Spare) -> Option<Spare> {
        self.by_doc.lock().unwrap().insert(doc.to_string(), s)
    }
    pub(crate) fn container(&self, doc: &str) -> Option<String> {
        self.by_doc
            .lock()
            .unwrap()
            .get(doc)
            .map(|s| s.container.clone())
    }
}

fn warm_dir(state: &SharedState, doc_id: &str) -> PathBuf {
    state.cfg.doc_dir(doc_id).join("warm")
}

/// Everything a spare's preamble depends on: every file but the snippets file, the
/// image, the class and whether shell escape is on. A spare only serves a build whose
/// key matches the one it was started with.
async fn preamble_key(
    state: &SharedState,
    doc_id: &str,
    commit: Oid,
    main: &str,
    image: &str,
    shell_escape: bool,
) -> Result<String> {
    let main = main.to_string();
    let mut h = Sha256::new();
    h.update(image.as_bytes());
    h.update([shell_escape as u8]);
    h.update(state.cfg.snippets_class.as_bytes());
    // Classes that follow a branch change without a change to the document's files.
    if let Ok(Some(d)) = crate::db::get_document(&state.db, doc_id).await {
        if let Ok(p) = crate::classes::plan_for(state, &d, commit).await {
            h.update(p.key().as_bytes());
        }
    }
    let h = with_repo(state, doc_id, move |repo| {
        gitrepo::for_each_file(repo, commit, |p, d, _| {
            if p != main {
                h.update(p.as_bytes());
                h.update([0]);
                h.update(Sha256::digest(d));
            }
            Ok(())
        })?;
        Ok(h)
    })
    .await?;
    Ok(hex::encode(h.finalize()))
}

/// Writes the files at `commit` into `dir`, keeping `dir` itself (a running container
/// has it mounted) and replacing everything in it.
pub(crate) fn export_in_place(
    repo: &git2::Repository,
    commit: Oid,
    dir: &Path,
    owner: crate::workspace::Owner,
) -> Result<()> {
    if !dir.exists() {
        crate::workspace::create_dir(dir, owner)?;
    }
    for e in std::fs::read_dir(dir)? {
        let p = e?.path();
        if p.is_dir() && !p.is_symlink() {
            std::fs::remove_dir_all(&p)?;
        } else {
            std::fs::remove_file(&p)?;
        }
    }
    let tmp = dir.with_extension("next");
    gitrepo::export(repo, commit, &tmp, owner)?;
    for e in std::fs::read_dir(&tmp)? {
        let e = e?;
        std::fs::rename(e.path(), dir.join(e.file_name()))?;
    }
    let _ = std::fs::remove_dir_all(&tmp);
    Ok(())
}

/// Stops a document's spare, if it has one.
pub async fn stop_spare(state: &SharedState, doc_id: &str) {
    if let Some(s) = state.snippet_spares.take(doc_id) {
        texdojo_runner::remove(&state.docker, &s.container).await;
    }
}

/// Starts a spare for the document's head, replacing any other. Runs in the background
/// after a snippet build; failures only mean the next build is a cold one.
pub fn spawn_spare(state: SharedState, doc: crate::db::DocRow) {
    if !state.cfg.snippets_warm {
        return;
    }
    tokio::spawn(async move {
        if let Err(e) = start_spare(&state, &doc).await {
            warn!(doc = %doc.id, "could not start a warm snippet build: {e:#}");
        }
    });
}

async fn start_spare(state: &SharedState, doc: &crate::db::DocRow) -> Result<()> {
    let fresh = crate::db::get_document(&state.db, &doc.id)
        .await?
        .context("document gone")?;
    if !fresh.is_snippets() {
        stop_spare(state, &doc.id).await;
        return Ok(());
    }
    let (commit, manifest) = crate::builds::resolve_with_manifest(state, &fresh, None)
        .await
        .map_err(|e| anyhow::anyhow!("{}", e.message()))?;
    let image = crate::layers::image_for(state, &manifest, |_| {}).await?;
    let shell_escape = manifest.shell_escape && fresh.shell_escape_approved;
    let key = preamble_key(state, &doc.id, commit, &fresh.main, &image, shell_escape).await?;

    stop_spare(state, &doc.id).await;
    let dir = warm_dir(state, &doc.id);
    let own = crate::docs::owner_ids(state);
    let (src, out) = (dir.join("src"), dir.join("out"));
    for d in [&dir, &out] {
        if !d.exists() {
            crate::workspace::create_dir(d, own)?;
        }
    }
    {
        let src = src.clone();
        with_repo(state, &doc.id, move |repo| {
            export_in_place(repo, commit, &src, own)
        })
        .await?;
    }
    let (class, options) = class_of(state, &manifest);
    let w = out.join(WRAPPER);
    std::fs::write(&w, wrapper(&class, &options, Body::Pipe))?;
    own.apply(&w);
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

    let classes_mount = crate::classes::mount_quiet(state, &fresh, Some(commit)).await?;
    let mut spec = RunSpec::tex(
        &image,
        &state.cfg.run_user,
        state.cfg.limits.clone(),
        vec![
            Mount::ro(state.cfg.host_doc_dir(&doc.id, "warm/src"), WORKDIR),
            Mount::rw(state.cfg.host_doc_dir(&doc.id, "warm/out"), BUILDDIR),
            crate::volumes::mount(state, &doc.id)?,
            classes_mount,
        ],
        command(fresh.engine(), &fresh.main, shell_escape),
    );
    spec.labels.push(("texdojo.spare".into(), doc.id.clone()));
    let id = texdojo_runner::start(&state.docker, &spec).await?;
    let started = Instant::now();
    if let Some(old) = state.snippet_spares.put(
        &doc.id,
        Spare {
            container: id.clone(),
            key,
            started,
        },
    ) {
        texdojo_runner::remove(&state.docker, &old.container).await;
    }
    info!(doc = %doc.id, "warm snippet build waiting");
    // Stop it when nobody uses it.
    let state = state.clone();
    let doc_id = doc.id.clone();
    tokio::spawn(async move {
        tokio::time::sleep(SPARE_IDLE).await;
        if state.snippet_spares.container(&doc_id).as_deref() == Some(id.as_str()) {
            info!(doc = %doc_id, "stopping idle warm snippet build");
            stop_spare(&state, &doc_id).await;
        }
    });
    Ok(())
}

/// Runs a build of `commit` on the document's spare, if it has one that fits. Returns
/// `None` (and stops the spare) when it does not, so the caller builds cold. On success,
/// the output files are in the document's build folder, as after a cold build.
pub async fn run_warm(
    state: &SharedState,
    doc: &crate::db::DocRow,
    commit: Oid,
    image: &str,
    shell_escape: bool,
    on_log: impl FnMut(bollard::container::LogOutput),
) -> Result<Option<CompileOutcome>> {
    let Some(spare) = state.snippet_spares.take(&doc.id) else {
        return Ok(None);
    };
    let key = preamble_key(state, &doc.id, commit, &doc.main, image, shell_escape).await?;
    if key != spare.key || !texdojo_runner::is_running(&state.docker, &spare.container).await {
        texdojo_runner::remove(&state.docker, &spare.container).await;
        return Ok(None);
    }
    let dir = warm_dir(state, &doc.id);
    let own = crate::docs::owner_ids(state);
    {
        let src = dir.join("src");
        with_repo(state, &doc.id, move |repo| {
            export_in_place(repo, commit, &src, own)
        })
        .await?;
    }
    // Hand the engine its body. The pipe opens only once the engine reads it, which a
    // just-started spare may not have reached yet.
    let pipe = dir.join("out").join(PIPE);
    let main = doc.main.clone();
    let docker = state.docker.clone();
    let container = spare.container.clone();
    let fed = async {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let p = pipe.clone();
            let m = main.clone();
            let r = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
                use std::io::Write;
                use std::os::unix::fs::OpenOptionsExt;
                let mut f = std::fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(0o4000) // O_NONBLOCK: fail at once while nobody reads
                    .open(&p)?;
                f.write_all(format!("\\input{{{m}}}\n").as_bytes())
            })
            .await?;
            match r {
                Ok(()) => return Ok::<bool, anyhow::Error>(true),
                Err(e) if e.raw_os_error() == Some(6) => {} // ENXIO: no reader yet
                Err(e) => return Err(e.into()),
            }
            if Instant::now() > deadline || !texdojo_runner::is_running(&docker, &container).await {
                return Ok(false);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    .await;
    match fed {
        Ok(true) => {}
        other => {
            if let Err(e) = other {
                warn!(doc = %doc.id, "feeding the warm snippet build: {e:#}");
            }
            texdojo_runner::remove(&state.docker, &spare.container).await;
            return Ok(None);
        }
    }
    let waited = spare.started.elapsed();
    let outcome = texdojo_runner::finish(
        &state.docker,
        &spare.container,
        state.cfg.limits.timeout,
        on_log,
    )
    .await?;
    // Move its output where a cold build leaves it.
    let stem = texdojo_api::main_stem(&doc.main).to_string();
    let build = state.cfg.doc_dir(&doc.id).join("build");
    let out = dir.join("out");
    for name in [
        format!("{stem}.pdf"),
        format!("{stem}.log"),
        format!("{stem}.synctex.gz"),
        format!("{stem}.aux"),
        BBOX.to_string(),
    ] {
        let from = out.join(&name);
        let to = build.join(&name);
        let _ = std::fs::remove_file(&to);
        if from.exists() {
            std::fs::copy(&from, &to)?;
            own.apply(&to);
        }
    }
    info!(doc = %doc.id, ms = outcome.elapsed.as_millis() as u64, waited_s = waited.as_secs(), "warm snippet build");
    Ok(Some(outcome))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SRC: &str = "% setup\n\\newcommand\\x{1}\n\n\\snippet{Euler}\n\\[ e^{i\\pi} \\]\n\n\\snippet[3in]{A {nested} title}\nfoo\n\\snippets{not one}\n  \\snippet{}\nbar\n";

    #[test]
    fn parses_snippet_lines() {
        assert_eq!(
            parse_source(SRC),
            vec![
                (4, "Euler".to_string()),
                (7, "A {nested} title".to_string()),
                (10, String::new())
            ]
        );
    }

    #[test]
    fn parses_bboxes() {
        let t = "%%BoundingBox: 6 5 56 16\n%%HiResBoundingBox: 6.336000 5.976000 55.457998 15.282000\n%%BoundingBox: 0 0 0 0\n%%HiResBoundingBox: 0.000000 0.000000 0.000000 0.000000\n";
        let b = parse_bboxes(t);
        assert_eq!(b.len(), 2);
        let first = b[0].unwrap();
        assert!((first[0] - (6.336 - CROP_MARGIN)).abs() < 1e-6);
        assert!(b[1].is_none());
    }

    #[test]
    fn assembles_pages_and_errors() {
        let log = "This is LuaHBTeX\n\
            ./preamble.tex:2: Undefined control sequence.\n\
            texdojo-snippet-start:4\n\
            texdojo-snippet-end\n\
            texdojo-snippet-start:7\n\
            ./snippets.tex:8: Undefined control sequence.\n\
            ./plots/styles.tex:3: Missing $ inserted.\n\
            texdojo-snippet-end\n\
            texdojo-snippet-start:10\n";
        let bb = vec![Some([1.0, 2.0, 3.0, 4.0]), None];
        let b = assemble("abc", "snippets.tex", SRC, log, &bb);
        assert_eq!(b.snippets.len(), 3);
        assert_eq!(b.snippets[0].page, Some(1));
        assert_eq!(b.snippets[0].bbox, Some([1.0, 2.0, 3.0, 4.0]));
        assert_eq!(b.snippets[0].end_line, 6);
        assert_eq!(b.snippets[1].page, Some(2));
        assert_eq!(b.snippets[1].errors.len(), 2);
        assert_eq!(b.snippets[1].errors[0].line, 8);
        assert_eq!(b.snippets[1].errors[1].file, "plots/styles.tex");
        assert_eq!(b.snippets[2].page, None);
        assert_eq!(b.snippets[2].end_line, 11);
        assert_eq!(b.errors.len(), 1);
        assert_eq!(b.errors[0].file, "preamble.tex");
    }

    fn two_page_pdf() -> Vec<u8> {
        use lopdf::{dictionary, Document, Object};
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let mut kids = Vec::new();
        for _ in 0..2 {
            let id = doc.add_object(dictionary! {
                "Type" => "Page",
                "Parent" => pages_id,
            });
            kids.push(Object::Reference(id));
        }
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => kids,
                "Count" => 2,
                "MediaBox" => vec![0.into(), 0.into(), 600.into(), 800.into()],
            }),
        );
        let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", catalog);
        let mut out = Vec::new();
        doc.save_to(&mut out).unwrap();
        out
    }

    #[test]
    fn crops_pages_and_sets_offsets() {
        let mut b = SnippetBuild {
            snippets: vec![
                Snippet {
                    page: Some(1),
                    bbox: Some([10.0, 700.0, 110.0, 790.0]),
                    ..Default::default()
                },
                Snippet {
                    page: Some(2),
                    bbox: Some([-5.0, 0.0, 50.0, 20.0]),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let out = crop_pdf(&two_page_pdf(), &mut b).unwrap();
        assert_eq!(b.snippets[0].offset, Some([10.0, 10.0]));
        assert_eq!(b.snippets[1].bbox, Some([0.0, 0.0, 50.0, 20.0]));
        assert_eq!(b.snippets[1].offset, Some([0.0, 780.0]));
        let doc = lopdf::Document::load_mem(&out).unwrap();
        let p1 = doc.get_pages()[&1];
        assert_eq!(page_box(&doc, p1), Some([10.0, 700.0, 110.0, 790.0]));
        let one = page_pdf(&out, 2).unwrap();
        assert_eq!(
            lopdf::Document::load_mem(&one).unwrap().get_pages().len(),
            1
        );
    }

    #[test]
    fn wrapper_reads_body() {
        let w = wrapper("lennylab", "11pt", Body::File("snippets.tex"));
        assert!(w.contains("\\documentclass[11pt]{lennylab}"));
        assert!(w.contains("\\input{snippets.tex}"));
        let w = wrapper("article", "", Body::Pipe);
        assert!(w.contains("\\documentclass{article}"));
        assert!(w.contains("/build/.texdojo-go"));
    }
}
