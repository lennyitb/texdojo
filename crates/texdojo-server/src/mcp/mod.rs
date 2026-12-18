//! The MCP endpoint (Streamable HTTP, stateless JSON responses) at `<base>/mcp`, so
//! any Claude (claude.ai custom connectors, Claude Desktop, Claude Code) can work on
//! documents: list and create them, read and edit files, run a shell in the
//! document's sandbox, compile, look at pages and read the history.
//!
//! Work happens in a per-(document, connection) session like an SSH agent's. Every
//! tool call that changes files is committed and merged into main right away, and
//! the session catches up with main before each call, so several Claudes can work
//! on one document without tracking each other.

pub mod oauth;
pub(crate) mod tools;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Extension, Json, Router};
use serde_json::{json, Value};

use crate::api::ApiResult;
use crate::auth::Caller;
use crate::SharedState;

/// Protocol versions this server speaks, newest first.
const VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

const INSTRUCTIONS: &str = "TeX dojo keeps LaTeX documents, each a git repository with its own sandboxed \
environment (TeX Live, the owner's fonts and classes, packages from the document's texdojo.toml). \
Name a document by its slug (list_documents). File tools and shell work in a private working copy at \
/work inside the document's container, which has no network. Every call that changes files is committed \
under this connection's name and merged into the document's main line immediately, and each call first \
catches up with main, so the owner and other Claudes see your edits at once. Use compile to build with the \
real build (the PDF the owner sees) and view_pdf to look at pages. Prefer edit_file for small changes. \
Build output files (aux, log, pdf) are never committed. Extra packages go in texdojo.toml, then run \
`texdojo deps apply` in the shell.\n\n\
Check your work visually when it matters. The owner watches the document's preview while you work: \
every compile shows there as it runs and each view_pdf call marks the page you're looking at, so \
compile here and not with latexmk in the shell. TeX dojo also builds main once your edits go quiet, \
and if a compile you started fails, your next tool result says so. You decide whether to wait: after \
changes that affect layout (figures, tables, page breaks, a new package or class option), compile and \
view_pdf the pages you changed (110 dpi default; 80 to scan layout, 150 to read a figure's small text), \
looking for what the log can't show: float placement, text in the margin, ?? references, overlapping \
plot labels, bad page breaks. Don't page through the PDF to find your work: compile's result lists \
the pages your changed lines landed on and the figures and tables that moved, view_pdf takes at \
(\"main.tex:412\", a \\label, \"figure 3\") to open the page something is on, and locate says the page \
without rendering, or lists every figure and table with its page. For other changes, compile with wait \
false and carry on; view_pdf waits for a running build. Builds take 10-30 s and run one at a time, so compile at checkpoints, and say \
which pages you checked when you did.\n\n\
Don't hard-wrap LaTeX prose: write each paragraph on one line, however long; the owner's editor wraps \
on screen. Keep meaningful breaks (blank lines between paragraphs, \\\\, one \\item per line, \
\\begin/\\end and sectioning on their own lines, code, tables and math as laid out). When your change \
is committed, prose lines you wrapped anyway are joined (only lines you added; the PDF is unchanged), \
so read a file again before editing text you wrote earlier.\n\n\
Write American English. An edit that adds misspellings or British spellings (colour, organise) to \
a .tex file's prose is refused with the words to fix; a shell call that does is left uncommitted \
until they are fixed. A word meant as written (a name, a part number, a term) goes in texdojo.toml \
under [spell] words = [\"...\"].\n\n\
To try variants of a figure, chart or equation without touching the document, use a snippet board: \
.snippets/<name>.tex, a file of \\snippet{title} variants built with the document's own preamble, \
class and files, each as a small cropped page; the document's build ignores boards. Workflow: \
new_board with the figure's label (its first variant, Original, is the figure as it is; leave it); \
add each variant as its own \\snippet with a title that says what differs, one idea per variant; \
compile with board (about 1 s warm) and fix any snippet that reports errors; look at every variant \
with view_pdf (board, snippet) before reporting; report them by title in a line or two each. \
Only promote_snippet when the owner asked you to pick or named a variant. Lines before the first \
\\snippet are setup for every variant (\\usepackage works there). Don't edit the document while \
working on variants, and don't delete boards you didn't make.\n\n\
Document classes are documents too (list_classes): NAME.cls plus test.tex, a texdojo.toml [class] \
section and CLASS.md, which says how that class is laid out; read it first. To work on a class: edit \
the .cls with the file tools, then compile_specimens (ready-made sample documents: a two-column paper, \
lab report, math, floats, bibliography, front matter, lists and code, a stress test, or any document) \
and view_specimen the pages that changed; errors point at file:line in the class, and a part of a \
specimen that fails in the class is skipped (reported, and boxed in the PDF) so the rest still shows. \
If the class is for a kind of document the built-in specimens don't cover, write your own sample text \
in .specimens/NAME.tex (CLASS.md says how) and build it by name. Variants are option \
sets in [class] options or patch files in .variants/NAME.tex. Documents pick classes with \
set_document_class, which pins a commit; they don't follow later class edits until updated. Ask for a \
release with release_class; only the owner tags it.";

/// Routes outside the bearer-token middleware (they check auth themselves).
pub fn public_routes() -> Router<SharedState> {
    Router::new()
        .route("/mcp", post(handle).get(no_stream).delete(no_session))
        .route(
            "/.well-known/oauth-protected-resource",
            get(oauth::protected_resource),
        )
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(oauth::protected_resource),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(oauth::authorization_server),
        )
        .route(
            "/.well-known/openid-configuration",
            get(oauth::authorization_server),
        )
        .route("/oauth/register", post(oauth::register))
        .route(
            "/oauth/authorize",
            get(oauth::authorize_page).post(oauth::authorize_submit),
        )
        .route("/oauth/token", post(oauth::token))
        .route("/oauth/revoke", post(oauth::revoke))
}

/// Discovery documents at the host root, where RFC 8414 and RFC 9728 put them for a
/// server under a base path (`/.well-known/oauth-authorization-server/texdojo`).
/// The reverse proxy has to send these paths to TeX dojo too.
pub fn root_routes(base: &str) -> Router<SharedState> {
    Router::new()
        .route(
            &format!("/.well-known/oauth-protected-resource{base}/mcp"),
            get(oauth::protected_resource),
        )
        .route(
            &format!("/.well-known/oauth-protected-resource{base}"),
            get(oauth::protected_resource),
        )
        .route(
            &format!("/.well-known/oauth-authorization-server{base}"),
            get(oauth::authorization_server),
        )
        .route(
            &format!("/.well-known/openid-configuration{base}"),
            get(oauth::authorization_server),
        )
}

/// Owner-only management routes, behind the normal API middleware.
pub fn owner_routes() -> Router<SharedState> {
    Router::new()
        .route("/mcp/connections", get(list_connections))
        .route("/mcp/connections/{key}", delete(revoke_connection))
}

async fn list_connections(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
) -> ApiResult<Json<Vec<Value>>> {
    c.require_owner()?;
    Ok(Json(oauth::list_connections(&state).await?))
}

async fn revoke_connection(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(key): Path<String>,
) -> ApiResult<Json<Value>> {
    c.require_owner()?;
    let n = oauth::revoke_connections(&state, &key).await?;
    if n == 0 {
        return Err(crate::api::AppError::new(
            StatusCode::NOT_FOUND,
            "no active connection with that id or name",
        ));
    }
    Ok(Json(json!({ "revoked": n })))
}

async fn no_stream() -> Response {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [(axum::http::header::ALLOW, "POST")],
        "this MCP server answers POST requests only",
    )
        .into_response()
}

async fn no_session() -> Response {
    StatusCode::METHOD_NOT_ALLOWED.into_response()
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

async fn handle(State(state): State<SharedState>, headers: HeaderMap, body: Bytes) -> Response {
    if !state.cfg.mcp {
        return (StatusCode::NOT_FOUND, "MCP is turned off on this server").into_response();
    }
    let Some(caller) = oauth::caller(&state, &headers).await else {
        let given = headers.contains_key(axum::http::header::AUTHORIZATION);
        return oauth::challenge(&state, &headers, given.then_some("invalid_token"));
    };
    let msg: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(rpc_error(Value::Null, -32700, &format!("parse error: {e}"))),
            )
                .into_response()
        }
    };
    match msg {
        Value::Array(items) => {
            let mut out = Vec::new();
            for m in items {
                if let Some(r) = dispatch(&state, &caller, m).await {
                    out.push(r);
                }
            }
            if out.is_empty() {
                StatusCode::ACCEPTED.into_response()
            } else {
                Json(Value::Array(out)).into_response()
            }
        }
        m => match dispatch(&state, &caller, m).await {
            Some(r) => Json(r).into_response(),
            None => StatusCode::ACCEPTED.into_response(),
        },
    }
}

/// One JSON-RPC message; `None` for notifications and responses.
async fn dispatch(state: &SharedState, caller: &Caller, m: Value) -> Option<Value> {
    let id = m.get("id").cloned();
    let method = m.get("method").and_then(Value::as_str).unwrap_or("");
    let params = m.get("params").cloned().unwrap_or(Value::Null);
    let Some(id) = id else {
        // notifications (initialized, cancelled, ...) need no answer
        return None;
    };
    if method.is_empty() {
        return None;
    }
    let result = match method {
        "initialize" => {
            let asked = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or("");
            let version = VERSIONS
                .iter()
                .find(|v| **v == asked)
                .copied()
                .unwrap_or(VERSIONS[0]);
            json!({
                "protocolVersion": version,
                "capabilities": {"tools": {"listChanged": false}},
                "serverInfo": {
                    "name": "texdojo",
                    "title": "TeX dojo",
                    "version": env!("CARGO_PKG_VERSION"),
                },
                "instructions": format!("{INSTRUCTIONS}{}", crate::style::section(crate::style::guide(state).await.as_deref())),
            })
        }
        "ping" => json!({}),
        "tools/list" => json!({ "tools": tools::definitions() }),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            if !tools::exists(name) {
                return Some(rpc_error(id, -32602, &format!("unknown tool {name:?}")));
            }
            let started = std::time::Instant::now();
            let r = tools::call(state, caller, name, &args).await;
            tracing::info!(
                tool = name,
                identity = %caller.name,
                ok = !r.is_error,
                ms = started.elapsed().as_millis() as u64,
                "MCP tool call"
            );
            r.to_json()
        }
        "resources/list" => json!({ "resources": [] }),
        "resources/templates/list" => json!({ "resourceTemplates": [] }),
        "prompts/list" => json!({ "prompts": [] }),
        _ => {
            return Some(rpc_error(
                id,
                -32601,
                &format!("method not found: {method}"),
            ))
        }
    };
    Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}
