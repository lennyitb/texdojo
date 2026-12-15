//! HTTP routes for classes, specimens and a document's `[classes]`.

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{header, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use texdojo_api::{
    ClassInfo, CreateClass, CreateDocument, DocClass, GithubLink, GithubRequest, GithubResolve,
    LinkClass, ReleaseClass, SetClass, SpecimenBuildRequest, SpecimenInfo, SpecimenResult,
    UpdateClasses,
};

use crate::api::{ApiResult, AppError};
use crate::auth::Caller;
use crate::db::{self, DocRow};
use crate::docs::{self, with_repo};
use crate::gitrepo;
use crate::SharedState;

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/classes", get(list).post(create))
        .route("/classes/link", post(link_repo))
        .route("/classes/{name}", get(one))
        .route(
            "/classes/{name}/github",
            post(github_link).delete(github_unlink),
        )
        .route("/classes/{name}/github/sync", post(github_sync))
        .route("/classes/{name}/github/resolve", post(github_resolve))
        .route("/classes/{name}/release", post(release))
        .route(
            "/classes/{name}/release-requests/{rid}",
            axum::routing::delete(dismiss_request),
        )
        .route("/classes/{name}/specimens", get(specimen_list))
        .route("/classes/{name}/specimens/build", post(specimen_build))
        .route("/classes/{name}/specimens/results", get(specimen_results))
        .route(
            "/classes/{name}/specimens/{variant}/{specimen}/pdf",
            get(specimen_pdf),
        )
        .route("/specimens", get(shelf))
        .route(
            "/documents/{id}/classes",
            get(doc_classes).post(doc_set_class),
        )
        .route("/documents/{id}/classes/update", post(doc_update))
}

fn bad(msg: impl Into<String>) -> AppError {
    AppError::new(StatusCode::BAD_REQUEST, msg)
}

/// A class document the caller may open.
pub async fn load_class(state: &SharedState, caller: &Caller, name: &str) -> ApiResult<DocRow> {
    let d = docs::load(state, caller, name).await?;
    if !d.is_class() {
        return Err(AppError::new(
            StatusCode::NOT_FOUND,
            format!("{name} is not a class document"),
        ));
    }
    Ok(d)
}

async fn list(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
) -> ApiResult<Json<Vec<ClassInfo>>> {
    let mut all = super::list(&state).await?;
    if !c.is_owner() {
        all.retain(|i| {
            c.documents
                .iter()
                .any(|d| d == "*" || d == &i.document_id || d == &i.name)
        });
    }
    Ok(Json(all))
}

async fn one(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(name): Path<String>,
) -> ApiResult<Json<ClassInfo>> {
    let d = load_class(&state, &c, &name).await?;
    let all = db::list_documents(&state.db, false).await?;
    Ok(Json(super::info(&state, &d, &all).await?))
}

/// Makes a class document (and its GitHub repo when asked).
pub async fn create_class(
    state: &SharedState,
    caller: &Caller,
    req: &CreateClass,
) -> ApiResult<ClassInfo> {
    let name = req.name.trim().to_string();
    if !crate::manifest::valid_class_name(&name) {
        return Err(bad("a class name is 1-40 of a-z, 0-9 and -"));
    }
    if db::slug_taken(&state.db, &name).await? {
        return Err(AppError::new(
            StatusCode::CONFLICT,
            format!("a document named {name} already exists"),
        ));
    }
    let from = req.from.clone().unwrap_or_else(|| "article".into());
    let files = match from.as_str() {
        "article" | "blank" => super::templates::files(&name, &from),
        other => {
            let src = load_class(state, caller, other).await.map_err(|_| {
                bad(format!(
                    "start from article, blank or a class document, not {other:?}"
                ))
            })?;
            let head = src
                .head
                .clone()
                .and_then(|h| git2::Oid::from_str(&h).ok())
                .ok_or_else(|| bad("that class has no commits yet"))?;
            let files = with_repo(state, &src.id, move |repo| {
                let mut v = Vec::new();
                gitrepo::for_each_file(repo, head, |p, d, x| {
                    v.push(gitrepo::NewFile {
                        path: p.to_string(),
                        data: d.to_vec(),
                        executable: x,
                    });
                    Ok(())
                })?;
                Ok(v)
            })
            .await?;
            let mut files = super::templates::renamed(files, other, &name);
            if !files.iter().any(|f| f.path == crate::manifest::FILE) {
                files.extend(
                    super::templates::files(&name, "article")
                        .into_iter()
                        .filter(|f| f.path == crate::manifest::FILE),
                );
            }
            if !files.iter().any(|f| f.path == "CLASS.md") {
                files.extend(
                    super::templates::files(&name, "article")
                        .into_iter()
                        .filter(|f| f.path == "CLASS.md"),
                );
            }
            files
        }
    };
    let main = if files.iter().any(|f| f.path == "test.tex") {
        "test.tex".to_string()
    } else {
        files
            .iter()
            .find(|f| f.path.ends_with(".tex") && !f.path.contains('/'))
            .map(|f| f.path.clone())
            .unwrap_or_else(|| "test.tex".into())
    };
    let doc = docs::create_with(
        state,
        caller,
        CreateDocument {
            title: req
                .title
                .clone()
                .filter(|t| !t.trim().is_empty())
                .unwrap_or_else(|| name.clone()),
            slug: Some(name.clone()),
            engine: None,
            main: Some(main),
            tags: vec!["class".into()],
            template: None,
        },
        Some(files),
    )
    .await?;
    db::set_kind(&state.db, &doc.id, texdojo_api::KIND_CLASS).await?;
    let doc = db::get_document(&state.db, &doc.id).await?.unwrap_or(doc);
    let mut note = None;
    if req.github {
        if let Err(e) = super::github::link(state, &doc, None).await {
            note = Some(format!("{e:#}"));
        }
    }
    let all = db::list_documents(&state.db, false).await?;
    let mut info = super::info(state, &doc, &all).await?;
    if let Some(n) = note {
        info.github = Some(GithubLink {
            state: "error".into(),
            detail: Some(n),
            ..Default::default()
        });
    }
    Ok(info)
}

async fn create(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Json(req): Json<CreateClass>,
) -> ApiResult<Json<ClassInfo>> {
    c.require_owner()?;
    Ok(Json(create_class(&state, &c, &req).await?))
}

async fn link_repo(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Json(req): Json<LinkClass>,
) -> ApiResult<Json<ClassInfo>> {
    c.require_owner()?;
    let d = super::github::import(&state, &req.url, req.name.as_deref(), &c.name)
        .await
        .map_err(|e| bad(format!("{e:#}")))?;
    let all = db::list_documents(&state.db, false).await?;
    Ok(Json(super::info(&state, &d, &all).await?))
}

async fn github_link(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(name): Path<String>,
    Json(req): Json<GithubRequest>,
) -> ApiResult<Json<GithubLink>> {
    c.require_owner()?;
    let d = load_class(&state, &c, &name).await?;
    Ok(Json(
        super::github::link(&state, &d, req.repo.as_deref())
            .await
            .map_err(|e| bad(format!("{e:#}")))?,
    ))
}

async fn github_unlink(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(name): Path<String>,
) -> ApiResult<StatusCode> {
    c.require_owner()?;
    let d = load_class(&state, &c, &name).await?;
    db::delete_class_remote(&state.db, &d.id).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn github_sync(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(name): Path<String>,
) -> ApiResult<Json<Option<GithubLink>>> {
    let d = load_class(&state, &c, &name).await?;
    let _ = super::github::sync_one(&state, &d.id).await;
    Ok(Json(super::github::link_info(&state, &d.id).await?))
}

async fn github_resolve(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(name): Path<String>,
    Json(req): Json<GithubResolve>,
) -> ApiResult<Json<Option<GithubLink>>> {
    c.require_owner()?;
    let d = load_class(&state, &c, &name).await?;
    super::github::resolve(&state, &d, &req.take)
        .await
        .map_err(|e| bad(format!("{e:#}")))?;
    Ok(Json(super::github::link_info(&state, &d.id).await?))
}

/// Tags a release. Agents can't: they file a request the owner approves in the editor.
async fn release(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(name): Path<String>,
    Json(req): Json<ReleaseClass>,
) -> ApiResult<Json<ClassInfo>> {
    let d = load_class(&state, &c, &name).await?;
    if c.is_owner() {
        super::release(&state, &d, &req.version, req.commit.as_deref())
            .await
            .map_err(|e| bad(format!("{e:#}")))?;
        // Releasing settles any matching request.
        for r in db::release_requests(&state.db, &d.id).await? {
            let v = req.version.trim().trim_start_matches('v');
            if r.version.trim_start_matches('v') == v {
                db::delete_release_request(&state.db, &d.id, &r.id).await?;
            }
        }
    } else {
        request_release(&state, &c, &d, &req).await?;
    }
    let all = db::list_documents(&state.db, false).await?;
    Ok(Json(super::info(&state, &d, &all).await?))
}

/// Files an agent's release request for the owner.
pub async fn request_release(
    state: &SharedState,
    c: &Caller,
    d: &DocRow,
    req: &ReleaseClass,
) -> ApiResult<()> {
    let v = req.version.trim().trim_start_matches('v').to_string();
    if v.is_empty() || !gitrepo::valid_tag(&format!("v{v}")) {
        return Err(bad("a version looks like 1.2"));
    }
    let commit = match req.commit.clone().or(d.head.clone()) {
        Some(c) => c,
        None => return Err(bad("the class has no commits yet")),
    };
    db::add_release_request(
        &state.db,
        &db::ReleaseRequestRow {
            id: db::new_id(),
            document_id: d.id.clone(),
            version: v,
            commit_sha: commit,
            requested_by: c.name.clone(),
            note: req
                .note
                .clone()
                .unwrap_or_default()
                .chars()
                .take(500)
                .collect(),
            created_at: db::now(),
        },
    )
    .await?;
    crate::events::head_moved(state, &d.id, d.head.as_deref().unwrap_or_default(), &c.name);
    Ok(())
}

async fn dismiss_request(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path((name, rid)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    c.require_owner()?;
    let d = load_class(&state, &c, &name).await?;
    db::delete_release_request(&state.db, &d.id, &rid).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn shelf(State(state): State<SharedState>) -> ApiResult<Json<Vec<SpecimenInfo>>> {
    Ok(Json(super::specimens::shelf(&state, None, &[]).await?))
}

async fn specimen_list(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(name): Path<String>,
) -> ApiResult<Json<Vec<SpecimenInfo>>> {
    let d = load_class(&state, &c, &name).await?;
    let all = db::list_documents(&state.db, false).await?;
    let info = super::info(&state, &d, &all).await?;
    let shelf = super::specimens::shelf(&state, Some(&d), &info.specimens).await?;
    // The class's own list first, in its order; then the rest of the shelf.
    let mut out: Vec<SpecimenInfo> = info
        .specimens
        .iter()
        .filter_map(|n| shelf.iter().find(|s| &s.name == n).cloned())
        .collect();
    for s in shelf {
        if !out.iter().any(|o| o.name == s.name) {
            out.push(s);
        }
    }
    Ok(Json(out))
}

async fn specimen_build(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(name): Path<String>,
    Json(req): Json<SpecimenBuildRequest>,
) -> ApiResult<Json<Vec<SpecimenResult>>> {
    let d = load_class(&state, &c, &name).await?;
    crate::api::require_image(&state).await?;
    Ok(Json(
        super::specimens::build(&state, &d, &req)
            .await
            .map_err(|e| bad(format!("{e:#}")))?,
    ))
}

async fn specimen_results(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(name): Path<String>,
) -> ApiResult<Json<Vec<SpecimenResult>>> {
    let d = load_class(&state, &c, &name).await?;
    Ok(Json(super::specimens::results(&state, &d.id)))
}

async fn specimen_pdf(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path((name, variant, specimen)): Path<(String, String, String)>,
) -> ApiResult<Response> {
    let d = load_class(&state, &c, &name).await?;
    let p = super::specimens::pdf_path(&state, &d.id, &variant, &specimen)
        .ok_or_else(|| bad("invalid specimen or variant"))?;
    let data = tokio::fs::read(&p)
        .await
        .map_err(|_| AppError::new(StatusCode::NOT_FOUND, "not built yet"))?;
    Ok(Response::builder()
        .header(header::CONTENT_TYPE, "application/pdf")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(data))
        .unwrap())
}

async fn doc_classes(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
) -> ApiResult<Json<Vec<DocClass>>> {
    let d = docs::load(&state, &c, &id).await?;
    Ok(Json(super::doc_classes(&state, &d).await?))
}

async fn doc_set_class(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    Json(req): Json<SetClass>,
) -> ApiResult<Json<Vec<DocClass>>> {
    c.require_owner()?;
    let d = docs::load(&state, &c, &id).await?;
    let r = req.r#ref.clone().unwrap_or_else(|| "main".into());
    super::set_class(
        &state,
        &d,
        c.author(&state, None),
        &c.name,
        &req.name,
        &r,
        req.documentclass,
    )
    .await
    .map_err(|e| bad(format!("{e:#}")))?;
    let d = db::get_document(&state.db, &d.id).await?.unwrap_or(d);
    Ok(Json(super::doc_classes(&state, &d).await?))
}

async fn doc_update(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    Json(req): Json<UpdateClasses>,
) -> ApiResult<Json<Vec<DocClass>>> {
    c.require_owner()?;
    let d = docs::load(&state, &c, &id).await?;
    super::update_locks(
        &state,
        &d,
        c.author(&state, None),
        &c.name,
        req.name.as_deref(),
    )
    .await
    .map_err(|e| bad(format!("{e:#}")))?;
    let d = db::get_document(&state.db, &d.id).await?.unwrap_or(d);
    Ok(Json(super::doc_classes(&state, &d).await?))
}
