//! The MCP tools.

use std::io::Read;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::Extension;
use base64::Engine as _;
use bollard::container::LogOutput;
use futures_util::StreamExt;
use git2::Oid;
use serde_json::{json, Value};
use texdojo_api::CreateDocument;

use crate::api::{ApiResult, AppError};
use crate::auth::{self, Caller};
use crate::db::{self, DocRow, SessionRow};
use crate::docs::{self, with_repo};
use crate::gitrepo;
use crate::sessions::{self, Live, TurnMerge};
use crate::spell;
use crate::SharedState;

/// What a tool returns: MCP content blocks.
pub struct ToolResult {
    pub content: Vec<Value>,
    pub is_error: bool,
}

impl ToolResult {
    fn text(t: impl Into<String>) -> Self {
        ToolResult {
            content: vec![json!({"type": "text", "text": t.into()})],
            is_error: false,
        }
    }
    fn error(t: impl Into<String>) -> Self {
        ToolResult {
            content: vec![json!({"type": "text", "text": t.into()})],
            is_error: true,
        }
    }
    pub fn to_json(&self) -> Value {
        json!({"content": self.content, "isError": self.is_error})
    }
}

/// Most text a tool returns before cutting the middle out.
const MAX_TEXT: usize = 60_000;
/// Largest file read_file returns.
const MAX_READ: usize = 20 * 1024 * 1024;
/// Largest file write_file takes.
const MAX_WRITE: usize = 10 * 1024 * 1024;
const SHELL_DEFAULT_SECS: u64 = 120;
const SHELL_MAX_SECS: u64 = 600;

fn doc_prop() -> Value {
    json!({"type": "string", "description": "The document's slug (or id), from list_documents."})
}

fn msg_prop() -> Value {
    json!({"type": "string", "description": "Optional commit message for the change."})
}

pub fn definitions() -> Vec<Value> {
    let ro = json!({"readOnlyHint": true, "destructiveHint": false, "openWorldHint": false});
    let write = json!({"readOnlyHint": false, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false});
    let shell = json!({"readOnlyHint": false, "destructiveHint": true, "openWorldHint": false});
    vec![
        json!({
            "name": "list_documents",
            "title": "List documents",
            "description": "Lists the TeX dojo documents this connection may open: slug, title, tags, last change and last build.",
            "inputSchema": {"type": "object", "properties": {
                "query": {"type": "string", "description": "Only documents whose title or slug contains this."}
            }},
            "annotations": ro,
        }),
        json!({
            "name": "create_document",
            "title": "Create a document",
            "description": "Creates a new document (a git repository and environment) with a friendly name (title) and returns its short path name (slug).",
            "inputSchema": {"type": "object", "properties": {
                "title": {"type": "string", "description": "The friendly name shown in the owner's document list and used as the exported PDF's file name, e.g. \"Lab 8: RC circuits\"."},
                "slug": {"type": "string", "description": "Optional short path name: 1-40 characters of a-z, 0-9 and -, used to name the document in these tools and as its SSH user name. Leave it out to let the server pick a short one."},
                "template": {"type": "string", "description": "article (default: a minimal main.tex), snippets (a snippet document: a snippets.tex of \\snippet{title} blocks, each built as its own small cropped page; no preamble to write), empty, or the slug of a document to copy."}
            }, "required": ["title"]},
            "annotations": {"readOnlyHint": false, "destructiveHint": false, "openWorldHint": false},
        }),
        json!({
            "name": "list_files",
            "title": "List files",
            "description": "Lists files in the document's working copy (/work) with their sizes, including build output that is not committed.",
            "inputSchema": {"type": "object", "properties": {
                "document": doc_prop(),
                "path": {"type": "string", "description": "Optional folder inside /work."}
            }, "required": ["document"]},
            "annotations": ro,
        }),
        json!({
            "name": "read_file",
            "title": "Read a file",
            "description": "Reads a file from the document's working copy. Text comes back with line numbers (cat -n style; the numbers are not part of the file). Images come back as images.",
            "inputSchema": {"type": "object", "properties": {
                "document": doc_prop(),
                "path": {"type": "string", "description": "Path relative to /work, e.g. main.tex or figures/plot.png."},
                "offset": {"type": "integer", "description": "First line to return, from 1."},
                "limit": {"type": "integer", "description": "Most lines to return (default 2000)."}
            }, "required": ["document", "path"]},
            "annotations": ro,
        }),
        json!({
            "name": "write_file",
            "title": "Write a file",
            "description": "Creates or replaces a text file in the document, then commits and merges it into main.",
            "inputSchema": {"type": "object", "properties": {
                "document": doc_prop(),
                "path": {"type": "string", "description": "Path relative to /work. Folders are created."},
                "content": {"type": "string"},
                "message": msg_prop()
            }, "required": ["document", "path", "content"]},
            "annotations": write,
        }),
        json!({
            "name": "edit_file",
            "title": "Edit a file",
            "description": "Replaces old_text with new_text in a file, then commits and merges the change into main. old_text must match the file exactly (without read_file's line numbers) and occur once, unless replace_all is set.",
            "inputSchema": {"type": "object", "properties": {
                "document": doc_prop(),
                "path": {"type": "string"},
                "old_text": {"type": "string"},
                "new_text": {"type": "string"},
                "replace_all": {"type": "boolean"},
                "message": msg_prop()
            }, "required": ["document", "path", "old_text", "new_text"]},
            "annotations": {"readOnlyHint": false, "destructiveHint": false, "openWorldHint": false},
        }),
        json!({
            "name": "shell",
            "title": "Run a shell command",
            "description": "Runs a bash command in the document's sandbox, in /work: TeX Live, latexmk, Python and the document's packages, no network. Returns the exit code and output. File changes are committed and merged into main afterwards. Don't compile here: use compile, which the owner can see. `texdojo deps apply` rebuilds packages after editing texdojo.toml.",
            "inputSchema": {"type": "object", "properties": {
                "document": doc_prop(),
                "command": {"type": "string"},
                "timeout_secs": {"type": "integer", "description": "Default 120, at most 600."},
                "message": msg_prop()
            }, "required": ["document", "command"]},
            "annotations": shell,
        }),
        json!({
            "name": "compile",
            "title": "Compile",
            "description": "Commits the working copy and compiles the document with the server's real build (the PDF the owner sees; the owner's preview shows this build while it runs). Returns the result and the TeX errors; the full log is at /run/texdojo/build.log for shell. With wait false it returns at once and the build goes on: view_pdf waits for it, and if it fails a later tool result says so. With board, builds that snippet board instead (about 1 s warm, 6 s cold) and returns each snippet's page, size and errors; the document's own build is left alone.",
            "inputSchema": {"type": "object", "properties": {
                "document": doc_prop(),
                "board": {"type": "string", "description": "Build this snippet board (.snippets/<board>.tex) instead of the document."},
                "wait": {"type": "boolean", "description": "Wait for the build and return its errors (default true). False: start it and carry on."}
            }, "required": ["document"]},
            "annotations": {"readOnlyHint": false, "destructiveHint": false, "openWorldHint": false},
        }),
        json!({
            "name": "view_pdf",
            "title": "View a PDF page",
            "description": "Renders a page of your latest compile (or main's latest build, if you haven't compiled) as an image, waiting for a compile of your work that is still running; the owner's preview marks the page you look at. With board, renders one snippet of that board's latest build instead (snippet: its title or number; \"current\" for the Current tile).",
            "inputSchema": {"type": "object", "properties": {
                "document": doc_prop(),
                "board": {"type": "string", "description": "A snippet board's name, to look at its build instead of the document's."},
                "snippet": {"type": "string", "description": "With board: the snippet's title or number from 1 (default 1), or current."},
                "page": {"type": "integer", "description": "Page number, from 1 (default 1)."},
                "at": {"type": "string", "description": "Instead of page: show the page this is on. A file and line (\"main.tex:412\"), a \\label name (\"fig:gain\"), \"figure 3\" / \"table 2\", or words of a caption or of the text."},
                "dpi": {"type": "integer", "description": "Resolution, 50-200 (default 110)."}
            }, "required": ["document"]},
            "annotations": ro,
        }),
        json!({
            "name": "locate",
            "title": "Find the page",
            "description": "Says which page of the PDF something landed on, without rendering it: a line or range of a .tex file (\"main.tex:412\", \"sec/intro.tex:40-80\"; line numbers of your working copy, mapped back to the build if you edited since), a \\label, \"figure 3\" / \"table 2\", or words of a caption or the text. With no target, lists every figure and table with its number, label, source lines and page. Answers from the build view_pdf shows you (your latest compile, else main's), waiting for one that is running. Use it instead of paging through view_pdf to find your work; compile's result already lists the pages your changes landed on.",
            "inputSchema": {"type": "object", "properties": {
                "document": doc_prop(),
                "at": {"type": "string", "description": "What to find. Leave out to list the figures and tables."}
            }, "required": ["document"]},
            "annotations": ro,
        }),
        json!({
            "name": "new_board",
            "title": "New snippet board",
            "description": "Makes a snippet board: .snippets/<name>.tex, a file of \\snippet{title} variants that build with the document's own preamble, class and files, each as its own small cropped page. With label (or file and line), the board is linked to that figure, table or equation: its first variant, \"Original\", is a copy of the figure's body, the board builds at the figure's width with a read-only Current tile, and promote_snippet can put a variant back. Without them the board is empty. Committed and merged like any edit; returns the board's text.",
            "inputSchema": {"type": "object", "properties": {
                "document": doc_prop(),
                "name": {"type": "string", "description": "Optional: 1-40 of a-z, 0-9, -. Made from the label when left out."},
                "label": {"type": "string", "description": "The \\label of the figure, table or equation to vary, e.g. fig:sweep."},
                "file": {"type": "string", "description": "With line: the file holding the figure (default: the main file)."},
                "line": {"type": "integer", "description": "A line inside the figure (from 1), when it has no label."},
                "end_line": {"type": "integer", "description": "With line: use exactly these lines instead of an environment."}
            }, "required": ["document"]},
            "annotations": {"readOnlyHint": false, "destructiveHint": false, "openWorldHint": false},
        }),
        json!({
            "name": "promote_snippet",
            "title": "Promote a snippet",
            "description": "Puts a snippet of a linked board into its figure: replaces the figure's body (keeping its caption, label and placement; when the body is one \\input, the variant goes into that file) and records the promotion in the board. One commit, merged into main. Refuses when the figure was edited since the board was made, unless force. Only promote when the owner asked you to pick or named a variant.",
            "inputSchema": {"type": "object", "properties": {
                "document": doc_prop(),
                "board": {"type": "string"},
                "snippet": {"type": "string", "description": "Its title, or its number from 1."},
                "force": {"type": "boolean", "description": "Replace the figure even though it changed since."}
            }, "required": ["document", "board", "snippet"]},
            "annotations": {"readOnlyHint": false, "destructiveHint": true, "openWorldHint": false},
        }),
        json!({
            "name": "history",
            "title": "History",
            "description": "The document's recent commits on main: id, time, author (person or connection), message, tags and build result.",
            "inputSchema": {"type": "object", "properties": {
                "document": doc_prop(),
                "limit": {"type": "integer", "description": "Default 20."},
                "author": {"type": "string", "description": "Only commits by this author or agent."}
            }, "required": ["document"]},
            "annotations": ro,
        }),
        json!({
            "name": "diff",
            "title": "Diff",
            "description": "A unified diff between two revisions (commit ids, tags, main, main~3). Defaults to the last commit on main against its parent.",
            "inputSchema": {"type": "object", "properties": {
                "document": doc_prop(),
                "from": {"type": "string"},
                "to": {"type": "string"}
            }, "required": ["document"]},
            "annotations": ro,
        }),
        json!({
            "name": "list_classes",
            "title": "List document classes",
            "description": "Lists the owner's document classes (class documents): name, head, releases, GitHub link, variants, specimens and the documents that use each. A class document is edited with the file tools like any document; its .cls is what other documents load.",
            "inputSchema": {"type": "object", "properties": {}},
            "annotations": ro,
        }),
        json!({
            "name": "create_class",
            "title": "Create a document class",
            "description": "Creates a class document NAME with NAME.cls, test.tex, texdojo.toml ([class] options, specimens) and CLASS.md. Read CLASS.md before changing the class.",
            "inputSchema": {"type": "object", "properties": {
                "name": {"type": "string", "description": "Class name, 1-40 of a-z, 0-9, -; becomes NAME.cls and the document's slug."},
                "from": {"type": "string", "description": "article (default: a working article-based skeleton with one/two-column options), blank, or an existing class to copy."},
                "github": {"type": "boolean", "description": "Also create a private GitHub repo and keep it in sync (needs the server's GitHub token)."}
            }, "required": ["name"]},
            "annotations": {"readOnlyHint": false, "destructiveHint": false, "openWorldHint": true},
        }),
        json!({
            "name": "compile_specimens",
            "title": "Compile class specimens",
            "description": "Builds sample documents (specimens: two-column-paper, lab-report, math, floats, bibliography, front-matter, lists-code, stress, the class's own .specimens/NAME.tex, or any document's slug) with a class, for one or more variants, and reports pages, errors (as file:line in the class), warnings, overfull/underfull boxes and the parts of a specimen that were skipped because they failed in this class (the rest still builds). Look at pages with view_specimen. A build that runs past about 45 s carries on in the background: the reply says which finished, and view_specimen shows the rest when they're done. When the built-in specimens don't fit what the class is for (a recipe card, a poster, a letter), write your own in .specimens/NAME.tex: a preamble (no \\documentclass) and a document body, see CLASS.md.",
            "inputSchema": {"type": "object", "properties": {
                "class": {"type": "string", "description": "The class name."},
                "specimens": {"type": "array", "items": {"type": "string"}, "description": "Default: the class's own list from [class] specimens."},
                "variants": {"type": "array", "items": {"type": "string"}, "description": "base (default), option-set or .variants/ patch names, or all."}
            }, "required": ["class"]},
            "annotations": {"readOnlyHint": true, "destructiveHint": false, "openWorldHint": false},
        }),
        json!({
            "name": "view_specimen",
            "title": "View a specimen page",
            "description": "Shows one page of a built specimen as an image.",
            "inputSchema": {"type": "object", "properties": {
                "class": {"type": "string"},
                "specimen": {"type": "string"},
                "variant": {"type": "string", "description": "Default base."},
                "page": {"type": "integer", "description": "From 1."},
                "dpi": {"type": "integer", "description": "50-200, default 110."}
            }, "required": ["class", "specimen"]},
            "annotations": ro,
        }),
        json!({
            "name": "set_document_class",
            "title": "Use a class in a document",
            "description": "Makes a document use a class: writes [classes] NAME = REF in its texdojo.toml, pins the commit in texdojo.lock and, when documentclass is set, points the main file's \\documentclass at it. REF is main (pinned to today's commit; moves only on update), a release tag like v1.2, a commit, or live (always the newest, no pin).",
            "inputSchema": {"type": "object", "properties": {
                "document": doc_prop(),
                "class": {"type": "string"},
                "ref": {"type": "string", "description": "main (default), vX.Y, a commit, or live."},
                "documentclass": {"type": "boolean", "description": "Also change \\documentclass in the main file. Default true."},
                "update": {"type": "boolean", "description": "Instead: move the document's existing pin for this class to the newest commit of its ref."}
            }, "required": ["document", "class"]},
            "annotations": write,
        }),
        json!({
            "name": "release_class",
            "title": "Ask to release a class",
            "description": "Asks the owner to tag a release (vX.Y) of a class at its head or a commit. The owner approves it in the editor; documents can then pin it.",
            "inputSchema": {"type": "object", "properties": {
                "class": {"type": "string"},
                "version": {"type": "string", "description": "e.g. 1.2"},
                "note": {"type": "string", "description": "What changed, for the owner."}
            }, "required": ["class", "version"]},
            "annotations": {"readOnlyHint": false, "destructiveHint": false, "openWorldHint": false},
        }),
    ]
}

pub fn exists(name: &str) -> bool {
    definitions()
        .iter()
        .any(|d| d.get("name").and_then(Value::as_str) == Some(name))
}

fn arg<'a>(args: &'a Value, k: &str) -> Option<&'a str> {
    args.get(k).and_then(Value::as_str)
}

fn need<'a>(args: &'a Value, k: &str) -> ApiResult<&'a str> {
    arg(args, k).ok_or_else(|| AppError::new(StatusCode::BAD_REQUEST, format!("{k} is required")))
}

fn num(args: &Value, k: &str) -> Option<i64> {
    args.get(k).and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
    })
}

pub async fn call(state: &SharedState, caller: &Caller, name: &str, args: &Value) -> ToolResult {
    let r = match name {
        "list_documents" => list_documents(state, caller, args).await,
        "create_document" => create_document(state, caller, args).await,
        "list_files" => list_files(state, caller, args).await,
        "read_file" => read_file(state, caller, args).await,
        "write_file" => write_file(state, caller, args).await,
        "edit_file" => edit_file(state, caller, args).await,
        "shell" => shell(state, caller, args).await,
        "compile" => compile(state, caller, args).await,
        "view_pdf" => view_pdf(state, caller, args).await,
        "locate" => locate(state, caller, args).await,
        "new_board" => new_board(state, caller, args).await,
        "promote_snippet" => promote_snippet(state, caller, args).await,
        "history" => history(state, caller, args).await,
        "diff" => diff(state, caller, args).await,
        "list_classes" => list_classes(state, caller).await,
        "create_class" => create_class(state, caller, args).await,
        "compile_specimens" => compile_specimens(state, caller, args).await,
        "view_specimen" => view_specimen(state, caller, args).await,
        "set_document_class" => set_document_class(state, caller, args).await,
        "release_class" => release_class(state, caller, args).await,
        _ => Err(AppError::new(StatusCode::BAD_REQUEST, "unknown tool")),
    };
    let mut r = r.unwrap_or_else(|e| ToolResult::error(e.message().to_string()));
    let notes = state.activity.take_notices(&caller.id);
    if !notes.is_empty() {
        let text = format!("Before this: {}\n", notes.join("\n"));
        r.content.insert(0, json!({"type": "text", "text": text}));
    }
    r
}

/// Cuts the middle out of long text.
fn clip(s: &str) -> String {
    if s.len() <= MAX_TEXT {
        return s.to_string();
    }
    let head_end = floor_char(s, MAX_TEXT / 4);
    let tail_start = ceil_char(s, s.len() - MAX_TEXT * 3 / 4);
    format!(
        "{}\n[... {} bytes cut ...]\n{}",
        &s[..head_end],
        tail_start - head_end,
        &s[tail_start..]
    )
}

fn floor_char(s: &str, mut i: usize) -> usize {
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn ceil_char(s: &str, mut i: usize) -> usize {
    while !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

/// A path under /work from what the model gave: `main.tex`, `./main.tex` or `/work/main.tex`.
fn work_path(p: &str) -> ApiResult<String> {
    let p = p.trim();
    let rel = p
        .strip_prefix("/work/")
        .or_else(|| p.strip_prefix("/work").filter(|r| r.is_empty()))
        .unwrap_or(p);
    let rel = rel.trim_start_matches("./");
    if rel.is_empty() || rel == "." {
        return Ok(String::new());
    }
    let safe = texdojo_api::safe_rel_path(rel).ok_or_else(|| {
        AppError::new(
            StatusCode::BAD_REQUEST,
            format!("{p:?} is not a path inside the document (use a relative path like main.tex)"),
        )
    })?;
    let w = texdojo_api::wire_path(&safe);
    if w == ".git" || w.starts_with(".git/") {
        return Err(AppError::new(
            StatusCode::BAD_REQUEST,
            "the .git folder is off limits",
        ));
    }
    Ok(w)
}

// ---------------------------------------------------------------- the session behind a call

pub(crate) struct Work {
    pub(crate) doc: DocRow,
    pub(crate) s: SessionRow,
    pub(crate) live: Arc<Live>,
    pub(crate) container: String,
}

/// The connection's session on the document, started if needed and caught up with main.
async fn work(state: &SharedState, caller: &Caller, key: &str) -> ApiResult<Work> {
    let doc = docs::load(state, caller, key).await?;
    if doc.archived {
        return Err(AppError::new(
            StatusCode::CONFLICT,
            "the document is archived",
        ));
    }
    let s = sessions::open_mcp(state, caller, &doc).await?;
    // a save held back for misspellings left changes in /work: keep them where they are
    let held = state.spell.held.lock().unwrap().contains(&s.id);
    if !held {
        if let Err(e) = sessions::follow_main(state, &s.id).await {
            tracing::warn!(session = %s.id, "catching up with main: {e:#}");
        }
    }
    let (s, live) = sessions::load_active(state, caller, &s.id).await?;
    let container = s
        .container_id
        .clone()
        .ok_or_else(|| AppError::new(StatusCode::CONFLICT, "the session has no container"))?;
    Ok(Work {
        doc,
        s,
        live,
        container,
    })
}

/// Commits the working copy and merges it into main. Returns a line for the model.
async fn finish(state: &SharedState, w: &Work, message: &str) -> Result<String> {
    let s = db::get_session(&state.db, &w.s.id)
        .await?
        .context("the session is gone")?;
    let report = {
        let _g = w.live.lock.lock().await;
        sessions::save_report(
            state,
            &s,
            Some(message),
            vec![("Via".into(), "MCP".into())],
            None,
            true,
        )
        .await?
    };
    let note = if report.unwrapped.is_empty() {
        String::new()
    } else {
        format!(
            " TeX dojo joined the hard-wrapped prose lines you added in {} (one line per paragraph; \
             the PDF is unchanged): read the file again before editing those lines.",
            report.unwrapped.join(", ")
        )
    };
    if !report.typos.is_empty() {
        return Ok(format!(
            "NOT COMMITTED: your changes add misspellings to the document's prose. They stay in \
             /work and are committed with your next change once these are gone:\n{}\n{}{note}",
            spell::guard::describe(&report.typos),
            spell::guard::HOW_TO_FIX
        ));
    }
    let saved = (report.tip, report.committed);
    let merged = sessions::merge_turn(state, &s.id, true, vec![]).await?;
    if matches!(merged, TurnMerge::Merged { .. }) {
        let by = crate::activity::By::session(state, &s).await;
        crate::activity::edited(state, &w.doc, by);
    }
    let line: String = match (saved.1, merged) {
        (false, TurnMerge::Nothing) => "No files changed.".into(),
        (_, TurnMerge::Merged { main, .. }) => format!(
            "Committed and merged into main at {}.",
            docs::short(&main.to_string())
        ),
        (true, TurnMerge::Nothing) => format!(
            "Committed {} (main already had it).",
            docs::short(&saved.0.to_string())
        ),
        (_, TurnMerge::Conflict(paths)) => format!(
            "Committed {} on branch {}, but it conflicts with changes on main in: {}. \
             It stays on the branch for the owner's review (texdojo review). To fix it yourself, \
             look at main's version (diff from your branch to main), make the conflicting lines in \
             your copy match main plus your change, and save again.",
            docs::short(&saved.0.to_string()),
            s.branch,
            paths.join(", ")
        ),
        (_, TurnMerge::Deferred) => "Committed; the merge waits.".into(),
    };
    Ok(line + &note)
}

/// Runs a command in the session container, with `stdin` as its input. Returns
/// (exit code, raw stdout, stdout and stderr as text, timed out).
async fn exec(
    state: &SharedState,
    w: &Work,
    cmd: Vec<String>,
    stdin: Option<Vec<u8>>,
    deadline: Duration,
    max_bytes: usize,
) -> Result<(i64, Vec<u8>, String, bool)> {
    let mut exec = texdojo_runner::exec_attached(
        &state.docker,
        &w.container,
        cmd,
        &state.cfg.run_user,
        texdojo_runner::WORKDIR,
        false,
        vec!["HOME=/tmp".into(), "TERM=dumb".into()],
    )
    .await?;
    let mut input = exec.input;
    let feed = tokio::spawn(async move {
        use tokio::io::AsyncWriteExt;
        if let Some(data) = stdin {
            let _ = input.write_all(&data).await;
        }
        let _ = input.shutdown().await;
    });
    let mut stdout = Vec::new();
    let mut text = Vec::new();
    let mut truncated = false;
    let live = w.live.clone();
    let read = async {
        while let Some(item) = exec.output.next().await {
            live.touch();
            let (bytes, is_out) = match item? {
                LogOutput::StdOut { message } | LogOutput::Console { message } => (message, true),
                LogOutput::StdErr { message } => (message, false),
                LogOutput::StdIn { .. } => continue,
            };
            if text.len() + bytes.len() > max_bytes {
                truncated = true;
                continue;
            }
            if is_out {
                stdout.extend_from_slice(&bytes);
            }
            text.extend_from_slice(&bytes);
        }
        anyhow::Ok(())
    };
    let timed_out = tokio::time::timeout(deadline, read).await.is_err();
    feed.abort();
    let code = if timed_out {
        -1
    } else {
        texdojo_runner::exec_exit_code(&state.docker, &exec.id)
            .await
            .unwrap_or(-1)
    };
    let mut t = String::from_utf8_lossy(&text).into_owned();
    if truncated {
        t.push_str("\n[output too long; the rest was dropped]");
    }
    Ok((code, stdout, t, timed_out))
}

/// One file from the working copy: (bytes, executable). `Ok(None)` when it is missing.
async fn fetch(state: &SharedState, w: &Work, rel: &str) -> ApiResult<Option<(Vec<u8>, bool)>> {
    let path = format!("{}/{rel}", texdojo_runner::WORKDIR);
    let tar = match texdojo_runner::download_tar(&state.docker, &w.container, &path, MAX_READ * 2)
        .await
    {
        Ok(t) => t,
        Err(e) => {
            let m = format!("{e:#}");
            if m.contains("404") || m.to_lowercase().contains("no such") || m.contains("not found")
            {
                return Ok(None);
            }
            return Err(e.into());
        }
    };
    let mut archive = tar::Archive::new(&tar[..]);
    for entry in archive.entries()? {
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        if kind.is_dir() {
            return Err(AppError::new(
                StatusCode::BAD_REQUEST,
                format!("{rel} is a folder; use list_files"),
            ));
        }
        if kind.is_symlink() {
            return Err(AppError::new(
                StatusCode::BAD_REQUEST,
                format!("{rel} is a symbolic link; read its target instead"),
            ));
        }
        if !kind.is_file() {
            continue;
        }
        if entry.header().size().unwrap_or(0) as usize > MAX_READ {
            return Err(AppError::new(
                StatusCode::BAD_REQUEST,
                format!("{rel} is larger than {} MB", MAX_READ / (1024 * 1024)),
            ));
        }
        let exec = entry
            .header()
            .mode()
            .map(|m| m & 0o111 != 0)
            .unwrap_or(false);
        let mut data = Vec::new();
        entry.read_to_end(&mut data)?;
        return Ok(Some((data, exec)));
    }
    Ok(None)
}

/// Writes one file into the working copy, making its folders.
async fn put(state: &SharedState, w: &Work, rel: &str, data: &[u8], exec: bool) -> ApiResult<()> {
    let (uid, gid) = state.cfg.run_ids().unwrap_or((1000, 1000));
    let mut b = tar::Builder::new(Vec::new());
    let parts: Vec<&str> = rel.split('/').collect();
    for i in 1..parts.len() {
        let dir = parts[..i].join("/");
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Directory);
        h.set_mode(0o755);
        h.set_uid(uid as u64);
        h.set_gid(gid as u64);
        h.set_size(0);
        b.append_data(&mut h, format!("{dir}/"), std::io::empty())?;
    }
    let mut h = tar::Header::new_gnu();
    h.set_entry_type(tar::EntryType::Regular);
    h.set_mode(if exec { 0o755 } else { 0o644 });
    h.set_uid(uid as u64);
    h.set_gid(gid as u64);
    h.set_size(data.len() as u64);
    h.set_mtime(time::OffsetDateTime::now_utc().unix_timestamp() as u64);
    b.append_data(&mut h, rel, data)?;
    let tar = b.into_inner()?;
    texdojo_runner::upload_tar(&state.docker, &w.container, texdojo_runner::WORKDIR, tar).await?;
    Ok(())
}

// ---------------------------------------------------------------- tools

async fn list_documents(
    state: &SharedState,
    caller: &Caller,
    args: &Value,
) -> ApiResult<ToolResult> {
    let needle = arg(args, "query").map(str::to_lowercase);
    let mut out = String::new();
    let mut n = 0;
    for d in db::list_documents(&state.db, false).await? {
        if !caller.may_open(&d) {
            continue;
        }
        if let Some(q) = &needle {
            if !d.title.to_lowercase().contains(q) && !d.slug.contains(q.as_str()) {
                continue;
            }
        }
        n += 1;
        let build = db::list_builds(&state.db, &d.id, 1)
            .await?
            .into_iter()
            .next()
            .map(|b| format!(", last build {}", b.status().as_str()))
            .unwrap_or_default();
        let tags = d.tags();
        out.push_str(&format!(
            "- {} \"{}\" (main file {}{}; changed {}{}{})\n",
            d.slug,
            d.title,
            d.main,
            if tags.is_empty() {
                String::new()
            } else {
                format!(", tags {}", tags.join(", "))
            },
            d.updated_at,
            d.last_editor
                .as_deref()
                .map(|e| format!(" by {e}"))
                .unwrap_or_default(),
            build
        ));
    }
    if n == 0 {
        out = "No documents yet. create_document makes one.".into();
    }
    Ok(ToolResult::text(out))
}

async fn create_document(
    state: &SharedState,
    caller: &Caller,
    args: &Value,
) -> ApiResult<ToolResult> {
    // creating is the owner's call; this connection got that right when the owner approved it
    let owner = auth::owner(state).await;
    let req = CreateDocument {
        title: need(args, "title")?.to_string(),
        slug: arg(args, "slug")
            .map(str::to_string)
            .filter(|s| !s.is_empty()),
        engine: None,
        main: None,
        tags: vec![],
        template: arg(args, "template")
            .map(str::to_string)
            .filter(|s| !s.is_empty()),
    };
    if let Some(t) = &req.template {
        if t != "article" && t != "empty" {
            // copying another document needs access to it
            docs::load(state, caller, t).await?;
        }
    }
    let d = docs::create(state, &owner, req).await?;
    if !caller.may_open(&d) {
        let mut scope = caller.documents.clone();
        scope.push(d.id.clone());
        db::set_identity_documents(&state.db, &caller.id, &scope).await?;
    }
    Ok(ToolResult::text(format!(
        "Created {} (\"{}\"), main file {}.",
        d.slug, d.title, d.main
    )))
}

async fn list_files(state: &SharedState, caller: &Caller, args: &Value) -> ApiResult<ToolResult> {
    let w = work(state, caller, need(args, "document")?).await?;
    let rel = work_path(arg(args, "path").unwrap_or(""))?;
    let dir = if rel.is_empty() { ".".to_string() } else { rel };
    let (code, _, text, _) = exec(
        state,
        &w,
        vec![
            "find".into(),
            dir,
            "-name".into(),
            ".git".into(),
            "-prune".into(),
            "-o".into(),
            "-type".into(),
            "f".into(),
            "-printf".into(),
            "%P\t%s\n".into(),
        ],
        None,
        Duration::from_secs(30),
        2 * 1024 * 1024,
    )
    .await?;
    if code != 0 {
        return Ok(ToolResult::error(text));
    }
    let mut lines: Vec<&str> = text.lines().collect();
    lines.sort();
    let total = lines.len();
    lines.truncate(2000);
    let mut out = format!("{total} files (path, bytes):\n");
    for l in &lines {
        out.push_str(l);
        out.push('\n');
    }
    if total > lines.len() {
        out.push_str("[more files not shown; narrow it with path]\n");
    }
    Ok(ToolResult::text(out))
}

fn image_type(rel: &str) -> Option<&'static str> {
    let lower = rel.to_lowercase();
    let ext = lower.rsplit('.').next()?;
    Some(match ext {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        _ => return None,
    })
}

async fn read_file(state: &SharedState, caller: &Caller, args: &Value) -> ApiResult<ToolResult> {
    let w = work(state, caller, need(args, "document")?).await?;
    let rel = work_path(need(args, "path")?)?;
    if rel.is_empty() {
        return Err(AppError::new(
            StatusCode::BAD_REQUEST,
            "that is the whole folder; use list_files",
        ));
    }
    let Some((data, _)) = fetch(state, &w, &rel).await? else {
        return Ok(ToolResult::error(format!(
            "{rel} does not exist in {}",
            w.doc.slug
        )));
    };
    if let Some(mime) = image_type(&rel) {
        if data.len() <= 5 * 1024 * 1024 {
            return Ok(ToolResult {
                content: vec![json!({
                    "type": "image",
                    "data": base64::engine::general_purpose::STANDARD.encode(&data),
                    "mimeType": mime,
                })],
                is_error: false,
            });
        }
    }
    let Ok(text) = String::from_utf8(data.clone()) else {
        return Ok(ToolResult::text(format!(
            "{rel} is a binary file of {} bytes.{}",
            data.len(),
            if rel.ends_with(".pdf") {
                " Use view_pdf for the document's built PDF."
            } else {
                ""
            }
        )));
    };
    let offset = num(args, "offset").unwrap_or(1).max(1) as usize;
    let limit = num(args, "limit").unwrap_or(2000).clamp(1, 20_000) as usize;
    let total = text.lines().count();
    let mut out = String::new();
    for (i, line) in text.lines().enumerate().skip(offset - 1).take(limit) {
        out.push_str(&format!("{:>6}\t{line}\n", i + 1));
    }
    let shown_end = (offset - 1 + limit).min(total);
    if offset > 1 || shown_end < total {
        out.push_str(&format!(
            "[lines {offset}-{shown_end} of {total}; use offset and limit for more]\n"
        ));
    }
    if text.is_empty() {
        out = format!("{rel} is empty.");
    }
    Ok(ToolResult::text(clip(&out)))
}

async fn write_file(state: &SharedState, caller: &Caller, args: &Value) -> ApiResult<ToolResult> {
    let content = need(args, "content")?;
    if content.len() > MAX_WRITE {
        return Err(AppError::new(
            StatusCode::BAD_REQUEST,
            "content is larger than 10 MB",
        ));
    }
    let w = work(state, caller, need(args, "document")?).await?;
    let rel = work_path(need(args, "path")?)?;
    if rel.is_empty() {
        return Err(AppError::new(StatusCode::BAD_REQUEST, "path is required"));
    }
    let current = fetch(state, &w, &rel).await.ok().flatten();
    let exec_bit = current.as_ref().map(|(_, x)| *x).unwrap_or(false);
    let old = current.and_then(|(d, _)| String::from_utf8(d).ok());
    if let Some(refusal) = spelling_refusal(state, &w, &rel, old.as_deref(), content).await {
        return Ok(refusal);
    }
    put(state, &w, &rel, content.as_bytes(), exec_bit).await?;
    let msg = arg(args, "message")
        .map(str::to_string)
        .unwrap_or_else(|| format!("Write {rel}"));
    let note = finish(state, &w, &msg).await?;
    Ok(ToolResult::text(format!(
        "Wrote {rel} ({} bytes). {note}",
        content.len()
    )))
}

async fn edit_file(state: &SharedState, caller: &Caller, args: &Value) -> ApiResult<ToolResult> {
    let old = need(args, "old_text")?;
    let new = need(args, "new_text")?;
    if old.is_empty() {
        return Err(AppError::new(
            StatusCode::BAD_REQUEST,
            "old_text is empty; use write_file to create a file",
        ));
    }
    let all = args
        .get("replace_all")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let w = work(state, caller, need(args, "document")?).await?;
    let rel = work_path(need(args, "path")?)?;
    let Some((data, exec_bit)) = fetch(state, &w, &rel).await? else {
        return Ok(ToolResult::error(format!(
            "{rel} does not exist in {}",
            w.doc.slug
        )));
    };
    let Ok(text) = String::from_utf8(data) else {
        return Ok(ToolResult::error(format!("{rel} is not a text file")));
    };
    let n = text.matches(old).count();
    if n == 0 {
        return Ok(ToolResult::error(format!(
            "old_text was not found in {rel}. Read the file again and copy the text exactly, without line numbers."
        )));
    }
    if n > 1 && !all {
        return Ok(ToolResult::error(format!(
            "old_text occurs {n} times in {rel}; add surrounding text to make it unique, or set replace_all."
        )));
    }
    let updated = if all {
        text.replace(old, new)
    } else {
        text.replacen(old, new, 1)
    };
    if let Some(refusal) = spelling_refusal(state, &w, &rel, Some(&text), &updated).await {
        return Ok(refusal);
    }
    put(state, &w, &rel, updated.as_bytes(), exec_bit).await?;
    let msg = arg(args, "message")
        .map(str::to_string)
        .unwrap_or_else(|| format!("Edit {rel}"));
    let note = finish(state, &w, &msg).await?;
    Ok(ToolResult::text(format!(
        "Replaced {} occurrence{} in {rel}. {note}",
        if all { n } else { 1 },
        if all && n != 1 { "s" } else { "" }
    )))
}

/// The refusal for a write that adds misspellings to the document's prose, if it does.
async fn spelling_refusal(
    state: &SharedState,
    w: &Work,
    rel: &str,
    old: Option<&str>,
    new: &str,
) -> Option<ToolResult> {
    if !spell::guard::handles_path(rel) {
        return None;
    }
    let toml = fetch(state, w, crate::manifest::FILE)
        .await
        .ok()
        .flatten()
        .and_then(|(d, _)| String::from_utf8(d).ok());
    let (st, rel, old, new) = (
        state.clone(),
        rel.to_string(),
        old.map(str::to_string),
        new.to_string(),
    );
    let typos = tokio::task::spawn_blocking(move || {
        let allowed = spell::guard::allowed_words(&st.cfg.data_dir, toml.as_deref());
        spell::guard::new_typos(&st.spell, &rel, old.as_deref(), &new, &allowed)
    })
    .await
    .ok()?;
    if typos.is_empty() {
        return None;
    }
    Some(ToolResult::error(format!(
        "Not written: this adds misspellings to the document's prose.\n{}\n{} Then make the change again.",
        spell::guard::describe(&typos),
        spell::guard::HOW_TO_FIX
    )))
}

async fn shell(state: &SharedState, caller: &Caller, args: &Value) -> ApiResult<ToolResult> {
    let command = need(args, "command")?.to_string();
    let secs = num(args, "timeout_secs")
        .map(|s| s.clamp(1, SHELL_MAX_SECS as i64) as u64)
        .unwrap_or(SHELL_DEFAULT_SECS);
    let w = work(state, caller, need(args, "document")?).await?;
    let (code, _, text, timed_out) = exec(
        state,
        &w,
        vec![
            "timeout".into(),
            "-s".into(),
            "KILL".into(),
            secs.to_string(),
            "bash".into(),
            "-c".into(),
            command.clone(),
        ],
        None,
        Duration::from_secs(secs + 15),
        4 * 1024 * 1024,
    )
    .await?;
    let first: String = command
        .lines()
        .next()
        .unwrap_or("")
        .chars()
        .take(60)
        .collect();
    let msg = arg(args, "message")
        .map(str::to_string)
        .unwrap_or_else(|| format!("Shell: {first}"));
    let note = finish(state, &w, &msg).await?;
    let status = if timed_out || code == 137 {
        format!("killed after the {secs} s timeout (exit {code})")
    } else {
        format!("exit code {code}")
    };
    let body = if text.trim().is_empty() {
        "(no output)".to_string()
    } else {
        clip(&text)
    };
    Ok(ToolResult::text(format!("{status}\n{body}\n{note}")))
}

async fn compile(state: &SharedState, caller: &Caller, args: &Value) -> ApiResult<ToolResult> {
    if let Some(board) = arg(args, "board").filter(|b| !b.trim().is_empty()) {
        return compile_board(state, caller, args, board.trim()).await;
    }
    let w = work(state, caller, need(args, "document")?).await?;
    let note = finish(state, &w, "Build check").await?;
    let s = db::get_session(&state.db, &w.s.id)
        .await?
        .context("the session is gone")?;
    let bref = sessions::branch_ref(&s.id);
    let (commit, on_main) = with_repo(state, &w.doc.id, move |repo| -> Result<(Oid, bool)> {
        let head = gitrepo::head(repo)?.context("no main line")?;
        let tip = gitrepo::ref_tip(repo, &bref)?.unwrap_or(head);
        if tip == head || gitrepo::is_ancestor(repo, tip, head)? {
            Ok((head, true))
        } else {
            Ok((tip, false))
        }
    })
    .await?;
    let wait = args.get("wait").and_then(Value::as_bool).unwrap_or(true);
    if !wait {
        let by = crate::activity::By::session(state, &s).await.notifying();
        let (st, s2) = (state.clone(), s.clone());
        tokio::spawn(async move {
            let _ = sessions::build_check(&st, &s2, commit, by).await;
        });
        return Ok(ToolResult::text(format!(
            "{note}\nStarted the build of {}{}; the owner's preview shows it as it runs. \
             view_pdf waits for it, and if it fails, a later tool result tells you.",
            docs::short(&commit.to_string()),
            if on_main {
                ""
            } else {
                " (your branch, not merged into main yet)"
            }
        )));
    }
    let by = crate::activity::By::session(state, &s).await;
    let (text, ok) = sessions::build_check(state, &s, commit, by).await;
    let mut out = format!("{note}\n{text}");
    if !on_main {
        out.push_str("(built your branch, which is not merged into main yet)\n");
    }
    if ok {
        out.push_str("view_pdf shows the pages.\n");
    }
    Ok(ToolResult {
        content: vec![json!({"type": "text", "text": clip(&out)})],
        is_error: false,
    })
}

/// Pages in the latest build, from the TeX log's "Output written on x.pdf (N pages".
fn pages_from_log(log: &str) -> Option<u32> {
    let i = log.rfind("Output written on")?;
    let rest = &log[i..];
    let open = rest.find('(')?;
    let n: String = rest[open + 1..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    n.parse().ok()
}

async fn view_pdf(state: &SharedState, caller: &Caller, args: &Value) -> ApiResult<ToolResult> {
    if let Some(board) = arg(args, "board").filter(|b| !b.trim().is_empty()) {
        return view_board(state, caller, args, board.trim()).await;
    }
    let key = need(args, "document")?;
    let doc = docs::load(state, caller, key).await?;
    let page = num(args, "page").unwrap_or(1).max(1);
    let dpi = num(args, "dpi").unwrap_or(110).clamp(50, 200);
    // the caller's own work: its branch (when a merge is waiting) and main
    let w = work(state, caller, key).await?;
    let bref = sessions::branch_ref(&w.s.id);
    let tips: Vec<Oid> = with_repo(state, &doc.id, move |repo| {
        let mut v = Vec::new();
        if let Some(t) = gitrepo::ref_tip(repo, &bref)? {
            v.push(t);
        }
        if let Some(h) = gitrepo::head(repo)? {
            v.push(h);
        }
        Ok(v)
    })
    .await?;
    let waited = crate::activity::wait_for_builds(state, &doc.id, &tips).await;
    let Some(b) = crate::activity::pick_build(state, &doc.id, tips).await else {
        return Ok(ToolResult::error(
            "there is no built PDF of your work yet; run compile first",
        ));
    };
    let mut found = String::new();
    let mut page = page;
    if let Some(at) = arg(args, "at").filter(|a| !a.trim().is_empty()) {
        let a = lookup_in(state, &w, &b, Some(at)).await?;
        match a.page {
            Some(p) => {
                page = p as i64;
                found = format!("{}\n", a.text);
            }
            None => return Ok(ToolResult::error(a.text)),
        }
    }
    let pdf = tokio::fs::read(
        state
            .cfg
            .doc_dir(&doc.id)
            .join(b.pdf_path.as_deref().unwrap_or("")),
    )
    .await
    .map_err(|_| {
        AppError::new(
            StatusCode::NOT_FOUND,
            "the latest PDF is no longer kept; run compile",
        )
    })?;
    let stem = texdojo_api::main_stem(&doc.main).to_string();
    let pages = crate::workspace::read_file(
        &state.cfg.doc_dir(&doc.id).join("build"),
        &format!("{stem}.log"),
    )
    .ok()
    .flatten()
    .and_then(|l| pages_from_log(&String::from_utf8_lossy(&l)));
    if let Some(n) = pages {
        if page > n as i64 {
            return Ok(ToolResult::error(format!("the PDF has {n} pages")));
        }
    }
    let png = match render(state, &w, pdf, page, dpi).await? {
        Ok(p) => p,
        Err(m) => return Ok(ToolResult::error(m)),
    };
    let by = crate::activity::By::session(state, &w.s).await;
    crate::events::viewed(
        state,
        &doc.id,
        by.public,
        Some(b.commit_sha.clone()),
        Some(page as u32),
        None,
    );
    let mut content = vec![json!({
        "type": "image",
        "data": base64::engine::general_purpose::STANDARD.encode(&png),
        "mimeType": "image/png",
    })];
    content.push(json!({"type": "text", "text": format!(
        "{found}{}Page {page}{} of the PDF built from {} ({}).",
        if waited { "(Waited for the build of your work.) " } else { "" },
        pages.map(|n| format!(" of {n}")).unwrap_or_default(),
        docs::short(&b.commit_sha),
        b.started_at
    )}));
    Ok(ToolResult {
        content,
        is_error: false,
    })
}

async fn history(state: &SharedState, caller: &Caller, args: &Value) -> ApiResult<ToolResult> {
    let doc = docs::load(state, caller, need(args, "document")?).await?;
    let limit = num(args, "limit").unwrap_or(20).clamp(1, 200) as usize;
    let vs = crate::api::versions(
        State(state.clone()),
        Extension(caller.clone()),
        Path(doc.id.clone()),
        Query(crate::api::VersionsQuery {
            limit: Some(limit),
            author: arg(args, "author").map(str::to_string),
            rev: None,
        }),
    )
    .await?
    .0;
    if vs.is_empty() {
        return Ok(ToolResult::text("No commits."));
    }
    let mut out = String::new();
    for v in vs {
        out.push_str(&format!(
            "{} {} {}: {}{}{}\n",
            docs::short(&v.commit),
            v.time,
            v.agent.as_deref().unwrap_or(&v.author),
            v.message,
            if v.tags.is_empty() {
                String::new()
            } else {
                format!(" [tags {}]", v.tags.join(", "))
            },
            v.build
                .map(|b| format!(" [build {}]", b.as_str()))
                .unwrap_or_default()
        ));
    }
    Ok(ToolResult::text(out))
}

async fn diff(state: &SharedState, caller: &Caller, args: &Value) -> ApiResult<ToolResult> {
    let doc = docs::load(state, caller, need(args, "document")?).await?;
    let from = arg(args, "from")
        .map(str::to_string)
        .filter(|s| !s.is_empty());
    let to = arg(args, "to")
        .map(str::to_string)
        .filter(|s| !s.is_empty());
    let text = with_repo(state, &doc.id, move |repo| {
        let to = match to {
            Some(r) => gitrepo::resolve(repo, &r)?,
            None => gitrepo::head(repo)?.ok_or_else(|| anyhow::anyhow!("no commits"))?,
        };
        let from = match from {
            Some(r) => Some(gitrepo::resolve(repo, &r)?),
            None => repo.find_commit(to)?.parent_ids().next(),
        };
        gitrepo::diff(repo, from, to)
    })
    .await
    .map_err(|e| crate::api::bad(format!("{e:#}")))?;
    Ok(ToolResult::text(if text.trim().is_empty() {
        "No differences.".to_string()
    } else {
        clip(&text)
    }))
}

/// Renders `page` of `pdf` in the session's container: Ok(PNG) or Err(message).
pub(crate) async fn render(
    state: &SharedState,
    w: &Work,
    pdf: Vec<u8>,
    page: i64,
    dpi: i64,
) -> Result<std::result::Result<Vec<u8>, String>> {
    // the PDF goes in on stdin to the container's tmpfs; the page comes back as PNG on stdout
    let script = format!(
        "cat > /tmp/texdojo-view.pdf || exit 1; if command -v pdftoppm >/dev/null; then pdftoppm -png -r {dpi} -f {page} -l {page} -singlefile /tmp/texdojo-view.pdf -; \
         elif command -v gs >/dev/null; then gs -q -dSAFER -dBATCH -dNOPAUSE -sDEVICE=png16m -r{dpi} -dFirstPage={page} -dLastPage={page} -sOutputFile=- /tmp/texdojo-view.pdf; \
         elif command -v mutool >/dev/null; then mutool draw -q -F png -r {dpi} -o - /tmp/texdojo-view.pdf {page}; \
         else echo 'no PDF renderer (pdftoppm, gs or mutool) in this image; add poppler-utils under [apt] in texdojo.toml' >&2; exit 127; fi"
    );
    let (code, png, text, _) = exec(
        state,
        w,
        vec!["bash".into(), "-c".into(), script],
        Some(pdf),
        Duration::from_secs(60),
        40 * 1024 * 1024,
    )
    .await?;
    if code != 0 || !png.starts_with(b"\x89PNG") {
        return Ok(Err(format!(
            "rendering page {page} failed (exit {code}): {}",
            text.chars()
                .filter(|c| !c.is_control() || *c == '\n')
                .take(2000)
                .collect::<String>()
        )));
    }
    Ok(Ok(png))
}

// ---------------------------------------------------------------- snippet boards

/// A board snippet by title, number from 1, or "current".
pub(crate) fn pick_snippet<'a>(
    built: &'a texdojo_api::SnippetBuild,
    which: &str,
) -> std::result::Result<&'a texdojo_api::Snippet, String> {
    let variants: Vec<&texdojo_api::Snippet> =
        built.snippets.iter().filter(|s| !s.current).collect();
    let pick = if which.eq_ignore_ascii_case("current") {
        built.snippets.iter().find(|s| s.current)
    } else {
        variants
            .iter()
            .find(|s| s.title == which)
            .or_else(|| {
                variants
                    .iter()
                    .find(|s| s.title.eq_ignore_ascii_case(which))
            })
            .or_else(|| {
                which
                    .parse::<usize>()
                    .ok()
                    .filter(|n| *n >= 1)
                    .and_then(|n| variants.get(n - 1))
            })
            .copied()
    };
    pick.ok_or_else(|| format!("no snippet {which:?} in this board's build"))
}

/// The commit an MCP call works on after `finish`: main, or the session's branch when
/// it could not merge.
async fn locate(state: &SharedState, caller: &Caller, args: &Value) -> ApiResult<ToolResult> {
    let key = need(args, "document")?;
    let w = work(state, caller, key).await?;
    let at = arg(args, "at").filter(|a| !a.trim().is_empty());
    let a = lookup(state, &w, at).await?;
    Ok(
        if a.page.is_none() && at.is_some() && a.text.starts_with("there is no built PDF") {
            ToolResult::error(a.text)
        } else {
            ToolResult::text(a.text)
        },
    )
}

/// The caller's build (the one view_pdf shows), waiting for one of its work that runs.
pub(crate) async fn caller_build(state: &SharedState, w: &Work) -> Result<Option<db::BuildRow>> {
    let bref = sessions::branch_ref(&w.s.id);
    let tips: Vec<Oid> = with_repo(state, &w.doc.id, move |repo| {
        let mut v = Vec::new();
        if let Some(t) = gitrepo::ref_tip(repo, &bref)? {
            v.push(t);
        }
        if let Some(h) = gitrepo::head(repo)? {
            v.push(h);
        }
        Ok(v)
    })
    .await?;
    crate::activity::wait_for_builds(state, &w.doc.id, &tips).await;
    Ok(crate::activity::pick_build(state, &w.doc.id, tips).await)
}

/// Looks `at` up (or lists the figures and tables) in the caller's build.
pub(crate) async fn lookup(
    state: &SharedState,
    w: &Work,
    at: Option<&str>,
) -> Result<crate::locate::Answer> {
    let Some(b) = caller_build(state, w).await? else {
        return Ok(crate::locate::Answer {
            text: "there is no built PDF of your work yet; compile first".into(),
            page: None,
        });
    };
    lookup_in(state, w, &b, at).await
}

/// Looks `at` up in `b`, a build of the caller's work, mapping line numbers from the
/// caller's working copy.
pub(crate) async fn lookup_in(
    state: &SharedState,
    w: &Work,
    b: &db::BuildRow,
    at: Option<&str>,
) -> Result<crate::locate::Answer> {
    let Some(built) = crate::locate::load(state, &w.doc, b).await? else {
        return Ok(crate::locate::Answer {
            text: format!(
                "The build of {} kept no SyncTeX (it is older than page lookups); compile again.",
                docs::short(&b.commit_sha)
            ),
            page: None,
        });
    };
    let target = at.map(crate::locate::parse_target);
    let files = match &target {
        Some(t) => built.files_for(t),
        None => built.files_for(&crate::locate::Target::Words(String::new())),
    };
    let mut current = std::collections::HashMap::new();
    for f in files.into_iter().take(24) {
        let Ok(rel) = work_path(&f) else { continue };
        if let Ok(Some((data, _))) = fetch(state, w, &rel).await {
            current.insert(f, String::from_utf8_lossy(&data).into_owned());
        }
    }
    Ok(match target {
        Some(t) => built.answer(&t, &current),
        None => crate::locate::Answer {
            text: built.float_list(&current),
            page: None,
        },
    })
}

async fn working_commit(state: &SharedState, w: &Work) -> Result<(Oid, bool)> {
    let s = db::get_session(&state.db, &w.s.id)
        .await?
        .context("the session is gone")?;
    let bref = sessions::branch_ref(&s.id);
    with_repo(state, &w.doc.id, move |repo| -> Result<(Oid, bool)> {
        let head = gitrepo::head(repo)?.context("no main line")?;
        let tip = gitrepo::ref_tip(repo, &bref)?.unwrap_or(head);
        if tip == head || gitrepo::is_ancestor(repo, tip, head)? {
            Ok((head, true))
        } else {
            Ok((tip, false))
        }
    })
    .await
}

/// The document's .tex files at `commit`.
async fn tex_files(
    state: &SharedState,
    doc_id: &str,
    commit: Oid,
) -> Result<std::collections::HashMap<String, String>> {
    with_repo(state, doc_id, move |repo| {
        let mut m = std::collections::HashMap::new();
        gitrepo::for_each_file(repo, commit, |p, data, _| {
            if p.ends_with(".tex") && data.len() < 4 * 1024 * 1024 {
                m.insert(p.to_string(), String::from_utf8_lossy(data).into_owned());
            }
            Ok(())
        })?;
        Ok(m)
    })
    .await
}

fn board_arg(args: &Value) -> ApiResult<String> {
    let b = need(args, "board")?.trim().trim_end_matches(".tex");
    let b = b.rsplit('/').next().unwrap_or(b).to_string();
    if !crate::boards::text::valid_name(&b) {
        return Err(AppError::new(
            StatusCode::BAD_REQUEST,
            format!("{b:?} is not a board name"),
        ));
    }
    Ok(b)
}

async fn compile_board(
    state: &SharedState,
    caller: &Caller,
    args: &Value,
    _board: &str,
) -> ApiResult<ToolResult> {
    let name = board_arg(args)?;
    let w = work(state, caller, need(args, "document")?).await?;
    let note = finish(state, &w, "Board check").await?;
    let (commit, on_main) = working_commit(state, &w).await?;
    let mut out = format!("{note}\n");
    match crate::boards::build_waiting(state, &w.doc, &name, commit).await {
        Err(m) => {
            return Ok(ToolResult::error(format!(
                "{out}board {name} could not build: {m}"
            )))
        }
        Ok((ok, output)) => {
            let kept =
                crate::boards::build::kept(state, &w.doc.id, &name, Some(&commit.to_string()));
            match (ok, kept) {
                (true, Some((b, _))) => {
                    out.push_str(&format!(
                        "board {name} built from {}:\n{}",
                        docs::short(&commit.to_string()),
                        crate::boards::summary(&name, &b)
                    ));
                    out.push_str("view_pdf with board and snippet shows each one.\n");
                }
                _ => {
                    out.push_str(&format!(
                        "board {name} did not build. End of the build output:\n{}\n",
                        crate::boards::tail(&output, 30)
                    ));
                }
            }
        }
    }
    if !on_main {
        out.push_str("(built your branch, which is not merged into main yet)\n");
    }
    Ok(ToolResult {
        content: vec![json!({"type": "text", "text": clip(&out)})],
        is_error: false,
    })
}

async fn view_board(
    state: &SharedState,
    caller: &Caller,
    args: &Value,
    _board: &str,
) -> ApiResult<ToolResult> {
    let name = board_arg(args)?;
    let key = need(args, "document")?;
    let doc = docs::load(state, caller, key).await?;
    let dpi = num(args, "dpi").unwrap_or(150).clamp(50, 200);
    let Some((built, path)) = crate::boards::build::kept(state, &doc.id, &name, None) else {
        return Ok(ToolResult::error(format!(
            "board {name} has no build yet; run compile with board first"
        )));
    };
    let which = arg(args, "snippet").unwrap_or("1").trim().to_string();
    let s = match pick_snippet(&built, &which) {
        Ok(s) => s,
        Err(e) => {
            return Ok(ToolResult::error(format!(
                "{e}:\n{}",
                crate::boards::summary(&name, &built)
            )))
        }
    };
    let Some(page) = s.page else {
        return Ok(ToolResult::error(format!(
            "snippet {which:?} made no page; its errors:\n{}",
            crate::boards::summary(&name, &built)
        )));
    };
    let pdf = tokio::fs::read(&path).await.map_err(|_| {
        AppError::new(
            StatusCode::NOT_FOUND,
            "the board's PDF is no longer kept; compile it again",
        )
    })?;
    let w = work(state, caller, key).await?;
    let png = match render(state, &w, pdf, page as i64, dpi).await? {
        Ok(p) => p,
        Err(m) => return Ok(ToolResult::error(m)),
    };
    let title = if s.current {
        "Current".to_string()
    } else if s.title.is_empty() {
        format!("snippet on page {page}")
    } else {
        s.title.clone()
    };
    let by = crate::activity::By::session(state, &w.s).await;
    crate::events::viewed(
        state,
        &doc.id,
        by.public,
        Some(built.commit.clone()),
        None,
        Some((name.clone(), title.clone())),
    );
    let mut text = format!(
        "\"{title}\" from board {name}, built from {}.",
        docs::short(&built.commit)
    );
    if !s.errors.is_empty() {
        text.push_str(" It has errors:\n");
        for e in &s.errors {
            text.push_str(&format!("{}:{}: {}\n", e.file, e.line, e.message));
        }
    }
    Ok(ToolResult {
        content: vec![
            json!({
                "type": "image",
                "data": base64::engine::general_purpose::STANDARD.encode(&png),
                "mimeType": "image/png",
            }),
            json!({"type": "text", "text": text}),
        ],
        is_error: false,
    })
}

async fn new_board(state: &SharedState, caller: &Caller, args: &Value) -> ApiResult<ToolResult> {
    let w = work(state, caller, need(args, "document")?).await?;
    finish(state, &w, "Save before a new board").await?;
    let (commit, _) = working_commit(state, &w).await?;
    let files = tex_files(state, &w.doc.id, commit).await?;
    let existing: Vec<String> = files
        .keys()
        .filter_map(|p| crate::boards::text::name_of_path(p).map(String::from))
        .collect();
    let req = texdojo_api::NewBoard {
        name: arg(args, "name")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        label: arg(args, "label")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        line: num(args, "line").map(|n| n.max(1) as u32),
        end_line: num(args, "end_line").map(|n| n.max(1) as u32),
        file: arg(args, "file")
            .map(work_path)
            .transpose()?
            .filter(|s| !s.is_empty()),
        empty: false,
    };
    let (name, text) =
        match crate::boards::plan_new(&w.doc.main, &req, &existing, |p| files.get(p).cloned()) {
            Ok(x) => x,
            Err(m) => return Ok(ToolResult::error(m)),
        };
    let path = crate::boards::text::board_path(&name);
    put(state, &w, &path, text.as_bytes(), false).await?;
    let note = finish(state, &w, &format!("New snippet board {name}")).await?;
    Ok(ToolResult::text(format!(
        "Made board {name} at {path}. {note}\nAdd variants as \\snippet{{title}} blocks (edit_file or write_file), then compile with board={name:?}.\n\n{text}"
    )))
}

async fn promote_snippet(
    state: &SharedState,
    caller: &Caller,
    args: &Value,
) -> ApiResult<ToolResult> {
    let name = board_arg(args)?;
    let which = need(args, "snippet")?.to_string();
    let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
    let w = work(state, caller, need(args, "document")?).await?;
    finish(state, &w, "Save before promoting").await?;
    let (commit, _) = working_commit(state, &w).await?;
    let files = tex_files(state, &w.doc.id, commit).await?;
    let Some(board) = files.get(&crate::boards::text::board_path(&name)).cloned() else {
        return Ok(ToolResult::error(format!("there is no board {name}")));
    };
    let (changes, message) = match crate::boards::plan_promote(&name, &board, &which, force, |p| {
        files.get(p).cloned()
    }) {
        Ok(x) => x,
        Err(crate::boards::PromoteError::Bad(m)) | Err(crate::boards::PromoteError::Drift(m)) => {
            return Ok(ToolResult::error(m))
        }
    };
    for c in &changes {
        put(state, &w, &c.path, c.text.as_bytes(), false).await?;
    }
    let note = finish(state, &w, &message).await?;
    Ok(ToolResult::text(format!(
        "{message}. {note} Compile the document to see it in place."
    )))
}

// ---------------------------------------------------------------- document classes

fn strings(args: &Value, k: &str) -> Vec<String> {
    match args.get(k) {
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(|v| v.as_str())
            .map(str::to_string)
            .collect(),
        Some(Value::String(s)) => s
            .split(',')
            .map(|x| x.trim().to_string())
            .filter(|x| !x.is_empty())
            .collect(),
        _ => vec![],
    }
}

fn class_summary(c: &texdojo_api::ClassInfo) -> String {
    let mut t = format!(
        "{} (head {}{})",
        c.name,
        c.head.as_deref().map(docs::short).unwrap_or("none"),
        c.releases
            .first()
            .map(|r| format!(", latest release {r}"))
            .unwrap_or_default()
    );
    if let Some(g) = &c.github {
        t.push_str(&format!("\n  GitHub {} ({})", g.repo, g.state));
    }
    if !c.variants.is_empty() {
        let v: Vec<String> = c.variants.iter().map(|v| v.name.clone()).collect();
        t.push_str(&format!("\n  variants: {}", v.join(", ")));
    }
    t.push_str(&format!("\n  specimens: {}", c.specimens.join(", ")));
    if !c.used_by.is_empty() {
        let u: Vec<String> = c
            .used_by
            .iter()
            .map(|u| format!("{} ({})", u.slug, u.r#ref))
            .collect();
        t.push_str(&format!("\n  used by: {}", u.join(", ")));
    }
    t
}

async fn list_classes(state: &SharedState, caller: &Caller) -> ApiResult<ToolResult> {
    let mut all = crate::classes::list(state).await?;
    all.retain(|i| {
        caller
            .documents
            .iter()
            .any(|d| d == "*" || d == &i.document_id || d == &i.name)
    });
    if all.is_empty() {
        return Ok(ToolResult::text(
            "No class documents yet. create_class makes one.",
        ));
    }
    Ok(ToolResult::text(
        all.iter().map(class_summary).collect::<Vec<_>>().join("\n"),
    ))
}

async fn create_class(state: &SharedState, caller: &Caller, args: &Value) -> ApiResult<ToolResult> {
    let owner = auth::owner(state).await;
    let req = texdojo_api::CreateClass {
        name: need(args, "name")?.to_string(),
        title: None,
        from: arg(args, "from")
            .map(str::to_string)
            .filter(|s| !s.is_empty()),
        github: args.get("github").and_then(Value::as_bool).unwrap_or(false),
    };
    if let Some(f) = &req.from {
        if f != "article" && f != "blank" {
            crate::classes::routes::load_class(state, caller, f).await?;
        }
    }
    let info = crate::classes::routes::create_class(state, &owner, &req).await?;
    if !caller
        .documents
        .iter()
        .any(|d| d == "*" || d == &info.document_id)
    {
        let mut scope = caller.documents.clone();
        scope.push(info.document_id.clone());
        db::set_identity_documents(&state.db, &caller.id, &scope).await?;
    }
    Ok(ToolResult::text(format!(
        "Created class document {}. Read its CLASS.md, edit {}.cls with the file tools, then compile_specimens.\n{}",
        info.name,
        info.name,
        class_summary(&info)
    )))
}

fn problem_lines(kind: &str, ps: &[texdojo_api::SpecimenProblem], most: usize, out: &mut String) {
    for p in ps.iter().take(most) {
        out.push_str(&format!(
            "    {kind}{}{}: {}\n",
            p.at.as_deref().map(|a| format!(" {a}")).unwrap_or_default(),
            p.page.map(|n| format!(" (page {n})")).unwrap_or_default(),
            p.message
        ));
    }
    if ps.len() > most {
        out.push_str(&format!("    … and {} more {kind}s\n", ps.len() - most));
    }
}

/// How long compile_specimens waits before leaving a build to run in the background.
const SPECIMEN_WAIT: Duration = Duration::from_secs(45);

async fn compile_specimens(
    state: &SharedState,
    caller: &Caller,
    args: &Value,
) -> ApiResult<ToolResult> {
    let class = crate::classes::routes::load_class(state, caller, need(args, "class")?).await?;
    crate::api::require_image(state).await?;
    let req = texdojo_api::SpecimenBuildRequest {
        specimens: strings(args, "specimens"),
        variants: strings(args, "variants"),
        commit: None,
    };
    // Past the client's patience the build carries on in the background; results are
    // kept as each specimen finishes.
    let started = crate::db::now();
    let job = {
        let (state, class) = (state.clone(), class.clone());
        tokio::spawn(async move { crate::classes::specimens::build(&state, &class, &req).await })
    };
    let (rs, pending) = match tokio::time::timeout(SPECIMEN_WAIT, job).await {
        Ok(joined) => (
            joined
                .map_err(|e| AppError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
                .map_err(|e| AppError::new(StatusCode::BAD_REQUEST, format!("{e:#}")))?,
            false,
        ),
        Err(_) => (
            crate::classes::specimens::results(state, &class.id)
                .into_iter()
                .filter(|r| r.built_at >= started)
                .collect(),
            true,
        ),
    };
    let mut out = String::new();
    let mut failed = 0;
    for r in &rs {
        if !r.ok {
            failed += 1;
        }
        out.push_str(&format!(
            "{} [{}]: {}, {} page{}, {:.1} s, {} error{}, {} warning{}, {} bad box{}\n",
            r.specimen,
            r.variant,
            if r.ok { "ok" } else { "FAILED" },
            r.pages,
            if r.pages == 1 { "" } else { "s" },
            r.seconds,
            r.errors.len(),
            if r.errors.len() == 1 { "" } else { "s" },
            r.warnings.len(),
            if r.warnings.len() == 1 { "" } else { "s" },
            r.boxes.len(),
            if r.boxes.len() == 1 { "" } else { "es" },
        ));
        problem_lines("skipped", r.skipped.as_slice(), 6, &mut out);
        problem_lines("error", &r.errors, 8, &mut out);
        problem_lines("warning", &r.warnings, 4, &mut out);
        problem_lines("box", &r.boxes, 3, &mut out);
    }
    let head = format!(
        "{} {} specimen{} of {} at {}{}.\n",
        if pending { "So far, built" } else { "Built" },
        rs.len(),
        if rs.len() == 1 { "" } else { "s" },
        class.slug,
        rs.first().map(|r| docs::short(&r.commit)).unwrap_or(""),
        if failed > 0 {
            format!(", {failed} failed")
        } else {
            String::new()
        }
    );
    let tail = if pending {
        "\nThe rest are still building in the background (one build at a time per class). \
         Don't start them again: wait, then view_specimen them; a specimen not built yet says so.\n"
    } else if rs.iter().any(|r| !r.skipped.is_empty()) {
        "\nSkipped parts failed in this class and were left out (a box marks each in the PDF). \
         The error may still be the class's: check the line it names.\n"
    } else {
        ""
    };
    Ok(ToolResult::text(clip(&format!("{head}{out}{tail}"))))
}

async fn view_specimen(
    state: &SharedState,
    caller: &Caller,
    args: &Value,
) -> ApiResult<ToolResult> {
    let name = need(args, "class")?;
    let class = crate::classes::routes::load_class(state, caller, name).await?;
    let specimen = need(args, "specimen")?;
    let variant = arg(args, "variant")
        .filter(|v| !v.is_empty())
        .unwrap_or("base");
    let page = num(args, "page").unwrap_or(1).max(1);
    let dpi = num(args, "dpi").unwrap_or(110).clamp(50, 200);
    let Some(r) = crate::classes::specimens::results(state, &class.id)
        .into_iter()
        .find(|r| r.specimen == specimen && r.variant == variant)
    else {
        return Ok(ToolResult::error(format!(
            "{specimen} [{variant}] has not been built; run compile_specimens first"
        )));
    };
    if r.pages == 0 {
        return Ok(ToolResult::error(format!(
            "{specimen} [{variant}] made no pages"
        )));
    }
    if page > r.pages as i64 {
        return Ok(ToolResult::error(format!(
            "{specimen} has {} pages",
            r.pages
        )));
    }
    let path = crate::classes::specimens::pdf_path(state, &class.id, variant, specimen)
        .ok_or_else(|| AppError::new(StatusCode::BAD_REQUEST, "invalid specimen or variant"))?;
    let pdf = tokio::fs::read(&path)
        .await
        .map_err(|_| AppError::new(StatusCode::NOT_FOUND, "not built yet"))?;
    let w = work(state, caller, name).await?;
    let png = match render(state, &w, pdf, page, dpi).await? {
        Ok(p) => p,
        Err(m) => return Ok(ToolResult::error(m)),
    };
    Ok(ToolResult {
        content: vec![
            json!({
                "type": "image",
                "data": base64::engine::general_purpose::STANDARD.encode(&png),
                "mimeType": "image/png",
            }),
            json!({"type": "text", "text": format!(
                "{specimen} [{variant}] page {page} of {}, class {} at {}.",
                r.pages, class.slug, docs::short(&r.commit)
            )}),
        ],
        is_error: false,
    })
}

async fn set_document_class(
    state: &SharedState,
    caller: &Caller,
    args: &Value,
) -> ApiResult<ToolResult> {
    let doc = docs::load(state, caller, need(args, "document")?).await?;
    let class = need(args, "class")?.to_string();
    let author = caller.author(state, None);
    let bad = |e: anyhow::Error| AppError::new(StatusCode::BAD_REQUEST, format!("{e:#}"));
    if args.get("update").and_then(Value::as_bool).unwrap_or(false) {
        crate::classes::update_locks(state, &doc, author, &caller.name, Some(&class))
            .await
            .map_err(bad)?;
    } else {
        let r = arg(args, "ref").filter(|r| !r.is_empty()).unwrap_or("main");
        let dc = args
            .get("documentclass")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        crate::classes::set_class(state, &doc, author, &caller.name, &class, r, dc)
            .await
            .map_err(bad)?;
    }
    let doc = db::get_document(&state.db, &doc.id).await?.unwrap_or(doc);
    let cs = crate::classes::doc_classes(state, &doc).await?;
    let lines: Vec<String> = cs
        .iter()
        .map(|c| {
            format!(
                "{} = {}{}",
                c.name,
                c.r#ref,
                c.commit
                    .as_deref()
                    .map(|x| format!(" (pinned {})", docs::short(x)))
                    .unwrap_or_default()
            )
        })
        .collect();
    Ok(ToolResult::text(format!(
        "{} now uses: {}. compile builds it with the class mounted at /classes.",
        doc.slug,
        lines.join(", ")
    )))
}

async fn release_class(
    state: &SharedState,
    caller: &Caller,
    args: &Value,
) -> ApiResult<ToolResult> {
    let class = crate::classes::routes::load_class(state, caller, need(args, "class")?).await?;
    let req = texdojo_api::ReleaseClass {
        version: need(args, "version")?.to_string(),
        commit: None,
        note: arg(args, "note").map(str::to_string),
    };
    crate::classes::routes::request_release(state, caller, &class, &req).await?;
    Ok(ToolResult::text(format!(
        "Asked the owner to release {} v{} at {}. They approve it in the editor.",
        class.slug,
        req.version.trim().trim_start_matches('v'),
        class.head.as_deref().map(docs::short).unwrap_or("its head")
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        assert_eq!(work_path("main.tex").ok().as_deref(), Some("main.tex"));
        assert_eq!(
            work_path("/work/figs/a.png").ok().as_deref(),
            Some("figs/a.png")
        );
        assert_eq!(work_path("./a/b.tex").ok().as_deref(), Some("a/b.tex"));
        assert_eq!(work_path("/work").ok().as_deref(), Some(""));
        assert!(work_path("../etc/passwd").is_err());
        assert!(work_path("/etc/passwd").is_err());
        assert!(work_path(".git/config").is_err());
    }

    #[test]
    fn log_pages() {
        assert_eq!(
            pages_from_log("...\nOutput written on main.pdf (12 pages, 345678 bytes).\n"),
            Some(12)
        );
        assert_eq!(pages_from_log("nothing"), None);
    }

    #[test]
    fn clipping() {
        let s = "é".repeat(MAX_TEXT);
        let c = clip(&s);
        assert!(c.len() < s.len());
        assert!(c.contains("bytes cut"));
    }

    #[test]
    fn tool_names() {
        assert!(exists("shell"));
        assert!(exists("locate"));
        assert!(!exists("rm_rf"));
        assert_eq!(definitions().len(), 20);
    }
}
