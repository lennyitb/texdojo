//! Agent runs: one Claude conversation inside a session container.
//!
//! The server starts agentd (see `agent/agentd.mjs`) with `docker exec`, feeds it
//! the person's messages on stdin, and turns what comes back into numbered events:
//! the SDK's own messages as-is, plus `commit` and `build` after every turn, and
//! `status`/`limit`/`error`/`done`. Every event is appended to
//! `agent/runs/<run>.ndjson` in the data folder, so a client can replay a run
//! from any point and then follow it live.

use std::collections::HashMap;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use axum::http::StatusCode;
use bollard::container::LogOutput;
use futures_util::StreamExt;
use serde_json::{json, Map, Value};
use texdojo_api::{
    AcceptMode, AgentRun, CredentialKind, Event, RunLimits, RunStatus, RunUsage, StartRun,
};
use tokio::io::AsyncWriteExt;
use tokio::sync::{broadcast, mpsc};
use tracing::{info, warn};

use super::{credentials, toolchain, Budget, Grant, AGENT_HOME, TOOLCHAIN_DIR};
use crate::api::{ApiResult, AppError};
use crate::auth::Caller;
use crate::db::{self, DocRow, IdentityRow, SessionRow};
use crate::{builds, docs, sessions, SharedState};

/// Resolve turns tried for one clash before it waits for the owner.
const MAX_RESOLVE_TRIES: u8 = 2;

/// A clash Claude was asked to resolve in its current turn.
#[derive(Debug, Clone)]
pub(crate) struct Resolving {
    clash: sessions::Clash,
    attempt: u8,
}

/// How long a run may keep going after it was asked to stop.
const STOP_GRACE: Duration = Duration::from_secs(30);

/// Runs that may wait for a slot, beyond those running.
const MAX_QUEUED: usize = 20;

/// Failed-build messages sent to Claude per message from the person.
const MAX_BUILD_NUDGES: u8 = 2;

/// Largest prompt or message accepted.
const MAX_MESSAGE: usize = 200_000;

// ---------------------------------------------------------------- database

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct RunRow {
    pub id: String,
    pub document_id: String,
    pub session_id: String,
    pub requested_by: String,
    pub identity_id: String,
    pub model: String,
    pub status: String,
    pub prompt: String,
    #[allow(dead_code)] // read through SELECT *; runs resume from it in SQL
    pub sdk_session_id: Option<String>,
    pub turns: i64,
    pub limits: String,
    pub error: Option<String>,
    pub started_at: String,
    pub ended_at: Option<String>,
    #[sqlx(default)]
    pub effort: Option<String>,
    #[sqlx(default)]
    pub accept: String,
    #[sqlx(default)]
    pub title: Option<String>,
}

pub async fn get_row(pool: &sqlx::SqlitePool, id: &str) -> Result<Option<RunRow>> {
    Ok(sqlx::query_as("SELECT * FROM agent_runs WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await?)
}

pub async fn list_rows(
    pool: &sqlx::SqlitePool,
    document: Option<&str>,
    limit: i64,
) -> Result<Vec<RunRow>> {
    Ok(match document {
        Some(d) => {
            sqlx::query_as(
                "SELECT * FROM agent_runs WHERE document_id = ? ORDER BY started_at DESC LIMIT ?",
            )
            .bind(d)
            .bind(limit)
            .fetch_all(pool)
            .await?
        }
        None => {
            sqlx::query_as("SELECT * FROM agent_runs ORDER BY started_at DESC LIMIT ?")
                .bind(limit)
                .fetch_all(pool)
                .await?
        }
    })
}

async fn set_status(state: &SharedState, id: &str, status: RunStatus, error: Option<&str>) {
    let ended = (!status.is_live()).then(db::now);
    let r = sqlx::query(
        "UPDATE agent_runs SET status = ?, error = COALESCE(?, error), ended_at = COALESCE(?, ended_at) WHERE id = ?",
    )
    .bind(status.as_str())
    .bind(error)
    .bind(ended)
    .bind(id)
    .execute(&state.db)
    .await;
    if let Err(e) = r {
        warn!(run = id, "updating run status: {e}");
    }
}

pub async fn usage_of(pool: &sqlx::SqlitePool, run: &str) -> Result<RunUsage> {
    let r: (i64, i64, i64, i64, i64, i64, f64) = sqlx::query_as(
        "SELECT COUNT(*), COALESCE(SUM(input_tokens), 0), COALESCE(SUM(output_tokens), 0),
           COALESCE(SUM(cache_read_tokens), 0), COALESCE(SUM(cache_write_tokens), 0),
           COALESCE(SUM(web_searches), 0), COALESCE(SUM(cost_usd), 0.0)
         FROM agent_usage WHERE run_id = ?",
    )
    .bind(run)
    .fetch_one(pool)
    .await?;
    Ok(RunUsage {
        calls: r.0 as u64,
        input_tokens: r.1 as u64,
        output_tokens: r.2 as u64,
        cache_read_tokens: r.3 as u64,
        cache_write_tokens: r.4 as u64,
        web_searches: r.5 as u64,
        cost_usd: r.6,
    })
}

type UsageSums = (i64, i64, i64, i64, i64, i64, i64, f64);
type UsageGroupRow = (String, String, i64, i64, i64, i64, i64, i64, i64, f64);

fn sums_to_usage(r: &UsageSums) -> RunUsage {
    RunUsage {
        calls: r.0 as u64,
        input_tokens: r.2 as u64,
        output_tokens: r.3 as u64,
        cache_read_tokens: r.4 as u64,
        cache_write_tokens: r.5 as u64,
        web_searches: r.6 as u64,
        cost_usd: r.7,
    }
}

/// Usage since `since` (RFC 3339, UTC), optionally only one requester's.
pub async fn usage_report(
    pool: &sqlx::SqlitePool,
    since: &str,
    requester: Option<&str>,
) -> Result<texdojo_api::UsageReport> {
    const SUMS: &str = "COUNT(*), COUNT(DISTINCT u.run_id), COALESCE(SUM(u.input_tokens), 0),
        COALESCE(SUM(u.output_tokens), 0), COALESCE(SUM(u.cache_read_tokens), 0),
        COALESCE(SUM(u.cache_write_tokens), 0), COALESCE(SUM(u.web_searches), 0),
        COALESCE(SUM(u.cost_usd), 0.0)";
    const WHERE: &str = "WHERE u.at >= ?1 AND (?2 IS NULL OR u.requester_id = ?2)";
    let total: UsageSums = sqlx::query_as(&format!("SELECT {SUMS} FROM agent_usage u {WHERE}"))
        .bind(since)
        .bind(requester)
        .fetch_one(pool)
        .await?;
    let group = |key: &str, name: &str, join: &str| {
        format!(
            "SELECT {key}, COALESCE({name}, {key}), {SUMS} FROM agent_usage u {join} {WHERE}
             GROUP BY {key} ORDER BY SUM(u.cost_usd) DESC"
        )
    };
    let mut groups = Vec::new();
    for sql in [
        group(
            "u.requester_id",
            "i.name",
            "LEFT JOIN identities i ON i.id = u.requester_id",
        ),
        group(
            "u.document_id",
            "d.slug",
            "LEFT JOIN documents d ON d.id = u.document_id",
        ),
        group("u.model", "NULL", ""),
    ] {
        let rows: Vec<UsageGroupRow> = sqlx::query_as(&sql)
            .bind(since)
            .bind(requester)
            .fetch_all(pool)
            .await?;
        groups.push(
            rows.into_iter()
                .map(|r| texdojo_api::UsageGroup {
                    id: r.0,
                    name: r.1,
                    runs: r.3 as u64,
                    usage: sums_to_usage(&(r.2, r.3, r.4, r.5, r.6, r.7, r.8, r.9)),
                })
                .collect::<Vec<_>>(),
        );
    }
    let by_model = groups.pop().unwrap_or_default();
    let by_document = groups.pop().unwrap_or_default();
    let by_requester = groups.pop().unwrap_or_default();
    Ok(texdojo_api::UsageReport {
        since: since.to_string(),
        runs: total.1 as u64,
        total: sums_to_usage(&total),
        by_requester,
        by_document,
        by_model,
    })
}

/// Marks runs that were live when the server stopped. Their sessions come back
/// up on their own; the conversation can be picked up by starting a new run in
/// the same session, which resumes it.
pub async fn recover(state: &SharedState) {
    let rows: Vec<RunRow> = match sqlx::query_as(
        "SELECT * FROM agent_runs WHERE status IN ('queued', 'starting', 'running')",
    )
    .fetch_all(&state.db)
    .await
    {
        Ok(r) => r,
        Err(e) => {
            warn!("listing agent runs: {e:#}");
            return;
        }
    };
    for r in rows {
        set_status(
            state,
            &r.id,
            RunStatus::Interrupted,
            Some("the server restarted during the run; start a new run in the same session to continue"),
        )
        .await;
        let _ = append_raw(state, &r.id, "done", json!({"status": "interrupted"}));
    }
}

/// Removes transcripts of runs that ended more than `days` ago. The runs and
/// their usage stay in the database.
pub async fn sweep_transcripts(state: &SharedState, days: u64) -> Result<usize> {
    let cutoff = (time::OffsetDateTime::now_utc() - time::Duration::days(days as i64))
        .format(&time::format_description::well_known::Rfc3339)?;
    let ids: Vec<String> =
        sqlx::query_scalar("SELECT id FROM agent_runs WHERE ended_at IS NOT NULL AND ended_at < ?")
            .bind(&cutoff)
            .fetch_all(&state.db)
            .await?;
    let mut n = 0;
    for id in ids {
        match std::fs::remove_file(transcript_path(state, &id)) {
            Ok(()) => n += 1,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => warn!(run = %id, "removing transcript: {e}"),
        }
    }
    Ok(n)
}

/// Daily cleanup: old transcripts (TEXDOJO_AGENT_TRANSCRIPT_DAYS) and old
/// agent toolchains.
pub async fn sweeper(state: SharedState) {
    let days = state.cfg.agent.transcript_days;
    tokio::time::sleep(Duration::from_secs(900)).await;
    loop {
        let swept = if days == 0 {
            Ok(0)
        } else {
            sweep_transcripts(&state, days).await
        };
        match swept {
            Ok(0) => {}
            Ok(n) => info!("removed {n} agent run transcript(s) older than {days} days"),
            Err(e) => warn!("agent transcript sweep failed: {e:#}"),
        }
        match toolchain::prune(&state).await {
            Ok(0) => {}
            Ok(n) => info!("removed {n} old agent toolchain(s)"),
            Err(e) => warn!("agent toolchain cleanup failed: {e:#}"),
        }
        tokio::time::sleep(Duration::from_secs(24 * 3600)).await;
    }
}

// ---------------------------------------------------------------- live runs

/// A run in progress.
pub struct RunHandle {
    pub id: String,
    pub document_id: String,
    pub session_id: String,
    input: mpsc::UnboundedSender<String>,
    events: broadcast::Sender<Arc<Value>>,
    seq: AtomicU64,
    log: Mutex<Option<std::fs::File>>,
    stop_requested: AtomicBool,
    /// Wakes a queued run that is stopped before it gets a slot.
    stop_notify: tokio::sync::Notify,
    limit_hit: Mutex<Option<String>>,
    agent_failed: Mutex<Option<String>>,
    in_turn: AtomicBool,
    /// Failed-build messages TeX dojo sent Claude since the person last wrote: at most
    /// [`MAX_BUILD_NUDGES`], so a build only a person can fix never keeps Claude going.
    build_nudges: AtomicU8,
    /// Accept edits: each turn merges into main when it ends.
    pub auto_accept: AtomicBool,
    /// The branch tip after the last turn: work saved mid-turn (`texdojo build`) still
    /// makes a turn when nothing changed after it.
    last_turn_tip: Mutex<Option<String>>,
    finishing: AtomicBool,
    last_message: Mutex<String>,
    /// Claude's text in the turn so far (capped), for the chat title after the first reply.
    reply: Mutex<String>,
    pub grant: Arc<Grant>,
    /// The clash the current turn is resolving, if it is a resolve turn.
    resolving: Mutex<Option<Resolving>>,
    /// Resolve turns tried for the clash at hand; back to 0 once a merge lands.
    resolve_tries: AtomicU8,
    /// A turn clashed with main: when this run ends, a new run in the same chat resolves it.
    next_resolve: AtomicBool,
    /// Main's head when the current turn began: messages sent mid-turn tell Claude
    /// which files the owner changed since.
    pub turn_main: Mutex<Option<String>>,
}

impl RunHandle {
    /// Records an event: numbered, appended to the transcript, sent to followers.
    pub fn emit(&self, kind: &str, body: Value) -> u64 {
        let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let v = event_value(seq, kind, body);
        if let Some(f) = self.log.lock().unwrap().as_mut() {
            let mut line = serde_json::to_vec(&v).unwrap_or_default();
            line.push(b'\n');
            if let Err(e) = f.write_all(&line) {
                warn!(run = %self.id, "writing transcript: {e}");
            }
        }
        let _ = self.events.send(Arc::new(v));
        seq
    }

    pub fn last_seq(&self) -> u64 {
        self.seq.load(Ordering::SeqCst)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Arc<Value>> {
        self.events.subscribe()
    }

    fn send(&self, msg: Value) -> bool {
        self.input.send(msg.to_string()).is_ok()
    }

    /// Passes a message to Claude; it joins the current turn if there is one.
    pub fn message(&self, text: &str) -> ApiResult<bool> {
        self.message_with_note(text, None)
    }

    /// A message with a note from TeX dojo added for Claude only (the transcript keeps
    /// what the person wrote).
    pub fn message_with_note(&self, text: &str, note: Option<&str>) -> ApiResult<bool> {
        if self.finishing.load(Ordering::SeqCst) {
            return Err(AppError::new(
                StatusCode::CONFLICT,
                "this run has finished; start a new run to continue the conversation",
            ));
        }
        check_text(text)?;
        *self.last_message.lock().unwrap() = text.to_string();
        self.build_nudges.store(0, Ordering::SeqCst);
        let queued = self.in_turn.swap(true, Ordering::SeqCst);
        self.emit("user", json!({"text": text}));
        let full = match note {
            Some(n) => format!("{text}\n\n{n}"),
            None => text.to_string(),
        };
        self.send(json!({"type": "user", "text": full}));
        Ok(queued)
    }

    pub fn interrupt(&self) {
        self.send(json!({"type": "interrupt"}));
    }

    /// A build Claude started without waiting for it failed. Mid-turn, Claude gets a
    /// message in the turn; between turns, the transcript gets a notice the editor can
    /// offer to fix (it never starts a turn on its own).
    pub fn build_failed(&self, text: &str, commit: &str, errors: &[String]) {
        // Only mid-turn, and only twice per message from the person: Claude stopping to
        // ask for help must end the chain, never restart it.
        let live = !self.finishing.load(Ordering::SeqCst)
            && !self.idle()
            && self.build_nudges.fetch_add(1, Ordering::SeqCst) < MAX_BUILD_NUDGES;
        self.emit(
            "notice",
            json!({"kind": "build_failed", "text": text, "commit": commit,
                   "errors": errors, "told_claude": live}),
        );
        if live {
            self.send(json!({"type": "user", "text": format!(
                "[TeX dojo] {text} Fix it before you finish; `texdojo build` shows the full errors."
            )}));
        }
    }

    pub fn set_model(&self, model: Option<&str>, effort: Option<&str>) {
        self.send(json!({"type": "model", "model": model, "effort": effort}));
    }

    /// Whether Claude is between turns.
    pub fn idle(&self) -> bool {
        !self.in_turn.load(Ordering::SeqCst)
    }

    pub fn stop(&self) {
        self.stop_requested.store(true, Ordering::SeqCst);
        self.stop_notify.notify_one();
        self.send(json!({"type": "stop"}));
    }
}

fn event_value(seq: u64, kind: &str, body: Value) -> Value {
    let mut m = Map::new();
    m.insert("seq".into(), json!(seq));
    m.insert("type".into(), json!(kind));
    m.insert("at".into(), json!(db::now()));
    if let Value::Object(b) = body {
        for (k, v) in b {
            m.entry(k).or_insert(v);
        }
    }
    Value::Object(m)
}

pub fn transcript_path(state: &SharedState, run: &str) -> std::path::PathBuf {
    state
        .cfg
        .data_dir
        .join("agent")
        .join("runs")
        .join(format!("{run}.ndjson"))
}

/// Appends an event to a run that isn't live (recovery, failed starts).
fn append_raw(state: &SharedState, run: &str, kind: &str, body: Value) -> Result<()> {
    let path = transcript_path(state, run);
    let seq = read_events(&path, 0)?
        .last()
        .map_or(0, |v| v["seq"].as_u64().unwrap_or(0))
        + 1;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    let mut line = serde_json::to_vec(&event_value(seq, kind, body))?;
    line.push(b'\n');
    f.write_all(&line)?;
    Ok(())
}

/// Events after `after` from a transcript file.
pub fn read_events(path: &std::path::Path, after: u64) -> Result<Vec<Value>> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    Ok(text
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v["seq"].as_u64().unwrap_or(0) > after)
        .collect())
}

/// Live runs by id.
#[derive(Default)]
pub struct Runs {
    live: Mutex<HashMap<String, Arc<RunHandle>>>,
    /// Slots for running agentd; runs beyond them wait in line.
    slots: std::sync::OnceLock<Arc<tokio::sync::Semaphore>>,
}

impl Runs {
    fn slots(&self, max: usize) -> Arc<tokio::sync::Semaphore> {
        self.slots
            .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(max.max(1))))
            .clone()
    }
    pub fn get(&self, id: &str) -> Option<Arc<RunHandle>> {
        self.live.lock().unwrap().get(id).cloned()
    }
    /// The run going in a session, if any.
    pub fn run_in_session(&self, sid: &str) -> Option<String> {
        self.in_session(sid)
    }
    fn count(&self) -> usize {
        self.live.lock().unwrap().len()
    }
    pub fn has_session(&self, sid: &str) -> bool {
        self.in_session(sid).is_some()
    }
    fn in_session(&self, sid: &str) -> Option<String> {
        self.live
            .lock()
            .unwrap()
            .values()
            .find(|h| h.session_id == sid)
            .map(|h| h.id.clone())
    }
    fn insert(&self, h: Arc<RunHandle>) {
        self.live.lock().unwrap().insert(h.id.clone(), h);
    }
    fn remove(&self, id: &str) {
        self.live.lock().unwrap().remove(id);
    }
}

// ---------------------------------------------------------------- starting

fn check_text(text: &str) -> ApiResult<()> {
    if text.trim().is_empty() {
        return Err(AppError::new(
            StatusCode::BAD_REQUEST,
            "the message is empty",
        ));
    }
    if text.len() > MAX_MESSAGE {
        return Err(AppError::new(
            StatusCode::BAD_REQUEST,
            "the message is too long",
        ));
    }
    Ok(())
}

pub fn valid_effort(e: &str) -> bool {
    matches!(e, "low" | "medium" | "high" | "xhigh" | "max")
}

pub fn valid_model(m: &str) -> bool {
    !m.is_empty()
        && m.len() <= 80
        && m.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-._[]".contains(c))
}

/// The agent identity that authors a requester's runs: `claude` for the owner.
pub async fn agent_identity(state: &SharedState, requester: &Caller) -> Result<Caller> {
    let id = format!("claude-{}", requester.id);
    let existing: Option<IdentityRow> = sqlx::query_as("SELECT * FROM identities WHERE id = ?")
        .bind(&id)
        .fetch_optional(&state.db)
        .await?;
    if let Some(r) = existing {
        return Ok(Caller::from_row(&r));
    }
    let base = if requester.id == db::OWNER_ID {
        "claude".to_string()
    } else {
        format!("claude-{}", requester.name)
    };
    for name in [base.clone(), format!("{base}-agent"), id.clone()] {
        let row = IdentityRow {
            id: id.clone(),
            name,
            kind: "agent".into(),
            token_hash: None,
            documents: "[\"*\"]".into(),
            created_at: db::now(),
        };
        if db::insert_identity(&state.db, &row).await.is_ok() {
            return Ok(Caller::from_row(&row));
        }
    }
    anyhow::bail!("could not create the agent identity {id}")
}

fn clamp_limits(state: &SharedState, req: Option<RunLimits>) -> RunLimits {
    let c = &state.cfg.agent;
    let r = req.unwrap_or_default();
    RunLimits {
        turns: Some(r.turns.unwrap_or(c.max_turns).clamp(1, c.max_turns)),
        minutes: Some(r.minutes.unwrap_or(c.max_minutes).clamp(1, c.max_minutes)),
        tokens: Some(r.tokens.unwrap_or(c.max_tokens).clamp(1, c.max_tokens)),
        usd: Some(r.usd.unwrap_or(c.max_usd).clamp(0.0, c.max_usd)),
    }
}

fn system_append(doc: &DocRow, style: Option<&str>) -> String {
    format!(
        r#"# TeX dojo

You are working in TeX dojo, a server that keeps LaTeX documents in git and compiles them in throwaway containers. The person is editing the document "{title}" (slug `{slug}`) in the TeX dojo editor, with its PDF beside the source, and chats with you from there. The main file is `{main}` and the engine is {engine}.

## Where things are
- `/work` is your working copy of the document, on this chat's own branch. Every file in it is part of the document: TeX dojo commits /work after each of your turns. Keep build byproducts out of it (`.aux`, `.log`, `.fls`, `.fdb_latexmk`, `.synctex.gz`, `.toc`, `.out`, old PDFs); compile into /tmp.
- `/volumes/<name>` holds folders the person attached from their computer: read-only, never committed: a network drive onto their computer, so a file is fetched when it is opened (the first read of a big file takes a moment) and reads fail while their editor is closed. `ls /volumes` to see them (it may be empty). To bring a project in, copy its sources into /work (`cp -r`), skipping byproducts and old PDFs, and make the root file `{main}` (rename it), because TeX dojo compiles `{main}`. Data that should stay outside the document can be read by absolute path, but then the build only works while the folder is attached.
- After each turn TeX dojo builds the PDF the person sees. Depending on their setting your turn merges into the main line right away (they can undo any turn) or waits for their review. Don't run `git commit` or `texdojo end`. Between turns /work can change to take in the person's own edits.

## Writing LaTeX
- Don't hard-wrap prose: write each paragraph on one line, however long. The editor wraps lines on screen, so breaks inside a sentence only get in the way. Keep the breaks that mean something: blank lines between paragraphs, `\\`, one `\item` per line, `\begin`/`\end` and sectioning commands on their own lines, and the line structure of code, tables and math. When TeX dojo commits your turn it joins any prose lines you wrapped anyway (never the person's own lines, and never in a way that changes the PDF), so read a file again before editing text you wrote earlier.
- Write American English. TeX dojo checks the prose lines you add to `.tex` files: after an edit that adds a misspelling or a British spelling (colour, organise) you're told which words, and your turn can't end until they're fixed. A word meant as written (a name, a part number, a term) goes in `texdojo.toml` under `[spell]` as `words = ["..."]`.

## Compiling and checking your work
- The person watches the PDF beside the source. Every `texdojo build` shows in their preview as it runs, so build where they can see it: don't compile with latexmk in this container unless `texdojo build` can't run.
- `texdojo build` saves /work and compiles it with TeX dojo's real build, the one that makes the person's PDF, in its own container. It prints whether the build passed and the TeX errors with context, and writes the full log to `/run/texdojo/build.log`. When the person asks you to build, this is the build they mean; tell them the result.
- TeX dojo builds your work after every turn anyway, and tells you if a build you started fails. You decide whether to wait for a build and look at it.
- Wait and look when the change affects layout: figures, tables, page breaks, a new package or class option. Run `texdojo build`, then look at the pages you changed with `texdojo view <page>` (several pages or a range like `3-5` work too) and open the image it writes with Read. Check what the log can't tell you: float placement, overfull lines running into the margin, ?? for broken references, overlapping labels in plots, odd page breaks.
- Don't page through the PDF to find your work. `texdojo build` lists the pages your changed lines landed on and the figures and tables that moved. `texdojo view main.tex:412` renders the page a line is on (a `\label` name or `figure 3` works too), and `texdojo where <target>` just says the page; `texdojo where` alone lists every figure and table with its page.
- For changes that don't, such as rewording prose, run `texdojo build --no-wait` and keep working, or just end your turn. `texdojo view` waits for a running build before it renders.
- A build takes as long as the person's own (often 10-30 s) and only one runs at a time, so build at checkpoints, not after every edit. Commands may run in the foreground for up to 10 minutes; don't put builds in the background and poll them.
- `texdojo view` defaults to 110 dpi. Use `--dpi 80` to scan layout across several pages and `--dpi 150` to read small text in a figure. Look at the pages you changed and their neighbors, not the whole document.
- When you looked, say what you checked ("checked p. 4-5: the table fits the column now").
- If you must compile here (say `texdojo build` is unavailable), use `latexmk -{engine_flag} -interaction=nonstopmode -outdir=/tmp/build {main}`, and delete /tmp/build after a killed compile, because a truncated `.aux` breaks the next one. This container's memory is shared with you, so a large document can be killed here (exit 137) though it builds fine in TeX dojo's build.

## Trying variants: snippet boards
- When asked to try versions of a figure, chart or equation, use a snippet board, not the document: `.snippets/<name>.tex`, a file of `\snippet{{title}}` variants that build with the document's own preamble, class and files (data/, plots/, figures/), each as its own small cropped page. The document's build ignores boards.
- `texdojo board new --from <label>` makes a board linked to that figure (or `--line N` for one without a label). Its first variant, `Original`, is the figure as it is now: leave it, so the person can compare. The board builds at the figure's width and shows a read-only Current tile.
- Add each variant as its own `\snippet{{title}}` block with a title that says what differs ("Log axis, annotated", not "Variant 3"), one idea per variant. Lines before the first `\snippet` are setup for every variant (`\usepackage` works there).
- `texdojo board build <name>` builds it (about 1 s once warm) and lists each snippet's page, size and errors; fix the ones that broke. Look at each variant with `texdojo board view <name> <title or number>` (it writes an image; open it with Read), then report the variants by title, a line or two each.
- Don't promote unless the person asked you to pick or named one: `texdojo board promote <name> <title>` puts it into the figure, keeping its caption, label and placement. Don't edit the document while working on variants, and don't delete boards you didn't make. `texdojo board help` lists the rest.

## Packages and limits
- TeX Live is complete, and the server's own classes are installed (`kpsewhich <file>` finds them). There is no network besides the Claude API.
- To add TeX, Python or apt packages, list them in `texdojo.toml` (sections `[tex] packages`, `[python] packages`, `[apt] packages`) and run `texdojo deps apply`. Shell escape needs the person's approval (`[build] shell_escape = true`, then they approve it).
- `texdojo help` lists the session commands.

Keep the document compiling."#,
        title = doc.title,
        slug = doc.slug,
        main = doc.main,
        engine = doc.engine,
        engine_flag = match doc.engine.as_str() {
            "pdflatex" => "pdf",
            "xelatex" => "xelatex",
            _ => "lualatex",
        },
    ) + &crate::style::section(style)
}

/// Starts a run: opens (or reuses) the requester's agent session on the
/// document, issues a gateway token, and starts agentd in the container.
pub async fn start(
    state: &SharedState,
    caller: &Caller,
    doc: &DocRow,
    req: StartRun,
) -> ApiResult<AgentRun> {
    start_inner(state, caller, doc, req, None).await
}

/// [`start`], or with `resolving`: a resolve run, whose first message (the prompt) asks
/// Claude to resolve a clash already written into `/work`.
async fn start_inner(
    state: &SharedState,
    caller: &Caller,
    doc: &DocRow,
    req: StartRun,
    resolving: Option<Resolving>,
) -> ApiResult<AgentRun> {
    // Runs are started by people, on whose credential they run.
    caller.require_owner()?;
    if !caller.may_open(doc) {
        return Err(AppError::not_found());
    }
    check_text(&req.prompt)?;
    let unavailable = |m: &str| AppError::new(StatusCode::SERVICE_UNAVAILABLE, m.to_string());
    let Some(key) = state.cfg.agent.secret_key.as_ref() else {
        return Err(unavailable(
            "set TEXDOJO_SECRET_KEY on the server so it can hold a Claude credential",
        ));
    };
    if state.cfg.agent.network.is_none() || state.cfg.agent.gateway_listen.is_none() {
        return Err(unavailable(
            "agent runs need TEXDOJO_AGENT_NETWORK and the model gateway (see docker-compose.yml)",
        ));
    }
    let Some(cred) = credentials::load(&state.db, key, &caller.id).await? else {
        return Err(AppError::new(
            StatusCode::BAD_REQUEST,
            "no Claude credential is stored; run `texdojo agent login`",
        ));
    };
    toolchain::version(&state.cfg.agent.toolchain).map_err(|e| unavailable(&format!("{e:#}")))?;
    let model = req
        .model
        .clone()
        .unwrap_or_else(|| state.cfg.agent.default_model.clone());
    if !valid_model(&model) {
        return Err(AppError::new(StatusCode::BAD_REQUEST, "invalid model name"));
    }
    let effort = req
        .effort
        .clone()
        .or_else(|| state.cfg.agent.default_effort.clone());
    if effort.as_deref().is_some_and(|e| !valid_effort(e)) {
        return Err(AppError::new(
            StatusCode::BAD_REQUEST,
            "effort is one of low, medium, high, xhigh, max",
        ));
    }
    let accept = req.accept.unwrap_or_default();
    if state.agent_runs.count() >= state.cfg.agent.max_runs.max(1) + MAX_QUEUED {
        return Err(unavailable(&format!(
            "{} agent runs are going or queued; stop one or wait",
            state.agent_runs.count()
        )));
    }

    let agent = agent_identity(state, caller).await?;
    let session = match req.session.as_deref() {
        Some("new") => sessions::open_with(state, &agent, doc, true, true).await?,
        Some(sid) => {
            let s = db::get_session(&state.db, sid)
                .await?
                .ok_or_else(|| AppError::new(StatusCode::NOT_FOUND, "no such session"))?;
            if s.document_id != doc.id
                || s.identity_id != agent.id
                || !s.agent
                || s.status() != texdojo_api::SessionStatus::Active
            {
                return Err(AppError::new(
                    StatusCode::CONFLICT,
                    "that session is not an open agent session of yours on this document",
                ));
            }
            // a parked chat gets its container back
            sessions::unpark(state, &s).await?;
            db::get_session(&state.db, &s.id).await?.unwrap_or(s)
        }
        None => sessions::open_with(state, &agent, doc, true, false).await?,
    };
    if !session.agent {
        return Err(AppError::new(
            StatusCode::CONFLICT,
            "the agent's open session on this document was not started for runs; end it first",
        ));
    }
    if let Some(other) = state.agent_runs.in_session(&session.id) {
        return Err(AppError::new(
            StatusCode::CONFLICT,
            format!("run {other} is still going in this session; send it a message instead"),
        ));
    }
    if accept == AcceptMode::Auto {
        // Accept edits: Claude starts from the latest main when the chat holds nothing unmerged.
        sessions::follow_main(state, &session.id).await?;
    }
    let live_session = state
        .sessions
        .get(&session.id)
        .ok_or_else(|| unavailable("the session's container is not running"))?;
    let container = session
        .container_id
        .clone()
        .ok_or_else(|| unavailable("the session has no container"))?;
    let resume: Option<String> = sqlx::query_scalar(
        "SELECT sdk_session_id FROM agent_runs WHERE session_id = ? AND sdk_session_id IS NOT NULL
         ORDER BY started_at DESC LIMIT 1",
    )
    .bind(&session.id)
    .fetch_optional(&state.db)
    .await?;

    let limits = clamp_limits(state, req.limits);
    let rid = format!("run_{}", &db::new_id()[..16]);
    // A slot right away, or the run waits in line (TEXDOJO_AGENT_MAX_RUNS).
    let slot = state
        .agent_runs
        .slots(state.cfg.agent.max_runs)
        .try_acquire_owned()
        .ok();
    let first_status = if slot.is_some() {
        RunStatus::Starting
    } else {
        RunStatus::Queued
    };
    let row = RunRow {
        id: rid.clone(),
        document_id: doc.id.clone(),
        session_id: session.id.clone(),
        requested_by: caller.id.clone(),
        identity_id: agent.id.clone(),
        model: model.clone(),
        status: first_status.as_str().into(),
        prompt: req.prompt.clone(),
        sdk_session_id: None,
        turns: 0,
        limits: serde_json::to_string(&limits)?,
        error: None,
        started_at: db::now(),
        ended_at: None,
        effort: effort.clone(),
        accept: accept.as_str().into(),
        title: None,
    };
    sqlx::query(
        "INSERT INTO agent_runs (id, document_id, session_id, requested_by, identity_id, model, status,
           prompt, turns, limits, started_at, effort, accept)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, 0, ?, ?, ?, ?)",
    )
    .bind(&row.id)
    .bind(&row.document_id)
    .bind(&row.session_id)
    .bind(&row.requested_by)
    .bind(&row.identity_id)
    .bind(&row.model)
    .bind(&row.status)
    .bind(&row.prompt)
    .bind(&row.limits)
    .bind(&row.started_at)
    .bind(&row.effort)
    .bind(&row.accept)
    .execute(&state.db)
    .await?;
    // a new run in a chat that has a title keeps it
    let _ = sqlx::query(
        "UPDATE agent_runs SET title = (SELECT title FROM agent_runs WHERE session_id = ? AND title IS NOT NULL
           ORDER BY started_at LIMIT 1) WHERE id = ?",
    )
    .bind(&row.session_id)
    .bind(&row.id)
    .execute(&state.db)
    .await;

    let (token, grant) = state.agent_grants.issue(Grant {
        run_id: rid.clone(),
        document_id: doc.id.clone(),
        requester_id: caller.id.clone(),
        budget: Budget {
            max_tokens: limits.tokens.unwrap_or(state.cfg.agent.max_tokens),
            max_usd: limits.usd.unwrap_or(state.cfg.agent.max_usd),
        },
        spent: Default::default(),
    });

    let config = json!({
        "model": model,
        "effort": effort,
        "resume": resume,
        "maxTurns": limits.turns,
        "maxBudgetUsd": (cred.kind == CredentialKind::ApiKey).then_some(limits.usd),
        "webSearch": state.cfg.agent.web_search,
        "systemAppend": system_append(doc, crate::style::guide(state).await.as_deref()),
    });
    let env = vec![
        format!("HOME={AGENT_HOME}"),
        format!("ANTHROPIC_BASE_URL={}", state.cfg.agent.gateway_url),
        format!("ANTHROPIC_API_KEY={token}"),
        "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1".into(),
        "DISABLE_AUTOUPDATER=1".into(),
        "DISABLE_TELEMETRY=1".into(),
        "DISABLE_ERROR_REPORTING=1".into(),
        format!("AGENTD_CONFIG={config}"),
    ];
    let dir = transcript_path(state, &rid);
    std::fs::create_dir_all(dir.parent().context("transcript folder")?)?;
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&dir)?;
    let (input, input_rx) = mpsc::unbounded_channel();
    // the branch tip now (catching up with main may have moved it)
    let start_tip = db::get_session(&state.db, &session.id)
        .await?
        .and_then(|s| s.last_commit)
        .or_else(|| session.last_commit.clone());
    let (events, _) = broadcast::channel(1024);
    let handle = Arc::new(RunHandle {
        id: rid.clone(),
        document_id: doc.id.clone(),
        session_id: session.id.clone(),
        input,
        events,
        seq: AtomicU64::new(0),
        log: Mutex::new(Some(log)),
        stop_requested: AtomicBool::new(false),
        stop_notify: tokio::sync::Notify::new(),
        limit_hit: Mutex::new(None),
        agent_failed: Mutex::new(None),
        in_turn: AtomicBool::new(false),
        build_nudges: AtomicU8::new(0),
        auto_accept: AtomicBool::new(accept == AcceptMode::Auto),
        last_turn_tip: Mutex::new(start_tip),
        finishing: AtomicBool::new(false),
        last_message: Mutex::new(String::new()),
        reply: Mutex::new(String::new()),
        grant,
        resolving: Mutex::new(None),
        resolve_tries: AtomicU8::new(resolving.as_ref().map_or(0, |r| r.attempt)),
        next_resolve: AtomicBool::new(false),
        turn_main: Mutex::new(
            resolving
                .as_ref()
                .map(|r| r.clash.main.to_string())
                .or_else(|| doc.head.clone()),
        ),
    });
    state.agent_runs.insert(handle.clone());
    handle.emit(
        "status",
        json!({"status": first_status.as_str(), "session": session.id, "model": row.model, "resume": resume.is_some()}),
    );
    match resolving {
        Some(r) => {
            // not the person's words: shown as a resolve event, sent to Claude as a message
            *handle.last_message.lock().unwrap() = format!(
                "resolve the clash with {}'s edits in {}",
                state.cfg.owner_name,
                r.clash.paths.join(", ")
            );
            handle.emit(
                "resolve",
                json!({"status": "started", "paths": r.clash.paths, "attempt": r.attempt,
                       "main": r.clash.main.to_string(), "tip": r.clash.tip.to_string()}),
            );
            *handle.resolving.lock().unwrap() = Some(r);
            handle.in_turn.store(true, Ordering::SeqCst);
            handle.send(json!({"type": "user", "text": req.prompt}));
        }
        None => {
            handle.message(&req.prompt)?;
        }
    }
    info!(run = %rid, doc = %doc.slug, session = %session.id, queued = slot.is_none(), "agent run started");

    let ctx = Drive {
        state: state.clone(),
        handle: handle.clone(),
        doc: doc.clone(),
        session,
        requester: caller.name.clone(),
        kind: cred.kind,
        minutes: limits.minutes.unwrap_or(state.cfg.agent.max_minutes),
        container,
        builds: Mutex::new(Vec::new()),
        resolved: Mutex::new(None),
        _conn: sessions::Connection::new(live_session),
    };
    tokio::spawn(launch(ctx, slot, env, input_rx));
    let row = get_row(&state.db, &rid).await?.unwrap_or(row);
    Ok(to_api(state, &row).await?)
}

/// Waits for a slot (unless the run already has one), then starts agentd and
/// drives the run. A run stopped while it waits ends without starting.
async fn launch(
    ctx: Drive,
    slot: Option<tokio::sync::OwnedSemaphorePermit>,
    env: Vec<String>,
    input_rx: mpsc::UnboundedReceiver<String>,
) {
    let h = ctx.handle.clone();
    let state = ctx.state.clone();
    let slot = match slot {
        Some(s) => s,
        None => {
            let slots = state.agent_runs.slots(state.cfg.agent.max_runs);
            let acquired = tokio::select! {
                s = slots.acquire_owned() => s.ok(),
                _ = h.stop_notify.notified() => None,
            };
            match acquired {
                Some(s) if !h.stop_requested.load(Ordering::SeqCst) => {
                    set_status(&state, &h.id, RunStatus::Starting, None).await;
                    h.emit("status", json!({"status": "starting"}));
                    s
                }
                _ => return end_unstarted(&ctx, RunStatus::Stopped, None).await,
            }
        }
    };
    let exec = match texdojo_runner::exec_attached(
        &state.docker,
        &ctx.container,
        vec![
            format!("{TOOLCHAIN_DIR}/node"),
            format!("{TOOLCHAIN_DIR}/agentd.mjs"),
        ],
        &state.cfg.run_user,
        texdojo_runner::WORKDIR,
        false,
        env,
    )
    .await
    {
        Ok(e) => e,
        Err(e) => {
            let msg = format!("could not start agentd: {e:#}");
            return end_unstarted(&ctx, RunStatus::Failed, Some(&msg)).await;
        }
    };
    drive(ctx, exec, input_rx).await;
    drop(slot);
}

/// Ends a run that never started agentd.
async fn end_unstarted(ctx: &Drive, status: RunStatus, error: Option<&str>) {
    let h = &ctx.handle;
    let state = &ctx.state;
    h.finishing.store(true, Ordering::SeqCst);
    state.agent_grants.revoke_run(&h.id);
    set_status(state, &h.id, status, error).await;
    if let Some(e) = error {
        warn!(run = %h.id, "agent run failed: {e}");
        h.emit("error", json!({"message": e}));
    }
    h.emit("done", json!({"status": status.as_str(), "limit": null}));
    state.agent_runs.remove(&h.id);
    *h.log.lock().unwrap() = None;
    info!(run = %h.id, status = status.as_str(), "agent run ended before it started");
}

// ---------------------------------------------------------------- accept edits

/// Switches a run between accept edits and manual. Turning accept edits on
/// takes what is waiting on the session branch into main (once Claude is idle).
pub async fn set_accept(state: &SharedState, r: &RunRow, mode: AcceptMode) -> ApiResult<()> {
    sqlx::query("UPDATE agent_runs SET accept = ? WHERE id = ?")
        .bind(mode.as_str())
        .bind(&r.id)
        .execute(&state.db)
        .await?;
    let live = state.agent_runs.get(&r.id);
    if let Some(h) = &live {
        h.auto_accept
            .store(mode == AcceptMode::Auto, Ordering::SeqCst);
        h.emit("accept", json!({"mode": mode.as_str()}));
    }
    if mode == AcceptMode::Auto {
        let requester = db::get_identity(&state.db, &r.requested_by)
            .await?
            .map(|i| i.name)
            .unwrap_or_default();
        match &live {
            Some(h) => {
                let idle = h.idle();
                accept_turns(state, h, &r.session_id, &requester, idle).await
            }
            None => {
                // The run has ended: merge on its own, reported in the result.
                let trailers = vec![
                    ("Run".to_string(), r.id.clone()),
                    ("On-behalf-of".to_string(), requester),
                ];
                match sessions::merge_turn(state, &r.session_id, true, trailers).await? {
                    sessions::TurnMerge::Merged { main, .. } => {
                        sqlx::query(
                            "UPDATE agent_turns SET status = 'merged', main_commit = ?
                             WHERE session_id = ? AND status IN ('branch', 'conflict')",
                        )
                        .bind(main.to_string())
                        .bind(&r.session_id)
                        .execute(&state.db)
                        .await?;
                    }
                    sessions::TurnMerge::Conflict(paths) => {
                        sqlx::query(
                            "UPDATE agent_turns SET status = 'conflict' WHERE session_id = ? AND status = 'branch'",
                        )
                        .bind(&r.session_id)
                        .execute(&state.db)
                        .await?;
                        // Claude resolves it in a new run of the chat
                        if resolve_in_new_run(state, r, 1).await?.is_none() {
                            return Err(AppError::new(
                                StatusCode::CONFLICT,
                                format!(
                                    "the chat's changes conflict with main in: {}; review the session",
                                    paths.join(", ")
                                ),
                            ));
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(())
}

pub async fn list_turns(state: &SharedState, rid: &str) -> Result<Vec<texdojo_api::RunTurn>> {
    type Row = (
        i64,
        String,
        String,
        Option<String>,
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        bool,
    );
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT turn, commit_sha, status, main_commit, at, kind, resolves_main, resolves_tip, paths, reviewed
         FROM agent_turns WHERE run_id = ? ORDER BY turn",
    )
    .bind(rid)
    .fetch_all(&state.db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| texdojo_api::RunTurn {
            turn: r.0 as u32,
            commit: r.1,
            status: r.2,
            main_commit: r.3,
            at: r.4,
            kind: r.5,
            resolves_main: r.6,
            resolves_tip: r.7,
            paths: r
                .8
                .and_then(|p| serde_json::from_str(&p).ok())
                .unwrap_or_default(),
            reviewed: r.9,
        })
        .collect())
}

/// Undo turn: reverts one merged turn on the main line, as a new commit.
pub async fn revert_turn(
    state: &SharedState,
    caller: &Caller,
    r: &RunRow,
    turn: u32,
) -> ApiResult<texdojo_api::RunTurn> {
    caller.require_owner()?;
    let row: Option<(String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT commit_sha, status, kind, main_commit FROM agent_turns WHERE run_id = ? AND turn = ?",
    )
    .bind(&r.id)
    .bind(turn as i64)
    .fetch_optional(&state.db)
    .await?;
    let Some((commit, status, kind, took_in)) = row else {
        return Err(AppError::new(StatusCode::NOT_FOUND, "no such turn"));
    };
    if status != "merged" {
        return Err(AppError::new(
            StatusCode::CONFLICT,
            format!("only a turn that is on main can be undone (this one is {status})"),
        ));
    }
    let c = git2::Oid::from_str(&commit)
        .map_err(|e| AppError::new(StatusCode::BAD_REQUEST, e.to_string()))?;
    let lock = state.doc_lock(&r.document_id);
    let reverted = {
        let _g = lock.lock().await;
        let author = caller.author(state, None);
        let title: String = sqlx::query_scalar("SELECT prompt FROM agent_runs WHERE id = ?")
            .bind(&r.id)
            .fetch_one(&state.db)
            .await?;
        let msg = if kind == "resolve" {
            format!(
                "Undo Claude's resolution of the clash with {}'s edits\n\nReverts {commit} against the main line it merged with.",
                state.cfg.owner_name
            )
        } else {
            format!(
                "Undo Claude's turn {turn}: {}\n\nReverts {commit}.",
                first_line(&title, 60)
            )
        };
        // A resolve turn merged main into the chat: undo it against main's side (parent 2),
        // which puts back the owner's text and drops the chat's clashing change with it.
        let mainline = if kind == "resolve" { 2 } else { 0 };
        docs::with_repo(
            state,
            &r.document_id,
            move |repo| -> Result<std::result::Result<git2::Oid, Vec<String>>> {
                let head = crate::gitrepo::head(repo)?.context("no main line")?;
                match crate::gitrepo::revert_tree(repo, c, head, mainline)? {
                    Ok(tree) => Ok(Ok(crate::gitrepo::commit(
                        repo,
                        crate::gitrepo::MAIN,
                        Some(head),
                        &[head],
                        tree,
                        &author,
                        &msg,
                    )?)),
                    Err(paths) => Ok(Err(paths)),
                }
            },
        )
        .await?
    };
    let main = match reverted {
        Ok(m) => m,
        Err(paths) => {
            return Err(AppError::new(
                StatusCode::CONFLICT,
                format!(
                "later changes touch the same lines, so the turn can't be undone on its own: {}",
                paths.join(", ")
            ),
            ))
        }
    };
    docs::after_commit(state, &r.document_id, main, &caller.name).await?;
    sqlx::query(
        "UPDATE agent_turns SET status = 'reverted', main_commit = ?, reviewed = 1 WHERE run_id = ? AND turn = ?",
    )
    .bind(main.to_string())
    .bind(&r.id)
    .bind(turn as i64)
    .execute(&state.db)
    .await?;
    if kind == "resolve" {
        // the clashing turns it carried into main are undone with it
        sqlx::query(
            "UPDATE agent_turns SET status = 'reverted' WHERE session_id = ? AND status = 'merged' AND main_commit = ?",
        )
        .bind(&r.session_id)
        .bind(took_in)
        .execute(&state.db)
        .await?;
    }
    // Claude's working copy follows, unless it is mid-turn (the next merge keeps the undo).
    let busy = state
        .agent_runs
        .in_session(&r.session_id)
        .and_then(|id| state.agent_runs.get(&id))
        .is_some_and(|h| !h.idle());
    if !busy {
        if let Err(e) = sessions::follow_main(state, &r.session_id).await {
            warn!(run = %r.id, "moving the session to main after an undo: {e:#}");
        }
    }
    if let Some(h) = state.agent_runs.get(&r.id) {
        h.emit("revert", json!({"turn": turn, "main": main.to_string()}));
    }
    list_turns(state, &r.id)
        .await?
        .into_iter()
        .find(|t| t.turn == turn)
        .ok_or_else(|| AppError::new(StatusCode::NOT_FOUND, "no such turn"))
}

/// Marks a resolve turn as looked at.
pub async fn mark_reviewed(state: &SharedState, r: &RunRow, turn: u32) -> ApiResult<()> {
    let n = sqlx::query("UPDATE agent_turns SET reviewed = 1 WHERE run_id = ? AND turn = ?")
        .bind(&r.id)
        .bind(turn as i64)
        .execute(&state.db)
        .await?
        .rows_affected();
    if n == 0 {
        return Err(AppError::new(StatusCode::NOT_FOUND, "no such turn"));
    }
    Ok(())
}

// ---------------------------------------------------------------- driving

struct Drive {
    state: SharedState,
    handle: Arc<RunHandle>,
    doc: DocRow,
    session: SessionRow,
    requester: String,
    kind: CredentialKind,
    minutes: u64,
    container: String,
    /// Builds of this run's commits; the run reports them before it's done.
    builds: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// The resolve turn just saved (its clash and commit), for the turn record.
    resolved: Mutex<Option<(Resolving, git2::Oid)>>,
    /// Keeps the session from ending as idle while the run goes.
    _conn: sessions::Connection,
}

async fn drive(
    ctx: Drive,
    exec: texdojo_runner::Exec,
    mut input_rx: mpsc::UnboundedReceiver<String>,
) {
    let h = ctx.handle.clone();
    let state = ctx.state.clone();
    let mut stdin = exec.input;
    let writer = tokio::spawn(async move {
        while let Some(line) = input_rx.recv().await {
            if stdin.write_all(line.as_bytes()).await.is_err()
                || stdin.write_all(b"\n").await.is_err()
                || stdin.flush().await.is_err()
            {
                break;
            }
        }
        let _ = stdin.shutdown().await;
    });

    set_status(&state, &h.id, RunStatus::Running, None).await;
    let mut output = exec.output;
    let mut buf: Vec<u8> = Vec::new();
    let mut deadline = tokio::time::Instant::now() + Duration::from_secs(ctx.minutes * 60);
    let mut stopping_since: Option<tokio::time::Instant> = None;
    let mut failure: Option<String> = None;
    let mut exited = false;

    while !exited {
        let next = match tokio::time::timeout_at(deadline, output.next()).await {
            Ok(n) => n,
            Err(_) => {
                if stopping_since.is_none() {
                    *h.limit_hit.lock().unwrap() = Some("minutes".into());
                    h.emit("limit", json!({"limit": "minutes", "minutes": ctx.minutes}));
                    h.stop();
                    stopping_since = Some(tokio::time::Instant::now());
                    deadline = tokio::time::Instant::now() + STOP_GRACE;
                    continue;
                }
                warn!(run = %h.id, "agentd did not stop in time; terminating it");
                terminate(&state, &ctx.container).await;
                failure.get_or_insert_with(|| "the run had to be terminated".into());
                break;
            }
        };
        let chunk = match next {
            None => break,
            Some(Err(e)) => {
                failure = Some(format!("lost the connection to agentd: {e}"));
                break;
            }
            Some(Ok(LogOutput::StdOut { message })) | Some(Ok(LogOutput::Console { message })) => {
                message
            }
            Some(Ok(LogOutput::StdErr { message })) => {
                let text = String::from_utf8_lossy(&message);
                h.emit("stderr", json!({"text": truncate(&text, 4000)}));
                continue;
            }
            Some(Ok(_)) => continue,
        };
        buf.extend_from_slice(&chunk);
        while let Some(i) = buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = buf.drain(..=i).collect();
            let Ok(v) = serde_json::from_slice::<Value>(&line) else {
                let text = String::from_utf8_lossy(&line);
                if !text.trim().is_empty() {
                    h.emit("stderr", json!({"text": truncate(text.trim_end(), 4000)}));
                }
                continue;
            };
            if let Some(msg) = v.get("sdk") {
                on_sdk(&ctx, msg).await;
            } else if let Some(a) = v.get("agentd") {
                if on_agentd(&ctx, a).await {
                    exited = true;
                }
            }
        }
        if h.stop_requested.load(Ordering::SeqCst) && stopping_since.is_none() {
            stopping_since = Some(tokio::time::Instant::now());
            deadline = deadline.min(tokio::time::Instant::now() + STOP_GRACE);
        }
    }

    h.finishing.store(true, Ordering::SeqCst);
    writer.abort();
    // Whatever Claude left after its last turn (say, when stopped mid-turn).
    commit_turn(&ctx, "Claude: work when the run ended", true).await;
    state.agent_grants.revoke_run(&h.id);
    // Report the last turn's build before the run is done.
    let pending: Vec<_> = std::mem::take(&mut *ctx.builds.lock().unwrap());
    let wait = state.cfg.limits.timeout + Duration::from_secs(120);
    for b in pending {
        let _ = tokio::time::timeout(wait, b).await;
    }

    let limit = h.limit_hit.lock().unwrap().clone();
    if failure.is_none() && limit.is_none() && !h.stop_requested.load(Ordering::SeqCst) {
        failure = h.agent_failed.lock().unwrap().clone();
    }
    let status = if let Some(f) = &failure {
        if limit.is_some() {
            RunStatus::Limit
        } else {
            warn!(run = %h.id, "agent run failed: {f}");
            RunStatus::Failed
        }
    } else if limit.is_some() {
        RunStatus::Limit
    } else if h.stop_requested.load(Ordering::SeqCst) {
        RunStatus::Stopped
    } else {
        RunStatus::Done
    };
    set_status(&state, &h.id, status, failure.as_deref()).await;
    if let Some(f) = &failure {
        h.emit("error", json!({"message": f}));
    }
    // The session is free now: a turn that clashed with main gets its resolve run.
    state.agent_runs.remove(&h.id);
    // (A stop that came after the clashing turn ended doesn't count: the editor stops every
    // run whose turn is over, to free its slot.)
    if h.next_resolve.load(Ordering::SeqCst)
        && !matches!(status, RunStatus::Failed | RunStatus::Limit)
    {
        let attempt = h.resolve_tries.load(Ordering::SeqCst) + 1;
        let next = match get_row(&state.db, &h.id).await {
            Ok(Some(row)) => resolve_in_new_run(&state, &row, attempt).await,
            Ok(None) => Ok(None),
            Err(e) => Err(e.into()),
        };
        match next {
            Ok(Some(run)) => {
                h.emit(
                    "resolve",
                    json!({"status": "started", "run": run.id, "attempt": attempt}),
                );
            }
            Ok(None) => {}
            Err(e) => {
                h.emit(
                    "resolve",
                    json!({"status": "error", "message": e.message()}),
                );
            }
        }
    }
    let usage = usage_of(&state.db, &h.id).await.unwrap_or_default();
    h.emit("usage", serde_json::to_value(&usage).unwrap_or_default());
    h.emit("done", json!({"status": status.as_str(), "limit": limit}));
    *h.log.lock().unwrap() = None;
    info!(run = %h.id, status = status.as_str(), "agent run ended");
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

async fn on_sdk(ctx: &Drive, msg: &Value) {
    let h = &ctx.handle;
    if msg["type"] == "system" && msg["subtype"] == "init" {
        if let Some(sid) = msg["session_id"].as_str() {
            let _ = sqlx::query(
                "UPDATE agent_runs SET sdk_session_id = ? WHERE id = ? AND sdk_session_id IS NULL",
            )
            .bind(sid)
            .bind(&h.id)
            .execute(&ctx.state.db)
            .await;
        }
    }
    if msg["type"] == "assistant" {
        if let Some(blocks) = msg["message"]["content"].as_array() {
            let mut r = h.reply.lock().unwrap();
            for b in blocks {
                if b["type"] == "text" && r.len() < 2000 {
                    r.push_str(b["text"].as_str().unwrap_or(""));
                    r.push('\n');
                }
            }
        }
    }
    h.emit("sdk", json!({"message": msg}));
}

/// After a chat's first reply: asks Claude for a short title in the background, stores it on
/// the chat's runs and tells followers. Does nothing when the chat has a title already.
fn title_chat(ctx: &Drive) {
    let reply = std::mem::take(&mut *ctx.handle.reply.lock().unwrap());
    let state = ctx.state.clone();
    let handle = ctx.handle.clone();
    let requester = ctx.requester.clone();
    tokio::spawn(async move {
        let has: Option<(Option<String>, String)> = sqlx::query_as(
            "SELECT (SELECT title FROM agent_runs WHERE session_id = r.session_id AND title IS NOT NULL LIMIT 1),
                    (SELECT prompt FROM agent_runs WHERE session_id = r.session_id ORDER BY started_at LIMIT 1)
             FROM agent_runs r WHERE r.id = ?",
        )
        .bind(&handle.id)
        .fetch_optional(&state.db)
        .await
        .ok()
        .flatten();
        let Some((None, prompt)) = has else { return };
        let Some(title) = super::naming::suggest_title(&state, &requester, &prompt, &reply).await
        else {
            return;
        };
        let r =
            sqlx::query("UPDATE agent_runs SET title = ? WHERE session_id = ? AND title IS NULL")
                .bind(&title)
                .bind(&handle.session_id)
                .execute(&state.db)
                .await;
        if r.is_ok() {
            handle.emit("title", json!({"title": title}));
        }
    });
}

/// Renames a chat: every run in the run's session.
pub async fn set_title(state: &SharedState, r: &RunRow, title: &str) -> ApiResult<String> {
    let t = title.split_whitespace().collect::<Vec<_>>().join(" ");
    if t.is_empty() || t.chars().count() > 120 {
        return Err(AppError::new(
            StatusCode::BAD_REQUEST,
            "a chat title is 1-120 characters",
        ));
    }
    sqlx::query("UPDATE agent_runs SET title = ? WHERE session_id = ?")
        .bind(&t)
        .bind(&r.session_id)
        .execute(&state.db)
        .await?;
    if let Some(h) = state.agent_runs.get(&r.id) {
        h.emit("title", json!({"title": t}));
    }
    Ok(t)
}

/// Handles one agentd event; true once agentd has exited.
async fn on_agentd(ctx: &Drive, a: &Value) -> bool {
    let h = &ctx.handle;
    let event = a["event"].as_str().unwrap_or("");
    match event {
        "ready" => {
            h.emit("status", json!({"status": "running"}));
        }
        "turn_end" => {
            h.in_turn
                .store(!a["idle"].as_bool().unwrap_or(true), Ordering::SeqCst);
            let _ = sqlx::query("UPDATE agent_runs SET turns = turns + 1 WHERE id = ?")
                .bind(&h.id)
                .execute(&ctx.state.db)
                .await;
            h.emit(
                "turn_end",
                json!({"subtype": a["subtype"], "interrupted": a["interrupted"], "idle": a["idle"]}),
            );
            let last = h.last_message.lock().unwrap().clone();
            commit_turn(ctx, &format!("Claude: {}", first_line(&last, 60)), h.idle()).await;
            title_chat(ctx);
            let spent = *h.grant.spent.lock().unwrap();
            h.emit(
                "usage",
                json!({"calls": spent.calls, "input_tokens": spent.input_tokens,
                       "output_tokens": spent.output_tokens, "cache_read_tokens": spent.cache_read_tokens,
                       "cache_write_tokens": spent.cache_write_tokens, "web_searches": spent.web_searches,
                       "cost_usd": spent.cost_usd}),
            );
            if let Some(hit) = h.grant.limit_hit(ctx.kind) {
                *h.limit_hit.lock().unwrap() = Some(hit.as_str().into());
                h.emit("limit", json!({"limit": hit.as_str()}));
                h.stop();
            }
            if a["subtype"] == "error_max_turns" {
                *h.limit_hit.lock().unwrap() = Some("turns".into());
                h.emit("limit", json!({"limit": "turns"}));
            }
        }
        "exit" => {
            if a["reason"] == "error" {
                *h.agent_failed.lock().unwrap() = Some("Claude Code stopped with an error".into());
            }
            return true;
        }
        "stderr" => {
            h.emit("stderr", json!({"text": a["text"]}));
        }
        "accepted" | "rejected" | "interrupted" | "model" | "error" => {
            let mut body = a.clone();
            if let Value::Object(m) = &mut body {
                m.remove("event");
            }
            if event == "model" {
                if let Some(m) = a["model"].as_str() {
                    let _ = sqlx::query("UPDATE agent_runs SET model = ? WHERE id = ?")
                        .bind(m)
                        .bind(&h.id)
                        .execute(&ctx.state.db)
                        .await;
                }
                if let Some(e) = a["effort"].as_str() {
                    let _ = sqlx::query("UPDATE agent_runs SET effort = ? WHERE id = ?")
                        .bind(e)
                        .bind(&h.id)
                        .execute(&ctx.state.db)
                        .await;
                }
            }
            h.emit(event, body);
        }
        _ => {}
    }
    false
}

fn first_line(s: &str, max: usize) -> String {
    let line = s
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    if line.chars().count() <= max {
        line.to_string()
    } else {
        format!("{}…", line.chars().take(max).collect::<String>())
    }
}

/// Commits /work on the session branch and starts a build of the commit.
async fn commit_turn(ctx: &Drive, message: &str, idle: bool) {
    let committed = save_turn(ctx, message).await;
    let h = &ctx.handle;
    if let Some(tip) = committed {
        let turn: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agent_turns WHERE run_id = ?")
            .bind(&h.id)
            .fetch_one(&ctx.state.db)
            .await
            .unwrap_or(0)
            + 1;
        let resolved = ctx
            .resolved
            .lock()
            .unwrap()
            .take()
            .filter(|(_, c)| *c == tip)
            .map(|(r, _)| r);
        let _ = sqlx::query(
            "INSERT OR REPLACE INTO agent_turns (run_id, turn, session_id, document_id, commit_sha, status, at,
               kind, resolves_main, resolves_tip, paths, reviewed)
             VALUES (?, ?, ?, ?, ?, 'branch', ?, ?, ?, ?, ?, ?)",
        )
        .bind(&h.id)
        .bind(turn)
        .bind(&ctx.session.id)
        .bind(&ctx.doc.id)
        .bind(tip.to_string())
        .bind(db::now())
        .bind(if resolved.is_some() { "resolve" } else { "turn" })
        .bind(resolved.as_ref().map(|r| r.clash.main.to_string()))
        .bind(resolved.as_ref().map(|r| r.clash.tip.to_string()))
        .bind(resolved.as_ref().map(|r| serde_json::to_string(&r.clash.paths).unwrap_or_default()))
        .bind(resolved.is_none())
        .execute(&ctx.state.db)
        .await;
    }
    if h.auto_accept.load(Ordering::SeqCst) {
        accept_turns(&ctx.state, h, &ctx.session.id, &ctx.requester, idle).await;
    }
}

/// Accept edits: takes the session's turns into main and reports it.
pub(crate) async fn accept_turns(
    state: &SharedState,
    h: &RunHandle,
    sid: &str,
    requester: &str,
    idle: bool,
) {
    let trailers = vec![
        ("Run".to_string(), h.id.clone()),
        ("On-behalf-of".to_string(), requester.to_string()),
    ];
    let r = sessions::merge_turn(state, sid, idle, trailers).await;
    let pending =
        "SELECT turn FROM agent_turns WHERE run_id = ? AND status IN ('branch', 'conflict')";
    match r {
        Ok(sessions::TurnMerge::Nothing) => {}
        Ok(sessions::TurnMerge::Merged { main, fast_forward }) => {
            let turns: Vec<i64> = sqlx::query_scalar(pending)
                .bind(&h.id)
                .fetch_all(&state.db)
                .await
                .unwrap_or_default();
            let _ = sqlx::query(
                "UPDATE agent_turns SET status = 'merged', main_commit = ?
                 WHERE session_id = ? AND status IN ('branch', 'conflict')",
            )
            .bind(main.to_string())
            .bind(sid)
            .execute(&state.db)
            .await;
            h.emit(
                "merge",
                json!({"status": "merged", "main": main.to_string(), "fast_forward": fast_forward, "turns": turns}),
            );
            if h.resolve_tries.swap(0, Ordering::SeqCst) > 0 {
                h.emit(
                    "resolve",
                    json!({"status": "merged", "main": main.to_string(), "turns": turns}),
                );
            }
        }
        Ok(sessions::TurnMerge::Deferred) => {
            h.emit("merge", json!({"status": "deferred"}));
        }
        Ok(sessions::TurnMerge::Conflict(paths)) => {
            let _ = sqlx::query(
                "UPDATE agent_turns SET status = 'conflict' WHERE session_id = ? AND status = 'branch'",
            )
            .bind(sid)
            .execute(&state.db)
            .await;
            h.emit("merge", json!({"status": "conflict", "paths": paths}));
            // Claude finished its turn (it wasn't stopped): a new run in this chat resolves
            // the clash as soon as this one ends.
            let stopped =
                h.stop_requested.load(Ordering::SeqCst) || h.limit_hit.lock().unwrap().is_some();
            if idle && !stopped {
                if h.resolve_tries.load(Ordering::SeqCst) < MAX_RESOLVE_TRIES {
                    // said once, though the run's last save checks the merge again
                    if !h.next_resolve.swap(true, Ordering::SeqCst) {
                        h.emit("resolve", json!({"status": "queued", "paths": paths}));
                    }
                } else {
                    h.emit("resolve", json!({"status": "gave_up", "paths": paths}));
                }
            }
        }
        Err(e) => {
            h.emit(
                "merge",
                json!({"status": "error", "message": format!("{e:#}")}),
            );
        }
    }
}

/// Starts a resolve run in a chat whose turn clashed with main: main is merged into
/// Claude's working copy with conflict markers in the clashing files, and Claude is asked
/// to resolve them, the owner's text winning where the two contradict. Its commit merges
/// main into the branch, so it then merges into main cleanly (unless the owner edited the
/// same lines yet again). None when there is no clash any more.
///
/// Boxed: a run's end starts the next run, whose end may start another.
pub(crate) fn resolve_in_new_run(
    state: &SharedState,
    r: &RunRow,
    attempt: u8,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ApiResult<Option<AgentRun>>> + Send>> {
    let (state, r) = (state.clone(), r.clone());
    Box::pin(async move { resolve_run(&state, &r, attempt).await })
}

async fn resolve_run(state: &SharedState, r: &RunRow, attempt: u8) -> ApiResult<Option<AgentRun>> {
    let Some(clash) = sessions::write_clash(state, &r.session_id).await? else {
        return Ok(None);
    };
    let doc = db::get_document(&state.db, &r.document_id)
        .await?
        .ok_or_else(AppError::not_found)?;
    let identity = db::get_identity(&state.db, &r.requested_by)
        .await?
        .ok_or_else(AppError::not_found)?;
    let caller = Caller::from_row(&identity);
    let req = StartRun {
        prompt: resolve_prompt(&state.cfg.owner_name, &clash.paths, attempt),
        model: Some(r.model.clone()),
        session: Some(r.session_id.clone()),
        limits: None,
        effort: r.effort.clone(),
        accept: Some(AcceptMode::Auto),
    };
    let run = start_inner(
        state,
        &caller,
        &doc,
        req,
        Some(Resolving { clash, attempt }),
    )
    .await?;
    Ok(Some(run))
}

fn resolve_prompt(owner: &str, paths: &[String], attempt: u8) -> String {
    let files = paths.join(", ");
    let again = if attempt > 1 {
        format!("{owner} edited the same lines again while you resolved the last clash. ")
    } else {
        String::new()
    };
    format!(
        "[TeX dojo] {again}While you were working, {owner} edited the same lines you changed in {files}, \
         so your work could not merge into the main line. /work now holds the main line merged \
         into your work. In {files}, each clash sits between conflict markers: \
         `<<<<<<< {ours}` (your version), `||||||| {base}` (the text before either of you \
         changed it), `=======`, and `>>>>>>> {theirs}` ({owner}'s version).\n\n\
         Resolve every clash: keep both intents where they fit together; where they directly \
         contradict, keep {owner}'s text. Change nothing outside the clashes. Remove every marker \
         line, then run `texdojo build` to check the document still compiles. Finish with one \
         or two sentences on what you kept from each side.",
        ours = crate::gitrepo::OURS_LABEL,
        base = crate::gitrepo::BASE_LABEL,
        theirs = crate::gitrepo::THEIRS_LABEL,
    )
}

/// Commits the session's working copy as one turn; the new commit, if any.
async fn save_turn(ctx: &Drive, message: &str) -> Option<git2::Oid> {
    let h = &ctx.handle;
    let trailers = vec![
        ("Run".to_string(), h.id.clone()),
        ("On-behalf-of".to_string(), ctx.requester.clone()),
    ];
    let live = ctx.state.sessions.get(&ctx.session.id);
    let _guard = match &live {
        Some(l) => Some(l.lock.lock().await),
        None => None,
    };
    let session = db::get_session(&ctx.state.db, &ctx.session.id)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| ctx.session.clone());
    // A resolve turn: its commit merges main in, once the markers are gone.
    let resolving = h.resolving.lock().unwrap().take();
    let mut merge_parent = None;
    if let Some(r) = &resolving {
        let left = sessions::marked_paths(&ctx.state, &session.id, &r.clash.paths)
            .await
            .unwrap_or_default();
        if left.is_empty() {
            merge_parent = Some(r.clash.main);
        } else {
            // Put the clashing files back to Claude's own version: the turn stays unmerged.
            let _ =
                sessions::reset_work(&ctx.state, &session.id, r.clash.scratch, r.clash.tip).await;
            h.emit(
                "resolve",
                json!({"status": "failed", "paths": left, "message": "conflict markers were left in the files"}),
            );
        }
    }
    let saved =
        sessions::save_with(&ctx.state, &session, Some(message), trailers, merge_parent).await;
    if let (Some(r), Ok((tip, true)), Some(_)) = (&resolving, &saved, merge_parent) {
        *ctx.resolved.lock().unwrap() = Some((r.clone(), *tip));
    }
    match saved {
        Ok((tip, changed)) => {
            let prev = h.last_turn_tip.lock().unwrap().replace(tip.to_string());
            if !changed {
                // nothing new since the last save: still a turn if that save happened during
                // this turn (`texdojo build`) and isn't on the main line yet
                if prev.as_deref() == Some(tip.to_string().as_str()) {
                    return None;
                }
                let on_main = docs::with_repo(&ctx.state, &ctx.doc.id, move |repo| {
                    Ok(match crate::gitrepo::head(repo)? {
                        Some(head) => head == tip || crate::gitrepo::is_ancestor(repo, tip, head)?,
                        None => false,
                    })
                })
                .await
                .unwrap_or(true);
                if on_main {
                    return None;
                }
            }
            h.emit(
                "commit",
                json!({"commit": tip.to_string(), "branch": session.branch, "message": message}),
            );
            build(ctx, tip).await;
            Some(tip)
        }
        Err(e) => {
            h.emit(
                "error",
                json!({"message": format!("saving the turn failed: {e:#}")}),
            );
            None
        }
    }
}

async fn build(ctx: &Drive, commit: git2::Oid) {
    let h = ctx.handle.clone();
    let c = commit.to_string();
    let by = crate::activity::By::session(&ctx.state, &ctx.session)
        .await
        .auto();
    match builds::spawn_commit(ctx.state.clone(), ctx.doc.clone(), commit, by).await {
        Ok(mut rx) => {
            let task = tokio::spawn(async move {
                let mut build_id = None;
                while let Some(ev) = rx.recv().await {
                    match ev {
                        Event::Started { build_id: b, .. } => {
                            h.emit(
                                "build",
                                json!({"status": "started", "build_id": b, "commit": c}),
                            );
                            build_id = Some(b);
                        }
                        Event::Done {
                            exit_code,
                            timed_out,
                            elapsed_ms,
                        } => {
                            let status = if timed_out {
                                "timeout"
                            } else if exit_code == Some(0) {
                                "ok"
                            } else {
                                "failed"
                            };
                            h.emit(
                                "build",
                                json!({"status": status, "build_id": build_id, "commit": c,
                                       "exit_code": exit_code, "elapsed_ms": elapsed_ms}),
                            );
                        }
                        Event::Error { message } => {
                            h.emit(
                                "build",
                                json!({"status": "error", "build_id": build_id, "commit": c, "message": message}),
                            );
                        }
                        _ => {}
                    }
                }
            });
            let mut builds = ctx.builds.lock().unwrap();
            builds.retain(|b| !b.is_finished());
            builds.push(task);
        }
        Err(e) => {
            h.emit(
                "build",
                json!({"status": "skipped", "commit": c, "message": e.message()}),
            );
        }
    }
}

/// Stops agentd by signal when it ignores the stop message.
async fn terminate(state: &SharedState, container: &str) {
    let r = texdojo_runner::exec_attached(
        &state.docker,
        container,
        vec![
            "sh".into(),
            "-c".into(),
            "kill -TERM \"$(cat /tmp/texdojo-agentd.pid)\" 2>/dev/null; sleep 3; kill -KILL \"$(cat /tmp/texdojo-agentd.pid)\" 2>/dev/null; true".into(),
        ],
        &state.cfg.run_user,
        "/",
        false,
        vec![],
    )
    .await;
    if let Ok(mut e) = r {
        while e.output.next().await.is_some() {}
    }
}

// ---------------------------------------------------------------- API shape

pub async fn to_api(state: &SharedState, r: &RunRow) -> Result<AgentRun> {
    let doc = db::get_document(&state.db, &r.document_id).await?;
    let name = |id: String| async move {
        db::get_identity(&state.db, &id)
            .await
            .ok()
            .flatten()
            .map(|i| i.name)
            .unwrap_or(id)
    };
    let last_seq = match state.agent_runs.get(&r.id) {
        Some(h) => h.last_seq(),
        None => read_events(&transcript_path(state, &r.id), 0)?
            .last()
            .and_then(|v| v["seq"].as_u64())
            .unwrap_or(0),
    };
    Ok(AgentRun {
        id: r.id.clone(),
        document: r.document_id.clone(),
        slug: doc.map(|d| d.slug).unwrap_or_default(),
        session: r.session_id.clone(),
        requested_by: name(r.requested_by.clone()).await,
        agent: name(r.identity_id.clone()).await,
        model: r.model.clone(),
        effort: r.effort.clone(),
        accept: AcceptMode::parse(&r.accept),
        status: RunStatus::parse(&r.status),
        prompt: r.prompt.clone(),
        title: r.title.clone(),
        turns: r.turns as u32,
        limits: serde_json::from_str(&r.limits).unwrap_or_default(),
        usage: usage_of(&state.db, &r.id).await?,
        error: r.error.clone(),
        started_at: r.started_at.clone(),
        ended_at: r.ended_at.clone(),
        last_seq,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn usage_report_groups_and_filters() {
        let (state, _dir) = crate::test_state(|_| {}).await;
        let rows = [
            (
                "r1",
                "alice",
                "d1",
                "claude-opus-5-5",
                100,
                1.0,
                "2026-12-01T00:00:00Z",
            ),
            (
                "r1",
                "alice",
                "d1",
                "claude-opus-5-5",
                50,
                0.5,
                "2026-12-01T00:01:00Z",
            ),
            (
                "r2",
                "bob",
                "d1",
                "claude-haiku-5-5",
                10,
                0.01,
                "2026-12-02T00:00:00Z",
            ),
            (
                "r0",
                "alice",
                "d2",
                "claude-opus-5-5",
                999,
                9.0,
                "2026-11-01T00:00:00Z",
            ),
        ];
        for (run, who, doc, model, input, cost, at) in rows {
            sqlx::query(
                "INSERT INTO agent_usage (run_id, requester_id, document_id, model, credential_kind,
                   status, input_tokens, cost_usd, at) VALUES (?, ?, ?, ?, 'oauth', 200, ?, ?, ?)",
            )
            .bind(run)
            .bind(who)
            .bind(doc)
            .bind(model)
            .bind(input)
            .bind(cost)
            .bind(at)
            .execute(&state.db)
            .await
            .unwrap();
        }
        let r = usage_report(&state.db, "2026-11-15T00:00:00Z", None)
            .await
            .unwrap();
        assert_eq!((r.runs, r.total.calls, r.total.input_tokens), (2, 3, 160));
        assert_eq!(r.by_requester[0].id, "alice");
        assert_eq!(r.by_requester[0].usage.input_tokens, 150);
        assert_eq!(r.by_document.len(), 1);
        assert_eq!(r.by_model.len(), 2);
        let r = usage_report(&state.db, "2026-11-15T00:00:00Z", Some("bob"))
            .await
            .unwrap();
        assert_eq!((r.runs, r.total.input_tokens), (1, 10));
        assert_eq!(r.by_requester.len(), 1);
    }

    #[test]
    fn events_are_numbered_and_flat() {
        let v = event_value(
            3,
            "commit",
            json!({"commit": "abc", "seq": 99, "type": "x"}),
        );
        assert_eq!(v["seq"], 3);
        assert_eq!(v["type"], "commit");
        assert_eq!(v["commit"], "abc");
        assert!(v["at"].is_string());
    }

    #[test]
    fn transcripts_replay_after_a_seq() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("r.ndjson");
        let mut f = std::fs::File::create(&p).unwrap();
        for i in 1..=5 {
            writeln!(f, "{}", event_value(i, "sdk", json!({}))).unwrap();
        }
        writeln!(f, "not json").unwrap();
        let evs = read_events(&p, 3).unwrap();
        assert_eq!(evs.len(), 2);
        assert_eq!(evs[0]["seq"], 4);
        assert!(read_events(&t.path().join("missing"), 0)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn names_and_lines() {
        assert!(valid_model("claude-opus-5-5"));
        assert!(valid_model("claude-opus-5-5[1m]"));
        assert!(!valid_model("x; rm -rf"));
        assert_eq!(
            first_line("\n  Fix the intro\nand more", 60),
            "Fix the intro"
        );
        assert_eq!(first_line("abcdef", 3), "abc…");
        assert_eq!(truncate("héllo", 2), "h…");
    }
}
