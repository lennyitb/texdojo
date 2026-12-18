//! Documents: creation, syncs that commit, restores, metadata, and migration from
//! the earlier per-environment workspaces.

use std::io::Read;

use anyhow::{bail, Context, Result};
use axum::http::StatusCode;
use git2::Oid;
use texdojo_api::{
    safe_rel_path, slugify, upload_path, valid_slug, CreateDocument, Document, Engine, ShellEscape,
    SyncHeader, SyncResult, SYNC_HEADER,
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
    // Classes: lock new [classes] entries; push class documents to their GitHub repos.
    if !manifest.classes.is_empty() || editor != "texdojo" {
        crate::classes::spawn_relock(state, doc_id);
    }
    if editor != "github" {
        crate::classes::github::kick(state, doc_id);
    }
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
    create_with(state, caller, req, None).await
}

/// Creates a document, from `files` when given instead of the request's template.
pub async fn create_with(
    state: &SharedState,
    caller: &Caller,
    req: CreateDocument,
    given: Option<Vec<NewFile>>,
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
    let files = match given {
        Some(f) => f,
        None => template_files(state, caller, req.template.as_deref(), &main).await?,
    };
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
        let Some(rel) = upload_path(&path) else {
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
        if upload_path(d).is_none() {
            bail!("{d}: invalid path");
        }
    }
    Ok((header, files))
}

/// How long a rolling autosave commit keeps absorbing later autosaves.
pub const AUTOSAVE_ROLL_MINS: i64 = 10;

/// What a sync does to the main line.
enum SyncOutcome {
    /// The base is stale and the upload clashes with the head.
    Refused(String),
    /// The upload changes nothing.
    Unchanged(Oid),
    Committed {
        commit: Oid,
        merged: bool,
        rolled: bool,
    },
}

/// A sync from the CLI or the editor: the uploaded files and deletions become one
/// commit on the main line.
///
/// - A stale base is refused with 409, unless the header asks to `merge`: then the
///   upload is three-way merged with the head, and only a same-line clash is refused.
/// - An `autosave` replaces the head instead of stacking on it when the head is the
///   document's rolling autosave commit and nothing else has seen it yet: no build,
///   tag or session branch holds it, no manual save sealed it, and it is younger than
///   [`AUTOSAVE_ROLL_MINS`]. A manual save folds into such a commit too, then seals it.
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
    let mut author = caller.author(state, None);
    let base = header.base.clone();
    let autosave = header.autosave;
    let merge = header.merge;
    let message = header.message.clone().filter(|m| !m.trim().is_empty());
    let (written, deleted) = (files.len(), header.delete.len());
    let deletes = header.delete.clone();

    // The rolling autosave commit, if one is still open and is the head.
    let head_now = doc.head.clone();
    let rolling = match db::get_autosave(&state.db, &doc.id).await? {
        Some(a) if !a.sealed && Some(&a.commit_sha) == head_now.as_ref() => {
            let young = db::parse_time(&a.since)
                .map(|t| {
                    time::OffsetDateTime::now_utc() - t
                        < time::Duration::minutes(AUTOSAVE_ROLL_MINS)
                })
                .unwrap_or(false);
            let built = db::commit_built(&state.db, &doc.id, &a.commit_sha).await?;
            (young && !built).then_some(a)
        }
        _ => None,
    };
    let roll_commit = rolling
        .as_ref()
        .and_then(|a| Oid::from_str(&a.commit_sha).ok());
    if autosave {
        author.trailers.push(("Autosave".into(), "true".into()));
    }
    let outcome = with_repo(state, &doc.id, move |repo| -> Result<SyncOutcome> {
        let head = gitrepo::head(repo)?;
        let head_s = head.map(|h| h.to_string());
        let mut merged = false;
        let tree = if base == head_s {
            gitrepo::apply_changes(repo, head, &files, &deletes)?
        } else {
            let base_commit = base
                .as_deref()
                .and_then(|b| Oid::from_str(b).ok())
                .filter(|b| repo.find_commit(*b).is_ok());
            let refused = || {
                format!(
                    "the document changed on the server since your copy (server has {}, you started from {}); run `texdojo pull` first",
                    head_s.as_deref().map(short).unwrap_or("nothing"),
                    base.as_deref().map(short).unwrap_or("nothing"),
                )
            };
            let (Some(b), Some(h), true) = (base_commit, head, merge) else {
                return Ok(SyncOutcome::Refused(refused()));
            };
            let ours = gitrepo::apply_changes(repo, Some(b), &files, &deletes)?;
            match gitrepo::merge_tree_ids(
                repo,
                gitrepo::tree_of(repo, b)?,
                ours,
                gitrepo::tree_of(repo, h)?,
            )? {
                Ok(t) => {
                    merged = true;
                    t
                }
                Err(paths) => {
                    return Ok(SyncOutcome::Refused(format!(
                        "your changes clash with newer changes on the server in: {}; pull first",
                        paths.join(", ")
                    )))
                }
            }
        };
        let Some(h) = head else {
            let msg = message.unwrap_or_else(|| "Save".into());
            let c = gitrepo::commit(repo, MAIN, None, &[], tree, &author, &msg)?;
            return Ok(SyncOutcome::Committed { commit: c, merged, rolled: false });
        };
        if gitrepo::tree_of(repo, h)? == tree {
            return Ok(SyncOutcome::Unchanged(h));
        }
        // Replace the rolling autosave commit when nothing else holds it.
        let roll = roll_commit == Some(h) && !gitrepo::is_shared(repo, h)?;
        let parents: Vec<Oid> = if roll {
            repo.find_commit(h)?.parent_ids().collect()
        } else {
            vec![h]
        };
        let from = match parents.first() {
            Some(p) => Some(gitrepo::tree_of(repo, *p)?),
            None => None,
        };
        let msg = if autosave || roll {
            let paths = gitrepo::changed_paths(repo, from, tree)?;
            let mut m = edit_message(&paths);
            if autosave {
                m.push_str(" (autosave)");
            }
            m
        } else {
            message.unwrap_or_else(|| "Save".into())
        };
        let c = gitrepo::commit(repo, MAIN, Some(h), &parents, tree, &author, &msg)?;
        Ok(SyncOutcome::Committed { commit: c, merged, rolled: roll })
    })
    .await?;
    let (commit, committed, merged, rolled) = match outcome {
        SyncOutcome::Refused(m) => return Err(AppError::new(StatusCode::CONFLICT, m)),
        SyncOutcome::Unchanged(h) => (h, false, false, false),
        SyncOutcome::Committed {
            commit,
            merged,
            rolled,
        } => (commit, true, merged, rolled),
    };
    if committed {
        let since = match (&rolling, rolled) {
            (Some(a), true) => a.since.clone(),
            _ => db::now(),
        };
        // An autosave opens (or keeps) the rolling commit; a manual save seals it.
        db::set_autosave(&state.db, &doc.id, &commit.to_string(), &since, !autosave).await?;
        after_commit(state, &doc.id, commit, &caller.name).await?;
    } else if !autosave {
        db::seal_autosave(&state.db, &doc.id).await?;
    }
    Ok(SyncResult {
        written,
        deleted,
        commit: Some(commit.to_string()),
        committed,
        merged,
        rolled,
    })
}

/// "Edit a.tex, b.tex" for a list of changed paths, shortened past three.
fn edit_message(paths: &[String]) -> String {
    match paths.len() {
        0 => "Edit".into(),
        1..=3 => format!("Edit {}", paths.join(", ")),
        n => format!("Edit {}, {} and {} more", paths[0], paths[1], n - 2),
    }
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

#[cfg(test)]
pub(crate) mod autosave_tests {
    use super::*;
    use texdojo_api::CreateDocument;

    thread_local!(static DOC: std::cell::RefCell<String> = Default::default());
    fn doc() -> String {
        DOC.with(|c| c.borrow().clone())
    }

    pub(crate) fn upload(header: &SyncHeader, files: &[(&str, &str)]) -> bytes::Bytes {
        let mut b = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        let mut add = |path: &str, data: &[u8]| {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            b.append_data(&mut h, path, data).unwrap();
        };
        add(
            SYNC_HEADER,
            serde_json::to_string(header).unwrap().as_bytes(),
        );
        for (p, d) in files {
            add(p, d.as_bytes());
        }
        bytes::Bytes::from(b.into_inner().unwrap().finish().unwrap())
    }

    async fn save(
        state: &SharedState,
        owner: &Caller,
        base: &str,
        autosave: bool,
        merge: bool,
        files: &[(&str, &str)],
    ) -> ApiResult<SyncResult> {
        let d = db::get_document(&state.db, &doc()).await.unwrap().unwrap();
        let h = SyncHeader {
            base: Some(base.into()),
            autosave,
            merge,
            ..Default::default()
        };
        sync(state, owner, &d, upload(&h, files)).await
    }

    async fn parents(state: &SharedState, c: &str) -> Vec<String> {
        let c = Oid::from_str(c).unwrap();
        with_repo(state, &doc(), move |r| {
            Ok(r.find_commit(c)?
                .parent_ids()
                .map(|p| p.to_string())
                .collect())
        })
        .await
        .unwrap()
    }

    async fn text(state: &SharedState, c: &str, path: &'static str) -> String {
        let c = Oid::from_str(c).unwrap();
        let b = with_repo(state, &doc(), move |r| gitrepo::read_file(r, c, path))
            .await
            .unwrap()
            .unwrap();
        String::from_utf8(b).unwrap()
    }

    #[tokio::test]
    async fn comment_threads_save_with_the_document() {
        let (state, _dir) = crate::test_state(|_| {}).await;
        let owner = crate::auth::owner(&state).await;
        let d = create(
            &state,
            &owner,
            CreateDocument {
                title: "Roll".into(),
                slug: Some("roll".into()),
                engine: None,
                main: None,
                tags: vec![],
                template: Some("empty".into()),
            },
        )
        .await
        .unwrap_or_else(|_| panic!("create"));
        DOC.with(|c| *c.borrow_mut() = d.id.clone());
        let threads = [
            ("main.tex", "new\n"),
            (texdojo_api::COMMENTS, "{\"threads\":[]}\n"),
        ];
        let base = d.head.clone().unwrap();
        let r = save(&state, &owner, &base, true, true, &threads)
            .await
            .unwrap_or_else(|e| panic!("{e:?}"));
        let commit = r.commit.unwrap();
        assert_eq!(
            text(&state, &commit, texdojo_api::COMMENTS).await,
            threads[1].1
        );
        let other = [(".texdojo/env.json", "{}")];
        assert!(save(&state, &owner, &commit, true, true, &other)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn autosaves_roll_until_seen_and_stale_saves_merge() {
        let (state, _dir) = crate::test_state(|_| {}).await;
        let owner = crate::auth::owner(&state).await;
        let d = create(
            &state,
            &owner,
            CreateDocument {
                title: "Roll".into(),
                slug: Some("roll".into()),
                engine: None,
                main: None,
                tags: vec![],
                template: Some("empty".into()),
            },
        )
        .await
        .unwrap_or_else(|_| panic!("create"));
        DOC.with(|c| *c.borrow_mut() = d.id.clone());
        let c0 = d.head.clone().unwrap();
        let lines = "a\nb\nc\nd\ne\nf\ng\nh\n";

        // A first autosave stacks; the next replaces it.
        let r1 = save(&state, &owner, &c0, true, true, &[("x.tex", lines)])
            .await
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert!(r1.committed && !r1.rolled);
        let c1 = r1.commit.unwrap();
        assert_eq!(parents(&state, &c1).await, vec![c0.clone()]);
        let r2 = save(
            &state,
            &owner,
            &c1,
            true,
            true,
            &[("x.tex", "A\nb\nc\nd\ne\nf\ng\nh\n")],
        )
        .await
        .unwrap_or_else(|e| panic!("{e:?}"));
        assert!(r2.rolled);
        let c2 = r2.commit.unwrap();
        assert_eq!(parents(&state, &c2).await, vec![c0.clone()]);

        // A stale save (based on the replaced commit) merges with the head.
        let r3 = save(
            &state,
            &owner,
            &c1,
            true,
            true,
            &[("x.tex", "a\nb\nc\nd\ne\nf\ng\nH\n")],
        )
        .await
        .unwrap_or_else(|e| panic!("{e:?}"));
        assert!(r3.merged && r3.rolled);
        let c3 = r3.commit.unwrap();
        assert_eq!(text(&state, &c3, "x.tex").await, "A\nb\nc\nd\ne\nf\ng\nH\n");

        // Without `merge` a stale base is still refused; a same-line clash always is.
        assert!(save(&state, &owner, &c1, true, false, &[("x.tex", "z\n")])
            .await
            .is_err());
        assert!(save(
            &state,
            &owner,
            &c1,
            true,
            true,
            &[("x.tex", "q\nb\nc\nd\ne\nf\ng\nh\n")]
        )
        .await
        .is_err());

        // A tag seals it: the next autosave stacks.
        let c3o = Oid::from_str(&c3).unwrap();
        with_repo(&state, &doc(), move |r| gitrepo::tag(r, "v1", c3o))
            .await
            .unwrap();
        let r4 = save(
            &state,
            &owner,
            &c3,
            true,
            true,
            &[("x.tex", "A\nB\nc\nd\ne\nf\ng\nH\n")],
        )
        .await
        .unwrap_or_else(|e| panic!("{e:?}"));
        assert!(!r4.rolled);
        let c4 = r4.commit.unwrap();
        assert_eq!(parents(&state, &c4).await, vec![c3.clone()]);

        // A manual save folds into the open autosave, then seals it.
        let r5 = save(
            &state,
            &owner,
            &c4,
            false,
            true,
            &[("x.tex", "A\nB\nC\nd\ne\nf\ng\nH\n")],
        )
        .await
        .unwrap_or_else(|e| panic!("{e:?}"));
        assert!(r5.rolled);
        let c5 = r5.commit.unwrap();
        assert_eq!(parents(&state, &c5).await, vec![c3.clone()]);
        let r6 = save(
            &state,
            &owner,
            &c5,
            true,
            true,
            &[("x.tex", "A\nB\nC\nD\ne\nf\ng\nH\n")],
        )
        .await
        .unwrap_or_else(|e| panic!("{e:?}"));
        assert!(!r6.rolled);
        assert_eq!(parents(&state, r6.commit.as_ref().unwrap()).await, vec![c5]);
    }
}
