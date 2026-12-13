//! Documents: creation, syncs that commit, restores, metadata, and migration from
//! the earlier per-environment workspaces.

use std::io::Read;

use anyhow::{bail, Context, Result};
use axum::http::StatusCode;
use git2::Oid;
use texdojo_api::{
    safe_rel_path, slugify, valid_slug, CreateDocument, Document, Engine, ShellEscape, SyncHeader,
    SyncResult, SYNC_HEADER,
};
use tracing::{info, warn};

use crate::api::{ApiResult, AppError};
use crate::auth::Caller;
use crate::db::{self, DocRow};
use crate::gitrepo::{self, NewFile, MAIN};
use crate::manifest::{self, Manifest};
use crate::workspace::Owner;
use crate::SharedState;

pub const ARTICLE_TEMPLATE: &str = r"\documentclass{article}
\usepackage{fontspec}

\title{Untitled}
\author{}

\begin{document}
\maketitle

Start writing here.

\end{document}
";

pub fn owner_ids(state: &SharedState) -> Owner {
    Owner(state.cfg.run_ids())
}

pub fn repo_path(state: &SharedState, id: &str) -> std::path::PathBuf {
    state.cfg.doc_dir(id).join("repo.git")
}

/// Runs blocking git work on a document's repository.
pub async fn with_repo<T: Send + 'static>(
    state: &SharedState,
    id: &str,
    f: impl FnOnce(&git2::Repository) -> Result<T> + Send + 'static,
) -> Result<T> {
    let path = repo_path(state, id);
    tokio::task::spawn_blocking(move || {
        let repo = gitrepo::open(&path)?;
        f(&repo)
    })
    .await?
}

pub fn check_main(main: &str) -> ApiResult<()> {
    if safe_rel_path(main).is_none() || !main.ends_with(".tex") {
        return Err(AppError::new(
            StatusCode::BAD_REQUEST,
            format!("main file must be a relative .tex path, got {main:?}"),
        ));
    }
    Ok(())
}

fn check_tags(tags: &[String]) -> ApiResult<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    for t in tags {
        let t = t.trim().to_lowercase();
        if t.is_empty() || t.len() > 40 || t.chars().any(|c| c.is_control() || c == ',') {
            return Err(AppError::new(
                StatusCode::BAD_REQUEST,
                format!("invalid tag {t:?}"),
            ));
        }
        if !out.contains(&t) {
            out.push(t);
        }
    }
    if out.len() > 30 {
        return Err(AppError::new(StatusCode::BAD_REQUEST, "at most 30 tags"));
    }
    Ok(out)
}

/// Loads a document the caller may open, by id or slug.
pub async fn load(state: &SharedState, caller: &Caller, key: &str) -> ApiResult<DocRow> {
    let doc = db::get_document(&state.db, key)
        .await?
        .ok_or_else(AppError::not_found)?;
    if !caller.may_open(&doc) {
        return Err(AppError::not_found());
    }
    Ok(doc)
}

pub async fn to_api(state: &SharedState, d: &DocRow) -> Result<Document> {
    Ok(Document {
        id: d.id.clone(),
        slug: d.slug.clone(),
        title: d.title.clone(),
        tags: d.tags(),
        engine: d.engine(),
        main: d.main.clone(),
        head: d.head.clone(),
        created_at: d.created_at.clone(),
        updated_at: d.updated_at.clone(),
        archived: d.archived,
        last_editor: d.last_editor.clone(),
        last_build: db::last_build(&state.db, &d.id, false)
            .await?
            .map(|b| b.summary()),
        last_good_build: db::last_build(&state.db, &d.id, true)
            .await?
            .map(|b| b.summary()),
        packages: d.packages(),
        shell_escape: ShellEscape {
            requested: d.shell_escape_requested,
            approved: d.shell_escape_approved,
        },
        ssh: state.cfg.ssh_line(&d.slug),
        kind: d.kind.clone(),
    })
}

async fn unique_slug(state: &SharedState, wanted: &str) -> Result<String> {
    if !db::slug_taken(&state.db, wanted).await? {
        return Ok(wanted.to_string());
    }
    for n in 2..1000 {
        let base: String = wanted.chars().take(36).collect();
        let s = format!("{}-{n}", base.trim_end_matches('-'));
        if !db::slug_taken(&state.db, &s).await? {
            return Ok(s);
        }
    }
    bail!("no free slug for {wanted:?}")
}

/// Records a new main-line head: metadata from its `texdojo.toml`, last editor, mirror push.
pub async fn after_commit(
    state: &SharedState,
    doc_id: &str,
    head: Oid,
    editor: &str,
) -> Result<()> {
    let id = doc_id.to_string();
    let m = with_repo(state, &id, move |repo| {
        gitrepo::read_file(repo, head, manifest::FILE)
    })
    .await?;
    let manifest = match Manifest::from_file(m.as_deref()) {
        Ok(m) => m,
        Err(e) => {
            warn!(doc = doc_id, "ignoring broken texdojo.toml: {e:#}");
            Manifest::default()
        }
    };
    db::set_head(
        &state.db,
        doc_id,
        &head.to_string(),
        editor,
        &manifest.hash(),
        &manifest.packages(),
        manifest.shell_escape,
        manifest.kind(),
    )
    .await?;
    crate::events::head_moved(state, doc_id, &head.to_string(), editor);
    let _ = state.mirror_tx.send(doc_id.to_string());
    Ok(())
}

/// Files for a new document from a template.
async fn template_files(
    state: &SharedState,
    caller: &Caller,
    template: Option<&str>,
    main: &str,
) -> ApiResult<Vec<NewFile>> {
    match template.unwrap_or("article") {
        "article" => Ok(vec![NewFile {
            path: main.to_string(),
            data: ARTICLE_TEMPLATE.as_bytes().to_vec(),
            executable: false,
        }]),
        "snippets" => {
            let f = |path: &str, text: String| NewFile {
                path: path.to_string(),
                data: text.into_bytes(),
                executable: false,
            };
            Ok(vec![
                f(main, crate::snippets::TEMPLATE_SNIPPETS.into()),
                f("preamble.tex", crate::snippets::TEMPLATE_PREAMBLE.into()),
                f(
                    manifest::FILE,
                    crate::snippets::template_manifest(&state.cfg.snippets_class),
                ),
            ])
        }
        "empty" => Ok(vec![]),
        other => {
            let src = load(state, caller, other).await.map_err(|_| {
                AppError::new(
                    StatusCode::BAD_REQUEST,
                    format!(
                        "unknown template {other:?}: use article, snippets, empty, or a document's slug"
                    ),
                )
            })?;
            let Some(head) = src.head.clone() else {
                return Ok(vec![]);
            };
            Ok(with_repo(state, &src.id, move |repo| {
                let mut files = Vec::new();
                gitrepo::for_each_file(repo, Oid::from_str(&head)?, |p, d, x| {
                    files.push(NewFile {
                        path: p.to_string(),
                        data: d.to_vec(),
                        executable: x,
                    });
                    Ok(())
                })?;
                Ok(files)
            })
            .await?)
        }
    }
}

pub async fn create(
    state: &SharedState,
    caller: &Caller,
    req: CreateDocument,
) -> ApiResult<DocRow> {
    caller.require_owner()?;
    let title = req.title.trim().to_string();
    if title.is_empty() || title.len() > 200 {
        return Err(AppError::new(
            StatusCode::BAD_REQUEST,
            "title must be 1-200 characters",
        ));
    }
    let main = req.main.clone().unwrap_or_else(|| {
        if req.template.as_deref() == Some("snippets") {
            crate::snippets::DEFAULT_FILE.into()
        } else {
            "main.tex".into()
        }
    });
    check_main(&main)?;
    let tags = check_tags(&req.tags)?;
    let wanted = req.slug.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let files = template_files(state, caller, req.template.as_deref(), &main).await?;
    let slug = match wanted {
        Some(s) => {
            if !valid_slug(s) {
                return Err(AppError::new(
                    StatusCode::BAD_REQUEST,
                    "slug must be 1-40 characters of a-z, 0-9 and -",
                ));
            }
            if db::slug_taken(&state.db, s).await? {
                return Err(AppError::new(
                    StatusCode::CONFLICT,
                    format!("slug {s:?} is taken"),
                ));
            }
            s.to_string()
        }
        None => {
            // A copied document's text says more than its title alone.
            let copied = !matches!(
                req.template.as_deref(),
                None | Some("article") | Some("empty") | Some("snippets")
            );
            let content = copied
                .then(|| files.iter().find(|f| f.path == main))
                .flatten()
                .map(|f| String::from_utf8_lossy(&f.data).into_owned());
            let base =
                crate::agent::naming::suggest_slug(state, &caller.id, &title, content.as_deref())
                    .await
                    .unwrap_or_else(|| slugify(&title));
            unique_slug(state, &base).await?
        }
    };

    let id = db::new_id();
    let now = db::now();
    let row = DocRow {
        id: id.clone(),
        slug,
        title: title.clone(),
        tags: db::tags_json(&tags),
        engine: req.engine.unwrap_or_default().as_str().to_string(),
        main,
        head: None,
        manifest_hash: String::new(),
        packages: "[]".into(),
        shell_escape_requested: false,
        shell_escape_approved: false,
        last_editor: None,
        created_at: now.clone(),
        updated_at: now,
        archived: false,
        kind: texdojo_api::KIND_DOCUMENT.into(),
    };
    let dir = state.cfg.doc_dir(&id);
    let own = owner_ids(state);
    let author = caller.author(state, None);
    let head = tokio::task::spawn_blocking(move || -> Result<Oid> {
        crate::workspace::create_dir(&dir, own)?;
        for sub in ["build", "pdfs", "sessions"] {
            crate::workspace::create_dir(&dir.join(sub), own)?;
        }
        let repo = gitrepo::init(&dir.join("repo.git"))?;
        let tree = gitrepo::tree_from_files(&repo, &files)?;
        gitrepo::commit(
            &repo,
            MAIN,
            None,
            &[],
            tree,
            &author,
            &format!("Create {title}"),
        )
    })
    .await??;
    db::insert_document(&state.db, &row).await?;
    after_commit(state, &id, head, &caller.name).await?;
    Ok(db::get_document(&state.db, &id).await?.unwrap_or(row))
}

/// Reads a sync upload: the header and the files.
fn read_upload(body: &[u8]) -> Result<(SyncHeader, Vec<NewFile>)> {
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(body));
    let mut header = SyncHeader::default();
    let mut files = Vec::new();
    for entry in archive.entries().context("reading upload")? {
        let mut entry = entry.context("reading upload")?;
        let path = entry.path()?.to_string_lossy().into_owned();
        let kind = entry.header().entry_type();
        if kind.is_dir() {
            continue;
        }
        if path == SYNC_HEADER {
            let mut s = String::new();
            entry.read_to_string(&mut s)?;
            header = serde_json::from_str(&s).context("reading the sync header")?;
            continue;
        }
        if !kind.is_file() {
            bail!("{path}: only regular files can be uploaded");
        }
        let Some(rel) = safe_rel_path(&path) else {
            bail!("{path}: invalid path");
        };
        let executable = entry
            .header()
            .mode()
            .map(|m| m & 0o111 != 0)
            .unwrap_or(false);
        let mut data = Vec::new();
        entry.read_to_end(&mut data)?;
        files.push(NewFile {
            path: texdojo_api::wire_path(&rel),
            data,
            executable,
        });
    }
    for d in &header.delete {
        if safe_rel_path(d).is_none() {
            bail!("{d}: invalid path");
        }
    }
    Ok((header, files))
}

/// A sync from the CLI: the uploaded files and deletions become one commit on the
/// main line, if its base is still the head.
pub async fn sync(
    state: &SharedState,
    caller: &Caller,
    doc: &DocRow,
    body: bytes::Bytes,
) -> ApiResult<SyncResult> {
    if !caller.is_owner() {
        return Err(AppError::new(
            StatusCode::FORBIDDEN,
            "agents change documents through sessions, not direct syncs",
        ));
    }
    let (header, files) = tokio::task::spawn_blocking(move || read_upload(&body))
        .await?
        .map_err(|e| AppError::new(StatusCode::BAD_REQUEST, format!("{e:#}")))?;
    let lock = state.doc_lock(&doc.id);
    let _guard = lock.lock().await;
    let author = caller.author(state, None);
    let base = header.base.clone();
    let message = header
        .message
        .clone()
        .filter(|m| !m.trim().is_empty())
        .unwrap_or_else(|| "Save".into());
    let (written, deleted) = (files.len(), header.delete.len());
    let deletes = header.delete.clone();
    let outcome = with_repo(state, &doc.id, move |repo| -> Result<std::result::Result<(Oid, bool), String>> {
        let head = gitrepo::head(repo)?;
        let head_s = head.map(|h| h.to_string());
        if base != head_s {
            return Ok(Err(format!(
                "the document changed on the server since your copy (server has {}, you started from {}); run `texdojo pull` first",
                head_s.as_deref().map(short).unwrap_or("nothing"),
                base.as_deref().map(short).unwrap_or("nothing"),
            )));
        }
        let tree = gitrepo::apply_changes(repo, head, &files, &deletes)?;
        if let Some(h) = head {
            if gitrepo::tree_of(repo, h)? == tree {
                return Ok(Ok((h, false)));
            }
        }
        let parents: Vec<Oid> = head.into_iter().collect();
        let c = gitrepo::commit(repo, MAIN, head, &parents, tree, &author, &message)?;
        Ok(Ok((c, true)))
    })
    .await?;
    let (commit, committed) = outcome.map_err(|m| AppError::new(StatusCode::CONFLICT, m))?;
    if committed {
        after_commit(state, &doc.id, commit, &caller.name).await?;
    }
    Ok(SyncResult {
        written,
        deleted,
        commit: Some(commit.to_string()),
        committed,
    })
}

pub fn short(sha: &str) -> &str {
    &sha[..sha.len().min(10)]
}

/// Makes a new main-line commit holding the files of `rev`.
pub async fn restore(
    state: &SharedState,
    caller: &Caller,
    doc: &DocRow,
    rev: &str,
) -> ApiResult<Oid> {
    caller.require_owner()?;
    let lock = state.doc_lock(&doc.id);
    let _guard = lock.lock().await;
    let author = caller.author(state, None);
    let rev = rev.to_string();
    let head = with_repo(state, &doc.id, move |repo| -> Result<Oid> {
        let target = gitrepo::resolve(repo, &rev)?;
        let head = gitrepo::head(repo)?;
        let tree = gitrepo::tree_of(repo, target)?;
        let parents: Vec<Oid> = head.into_iter().collect();
        gitrepo::commit(
            repo,
            MAIN,
            head,
            &parents,
            tree,
            &author,
            &format!("Restore {}", short(&target.to_string())),
        )
    })
    .await
    .map_err(|e| AppError::new(StatusCode::BAD_REQUEST, format!("{e:#}")))?;
    after_commit(state, &doc.id, head, &caller.name).await?;
    Ok(head)
}

/// Moves the legacy per-environment workspaces (milestones 1-5) into documents.
/// Each environment keeps its id, so a folder's saved CLI state still finds it.
pub async fn migrate_legacy(state: &SharedState) -> Result<()> {
    let envs = db::legacy_envs(&state.db).await?;
    if envs.is_empty() {
        return Ok(());
    }
    let owner = crate::auth::owner(state).await;
    let author = owner.author(state, None);
    for env in envs {
        let src = state.cfg.data_dir.join("envs").join(&env.id);
        let dir = state.cfg.doc_dir(&env.id);
        let main = env.main.clone();
        let own = owner_ids(state);
        let a = author.clone();
        let name = env.name.clone();
        let head = tokio::task::spawn_blocking(move || -> Result<Oid> {
            let stem = texdojo_api::main_stem(&main).to_string();
            let mut files = Vec::new();
            if src.is_dir() {
                for entry in walkdir::WalkDir::new(&src).follow_links(false).min_depth(1) {
                    let entry = entry?;
                    if !entry.file_type().is_file() {
                        continue;
                    }
                    let rel = texdojo_api::wire_path(entry.path().strip_prefix(&src)?);
                    if texdojo_api::is_build_artifact(&rel, &stem)
                        || texdojo_api::always_ignored(&rel)
                        || rel.contains(".texdojo-upload-")
                    {
                        continue;
                    }
                    files.push(NewFile {
                        path: rel,
                        data: std::fs::read(entry.path())?,
                        executable: false,
                    });
                }
            }
            crate::workspace::create_dir(&dir, own)?;
            for sub in ["build", "pdfs", "sessions"] {
                crate::workspace::create_dir(&dir.join(sub), own)?;
            }
            let repo = match gitrepo::open(&dir.join("repo.git")) {
                Ok(r) => r,
                Err(_) => gitrepo::init(&dir.join("repo.git"))?,
            };
            if let Some(h) = gitrepo::head(&repo)? {
                return Ok(h);
            }
            let tree = gitrepo::tree_from_files(&repo, &files)?;
            gitrepo::commit(&repo, MAIN, None, &[], tree, &a, &format!("Import {name}"))
        })
        .await??;

        let slug = unique_slug(
            state,
            &slugify(env.name.split('/').next().unwrap_or(&env.name)),
        )
        .await?;
        if db::get_document(&state.db, &env.id).await?.is_none() {
            let now = db::now();
            db::insert_document(
                &state.db,
                &DocRow {
                    id: env.id.clone(),
                    slug: slug.clone(),
                    title: env.name.clone(),
                    tags: "[]".into(),
                    engine: Engine::parse(&env.engine)
                        .unwrap_or_default()
                        .as_str()
                        .into(),
                    main: env.main.clone(),
                    head: None,
                    manifest_hash: String::new(),
                    packages: "[]".into(),
                    shell_escape_requested: false,
                    shell_escape_approved: false,
                    last_editor: None,
                    created_at: env.created_at.clone(),
                    updated_at: now,
                    archived: false,
                    kind: texdojo_api::KIND_DOCUMENT.into(),
                },
            )
            .await?;
        }
        after_commit(state, &env.id, head, &owner.name).await?;
        db::delete_legacy_env(&state.db, &env.id).await?;
        // Keep the old folder aside rather than deleting anything.
        let old = state.cfg.data_dir.join("envs").join(&env.id);
        if old.exists() {
            let aside = state.cfg.data_dir.join("envs-migrated");
            let _ = std::fs::create_dir_all(&aside);
            let _ = std::fs::rename(&old, aside.join(&env.id));
        }
        info!(id = %env.id, %slug, "migrated environment {:?} into a document", env.name);
    }
    Ok(())
}
