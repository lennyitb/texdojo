//! SQLite metadata. Git is the source of truth for versions; this database holds
//! what git does not (titles, builds, identities, sessions) and fast lookups.

use std::path::Path;

use anyhow::{Context, Result};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::SqlitePool;
use texdojo_api::{BuildStatus, IdentityKind, SessionStatus};

pub async fn open(path: &Path) -> Result<SqlitePool> {
    let opts = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .busy_timeout(std::time::Duration::from_secs(10));
    let pool = SqlitePoolOptions::new()
        .max_connections(4)
        .connect_with(opts)
        .await
        .with_context(|| format!("opening {}", path.display()))?;
    sqlx::migrate!("./migrations").run(&pool).await?;
    Ok(pool)
}

pub fn now() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

pub fn rfc3339(unix: i64) -> String {
    time::OffsetDateTime::from_unix_timestamp(unix)
        .ok()
        .and_then(|t| {
            t.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
        .unwrap_or_default()
}

pub fn parse_time(s: &str) -> Option<time::OffsetDateTime> {
    time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).ok()
}

pub fn new_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

fn json_list(s: &str) -> Vec<String> {
    serde_json::from_str(s).unwrap_or_default()
}

fn to_json(v: &[String]) -> String {
    serde_json::to_string(v).unwrap_or_else(|_| "[]".into())
}

// ---------------------------------------------------------------- documents

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct DocRow {
    pub id: String,
    pub slug: String,
    pub title: String,
    pub tags: String,
    pub engine: String,
    pub main: String,
    pub head: Option<String>,
    pub manifest_hash: String,
    pub packages: String,
    pub shell_escape_requested: bool,
    pub shell_escape_approved: bool,
    pub last_editor: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub archived: bool,
    /// `document` or `snippets`, from the head's `texdojo.toml`; `class` for class
    /// documents, which stay class documents.
    pub kind: String,
}

impl DocRow {
    pub fn is_class(&self) -> bool {
        self.kind == texdojo_api::KIND_CLASS
    }
    pub fn is_snippets(&self) -> bool {
        self.kind == texdojo_api::KIND_SNIPPETS
    }
    pub fn tags(&self) -> Vec<String> {
        json_list(&self.tags)
    }
    pub fn packages(&self) -> Vec<String> {
        json_list(&self.packages)
    }
    pub fn engine(&self) -> texdojo_api::Engine {
        texdojo_api::Engine::parse(&self.engine).unwrap_or_default()
    }
}

pub async fn insert_document(db: &SqlitePool, d: &DocRow) -> Result<()> {
    sqlx::query(
        "INSERT INTO documents (id, slug, title, tags, engine, main, head, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&d.id)
    .bind(&d.slug)
    .bind(&d.title)
    .bind(&d.tags)
    .bind(&d.engine)
    .bind(&d.main)
    .bind(&d.head)
    .bind(&d.created_at)
    .bind(&d.updated_at)
    .execute(db)
    .await?;
    Ok(())
}

/// A document by id or slug.
pub async fn get_document(db: &SqlitePool, key: &str) -> Result<Option<DocRow>> {
    Ok(
        sqlx::query_as("SELECT * FROM documents WHERE id = ? OR slug = ?")
            .bind(key)
            .bind(key)
            .fetch_optional(db)
            .await?,
    )
}

pub async fn list_documents(db: &SqlitePool, archived: bool) -> Result<Vec<DocRow>> {
    Ok(
        sqlx::query_as("SELECT * FROM documents WHERE archived = ? ORDER BY updated_at DESC")
            .bind(archived)
            .fetch_all(db)
            .await?,
    )
}

pub async fn all_documents(db: &SqlitePool) -> Result<Vec<DocRow>> {
    Ok(
        sqlx::query_as("SELECT * FROM documents ORDER BY created_at")
            .fetch_all(db)
            .await?,
    )
}

pub async fn slug_taken(db: &SqlitePool, slug: &str) -> Result<bool> {
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM documents WHERE slug = ? OR id = ?")
        .bind(slug)
        .bind(slug)
        .fetch_one(db)
        .await?;
    Ok(n > 0)
}

pub async fn update_meta(db: &SqlitePool, d: &DocRow) -> Result<()> {
    sqlx::query(
        "UPDATE documents SET title = ?, tags = ?, engine = ?, main = ?, archived = ?, updated_at = ?
         WHERE id = ?",
    )
    .bind(&d.title)
    .bind(&d.tags)
    .bind(&d.engine)
    .bind(&d.main)
    .bind(d.archived)
    .bind(now())
    .bind(&d.id)
    .execute(db)
    .await?;
    Ok(())
}

/// Gives a document a new slug. Identity scopes that named the old slug are
/// pointed at the document's id, so they neither break nor pass to a later
/// document that takes the old slug.
pub async fn rename_slug(db: &SqlitePool, id: &str, old: &str, new: &str) -> Result<()> {
    let mut tx = db.begin().await?;
    sqlx::query("UPDATE documents SET slug = ?, updated_at = ? WHERE id = ?")
        .bind(new)
        .bind(now())
        .bind(id)
        .execute(&mut *tx)
        .await?;
    let rows: Vec<(String, String)> = sqlx::query_as("SELECT id, documents FROM identities")
        .fetch_all(&mut *tx)
        .await?;
    for (ident, docs) in rows {
        let list: Vec<String> = serde_json::from_str(&docs).unwrap_or_default();
        if list.iter().any(|d| d == old) {
            let mut out: Vec<String> = Vec::new();
            for d in list {
                let d = if d == old { id.to_string() } else { d };
                if !out.contains(&d) {
                    out.push(d);
                }
            }
            sqlx::query("UPDATE identities SET documents = ? WHERE id = ?")
                .bind(to_json(&out))
                .bind(&ident)
                .execute(&mut *tx)
                .await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

pub fn tags_json(tags: &[String]) -> String {
    to_json(tags)
}

/// Records a new head and what its `texdojo.toml` asks for. Withdrawing the shell
/// escape request also withdraws its approval, so turning it back on needs a new one.
#[allow(clippy::too_many_arguments)]
pub async fn set_head(
    db: &SqlitePool,
    id: &str,
    head: &str,
    editor: &str,
    manifest_hash: &str,
    packages: &[String],
    shell_escape_requested: bool,
    kind: &str,
) -> Result<()> {
    sqlx::query(
        "UPDATE documents SET head = ?, last_editor = ?, manifest_hash = ?, packages = ?,
           shell_escape_requested = ?,
           kind = CASE WHEN kind = 'class' THEN kind ELSE ? END,
           shell_escape_approved = CASE WHEN ? THEN shell_escape_approved ELSE 0 END,
           updated_at = ?
         WHERE id = ?",
    )
    .bind(head)
    .bind(editor)
    .bind(manifest_hash)
    .bind(to_json(packages))
    .bind(shell_escape_requested)
    .bind(kind)
    .bind(shell_escape_requested)
    .bind(now())
    .bind(id)
    .execute(db)
    .await?;
    Ok(())
}

pub async fn set_shell_escape_approved(db: &SqlitePool, id: &str, approved: bool) -> Result<()> {
    sqlx::query("UPDATE documents SET shell_escape_approved = ? WHERE id = ?")
        .bind(approved)
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

pub async fn delete_document(db: &SqlitePool, id: &str) -> Result<()> {
    let mut tx = db.begin().await?;
    for table in ["builds", "sessions", "mirror_state"] {
        sqlx::query(&format!("DELETE FROM {table} WHERE document_id = ?"))
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query("DELETE FROM documents WHERE id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

// ---------------------------------------------------------------- builds

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct BuildRow {
    pub id: String,
    pub document_id: String,
    pub commit_sha: String,
    pub status: String,
    pub started_at: String,
    pub duration_ms: Option<i64>,
    pub exit_code: Option<i64>,
    pub warnings: Option<i64>,
    pub pdf_path: Option<String>,
}

impl BuildRow {
    pub fn status(&self) -> BuildStatus {
        BuildStatus::parse(&self.status)
    }
    pub fn to_api(&self) -> texdojo_api::Build {
        texdojo_api::Build {
            id: self.id.clone(),
            document: self.document_id.clone(),
            commit: self.commit_sha.clone(),
            status: self.status(),
            started_at: self.started_at.clone(),
            duration_ms: self.duration_ms,
            exit_code: self.exit_code,
            warnings: self.warnings,
            has_pdf: self.pdf_path.is_some(),
        }
    }
    pub fn summary(&self) -> texdojo_api::BuildSummary {
        texdojo_api::BuildSummary {
            id: self.id.clone(),
            commit: self.commit_sha.clone(),
            status: self.status(),
            started_at: self.started_at.clone(),
        }
    }
}

pub async fn insert_build(db: &SqlitePool, id: &str, doc: &str, commit: &str) -> Result<()> {
    sqlx::query(
        "INSERT INTO builds (id, document_id, commit_sha, status, started_at) VALUES (?, ?, ?, 'running', ?)",
    )
    .bind(id)
    .bind(doc)
    .bind(commit)
    .bind(now())
    .execute(db)
    .await?;
    Ok(())
}

pub async fn finish_build(
    db: &SqlitePool,
    id: &str,
    status: BuildStatus,
    duration_ms: i64,
    exit_code: Option<i64>,
    warnings: Option<i64>,
    pdf_path: Option<&str>,
) -> Result<()> {
    sqlx::query(
        "UPDATE builds SET status = ?, duration_ms = ?, exit_code = ?, warnings = ?, pdf_path = ? WHERE id = ?",
    )
    .bind(status.as_str())
    .bind(duration_ms)
    .bind(exit_code)
    .bind(warnings)
    .bind(pdf_path)
    .bind(id)
    .execute(db)
    .await?;
    Ok(())
}

/// Builds left `running` by a server that stopped mid-compile.
pub async fn fail_running_builds(db: &SqlitePool) -> Result<u64> {
    Ok(
        sqlx::query("UPDATE builds SET status = 'error' WHERE status = 'running'")
            .execute(db)
            .await?
            .rows_affected(),
    )
}

pub async fn last_build(db: &SqlitePool, doc: &str, ok_only: bool) -> Result<Option<BuildRow>> {
    let sql = if ok_only {
        "SELECT * FROM builds WHERE document_id = ? AND status = 'ok' ORDER BY started_at DESC, rowid DESC LIMIT 1"
    } else {
        "SELECT * FROM builds WHERE document_id = ? ORDER BY started_at DESC, rowid DESC LIMIT 1"
    };
    Ok(sqlx::query_as(sql).bind(doc).fetch_optional(db).await?)
}

pub async fn list_builds(db: &SqlitePool, doc: &str, limit: i64) -> Result<Vec<BuildRow>> {
    Ok(sqlx::query_as(
        "SELECT * FROM builds WHERE document_id = ? ORDER BY started_at DESC, rowid DESC LIMIT ?",
    )
    .bind(doc)
    .bind(limit)
    .fetch_all(db)
    .await?)
}

pub async fn builds_with_pdf(db: &SqlitePool, doc: &str) -> Result<Vec<BuildRow>> {
    Ok(sqlx::query_as(
        "SELECT * FROM builds WHERE document_id = ? AND pdf_path IS NOT NULL ORDER BY started_at DESC, rowid DESC",
    )
    .bind(doc)
    .fetch_all(db)
    .await?)
}

pub async fn clear_pdf(db: &SqlitePool, doc: &str, commit: &str) -> Result<()> {
    sqlx::query("UPDATE builds SET pdf_path = NULL WHERE document_id = ? AND commit_sha = ?")
        .bind(doc)
        .bind(commit)
        .execute(db)
        .await?;
    Ok(())
}

// ---------------------------------------------------------------- identities

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct IdentityRow {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub token_hash: Option<String>,
    pub documents: String,
    pub created_at: String,
}

impl IdentityRow {
    pub fn kind(&self) -> IdentityKind {
        if self.kind == "owner" {
            IdentityKind::Owner
        } else {
            IdentityKind::Agent
        }
    }
    pub fn documents(&self) -> Vec<String> {
        json_list(&self.documents)
    }
}

pub const OWNER_ID: &str = "owner";

/// Makes sure the owner identity exists and carries the configured name.
pub async fn ensure_owner(db: &SqlitePool, name: &str) -> Result<()> {
    sqlx::query(
        "INSERT INTO identities (id, name, kind, documents, created_at) VALUES (?, ?, 'owner', '[\"*\"]', ?)
         ON CONFLICT(id) DO UPDATE SET name = excluded.name",
    )
    .bind(OWNER_ID)
    .bind(name)
    .bind(now())
    .execute(db)
    .await?;
    Ok(())
}

pub async fn insert_identity(db: &SqlitePool, r: &IdentityRow) -> Result<()> {
    sqlx::query(
        "INSERT INTO identities (id, name, kind, token_hash, documents, created_at) VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(&r.id)
    .bind(&r.name)
    .bind(&r.kind)
    .bind(&r.token_hash)
    .bind(&r.documents)
    .bind(&r.created_at)
    .execute(db)
    .await?;
    Ok(())
}

pub async fn identity_by_token_hash(db: &SqlitePool, hash: &str) -> Result<Option<IdentityRow>> {
    Ok(
        sqlx::query_as("SELECT * FROM identities WHERE token_hash = ?")
            .bind(hash)
            .fetch_optional(db)
            .await?,
    )
}

/// An identity by id or name.
pub async fn get_identity(db: &SqlitePool, key: &str) -> Result<Option<IdentityRow>> {
    Ok(
        sqlx::query_as("SELECT * FROM identities WHERE id = ? OR name = ?")
            .bind(key)
            .bind(key)
            .fetch_optional(db)
            .await?,
    )
}

pub async fn list_identities(db: &SqlitePool) -> Result<Vec<IdentityRow>> {
    Ok(
        sqlx::query_as("SELECT * FROM identities ORDER BY kind DESC, name")
            .fetch_all(db)
            .await?,
    )
}

pub async fn set_identity_documents(db: &SqlitePool, id: &str, docs: &[String]) -> Result<()> {
    sqlx::query("UPDATE identities SET documents = ? WHERE id = ?")
        .bind(to_json(docs))
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

pub async fn set_identity_token(db: &SqlitePool, id: &str, hash: &str) -> Result<()> {
    sqlx::query("UPDATE identities SET token_hash = ? WHERE id = ?")
        .bind(hash)
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

pub async fn delete_identity(db: &SqlitePool, id: &str) -> Result<()> {
    sqlx::query("DELETE FROM ssh_keys WHERE identity_id = ?")
        .bind(id)
        .execute(db)
        .await?;
    sqlx::query("DELETE FROM identities WHERE id = ?")
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct KeyRow {
    pub fingerprint: String,
    pub identity_id: String,
    pub public_key: String,
    pub algorithm: String,
    pub comment: String,
    pub added_at: String,
}

impl KeyRow {
    pub fn to_api(&self) -> texdojo_api::SshKey {
        texdojo_api::SshKey {
            fingerprint: self.fingerprint.clone(),
            identity: self.identity_id.clone(),
            algorithm: self.algorithm.clone(),
            comment: self.comment.clone(),
            added_at: self.added_at.clone(),
        }
    }
}

pub async fn insert_key(db: &SqlitePool, k: &KeyRow) -> Result<()> {
    sqlx::query(
        "INSERT INTO ssh_keys (fingerprint, identity_id, public_key, algorithm, comment, added_at)
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(&k.fingerprint)
    .bind(&k.identity_id)
    .bind(&k.public_key)
    .bind(&k.algorithm)
    .bind(&k.comment)
    .bind(&k.added_at)
    .execute(db)
    .await?;
    Ok(())
}

pub async fn key_by_fingerprint(db: &SqlitePool, fp: &str) -> Result<Option<KeyRow>> {
    Ok(
        sqlx::query_as("SELECT * FROM ssh_keys WHERE fingerprint = ?")
            .bind(fp)
            .fetch_optional(db)
            .await?,
    )
}

pub async fn list_keys(db: &SqlitePool, identity: Option<&str>) -> Result<Vec<KeyRow>> {
    Ok(match identity {
        Some(i) => {
            sqlx::query_as("SELECT * FROM ssh_keys WHERE identity_id = ? ORDER BY added_at")
                .bind(i)
                .fetch_all(db)
                .await?
        }
        None => {
            sqlx::query_as("SELECT * FROM ssh_keys ORDER BY added_at")
                .fetch_all(db)
                .await?
        }
    })
}

pub async fn delete_key(db: &SqlitePool, fp: &str) -> Result<bool> {
    Ok(sqlx::query("DELETE FROM ssh_keys WHERE fingerprint = ?")
        .bind(fp)
        .execute(db)
        .await?
        .rows_affected()
        > 0)
}

// ---------------------------------------------------------------- sessions

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct SessionRow {
    pub id: String,
    pub document_id: String,
    pub identity_id: String,
    pub branch: String,
    pub base: String,
    pub last_commit: Option<String>,
    pub container_id: Option<String>,
    pub image: Option<String>,
    pub status: String,
    pub started_at: String,
    pub last_active_at: String,
    pub ended_at: Option<String>,
    pub note: Option<String>,
    /// Opened for Claude agent runs: on the agent network, always reviewed.
    #[sqlx(default)]
    pub agent: bool,
    /// Opened by an MCP connection: every tool call saves and merges, so it can end when idle.
    #[sqlx(default)]
    pub mcp: bool,
}

impl SessionRow {
    pub fn status(&self) -> SessionStatus {
        SessionStatus::parse(&self.status)
    }
}

pub async fn insert_session(db: &SqlitePool, s: &SessionRow) -> Result<()> {
    sqlx::query(
        "INSERT INTO sessions (id, document_id, identity_id, branch, base, last_commit, container_id, image,
           status, started_at, last_active_at, agent, mcp) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&s.id)
    .bind(&s.document_id)
    .bind(&s.identity_id)
    .bind(&s.branch)
    .bind(&s.base)
    .bind(&s.last_commit)
    .bind(&s.container_id)
    .bind(&s.image)
    .bind(&s.status)
    .bind(&s.started_at)
    .bind(&s.last_active_at)
    .bind(s.agent)
    .bind(s.mcp)
    .execute(db)
    .await?;
    Ok(())
}

pub async fn get_session(db: &SqlitePool, id: &str) -> Result<Option<SessionRow>> {
    Ok(sqlx::query_as("SELECT * FROM sessions WHERE id = ?")
        .bind(id)
        .fetch_optional(db)
        .await?)
}

pub async fn active_session_for(
    db: &SqlitePool,
    doc: &str,
    identity: &str,
) -> Result<Option<SessionRow>> {
    Ok(sqlx::query_as(
        "SELECT * FROM sessions WHERE document_id = ? AND identity_id = ? AND status = 'active'
         ORDER BY started_at DESC LIMIT 1",
    )
    .bind(doc)
    .bind(identity)
    .fetch_optional(db)
    .await?)
}

pub async fn list_sessions(
    db: &SqlitePool,
    doc: Option<&str>,
    statuses: &[SessionStatus],
) -> Result<Vec<SessionRow>> {
    let rows: Vec<SessionRow> = match doc {
        Some(d) => {
            sqlx::query_as("SELECT * FROM sessions WHERE document_id = ? ORDER BY started_at DESC")
                .bind(d)
                .fetch_all(db)
                .await?
        }
        None => {
            sqlx::query_as("SELECT * FROM sessions ORDER BY started_at DESC LIMIT 500")
                .fetch_all(db)
                .await?
        }
    };
    Ok(rows
        .into_iter()
        .filter(|r| statuses.is_empty() || statuses.contains(&r.status()))
        .collect())
}

pub async fn session_container(
    db: &SqlitePool,
    id: &str,
    container: &str,
    image: &str,
) -> Result<()> {
    sqlx::query("UPDATE sessions SET container_id = ?, image = ? WHERE id = ?")
        .bind(container)
        .bind(image)
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

pub async fn session_commit(db: &SqlitePool, id: &str, commit: &str) -> Result<()> {
    sqlx::query("UPDATE sessions SET last_commit = ? WHERE id = ?")
        .bind(commit)
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

pub async fn session_touch(db: &SqlitePool, id: &str) -> Result<()> {
    sqlx::query("UPDATE sessions SET last_active_at = ? WHERE id = ?")
        .bind(now())
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

pub async fn session_end(
    db: &SqlitePool,
    id: &str,
    status: SessionStatus,
    note: &str,
) -> Result<()> {
    sqlx::query(
        "UPDATE sessions SET status = ?, note = ?, ended_at = COALESCE(ended_at, ?), container_id = NULL WHERE id = ?",
    )
    .bind(status.as_str())
    .bind(note)
    .bind(now())
    .bind(id)
    .execute(db)
    .await?;
    Ok(())
}

// ---------------------------------------------------------------- package layers

/// A built package layer (every column is read by `SELECT *`).
#[allow(dead_code)]
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ImageRow {
    pub image: String,
    pub manifest_hash: String,
    pub size_bytes: Option<i64>,
    pub built_at: String,
    pub last_used_at: String,
}

pub async fn upsert_image(
    db: &SqlitePool,
    image: &str,
    hash: &str,
    size: Option<i64>,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO doc_images (image, manifest_hash, size_bytes, built_at, last_used_at) VALUES (?, ?, ?, ?, ?)
         ON CONFLICT(image) DO UPDATE SET manifest_hash = excluded.manifest_hash, size_bytes = excluded.size_bytes,
           built_at = excluded.built_at, last_used_at = excluded.last_used_at",
    )
    .bind(image)
    .bind(hash)
    .bind(size)
    .bind(now())
    .bind(now())
    .execute(db)
    .await?;
    Ok(())
}

pub async fn touch_image(db: &SqlitePool, image: &str) -> Result<()> {
    sqlx::query("UPDATE doc_images SET last_used_at = ? WHERE image = ?")
        .bind(now())
        .bind(image)
        .execute(db)
        .await?;
    Ok(())
}

pub async fn list_images(db: &SqlitePool) -> Result<Vec<ImageRow>> {
    Ok(sqlx::query_as("SELECT * FROM doc_images ORDER BY built_at")
        .fetch_all(db)
        .await?)
}

pub async fn delete_image(db: &SqlitePool, image: &str) -> Result<()> {
    sqlx::query("DELETE FROM doc_images WHERE image = ?")
        .bind(image)
        .execute(db)
        .await?;
    Ok(())
}

// ---------------------------------------------------------------- mirror

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct MirrorRow {
    pub document_id: String,
    pub remote: String,
    pub pushed_sha: Option<String>,
    pub last_error: Option<String>,
    pub last_attempt_at: Option<String>,
}

pub async fn mirror_result(
    db: &SqlitePool,
    doc: &str,
    remote: &str,
    pushed: Option<&str>,
    error: Option<&str>,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO mirror_state (document_id, remote, pushed_sha, last_error, last_attempt_at)
         VALUES (?, ?, ?, ?, ?)
         ON CONFLICT(document_id) DO UPDATE SET remote = excluded.remote,
           pushed_sha = COALESCE(excluded.pushed_sha, mirror_state.pushed_sha),
           last_error = excluded.last_error, last_attempt_at = excluded.last_attempt_at",
    )
    .bind(doc)
    .bind(remote)
    .bind(pushed)
    .bind(error)
    .bind(now())
    .execute(db)
    .await?;
    Ok(())
}

pub async fn list_mirror(db: &SqlitePool) -> Result<Vec<MirrorRow>> {
    Ok(sqlx::query_as("SELECT * FROM mirror_state")
        .fetch_all(db)
        .await?)
}

// ---------------------------------------------------------------- backups

#[allow(dead_code)]
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct BackupRow {
    pub id: i64,
    pub kind: String,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub ok: bool,
    pub message: String,
}

impl BackupRow {
    pub fn to_api(&self) -> texdojo_api::BackupRun {
        texdojo_api::BackupRun {
            kind: self.kind.clone(),
            started_at: self.started_at.clone(),
            finished_at: self.finished_at.clone(),
            ok: self.ok,
            message: self.message.clone(),
        }
    }
}

pub async fn backup_start(db: &SqlitePool, kind: &str) -> Result<i64> {
    Ok(
        sqlx::query("INSERT INTO backup_runs (kind, started_at) VALUES (?, ?)")
            .bind(kind)
            .bind(now())
            .execute(db)
            .await?
            .last_insert_rowid(),
    )
}

pub async fn backup_finish(db: &SqlitePool, id: i64, ok: bool, message: &str) -> Result<()> {
    sqlx::query("UPDATE backup_runs SET finished_at = ?, ok = ?, message = ? WHERE id = ?")
        .bind(now())
        .bind(ok)
        .bind(message)
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

pub async fn last_backup(db: &SqlitePool, kind: &str, ok_only: bool) -> Result<Option<BackupRow>> {
    let sql = if ok_only {
        "SELECT * FROM backup_runs WHERE kind = ? AND ok = 1 ORDER BY id DESC LIMIT 1"
    } else {
        "SELECT * FROM backup_runs WHERE kind = ? ORDER BY id DESC LIMIT 1"
    };
    Ok(sqlx::query_as(sql).bind(kind).fetch_optional(db).await?)
}

// ---------------------------------------------------------------- legacy environments

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct EnvRow {
    pub id: String,
    pub name: String,
    pub engine: String,
    pub main: String,
    pub created_at: String,
}

pub async fn legacy_envs(db: &SqlitePool) -> Result<Vec<EnvRow>> {
    Ok(
        sqlx::query_as("SELECT id, name, engine, main, created_at FROM envs ORDER BY created_at")
            .fetch_all(db)
            .await?,
    )
}

pub async fn delete_legacy_env(db: &SqlitePool, id: &str) -> Result<()> {
    sqlx::query("DELETE FROM envs WHERE id = ?")
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(id: &str, slug: &str) -> DocRow {
        DocRow {
            id: id.into(),
            slug: slug.into(),
            title: "Lab 8: RC circuits".into(),
            tags: "[]".into(),
            engine: "lualatex".into(),
            main: "main.tex".into(),
            head: None,
            manifest_hash: String::new(),
            packages: "[]".into(),
            shell_escape_requested: false,
            shell_escape_approved: false,
            last_editor: None,
            created_at: now(),
            updated_at: now(),
            archived: false,
            kind: texdojo_api::KIND_DOCUMENT.into(),
        }
    }

    #[tokio::test]
    async fn renaming_a_slug_moves_scopes_to_the_id() {
        let (state, _dir) = crate::test_state(|_| {}).await;
        insert_document(&state.db, &doc("d1", "lab-8-rc-circuits"))
            .await
            .unwrap();
        insert_identity(
            &state.db,
            &IdentityRow {
                id: "a1".into(),
                name: "agent".into(),
                kind: "agent".into(),
                token_hash: None,
                documents: to_json(&["lab-8-rc-circuits".to_string(), "other".to_string()]),
                created_at: now(),
            },
        )
        .await
        .unwrap();
        rename_slug(&state.db, "d1", "lab-8-rc-circuits", "lab08")
            .await
            .unwrap();
        let d = get_document(&state.db, "d1").await.unwrap().unwrap();
        assert_eq!(d.slug, "lab08");
        assert!(!slug_taken(&state.db, "lab-8-rc-circuits").await.unwrap());
        let i = get_identity(&state.db, "a1").await.unwrap().unwrap();
        assert_eq!(i.documents(), vec!["d1".to_string(), "other".to_string()]);
    }
}

// ---------------------------------------------------------------- autosaves

/// A document's rolling autosave commit.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct AutosaveRow {
    pub commit_sha: String,
    pub since: String,
    pub sealed: bool,
}

pub async fn get_autosave(pool: &SqlitePool, doc: &str) -> Result<Option<AutosaveRow>> {
    Ok(sqlx::query_as::<_, AutosaveRow>(
        "SELECT commit_sha, since, sealed FROM autosaves WHERE document_id = ?",
    )
    .bind(doc)
    .fetch_optional(pool)
    .await?)
}

pub async fn set_autosave(
    pool: &SqlitePool,
    doc: &str,
    commit: &str,
    since: &str,
    sealed: bool,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO autosaves (document_id, commit_sha, since, sealed) VALUES (?, ?, ?, ?)
         ON CONFLICT(document_id) DO UPDATE SET commit_sha = excluded.commit_sha,
         since = excluded.since, sealed = excluded.sealed",
    )
    .bind(doc)
    .bind(commit)
    .bind(since)
    .bind(sealed)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn seal_autosave(pool: &SqlitePool, doc: &str) -> Result<()> {
    sqlx::query("UPDATE autosaves SET sealed = 1 WHERE document_id = ?")
        .bind(doc)
        .execute(pool)
        .await?;
    Ok(())
}

/// Whether any build of `commit` was started.
pub async fn commit_built(pool: &SqlitePool, doc: &str, commit: &str) -> Result<bool> {
    let n: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM builds WHERE document_id = ? AND commit_sha = ?")
            .bind(doc)
            .bind(commit)
            .fetch_one(pool)
            .await?;
    Ok(n > 0)
}

// ---------------------------------------------------------------------------- classes

pub async fn set_kind(db: &SqlitePool, id: &str, kind: &str) -> Result<()> {
    sqlx::query("UPDATE documents SET kind = ? WHERE id = ?")
        .bind(kind)
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

#[derive(Debug, Clone, sqlx::FromRow)]
#[allow(dead_code)]
pub struct ClassRemoteRow {
    pub document_id: String,
    pub repo: String,
    pub url: String,
    pub branch: String,
    pub state: String,
    pub detail: Option<String>,
    pub remote_head: Option<String>,
    pub last_sync: Option<String>,
    pub created_at: String,
}

pub async fn get_class_remote(db: &SqlitePool, doc: &str) -> Result<Option<ClassRemoteRow>> {
    Ok(
        sqlx::query_as("SELECT * FROM class_remotes WHERE document_id = ?")
            .bind(doc)
            .fetch_optional(db)
            .await?,
    )
}

pub async fn list_class_remotes(db: &SqlitePool) -> Result<Vec<ClassRemoteRow>> {
    Ok(sqlx::query_as("SELECT * FROM class_remotes")
        .fetch_all(db)
        .await?)
}

pub async fn put_class_remote(
    db: &SqlitePool,
    doc: &str,
    repo: &str,
    url: &str,
    branch: &str,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO class_remotes (document_id, repo, url, branch, state, created_at) VALUES (?, ?, ?, ?, 'syncing', ?)
         ON CONFLICT(document_id) DO UPDATE SET repo = excluded.repo, url = excluded.url,
           branch = excluded.branch, state = 'syncing', detail = NULL, remote_head = NULL",
    )
    .bind(doc)
    .bind(repo)
    .bind(url)
    .bind(branch)
    .bind(now())
    .execute(db)
    .await?;
    Ok(())
}

pub async fn delete_class_remote(db: &SqlitePool, doc: &str) -> Result<()> {
    sqlx::query("DELETE FROM class_remotes WHERE document_id = ?")
        .bind(doc)
        .execute(db)
        .await?;
    Ok(())
}

pub async fn set_class_remote_state(
    db: &SqlitePool,
    doc: &str,
    state: &str,
    detail: Option<&str>,
    remote_head: Option<&str>,
) -> Result<()> {
    sqlx::query(
        "UPDATE class_remotes SET state = ?, detail = ?, remote_head = COALESCE(?, remote_head),
           last_sync = ? WHERE document_id = ?",
    )
    .bind(state)
    .bind(detail)
    .bind(remote_head)
    .bind(now())
    .bind(doc)
    .execute(db)
    .await?;
    Ok(())
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ReleaseRequestRow {
    pub id: String,
    pub document_id: String,
    pub version: String,
    pub commit_sha: String,
    pub requested_by: String,
    pub note: String,
    pub created_at: String,
}

pub async fn add_release_request(db: &SqlitePool, r: &ReleaseRequestRow) -> Result<()> {
    sqlx::query(
        "INSERT INTO release_requests (id, document_id, version, commit_sha, requested_by, note, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&r.id)
    .bind(&r.document_id)
    .bind(&r.version)
    .bind(&r.commit_sha)
    .bind(&r.requested_by)
    .bind(&r.note)
    .bind(&r.created_at)
    .execute(db)
    .await?;
    Ok(())
}

pub async fn release_requests(db: &SqlitePool, doc: &str) -> Result<Vec<ReleaseRequestRow>> {
    Ok(sqlx::query_as(
        "SELECT * FROM release_requests WHERE document_id = ? ORDER BY created_at DESC",
    )
    .bind(doc)
    .fetch_all(db)
    .await?)
}

pub async fn delete_release_request(db: &SqlitePool, doc: &str, id: &str) -> Result<bool> {
    Ok(
        sqlx::query("DELETE FROM release_requests WHERE document_id = ? AND id = ?")
            .bind(doc)
            .bind(id)
            .execute(db)
            .await?
            .rows_affected()
            > 0,
    )
}

pub async fn task_done(db: &SqlitePool, name: &str) -> Result<bool> {
    Ok(
        sqlx::query_scalar::<_, String>("SELECT done_at FROM server_tasks WHERE name = ?")
            .bind(name)
            .fetch_optional(db)
            .await?
            .is_some(),
    )
}

pub async fn mark_task_done(db: &SqlitePool, name: &str) -> Result<()> {
    sqlx::query("INSERT OR REPLACE INTO server_tasks (name, done_at) VALUES (?, ?)")
        .bind(name)
        .bind(now())
        .execute(db)
        .await?;
    Ok(())
}
