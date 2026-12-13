//! The boards API:
//!
//! - `GET    /documents/{id}/boards[?rev=]`: the document's boards
//! - `POST   /documents/{id}/boards[?dry_run=true]`: a new board, empty or from a figure
//! - `DELETE /documents/{id}/boards/{name}`
//! - `POST   /documents/{id}/boards/{name}/build[?rev=]`: build it (ndjson events)
//! - `GET    /documents/{id}/boards/{name}/build[?rev=]`: its kept build's snippets
//! - `GET    /documents/{id}/boards/{name}/pdf[?rev=&page=]`: that build's cropped PDF
//! - `GET    /documents/{id}/boards/{name}/synctex[?rev=]`: its SyncTeX, gzipped
//! - `POST   /documents/{id}/boards/{name}/promote`: put a snippet into the linked figure
//!
//! Creating, deleting and promoting commit on main, so only the owner can (agents do
//! the same in their working copy, through MCP or `texdojo board` in a session);
//! `dry_run` works out the change without committing, for the editor, which applies
//! it to its open buffers so Undo works.

use axum::extract::{Path, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use git2::Oid;
use serde::Deserialize;
use texdojo_api::{
    Board, BoardCreated, FileText, NewBoard, PromoteRequest, PromoteResult, SnippetBuild,
};

use super::{build, text, PromoteError};
use crate::api::{bad, event_stream, ApiResult, AppError};
use crate::auth::Caller;
use crate::db::DocRow;
use crate::docs::{self, with_repo};
use crate::gitrepo::{self, NewFile};
use crate::SharedState;

#[derive(Deserialize, Default)]
pub struct RevQuery {
    rev: Option<String>,
}

#[derive(Deserialize, Default)]
pub struct CreateQuery {
    #[serde(default)]
    dry_run: bool,
}

#[derive(Deserialize, Default)]
pub struct PdfQuery {
    rev: Option<String>,
    page: Option<u32>,
}

fn check_name(name: &str) -> ApiResult<()> {
    if text::valid_name(name) {
        Ok(())
    } else {
        Err(bad(format!("{name:?} is not a board name")))
    }
}

async fn resolve(state: &SharedState, d: &DocRow, rev: Option<String>) -> ApiResult<Oid> {
    with_repo(state, &d.id, move |repo| match rev {
        Some(r) => gitrepo::resolve(repo, &r),
        None => gitrepo::head(repo)?.ok_or_else(|| anyhow::anyhow!("the document has no commits")),
    })
    .await
    .map_err(|e| bad(format!("{e:#}")))
}

/// Every board at `commit`: (name, text).
pub async fn boards_at(
    state: &SharedState,
    doc_id: &str,
    commit: Oid,
) -> anyhow::Result<Vec<(String, String)>> {
    with_repo(state, doc_id, move |repo| {
        let mut out = Vec::new();
        for path in gitrepo::list_files(repo, Some(commit))?.keys() {
            if let Some(name) = text::name_of_path(path) {
                if let Some(b) = gitrepo::read_file(repo, commit, path)? {
                    out.push((name.to_string(), String::from_utf8_lossy(&b).into_owned()));
                }
            }
        }
        Ok(out)
    })
    .await
}

/// Reads files of the document at `commit`, for the planners.
async fn files_at(
    state: &SharedState,
    doc_id: &str,
    commit: Oid,
    paths: Vec<String>,
) -> anyhow::Result<std::collections::HashMap<String, String>> {
    with_repo(state, doc_id, move |repo| {
        let mut m = std::collections::HashMap::new();
        for p in paths {
            if let Some(b) = gitrepo::read_file(repo, commit, &p)? {
                m.insert(p, String::from_utf8_lossy(&b).into_owned());
            }
        }
        Ok(m)
    })
    .await
}

/// Every text file of the document at `commit` (boards are small; documents too).
async fn all_text(
    state: &SharedState,
    doc_id: &str,
    commit: Oid,
) -> anyhow::Result<std::collections::HashMap<String, String>> {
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

/// One commit on main with `writes` and `deletes`, by the owner.
#[allow(clippy::too_many_arguments)]
async fn commit_main(
    state: &SharedState,
    caller: &Caller,
    d: &DocRow,
    base: Oid,
    writes: Vec<FileText>,
    deletes: Vec<String>,
    message: String,
    trailers: Vec<(String, String)>,
) -> ApiResult<Oid> {
    if !caller.is_owner() {
        return Err(AppError::new(
            StatusCode::FORBIDDEN,
            "agents change boards in their working copy (MCP tools or `texdojo board` in a session)",
        ));
    }
    let lock = state.doc_lock(&d.id);
    let _g = lock.lock().await;
    let mut author = caller.author(state, None);
    author.trailers.extend(trailers);
    let files: Vec<NewFile> = writes
        .into_iter()
        .map(|f| NewFile {
            path: f.path,
            data: f.text.into_bytes(),
            executable: false,
        })
        .collect();
    let c = with_repo(
        state,
        &d.id,
        move |repo| -> anyhow::Result<Result<Oid, String>> {
            let head = gitrepo::head(repo)?;
            if head != Some(base) {
                return Ok(Err(
                    "the document changed while this was worked out; try again".to_string(),
                ));
            }
            let tree = gitrepo::apply_changes(repo, head, &files, &deletes)?;
            Ok(Ok(gitrepo::commit(
                repo,
                gitrepo::MAIN,
                head,
                &[base],
                tree,
                &author,
                &message,
            )?))
        },
    )
    .await?
    .map_err(|m| AppError::new(StatusCode::CONFLICT, m))?;
    docs::after_commit(state, &d.id, c, &caller.name).await?;
    Ok(c)
}

pub async fn list(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    Query(q): Query<RevQuery>,
) -> ApiResult<Json<Vec<Board>>> {
    let d = docs::load(&state, &c, &id).await?;
    if d.head.is_none() {
        return Ok(Json(vec![]));
    }
    let commit = resolve(&state, &d, q.rev).await?;
    let boards = boards_at(&state, &d.id, commit).await?;
    Ok(Json(
        boards.iter().map(|(n, t)| super::board_of(n, t)).collect(),
    ))
}

pub async fn create(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    Query(q): Query<CreateQuery>,
    Json(req): Json<NewBoard>,
) -> ApiResult<Json<BoardCreated>> {
    let d = docs::load(&state, &c, &id).await?;
    let commit = resolve(&state, &d, None).await?;
    let existing: Vec<String> = boards_at(&state, &d.id, commit)
        .await?
        .into_iter()
        .map(|b| b.0)
        .collect();
    let files = all_text(&state, &d.id, commit).await?;
    let (name, board) =
        super::plan_new(&d.main, &req, &existing, |p| files.get(p).cloned()).map_err(bad)?;
    let path = text::board_path(&name);
    let commit = if q.dry_run {
        None
    } else {
        Some(
            commit_main(
                &state,
                &c,
                &d,
                commit,
                vec![FileText {
                    path: path.clone(),
                    text: board.clone(),
                }],
                vec![],
                format!("New snippet board {name}"),
                vec![("Texdojo-Board".into(), name.clone())],
            )
            .await?
            .to_string(),
        )
    };
    Ok(Json(BoardCreated {
        board: super::board_of(&name, &board),
        commit,
        text: board,
    }))
}

pub async fn remove(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path((id, name)): Path<(String, String)>,
) -> ApiResult<Json<serde_json::Value>> {
    check_name(&name)?;
    let d = docs::load(&state, &c, &id).await?;
    let commit = resolve(&state, &d, None).await?;
    let path = text::board_path(&name);
    let has = files_at(&state, &d.id, commit, vec![path.clone()]).await?;
    if has.is_empty() {
        return Err(AppError::new(
            StatusCode::NOT_FOUND,
            format!("there is no board {name}"),
        ));
    }
    let c2 = commit_main(
        &state,
        &c,
        &d,
        commit,
        vec![],
        vec![path],
        format!("Delete snippet board {name}"),
        vec![("Texdojo-Board".into(), name.clone())],
    )
    .await?;
    let _ = std::fs::remove_dir_all(build::results_dir(&state, &d.id, &name));
    Ok(Json(serde_json::json!({ "commit": c2.to_string() })))
}

pub async fn start_build(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path((id, name)): Path<(String, String)>,
    Query(q): Query<RevQuery>,
) -> ApiResult<Response> {
    check_name(&name)?;
    let d = docs::load(&state, &c, &id).await?;
    let commit = resolve(&state, &d, q.rev).await?;
    let rx = build::start(state.clone(), d, name, commit).await?;
    Ok(event_stream(rx))
}

pub async fn result(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path((id, name)): Path<(String, String)>,
    Query(q): Query<RevQuery>,
) -> ApiResult<Json<SnippetBuild>> {
    check_name(&name)?;
    let d = docs::load(&state, &c, &id).await?;
    let commit = match q.rev {
        Some(r) => Some(resolve(&state, &d, Some(r)).await?.to_string()),
        None => None,
    };
    build::kept(&state, &d.id, &name, commit.as_deref())
        .map(|(b, _)| Json(b))
        .ok_or_else(|| {
            AppError::new(
                StatusCode::NOT_FOUND,
                format!("board {name} has no kept build; build it first"),
            )
        })
}

pub async fn pdf(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path((id, name)): Path<(String, String)>,
    Query(q): Query<PdfQuery>,
) -> ApiResult<Response> {
    check_name(&name)?;
    let d = docs::load(&state, &c, &id).await?;
    let commit = match q.rev {
        Some(r) => Some(resolve(&state, &d, Some(r)).await?.to_string()),
        None => None,
    };
    let (built, path) = build::kept(&state, &d.id, &name, commit.as_deref()).ok_or_else(|| {
        AppError::new(
            StatusCode::NOT_FOUND,
            format!("board {name} has no kept build; build it first"),
        )
    })?;
    let pdf = tokio::fs::read(&path)
        .await
        .map_err(|_| AppError::new(StatusCode::NOT_FOUND, "the board's PDF is no longer kept"))?;
    let (out, title) = match q.page {
        None => (pdf, format!("{} - {name}", d.title)),
        Some(p) => {
            let s = built
                .snippets
                .iter()
                .find(|s| s.page == Some(p))
                .ok_or_else(|| {
                    AppError::new(StatusCode::NOT_FOUND, format!("no snippet on page {p}"))
                })?;
            let title = if s.title.is_empty() {
                format!("{name} - snippet {p}")
            } else {
                s.title.clone()
            };
            let one = tokio::task::spawn_blocking(move || crate::snippets::page_pdf(&pdf, p))
                .await
                .map_err(|e| bad(format!("{e:#}")))?
                .map_err(|e| bad(format!("{e:#}")))?;
            (one, title)
        }
    };
    let file = texdojo_api::pdf_file_name(&title, &name);
    Ok((
        [
            (header::CONTENT_TYPE, "application/pdf".to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("inline; filename=\"{}\"", file.replace('"', "")),
            ),
        ],
        out,
    )
        .into_response())
}

/// The kept build's SyncTeX (gzipped), for clicks between the board's pages and its source.
pub async fn synctex(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path((id, name)): Path<(String, String)>,
    Query(q): Query<RevQuery>,
) -> ApiResult<Response> {
    check_name(&name)?;
    let d = docs::load(&state, &c, &id).await?;
    let commit = match q.rev {
        Some(r) => Some(resolve(&state, &d, Some(r)).await?.to_string()),
        None => None,
    };
    let (built, _) = build::kept(&state, &d.id, &name, commit.as_deref()).ok_or_else(|| {
        AppError::new(
            StatusCode::NOT_FOUND,
            format!("board {name} has no kept build"),
        )
    })?;
    let path =
        build::results_dir(&state, &d.id, &name).join(format!("{}.synctex.gz", built.commit));
    let data = tokio::fs::read(&path)
        .await
        .map_err(|_| AppError::new(StatusCode::NOT_FOUND, "no SyncTeX for this build"))?;
    Ok((
        [(header::CONTENT_TYPE, "application/gzip".to_string())],
        data,
    )
        .into_response())
}

pub async fn promote(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path((id, name)): Path<(String, String)>,
    Json(req): Json<PromoteRequest>,
) -> ApiResult<Json<PromoteResult>> {
    check_name(&name)?;
    let d = docs::load(&state, &c, &id).await?;
    let commit = resolve(&state, &d, None).await?;
    let files = all_text(&state, &d.id, commit).await?;
    let board = files
        .get(&text::board_path(&name))
        .cloned()
        .ok_or_else(|| AppError::new(StatusCode::NOT_FOUND, format!("there is no board {name}")))?;
    let (changes, message) = super::plan_promote(&name, &board, &req.snippet, req.force, |p| {
        files.get(p).cloned()
    })
    .map_err(|e| match e {
        PromoteError::Bad(m) => bad(m),
        PromoteError::Drift(m) => AppError::new(StatusCode::CONFLICT, m),
    })?;
    let commit = if req.dry_run {
        None
    } else {
        Some(
            commit_main(
                &state,
                &c,
                &d,
                commit,
                changes.clone(),
                vec![],
                message.clone(),
                vec![("Texdojo-Promote".into(), format!("{name}: {}", req.snippet))],
            )
            .await?
            .to_string(),
        )
    };
    Ok(Json(PromoteResult {
        changes,
        commit,
        message,
    }))
}
