//! SQLite metadata for environments.

use std::path::Path;

use anyhow::{Context, Result};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::SqlitePool;
use texdojo_api::{Engine, Env};

pub async fn open(path: &Path) -> Result<SqlitePool> {
    let opts = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal);
    let pool = SqlitePoolOptions::new()
        .max_connections(4)
        .connect_with(opts)
        .await
        .with_context(|| format!("opening {}", path.display()))?;
    sqlx::migrate!("./migrations").run(&pool).await?;
    Ok(pool)
}

#[derive(sqlx::FromRow)]
struct Row {
    id: String,
    name: String,
    engine: String,
    main: String,
    created_at: String,
    last_compiled_at: Option<String>,
    last_exit_code: Option<i64>,
}

impl From<Row> for Env {
    fn from(r: Row) -> Env {
        Env {
            id: r.id,
            name: r.name,
            engine: Engine::parse(&r.engine).unwrap_or_default(),
            main: r.main,
            created_at: r.created_at,
            last_compiled_at: r.last_compiled_at,
            last_exit_code: r.last_exit_code,
        }
    }
}

pub fn now() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

pub async fn insert(db: &SqlitePool, env: &Env) -> Result<()> {
    sqlx::query("INSERT INTO envs (id, name, engine, main, created_at) VALUES (?, ?, ?, ?, ?)")
        .bind(&env.id)
        .bind(&env.name)
        .bind(env.engine.as_str())
        .bind(&env.main)
        .bind(&env.created_at)
        .execute(db)
        .await?;
    Ok(())
}

pub async fn list(db: &SqlitePool) -> Result<Vec<Env>> {
    let rows: Vec<Row> = sqlx::query_as("SELECT * FROM envs ORDER BY created_at")
        .fetch_all(db)
        .await?;
    Ok(rows.into_iter().map(Env::from).collect())
}

pub async fn get(db: &SqlitePool, id: &str) -> Result<Option<Env>> {
    let row: Option<Row> = sqlx::query_as("SELECT * FROM envs WHERE id = ?")
        .bind(id)
        .fetch_optional(db)
        .await?;
    Ok(row.map(Env::from))
}

pub async fn update_settings(db: &SqlitePool, id: &str, engine: Engine, main: &str) -> Result<()> {
    sqlx::query("UPDATE envs SET engine = ?, main = ? WHERE id = ?")
        .bind(engine.as_str())
        .bind(main)
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

pub async fn record_compile(db: &SqlitePool, id: &str, exit_code: Option<i64>) -> Result<()> {
    sqlx::query("UPDATE envs SET last_compiled_at = ?, last_exit_code = ? WHERE id = ?")
        .bind(now())
        .bind(exit_code)
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

pub async fn delete(db: &SqlitePool, id: &str) -> Result<bool> {
    let r = sqlx::query("DELETE FROM envs WHERE id = ?")
        .bind(id)
        .execute(db)
        .await?;
    Ok(r.rows_affected() > 0)
}
