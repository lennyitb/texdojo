//! HTTP API.

use std::convert::Infallible;
use std::sync::atomic::Ordering;

use anyhow::Result;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Extension, Json, Router};
use bollard::container::LogOutput;
use futures_util::StreamExt;
use serde::Deserialize;
use texdojo_api::{
    AddKey, ApiError, BuildRequest, CreateDocument, CreateIdentity, DepsStatus, Document,
    EndResult, Event, ExecRequest, FileList, Health, Identity, IdentityCreated, IdentityKind,
    ImageInfo, RestoreRequest, SaveRequest, SaveResult, SessionStatus, Stream, TagRequest,
    UnwrapRequest, UnwrapResult, UpdateDocument, UpdateIdentity, Version, WhoAmI, NDJSON,
};
use tokio::sync::mpsc;
use tokio_stream::wrappers::UnboundedReceiverStream;
use tower_http::trace::TraceLayer;
use tracing::{info, warn};

use crate::auth::{self, Caller};
use crate::db::{self, DocRow};
use crate::docs::{self, with_repo};
use crate::manifest::{self, Manifest};
use crate::{agent, backup, builds, gitrepo, image, layers, sessions, volumes, SharedState};

#[derive(Debug)]
pub struct AppError(StatusCode, String);

impl AppError {
    pub fn new(code: StatusCode, msg: impl Into<String>) -> Self {
        AppError(code, msg.into())
    }
    pub fn not_found() -> Self {
        Self::new(StatusCode::NOT_FOUND, "no such document")
    }
    pub fn busy() -> Self {
        Self::new(
            StatusCode::CONFLICT,
            "this document is busy with another compile",
        )
    }
    pub fn status(&self) -> StatusCode {
        self.0
    }
    pub fn message(&self) -> &str {
        &self.1
    }
}

impl<E: Into<anyhow::Error>> From<E> for AppError {
    fn from(e: E) -> Self {
        let e = e.into();
        warn!("request failed: {e:#}");
        AppError(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        (self.0, Json(ApiError { error: self.1 })).into_response()
    }
}

pub type ApiResult<T> = Result<T, AppError>;

pub fn router(state: SharedState) -> Router {
    let protected = Router::new()
        .route("/whoami", get(whoami))
        .route("/documents", post(create_doc).get(list_docs))
        .route(
            "/documents/{id}",
            get(get_doc).patch(update_doc).delete(delete_doc),
        )
        .route("/documents/{id}/files", get(list_files).put(put_files))
        .route("/documents/{id}/files/ops", post(file_ops))
        .route("/documents/{id}/archive", get(archive))
        .route("/documents/{id}/versions", get(versions))
        .route("/documents/{id}/diff", get(diff))
        .route("/documents/{id}/tags", post(tag))
        .route("/documents/{id}/unwrap", post(unwrap_text))
        .route("/documents/{id}/restore", post(restore))
        .route("/documents/{id}/builds", post(build).get(list_builds))
        .route(
            "/documents/{id}/builds/{bid}/log",
            get(crate::activity::follow_log),
        )
        .route("/documents/{id}/pdf", get(pdf))
        .route("/documents/{id}/snippets", get(snippets_info))
        .route("/documents/{id}/snippets/pdf", get(snippets_pdf))
        .route(
            "/documents/{id}/boards",
            get(crate::boards::routes::list).post(crate::boards::routes::create),
        )
        .route(
            "/documents/{id}/boards/{name}",
            delete(crate::boards::routes::remove),
        )
        .route(
            "/documents/{id}/boards/{name}/build",
            post(crate::boards::routes::start_build).get(crate::boards::routes::result),
        )
        .route(
            "/documents/{id}/boards/{name}/pdf",
            get(crate::boards::routes::pdf),
        )
        .route(
            "/documents/{id}/boards/{name}/synctex",
            get(crate::boards::routes::synctex),
        )
        .route(
            "/documents/{id}/boards/{name}/promote",
            post(crate::boards::routes::promote),
        )
        .route("/documents/{id}/events", get(crate::events::follow))
        .route("/documents/{id}/output/{*path}", get(get_output))
        .route("/documents/{id}/exec", post(exec))
        .route("/documents/{id}/approve", post(approve))
        .route("/documents/{id}/deps", get(deps_status))
        .route("/documents/{id}/deps/apply", post(deps_apply))
        .route(
            "/documents/{id}/sessions",
            post(open_session).get(doc_sessions),
        )
        .route("/sessions", get(list_sessions))
        .route("/sessions/{sid}", get(get_session))
        .route("/sessions/{sid}/exec", post(session_exec))
        .route("/sessions/{sid}/save", post(session_save))
        .route("/sessions/{sid}/files", axum::routing::put(session_upload))
        .route("/sessions/{sid}/archive", get(session_archive))
        .route("/sessions/{sid}/end", post(session_end))
        .route("/sessions/{sid}/merge", post(session_merge))
        .route("/sessions/{sid}/discard", post(session_discard))
        .route("/identities", get(list_identities).post(create_identity))
        .route(
            "/identities/{id}",
            axum::routing::patch(update_identity).delete(delete_identity),
        )
        .route("/identities/{id}/token", post(rotate_token))
        .route("/keys", get(list_keys).post(add_key))
        .route("/keys/{fp}", delete(delete_key))
        .route("/packages/usage", get(package_usage))
        .route("/image", get(image_status))
        .route("/classes/sync", post(classes_sync))
        .route("/backups/status", get(backup_status))
        .route("/backups/run", post(backup_run))
        .route("/backups/drill", post(backup_drill))
        .route(
            "/agent/credentials",
            get(agent::routes::get_credential)
                .put(agent::routes::put_credential)
                .delete(agent::routes::delete_credential),
        )
        .route(
            "/agent/credentials/test",
            post(agent::routes::test_credential),
        )
        .route("/documents/{id}/agent/runs", post(agent::routes::start_run))
        .route("/agent/runs", get(agent::routes::list_runs))
        .route("/documents/{id}/volumes", get(volumes::list))
        .route(
            "/documents/{id}/volumes/{name}",
            axum::routing::put(volumes::upload_gone)
                .patch(volumes::upload_gone)
                .delete(volumes::eject),
        )
        .route("/documents/{id}/volumes/{name}/serve", get(volumes::serve))
        .route(
            "/documents/{id}/volumes/{name}/answers/{rid}",
            post(volumes::answer),
        )
        .route("/agent/usage", get(agent::routes::usage))
        .route("/agent/runs/{rid}", get(agent::routes::get_run))
        .route("/agent/runs/{rid}/events", get(agent::routes::run_events))
        .route(
            "/agent/runs/{rid}/messages",
            post(agent::routes::run_message),
        )
        .route(
            "/agent/runs/{rid}/interrupt",
            post(agent::routes::run_interrupt),
        )
        .route("/agent/runs/{rid}/stop", post(agent::routes::run_stop))
        .route("/agent/runs/{rid}/model", post(agent::routes::run_model))
        .route("/agent/runs/{rid}/accept", post(agent::routes::run_accept))
        .route("/agent/runs/{rid}/title", post(agent::routes::run_title))
        .route("/agent/runs/{rid}/turns", get(agent::routes::run_turns))
        .route(
            "/agent/runs/{rid}/turns/{turn}/revert",
            post(agent::routes::turn_revert),
        )
        .route(
            "/agent/runs/{rid}/turns/{turn}/reviewed",
            post(agent::routes::turn_reviewed),
        )
        .merge(crate::mcp::owner_routes())
        .merge(crate::classes::routes::routes())
        .merge(crate::spell::routes::routes())
        .layer(DefaultBodyLimit::max(state.cfg.max_upload_bytes))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::middleware,
        ));

    let api = Router::new()
        .route("/healthz", get(health))
        .merge(crate::mcp::public_routes().layer(DefaultBodyLimit::max(16 * 1024 * 1024)))
        .merge(protected)
        .with_state(state.clone());

    let app = if state.cfg.base_path.is_empty() {
        api
    } else {
        Router::new()
            .nest(&state.cfg.base_path, api)
            .merge(crate::mcp::root_routes(&state.cfg.base_path).with_state(state.clone()))
    };
    app.layer(TraceLayer::new_for_http())
}

async fn health() -> Json<Health> {
    Json(Health {
        ok: true,
        version: env!("CARGO_PKG_VERSION").to_string(),
    })
}

async fn whoami(State(state): State<SharedState>, Extension(c): Extension<Caller>) -> Json<WhoAmI> {
    Json(WhoAmI {
        identity: c.id.clone(),
        name: c.name.clone(),
        kind: c.kind,
        ssh: state.cfg.ssh_public_host.as_ref().map(|h| {
            format!(
                "{h}:{} (host key {})",
                state.cfg.ssh_public_port,
                crate::ssh::host_fingerprint(&state).unwrap_or_else(|| "not created yet".into())
            )
        }),
    })
}

pub(crate) fn bad(e: impl std::fmt::Display) -> AppError {
    AppError::new(StatusCode::BAD_REQUEST, e.to_string())
}

// ---------------------------------------------------------------- documents

#[derive(Deserialize, Default)]
struct ListQuery {
    q: Option<String>,
    tag: Option<String>,
    editor: Option<String>,
    #[serde(default)]
    archived: bool,
}

async fn list_docs(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Query(q): Query<ListQuery>,
) -> ApiResult<Json<Vec<Document>>> {
    let needle = q.q.as_deref().map(str::to_lowercase);
    let mut out = Vec::new();
    for d in db::list_documents(&state.db, q.archived).await? {
        if !c.may_open(&d) {
            continue;
        }
        if let Some(n) = &needle {
            if !d.title.to_lowercase().contains(n) && !d.slug.contains(n.as_str()) {
                continue;
            }
        }
        if let Some(t) = &q.tag {
            if !d.tags().iter().any(|x| x.eq_ignore_ascii_case(t)) {
                continue;
            }
        }
        if let Some(e) = &q.editor {
            if d.last_editor.as_deref() != Some(e.as_str()) {
                continue;
            }
        }
        out.push(docs::to_api(&state, &d).await?);
    }
    Ok(Json(out))
}

async fn create_doc(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Json(req): Json<CreateDocument>,
) -> ApiResult<(StatusCode, Json<Document>)> {
    let d = docs::create(&state, &c, req).await?;
    Ok((StatusCode::CREATED, Json(docs::to_api(&state, &d).await?)))
}

async fn get_doc(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
) -> ApiResult<Json<Document>> {
    let d = docs::load(&state, &c, &id).await?;
    Ok(Json(docs::to_api(&state, &d).await?))
}

async fn update_doc(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    Json(req): Json<UpdateDocument>,
) -> ApiResult<Json<Document>> {
    c.require_owner()?;
    let mut d = docs::load(&state, &c, &id).await?;
    if let Some(t) = req.title {
        let t = t.trim().to_string();
        if t.is_empty() || t.len() > 200 {
            return Err(bad("title must be 1-200 characters"));
        }
        d.title = t;
    }
    if let Some(slug) = req.slug {
        let slug = slug.trim().to_string();
        if slug != d.slug {
            if !texdojo_api::valid_slug(&slug) {
                return Err(bad("slug must be 1-40 characters of a-z, 0-9 and -"));
            }
            if db::slug_taken(&state.db, &slug).await? {
                return Err(AppError::new(
                    StatusCode::CONFLICT,
                    format!("slug {slug:?} is taken"),
                ));
            }
            db::rename_slug(&state.db, &d.id, &d.slug, &slug).await?;
            info!(id = %d.id, from = %d.slug, to = %slug, "document renamed");
            d.slug = slug;
        }
    }
    if let Some(tags) = req.tags {
        let tags: Vec<String> = tags
            .iter()
            .map(|t| t.trim().to_lowercase())
            .filter(|t| !t.is_empty())
            .collect();
        if tags.len() > 30 || tags.iter().any(|t| t.len() > 40 || t.contains(',')) {
            return Err(bad("at most 30 tags of up to 40 characters, no commas"));
        }
        d.tags = db::tags_json(&tags);
    }
    if let Some(e) = req.engine {
        d.engine = e.as_str().into();
    }
    if let Some(m) = req.main {
        docs::check_main(&m)?;
        d.main = m;
    }
    if let Some(a) = req.archived {
        d.archived = a;
    }
    db::update_meta(&state.db, &d).await?;
    let d = docs::load(&state, &c, &d.id).await?;
    Ok(Json(docs::to_api(&state, &d).await?))
}

#[derive(Deserialize)]
struct DeleteQuery {
    confirm: Option<String>,
}

async fn delete_doc(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    Query(q): Query<DeleteQuery>,
) -> ApiResult<StatusCode> {
    c.require_owner()?;
    let d = docs::load(&state, &c, &id).await?;
    if !d.archived {
        return Err(AppError::new(
            StatusCode::CONFLICT,
            "archive the document first; deleting is a separate step",
        ));
    }
    if q.confirm.as_deref() != Some(d.slug.as_str()) {
        return Err(bad(format!("confirm with ?confirm={}", d.slug)));
    }
    if !db::list_sessions(&state.db, Some(&d.id), &[SessionStatus::Active])
        .await?
        .is_empty()
    {
        return Err(AppError::new(
            StatusCode::CONFLICT,
            "end the document's sessions first",
        ));
    }
    let _busy = state.try_busy(&d.id).ok_or_else(AppError::busy)?;
    crate::snippets::stop_spare(&state, &d.id).await;
    crate::boards::build::stop_spare(&state, &d.id).await;
    let dir = state.cfg.doc_dir(&d.id);
    tokio::task::spawn_blocking(move || match std::fs::remove_dir_all(&dir) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    })
    .await??;
    db::delete_document(&state.db, &d.id).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize, Default)]
struct RevQuery {
    rev: Option<String>,
}

#[derive(Deserialize, Default)]
struct FilesQuery {
    rev: Option<String>,
    /// Also report files renamed and deleted since this commit.
    since: Option<String>,
}

async fn list_files(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    Query(q): Query<FilesQuery>,
) -> ApiResult<Json<FileList>> {
    let d = docs::load(&state, &c, &id).await?;
    let list = with_repo(&state, &d.id, move |repo| {
        let commit = match q.rev {
            Some(r) => Some(gitrepo::resolve(repo, &r)?),
            None => gitrepo::head(repo)?,
        };
        let (renamed, deleted) = match (&q.since, commit) {
            (Some(s), Some(to)) => {
                crate::fileops::changes_since(repo, gitrepo::resolve(repo, s)?, to)?
            }
            _ => Default::default(),
        };
        Ok(FileList {
            commit: commit.map(|c| c.to_string()),
            files: gitrepo::list_files(repo, commit)?,
            renamed,
            deleted,
        })
    })
    .await
    .map_err(|e| bad(format!("{e:#}")))?;
    Ok(Json(list))
}

async fn put_files(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<Json<texdojo_api::SyncResult>> {
    let d = docs::load(&state, &c, &id).await?;
    Ok(Json(docs::sync(&state, &c, &d, body).await?))
}

/// Renames, deletes and creates files as one commit on main (src/fileops.rs).
async fn file_ops(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    Json(req): Json<texdojo_api::FileOpsRequest>,
) -> ApiResult<Json<texdojo_api::FileOpsResult>> {
    let d = docs::load(&state, &c, &id).await?;
    Ok(Json(crate::fileops::apply(&state, &c, &d, req).await?))
}

async fn archive(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    Query(q): Query<RevQuery>,
) -> ApiResult<Response> {
    let d = docs::load(&state, &c, &id).await?;
    let (commit, data) = with_repo(&state, &d.id, move |repo| {
        let commit = match q.rev {
            Some(r) => gitrepo::resolve(repo, &r)?,
            None => gitrepo::head(repo)?.ok_or_else(|| anyhow::anyhow!("no commits"))?,
        };
        Ok((commit, gitrepo::archive(repo, commit)?))
    })
    .await
    .map_err(|e| bad(format!("{e:#}")))?;
    Ok((
        [
            (header::CONTENT_TYPE, "application/gzip".to_string()),
            (
                header::HeaderName::from_static("x-texdojo-commit"),
                commit.to_string(),
            ),
        ],
        data,
    )
        .into_response())
}

#[derive(Deserialize, Default)]
pub(crate) struct VersionsQuery {
    pub limit: Option<usize>,
    pub author: Option<String>,
    pub rev: Option<String>,
}

pub(crate) async fn versions(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    Query(q): Query<VersionsQuery>,
) -> ApiResult<Json<Vec<Version>>> {
    let d = docs::load(&state, &c, &id).await?;
    let limit = q.limit.unwrap_or(50).clamp(1, 1000);
    let author = q.author.clone();
    let (log, tags, boards) = with_repo(&state, &d.id, move |repo| {
        let from = match q.rev {
            Some(r) => Some(gitrepo::resolve(repo, &r)?),
            None => gitrepo::head(repo)?,
        };
        let Some(from) = from else {
            return Ok((vec![], Default::default(), Default::default()));
        };
        // Walk further when filtering, so the filter still finds up to `limit` matches.
        let walk = if author.is_some() { limit * 20 } else { limit };
        let log = gitrepo::log(repo, from, walk)?;
        let boards: std::collections::HashSet<String> = log
            .iter()
            .filter(|ci| {
                git2::Oid::from_str(&ci.id)
                    .ok()
                    .and_then(|o| gitrepo::only_under(repo, o, ".snippets/").ok())
                    .unwrap_or(false)
            })
            .map(|ci| ci.id.clone())
            .collect();
        Ok((log, gitrepo::tags(repo)?, boards))
    })
    .await
    .map_err(|e| bad(format!("{e:#}")))?;
    let builds = db::list_builds(&state.db, &d.id, 2000).await?;
    let mut out = Vec::new();
    for ci in log {
        let agent = ci.trailers.get("Agent").cloned();
        if let Some(a) = &q.author {
            if &ci.author != a && agent.as_deref() != Some(a.as_str()) {
                continue;
            }
        }
        let b = builds.iter().find(|b| b.commit_sha == ci.id);
        let oid = git2::Oid::from_str(&ci.id)?;
        out.push(Version {
            commit: ci.id.clone(),
            parents: ci.parents,
            author: ci.author,
            agent,
            session: ci.trailers.get("Session").cloned(),
            message: ci
                .message
                .split("\n\n")
                .next()
                .unwrap_or("")
                .trim()
                .to_string(),
            time: db::rfc3339(ci.time),
            tags: tags.get(&oid).cloned().unwrap_or_default(),
            build: b.map(|b| b.status()),
            has_pdf: builds
                .iter()
                .any(|b| b.commit_sha == ci.id && b.pdf_path.is_some()),
            boards_only: boards.contains(&ci.id),
        });
        if out.len() >= limit {
            break;
        }
    }
    Ok(Json(out))
}

#[derive(Deserialize)]
struct DiffQuery {
    from: Option<String>,
    to: Option<String>,
}

async fn diff(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    Query(q): Query<DiffQuery>,
) -> ApiResult<Response> {
    let d = docs::load(&state, &c, &id).await?;
    let text = with_repo(&state, &d.id, move |repo| {
        let to = match q.to {
            Some(r) => gitrepo::resolve(repo, &r)?,
            None => gitrepo::head(repo)?.ok_or_else(|| anyhow::anyhow!("no commits"))?,
        };
        let from = match q.from {
            Some(r) => Some(gitrepo::resolve(repo, &r)?),
            None => repo.find_commit(to)?.parent_ids().next(),
        };
        gitrepo::diff(repo, from, to)
    })
    .await
    .map_err(|e| bad(format!("{e:#}")))?;
    Ok(([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], text).into_response())
}

/// Joins hard-wrapped prose lines in the text the editor sends (`:Unwrap`), the
/// owner's lines included, with the rules of the automatic unwrap (src/unwrap.rs).
/// Nothing is saved: the editor puts the result in its buffer.
async fn unwrap_text(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    Json(req): Json<UnwrapRequest>,
) -> ApiResult<Json<UnwrapResult>> {
    docs::load(&state, &c, &id).await?;
    if !req.path.ends_with(".tex") {
        return Err(bad("only .tex files can be unwrapped"));
    }
    let range = match (req.from, req.to) {
        (None, None) => None,
        (Some(a), Some(b)) if a >= 1 && a <= b => Some((a, b)),
        (Some(a), None) if a >= 1 => Some((a, a)),
        _ => return Err(bad("from and to are 1-based lines, from <= to")),
    };
    Ok(Json(match crate::unwrap::unwrap_range(&req.text, range) {
        Some((text, joined)) => UnwrapResult { text, joined },
        None => UnwrapResult {
            text: req.text,
            joined: 0,
        },
    }))
}

async fn tag(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    Json(req): Json<TagRequest>,
) -> ApiResult<Json<Version>> {
    c.require_owner()?;
    let d = docs::load(&state, &c, &id).await?;
    let name = req.name.clone();
    let commit = with_repo(&state, &d.id, move |repo| {
        let commit = match req.rev {
            Some(r) => gitrepo::resolve(repo, &r)?,
            None => gitrepo::head(repo)?.ok_or_else(|| anyhow::anyhow!("no commits"))?,
        };
        gitrepo::tag(repo, &req.name, commit)?;
        Ok(commit)
    })
    .await
    .map_err(|e| bad(format!("{e:#}")))?;
    let _ = state.mirror_tx.send(d.id.clone());
    let v = versions(
        State(state),
        Extension(c),
        Path(id),
        Query(VersionsQuery {
            limit: Some(1),
            author: None,
            rev: Some(commit.to_string()),
        }),
    )
    .await?
    .0
    .into_iter()
    .next()
    .ok_or_else(|| bad(format!("tagged {name} but could not read it back")))?;
    Ok(Json(v))
}

async fn restore(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    Json(req): Json<RestoreRequest>,
) -> ApiResult<Json<texdojo_api::SyncResult>> {
    let d = docs::load(&state, &c, &id).await?;
    let head = docs::restore(&state, &c, &d, &req.rev).await?;
    Ok(Json(texdojo_api::SyncResult {
        written: 0,
        deleted: 0,
        commit: Some(head.to_string()),
        committed: true,
        merged: false,
        rolled: false,
    }))
}

async fn build(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    body: Option<Json<BuildRequest>>,
) -> ApiResult<Response> {
    let d = docs::load(&state, &c, &id).await?;
    let req = body.map(|Json(r)| r).unwrap_or_default();
    builds::start(state, &c, d, req).await
}

async fn list_builds(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
) -> ApiResult<Json<Vec<texdojo_api::Build>>> {
    let d = docs::load(&state, &c, &id).await?;
    Ok(Json(
        db::list_builds(&state.db, &d.id, 100)
            .await?
            .iter()
            .map(|b| b.to_api())
            .collect(),
    ))
}

/// `inline` with the name both as a plain-ASCII fallback and RFC 5987-encoded.
#[derive(Deserialize)]
struct SnippetPdfQuery {
    rev: Option<String>,
    /// Only this snippet's page, from 1.
    page: Option<u32>,
}

/// A snippet build's result: the commit, its PDF and its snippets.
async fn snippet_build(
    state: &SharedState,
    d: &DocRow,
    rev: Option<String>,
) -> ApiResult<(texdojo_api::SnippetBuild, std::path::PathBuf)> {
    let commit = with_repo(state, &d.id, move |repo| match rev {
        Some(r) => gitrepo::resolve(repo, &r),
        None => gitrepo::head(repo)?.ok_or_else(|| anyhow::anyhow!("no commits")),
    })
    .await
    .map_err(|e| bad(format!("{e:#}")))?
    .to_string();
    let path = crate::snippets::result_path(state, &d.id, &commit);
    let data = tokio::fs::read(&path).await.map_err(|_| {
        AppError::new(
            StatusCode::NOT_FOUND,
            format!(
                "no snippet build kept for {}; build it first",
                docs::short(&commit)
            ),
        )
    })?;
    let built = serde_json::from_slice(&data).map_err(|e| bad(format!("{e:#}")))?;
    let pdf = state
        .cfg
        .doc_dir(&d.id)
        .join("pdfs")
        .join(format!("{commit}.pdf"));
    Ok((built, pdf))
}

async fn snippets_info(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    Query(q): Query<RevQuery>,
) -> ApiResult<Json<texdojo_api::SnippetBuild>> {
    let d = docs::load(&state, &c, &id).await?;
    Ok(Json(snippet_build(&state, &d, q.rev).await?.0))
}

/// The snippet build's (cropped) PDF, or one snippet's page of it with `page`.
async fn snippets_pdf(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    Query(q): Query<SnippetPdfQuery>,
) -> ApiResult<Response> {
    let d = docs::load(&state, &c, &id).await?;
    let (built, path) = snippet_build(&state, &d, q.rev).await?;
    let pdf = tokio::fs::read(&path)
        .await
        .map_err(|_| AppError::new(StatusCode::NOT_FOUND, "the build's PDF is no longer kept"))?;
    let name = match q.page {
        None => texdojo_api::pdf_file_name(&d.title, &d.slug),
        Some(p) => {
            let s = built
                .snippets
                .iter()
                .find(|s| s.page == Some(p))
                .ok_or_else(|| {
                    AppError::new(StatusCode::NOT_FOUND, format!("no snippet on page {p}"))
                })?;
            let n = built
                .snippets
                .iter()
                .position(|x| x.line == s.line)
                .unwrap_or(0)
                + 1;
            let title = if s.title.is_empty() {
                format!("{} - snippet {n}", d.title)
            } else {
                s.title.clone()
            };
            texdojo_api::pdf_file_name(&title, &format!("{}-{n}", d.slug))
        }
    };
    let out = match q.page {
        None => pdf,
        Some(p) => tokio::task::spawn_blocking(move || crate::snippets::page_pdf(&pdf, p))
            .await?
            .map_err(|e| bad(format!("{e:#}")))?,
    };
    drop(built);
    Ok((
        [
            (header::CONTENT_TYPE, "application/pdf".to_string()),
            (header::CONTENT_DISPOSITION, content_disposition(&name)),
        ],
        out,
    )
        .into_response())
}

fn content_disposition(name: &str) -> String {
    let ascii: String = name
        .chars()
        .map(|c| {
            if c.is_ascii() && c != '"' && c != '\\' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let mut enc = String::new();
    for b in name.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            enc.push(b as char);
        } else {
            enc.push_str(&format!("%{b:02X}"));
        }
    }
    format!("inline; filename=\"{ascii}\"; filename*=UTF-8''{enc}")
}

async fn pdf(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    Query(q): Query<RevQuery>,
) -> ApiResult<Response> {
    let d = docs::load(&state, &c, &id).await?;
    let commit = with_repo(&state, &d.id, move |repo| match q.rev {
        Some(r) => gitrepo::resolve(repo, &r),
        None => gitrepo::head(repo)?.ok_or_else(|| anyhow::anyhow!("no commits")),
    })
    .await
    .map_err(|e| bad(format!("{e:#}")))?;
    let path = state
        .cfg
        .doc_dir(&d.id)
        .join("pdfs")
        .join(format!("{commit}.pdf"));
    match tokio::fs::read(&path).await {
        Ok(data) => Ok((
            [
                (header::CONTENT_TYPE, "application/pdf".to_string()),
                (
                    header::CONTENT_DISPOSITION,
                    content_disposition(&texdojo_api::pdf_file_name(&d.title, &d.slug)),
                ),
                (
                    header::HeaderName::from_static("x-texdojo-commit"),
                    commit.to_string(),
                ),
            ],
            data,
        )
            .into_response()),
        Err(_) => Err(AppError::new(
            StatusCode::NOT_FOUND,
            format!(
                "no PDF kept for {}; build it with `texdojo build --rev {}`",
                docs::short(&commit.to_string()),
                docs::short(&commit.to_string())
            ),
        )),
    }
}

async fn get_output(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path((id, path)): Path<(String, String)>,
) -> ApiResult<Response> {
    let d = docs::load(&state, &c, &id).await?;
    let dir = state.cfg.doc_dir(&d.id).join("build");
    let p = path.clone();
    let data = tokio::task::spawn_blocking(move || crate::workspace::read_file(&dir, &p))
        .await?
        .map_err(|e| bad(format!("{e:#}")))?
        .ok_or_else(|| AppError::new(StatusCode::NOT_FOUND, format!("{path} not found")))?;
    let mime = match path.rsplit('.').next().unwrap_or("") {
        "pdf" => "application/pdf",
        "gz" => "application/gzip",
        "json" => "application/json",
        "log" | "tex" | "txt" | "aux" | "bib" | "cls" | "sty" | "blg" => {
            "text/plain; charset=utf-8"
        }
        _ => "application/octet-stream",
    };
    Ok(([(header::CONTENT_TYPE, mime)], data).into_response())
}

/// An NDJSON response fed by `rx`. `X-Accel-Buffering: no` tells nginx to pass it through live.
pub fn event_stream(rx: mpsc::UnboundedReceiver<Event>) -> Response {
    let body = UnboundedReceiverStream::new(rx).map(|ev| {
        let mut line = serde_json::to_vec(&ev).unwrap_or_default();
        line.push(b'\n');
        Ok::<_, Infallible>(Bytes::from(line))
    });
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(NDJSON));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
    (headers, Body::from_stream(body)).into_response()
}

pub fn log_event(out: LogOutput) -> Option<Event> {
    let (stream, bytes) = match out {
        LogOutput::StdOut { message } | LogOutput::Console { message } => (Stream::Stdout, message),
        LogOutput::StdErr { message } => (Stream::Stderr, message),
        LogOutput::StdIn { .. } => return None,
    };
    Some(Event::Log {
        stream,
        text: String::from_utf8_lossy(&bytes).into_owned(),
    })
}

pub async fn require_image(state: &SharedState) -> ApiResult<()> {
    if state.building.load(Ordering::SeqCst) {
        return Err(AppError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "the compile image is being built; try again in a few minutes",
        ));
    }
    if texdojo_runner::image_info(&state.docker, &state.cfg.tex_image)
        .await
        .is_none()
    {
        return Err(AppError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            format!(
                "compile image {} is missing; run `texdojo classes sync` to build it",
                state.cfg.tex_image
            ),
        ));
    }
    Ok(())
}

async fn exec(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    Json(req): Json<ExecRequest>,
) -> ApiResult<Response> {
    let d = docs::load(&state, &c, &id).await?;
    let Some(program) = req.cmd.first() else {
        return Err(bad("empty command"));
    };
    if !state.cfg.exec_allow.iter().any(|p| p == program) {
        return Err(AppError::new(
            StatusCode::FORBIDDEN,
            format!(
                "{program:?} is not allowed; allowed: {}",
                state.cfg.exec_allow.join(", ")
            ),
        ));
    }
    let tex_program = ["lualatex", "pdflatex", "xelatex", "latexmk"].contains(&program.as_str());
    let escapes = |a: &String| {
        a.contains("shell-escape") || a.contains("shell-restricted") || a == "-r" || a == "-e"
    };
    if tex_program && req.cmd.iter().any(escapes) {
        return Err(AppError::new(
            StatusCode::FORBIDDEN,
            "shell escape and latexmk -r/-e are not allowed",
        ));
    }
    builds::exec(state, d, req.cmd).await
}

#[derive(Deserialize, Default)]
struct ApproveBody {
    #[serde(default = "yes")]
    approve: bool,
}

fn yes() -> bool {
    true
}

async fn approve(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    body: Option<Json<ApproveBody>>,
) -> ApiResult<Json<Document>> {
    c.require_owner()?;
    let d = docs::load(&state, &c, &id).await?;
    let approve = body.map(|Json(b)| b.approve).unwrap_or(true);
    if approve && !d.shell_escape_requested {
        return Err(AppError::new(
            StatusCode::CONFLICT,
            "the head's texdojo.toml does not ask for shell escape ([build] shell_escape = true)",
        ));
    }
    db::set_shell_escape_approved(&state.db, &d.id, approve).await?;
    let d = docs::load(&state, &c, &id).await?;
    Ok(Json(docs::to_api(&state, &d).await?))
}

async fn head_manifest(state: &SharedState, d: &DocRow) -> ApiResult<Manifest> {
    let raw = with_repo(state, &d.id, |repo| {
        let Some(h) = gitrepo::head(repo)? else {
            return Ok(None);
        };
        gitrepo::read_file(repo, h, manifest::FILE)
    })
    .await?;
    Manifest::from_file(raw.as_deref()).map_err(|e| bad(format!("{e:#}")))
}

async fn deps_status(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
) -> ApiResult<Json<DepsStatus>> {
    let d = docs::load(&state, &c, &id).await?;
    let m = head_manifest(&state, &d).await?;
    let image = if m.has_packages() {
        layers::tag_for_hash(&state, &m.hash()).await?
    } else {
        state.cfg.tex_image.clone()
    };
    let present = texdojo_runner::image_size(&state.docker, &image)
        .await
        .is_some();
    Ok(Json(DepsStatus {
        manifest_hash: m.hash(),
        packages: m.packages(),
        present,
        // What the packages add, not the whole image with TeX Live.
        size_bytes: layers::layer_size(&state, &image).await,
        image,
    }))
}

async fn deps_apply(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let d = docs::load(&state, &c, &id).await?;
    let m = head_manifest(&state, &d).await?;
    require_image(&state).await?;
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let started = std::time::Instant::now();
        let log_tx = tx.clone();
        let r = layers::image_for(&state, &m, move |l| {
            let _ = log_tx.send(Event::Log {
                stream: Stream::Stdout,
                text: l.to_string(),
            });
        })
        .await;
        let _ = tx.send(match r {
            Ok(img) => {
                let _ = tx.send(Event::Log {
                    stream: Stream::Stdout,
                    text: format!("texdojo: {} runs on {img}\n", d.slug),
                });
                Event::Done {
                    exit_code: Some(0),
                    timed_out: false,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                }
            }
            Err(e) => Event::Error {
                message: format!("{e:#}"),
            },
        });
    });
    Ok(event_stream(rx))
}

async fn package_usage(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
) -> ApiResult<Json<Vec<texdojo_api::PackageUsage>>> {
    c.require_owner()?;
    Ok(Json(layers::usage(&state).await?))
}

// ---------------------------------------------------------------- sessions

async fn open_session(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
) -> ApiResult<(StatusCode, Json<texdojo_api::Session>)> {
    let d = docs::load(&state, &c, &id).await?;
    if d.archived {
        return Err(AppError::new(
            StatusCode::CONFLICT,
            "the document is archived",
        ));
    }
    let s = sessions::open(&state, &c, &d).await?;
    Ok((
        StatusCode::CREATED,
        Json(sessions::to_api(&state, &s).await),
    ))
}

async fn doc_sessions(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
) -> ApiResult<Json<Vec<texdojo_api::Session>>> {
    let d = docs::load(&state, &c, &id).await?;
    let mut out = Vec::new();
    for s in db::list_sessions(&state.db, Some(&d.id), &[]).await? {
        if c.is_owner() || s.identity_id == c.id {
            out.push(sessions::to_api(&state, &s).await);
        }
    }
    Ok(Json(out))
}

#[derive(Deserialize, Default)]
struct SessionsQuery {
    status: Option<String>,
}

async fn list_sessions(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Query(q): Query<SessionsQuery>,
) -> ApiResult<Json<Vec<texdojo_api::Session>>> {
    let statuses: Vec<SessionStatus> = q
        .status
        .as_deref()
        .map(|s| s.split(',').map(SessionStatus::parse).collect())
        .unwrap_or_default();
    let mut out = Vec::new();
    for s in db::list_sessions(&state.db, None, &statuses).await? {
        if c.is_owner() || s.identity_id == c.id {
            out.push(sessions::to_api(&state, &s).await);
        }
    }
    Ok(Json(out))
}

async fn get_session(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(sid): Path<String>,
) -> ApiResult<Json<texdojo_api::Session>> {
    let s = sessions::load(&state, &c, &sid).await?;
    Ok(Json(sessions::to_api(&state, &s).await))
}

async fn session_exec(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(sid): Path<String>,
    Json(req): Json<ExecRequest>,
) -> ApiResult<Response> {
    let (s, live) = sessions::load_active(&state, &c, &sid).await?;
    if req.cmd.is_empty() {
        return Err(bad("empty command"));
    }
    let container = s
        .container_id
        .clone()
        .ok_or_else(|| AppError::new(StatusCode::CONFLICT, "the session has no container"))?;
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let started = std::time::Instant::now();
        let r: Result<i64> = async {
            let mut exec = texdojo_runner::exec_attached(
                &state.docker,
                &container,
                req.cmd,
                &state.cfg.run_user,
                texdojo_runner::WORKDIR,
                false,
                vec![],
            )
            .await?;
            drop(exec.input);
            while let Some(item) = exec.output.next().await {
                live.touch();
                if let Some(ev) = log_event(item?) {
                    let _ = tx.send(ev);
                }
            }
            Ok(texdojo_runner::exec_exit_code(&state.docker, &exec.id)
                .await
                .unwrap_or(-1))
        }
        .await;
        let _ = tx.send(match r {
            Ok(code) => Event::Done {
                exit_code: Some(code),
                timed_out: false,
                elapsed_ms: started.elapsed().as_millis() as u64,
            },
            Err(e) => Event::Error {
                message: format!("{e:#}"),
            },
        });
    });
    Ok(event_stream(rx))
}

async fn session_save(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(sid): Path<String>,
    body: Option<Json<SaveRequest>>,
) -> ApiResult<Json<SaveResult>> {
    let (s, live) = sessions::load_active(&state, &c, &sid).await?;
    let msg = body.and_then(|Json(b)| b.message);
    let _g = live.lock.lock().await;
    let (tip, committed) = sessions::save(&state, &s, msg.as_deref()).await?;
    Ok(Json(SaveResult {
        commit: Some(tip.to_string()),
        committed,
    }))
}

async fn session_upload(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(sid): Path<String>,
    body: Bytes,
) -> ApiResult<Json<texdojo_api::SyncResult>> {
    let (s, _live) = sessions::load_active(&state, &c, &sid).await?;
    let container = s
        .container_id
        .clone()
        .ok_or_else(|| AppError::new(StatusCode::CONFLICT, "the session has no container"))?;
    let (uid, gid) = state.cfg.run_ids().unwrap_or((1000, 1000));
    let (tar, n) =
        tokio::task::spawn_blocking(move || sessions::repack_upload(&body, uid as u64, gid as u64))
            .await?
            .map_err(|e| bad(format!("{e:#}")))?;
    texdojo_runner::upload_tar(&state.docker, &container, texdojo_runner::WORKDIR, tar).await?;
    Ok(Json(texdojo_api::SyncResult {
        written: n,
        deleted: 0,
        commit: s.last_commit.clone(),
        committed: false,
        merged: false,
        rolled: false,
    }))
}

async fn session_archive(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(sid): Path<String>,
) -> ApiResult<Response> {
    let (s, _live) = sessions::load_active(&state, &c, &sid).await?;
    let container = s
        .container_id
        .clone()
        .ok_or_else(|| AppError::new(StatusCode::CONFLICT, "the session has no container"))?;
    let tar =
        texdojo_runner::download_tar(&state.docker, &container, texdojo_runner::WORKDIR, 1 << 30)
            .await?;
    // Re-pack as a gzip of the working copy, without the `work/` prefix.
    let gz = tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
        let mut out = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::default(),
        ));
        let mut archive = tar::Archive::new(&tar[..]);
        for entry in archive.entries()? {
            let mut entry = entry?;
            if !entry.header().entry_type().is_file() {
                continue;
            }
            let path = entry.path()?.to_string_lossy().into_owned();
            let Some((_, rel)) = path.split_once('/') else {
                continue;
            };
            let Some(rel) = texdojo_api::safe_rel_path(rel) else {
                continue;
            };
            let mut data = Vec::new();
            std::io::Read::read_to_end(&mut entry, &mut data)?;
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            h.set_entry_type(tar::EntryType::Regular);
            out.append_data(&mut h, rel, &data[..])?;
        }
        Ok(out.into_inner()?.finish()?)
    })
    .await??;
    Ok(([(header::CONTENT_TYPE, "application/gzip")], gz).into_response())
}

async fn session_end(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(sid): Path<String>,
) -> ApiResult<Json<EndResult>> {
    sessions::load(&state, &c, &sid).await?;
    let (s, outcome) = sessions::end(&state, &sid).await?;
    Ok(Json(EndResult {
        session: sessions::to_api(&state, &s).await,
        outcome,
    }))
}

async fn session_merge(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(sid): Path<String>,
) -> ApiResult<Json<EndResult>> {
    let (s, outcome) = sessions::merge_review(&state, &c, &sid).await?;
    Ok(Json(EndResult {
        session: sessions::to_api(&state, &s).await,
        outcome,
    }))
}

async fn session_discard(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(sid): Path<String>,
) -> ApiResult<Json<EndResult>> {
    let s = sessions::discard(&state, &c, &sid).await?;
    Ok(Json(EndResult {
        session: sessions::to_api(&state, &s).await,
        outcome: "discarded".into(),
    }))
}

// ---------------------------------------------------------------- identities and keys

async fn identity_api(state: &SharedState, r: &db::IdentityRow) -> ApiResult<Identity> {
    Ok(Identity {
        id: r.id.clone(),
        name: r.name.clone(),
        kind: r.kind(),
        documents: r.documents(),
        created_at: r.created_at.clone(),
        keys: db::list_keys(&state.db, Some(&r.id))
            .await?
            .iter()
            .map(|k| k.to_api())
            .collect(),
    })
}

async fn list_identities(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
) -> ApiResult<Json<Vec<Identity>>> {
    c.require_owner()?;
    let mut out = Vec::new();
    for r in db::list_identities(&state.db).await? {
        out.push(identity_api(&state, &r).await?);
    }
    Ok(Json(out))
}

async fn check_scope(state: &SharedState, docs_scope: &[String]) -> ApiResult<Vec<String>> {
    let mut out = Vec::new();
    for d in docs_scope {
        if d == "*" {
            out.push(d.clone());
            continue;
        }
        let doc = db::get_document(&state.db, d)
            .await?
            .ok_or_else(|| bad(format!("no document {d:?}")))?;
        out.push(doc.id);
    }
    Ok(out)
}

async fn add_key_for(state: &SharedState, identity: &str, line: &str) -> ApiResult<db::KeyRow> {
    let (fp, alg, comment, normalized) =
        auth::parse_public_key(line).map_err(|e| bad(format!("{e:#}")))?;
    if let Some(existing) = db::key_by_fingerprint(&state.db, &fp).await? {
        return Err(AppError::new(
            StatusCode::CONFLICT,
            format!("key {fp} is already registered to {}", existing.identity_id),
        ));
    }
    let row = db::KeyRow {
        fingerprint: fp,
        identity_id: identity.to_string(),
        public_key: normalized,
        algorithm: alg,
        comment,
        added_at: db::now(),
    };
    db::insert_key(&state.db, &row).await?;
    Ok(row)
}

async fn create_identity(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Json(req): Json<CreateIdentity>,
) -> ApiResult<(StatusCode, Json<IdentityCreated>)> {
    c.require_owner()?;
    if !auth::valid_name(&req.name) {
        return Err(bad(
            "agent names are 1-40 characters of letters, digits, - _ .",
        ));
    }
    if db::get_identity(&state.db, &req.name).await?.is_some() || req.name == state.cfg.owner_name {
        return Err(AppError::new(
            StatusCode::CONFLICT,
            format!("{:?} already exists", req.name),
        ));
    }
    let scope = check_scope(&state, &req.documents).await?;
    let token = auth::new_token();
    let row = db::IdentityRow {
        id: db::new_id(),
        name: req.name.clone(),
        kind: "agent".into(),
        token_hash: Some(auth::hash_token(&token)),
        documents: serde_json::to_string(&scope)?,
        created_at: db::now(),
    };
    if let Some(k) = &req.ssh_key {
        auth::parse_public_key(k).map_err(|e| bad(format!("{e:#}")))?;
    }
    db::insert_identity(&state.db, &row).await?;
    if let Some(k) = &req.ssh_key {
        add_key_for(&state, &row.id, k).await?;
    }
    Ok((
        StatusCode::CREATED,
        Json(IdentityCreated {
            identity: identity_api(&state, &row).await?,
            token,
        }),
    ))
}

async fn update_identity(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    Json(req): Json<UpdateIdentity>,
) -> ApiResult<Json<Identity>> {
    c.require_owner()?;
    let r = db::get_identity(&state.db, &id)
        .await?
        .ok_or_else(|| AppError::new(StatusCode::NOT_FOUND, "no such identity"))?;
    if r.kind() == IdentityKind::Owner {
        return Err(bad("the owner's scope is every document"));
    }
    if let Some(docs) = req.documents {
        let scope = check_scope(&state, &docs).await?;
        db::set_identity_documents(&state.db, &r.id, &scope).await?;
    }
    let r = db::get_identity(&state.db, &r.id).await?.unwrap_or(r);
    Ok(Json(identity_api(&state, &r).await?))
}

async fn delete_identity(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    c.require_owner()?;
    let r = db::get_identity(&state.db, &id)
        .await?
        .ok_or_else(|| AppError::new(StatusCode::NOT_FOUND, "no such identity"))?;
    if r.kind() == IdentityKind::Owner {
        return Err(bad("the owner cannot be removed"));
    }
    for s in db::list_sessions(&state.db, None, &[SessionStatus::Active]).await? {
        if s.identity_id == r.id {
            let _ = sessions::end(&state, &s.id).await;
        }
    }
    db::delete_identity(&state.db, &r.id).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn rotate_token(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
) -> ApiResult<Json<IdentityCreated>> {
    c.require_owner()?;
    let r = db::get_identity(&state.db, &id)
        .await?
        .ok_or_else(|| AppError::new(StatusCode::NOT_FOUND, "no such identity"))?;
    if r.kind() == IdentityKind::Owner {
        return Err(bad(
            "the owner's token is TEXDOJO_TOKEN in the server's settings",
        ));
    }
    let token = auth::new_token();
    db::set_identity_token(&state.db, &r.id, &auth::hash_token(&token)).await?;
    Ok(Json(IdentityCreated {
        identity: identity_api(&state, &r).await?,
        token,
    }))
}

async fn list_keys(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
) -> ApiResult<Json<Vec<texdojo_api::SshKey>>> {
    let rows = if c.is_owner() {
        db::list_keys(&state.db, None).await?
    } else {
        db::list_keys(&state.db, Some(&c.id)).await?
    };
    Ok(Json(rows.iter().map(|k| k.to_api()).collect()))
}

async fn add_key(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Json(req): Json<AddKey>,
) -> ApiResult<(StatusCode, Json<texdojo_api::SshKey>)> {
    // Only the owner registers keys, for itself or for an agent.
    c.require_owner()?;
    let identity = match &req.identity {
        Some(i) => {
            db::get_identity(&state.db, i)
                .await?
                .ok_or_else(|| AppError::new(StatusCode::NOT_FOUND, "no such identity"))?
                .id
        }
        None => c.id.clone(),
    };
    let row = add_key_for(&state, &identity, &req.public_key).await?;
    Ok((StatusCode::CREATED, Json(row.to_api())))
}

async fn delete_key(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(fp): Path<String>,
) -> ApiResult<StatusCode> {
    c.require_owner()?;
    if db::delete_key(&state.db, &fp).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(AppError::new(StatusCode::NOT_FOUND, "no such key"))
    }
}

// ---------------------------------------------------------------- image and backups

async fn image_status(State(state): State<SharedState>) -> ApiResult<Json<ImageInfo>> {
    let info = texdojo_runner::image_info(&state.docker, &state.cfg.tex_image).await;
    Ok(Json(ImageInfo {
        image: state.cfg.tex_image.clone(),
        present: info.is_some(),
        id: info.as_ref().map(|i| i.0.clone()),
        created: info.map(|i| i.1),
        building: state.building.load(Ordering::SeqCst),
        class_repos: state.cfg.class_repos.clone(),
    }))
}

/// Builds the compile image. The caller must hold the build guard.
pub async fn build_tex_image(state: &SharedState, mut on_line: impl FnMut(&str)) -> Result<()> {
    // Pull the TeX Live base only when it is missing, so a rebuild never moves to a
    // newer TeX Live by surprise. Pin TEXDOJO_BASE_IMAGE to a year tag to be explicit.
    texdojo_runner::ensure_image(&state.docker, &state.cfg.base_image, |l| {
        on_line(&format!("{l}\n"))
    })
    .await?;
    let cfg = state.cfg.clone();
    let (context, _fonts) =
        tokio::task::spawn_blocking(move || image::build_context(&cfg)).await??;
    texdojo_runner::build_image(
        &state.docker,
        &state.cfg.tex_image,
        context,
        &image::build_args(&state.cfg),
        on_line,
    )
    .await
}

async fn classes_sync(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
) -> ApiResult<Response> {
    c.require_owner()?;
    let guard = state
        .try_build()
        .ok_or_else(|| AppError::new(StatusCode::CONFLICT, "an image build is already running"))?;
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let _guard = guard;
        let started = std::time::Instant::now();
        let fonts = image::font_files(&state.cfg.fonts_dir)
            .map(|f| f.len())
            .unwrap_or(0);
        let _ = tx.send(Event::Log {
            stream: Stream::Stdout,
            text: format!(
                "texdojo: building {} from {} with {fonts} font file(s) and class repos: {}\n",
                state.cfg.tex_image,
                state.cfg.base_image,
                if state.cfg.class_repos.is_empty() {
                    "none".to_string()
                } else {
                    state.cfg.class_repos.join(", ")
                }
            ),
        });
        let log_tx = tx.clone();
        let result = build_tex_image(&state, move |line| {
            let _ = log_tx.send(Event::Log {
                stream: Stream::Stdout,
                text: line.to_string(),
            });
        })
        .await;
        let _ = tx.send(match result {
            Ok(()) => Event::Done {
                exit_code: Some(0),
                timed_out: false,
                elapsed_ms: started.elapsed().as_millis() as u64,
            },
            Err(e) => Event::Error {
                message: format!("{e:#}"),
            },
        });
    });
    Ok(event_stream(rx))
}

async fn backup_status(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
) -> ApiResult<Json<texdojo_api::BackupStatus>> {
    c.require_owner()?;
    Ok(Json(backup::status(&state).await?))
}

fn backup_stream(state: SharedState, drill: bool) -> Response {
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let started = std::time::Instant::now();
        let log_tx = tx.clone();
        let mut on_line = move |l: &str| {
            let _ = log_tx.send(Event::Log {
                stream: Stream::Stdout,
                text: l.to_string(),
            });
        };
        let r = if drill {
            backup::drill(&state, &mut on_line).await
        } else {
            backup::snapshot(&state, &mut on_line).await
        };
        let _ = tx.send(match r {
            Ok(msg) => {
                let _ = tx.send(Event::Log {
                    stream: Stream::Stdout,
                    text: format!("texdojo: {msg}\n"),
                });
                Event::Done {
                    exit_code: Some(0),
                    timed_out: false,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                }
            }
            Err(e) => Event::Error {
                message: format!("{e:#}"),
            },
        });
    });
    event_stream(rx)
}

async fn backup_run(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
) -> ApiResult<Response> {
    c.require_owner()?;
    Ok(backup_stream(state, false))
}

async fn backup_drill(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
) -> ApiResult<Response> {
    c.require_owner()?;
    Ok(backup_stream(state, true))
}
