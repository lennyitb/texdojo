//! `/agent/...` HTTP routes.

use axum::extract::State;
use axum::http::StatusCode;
use axum::{Extension, Json};
use texdojo_api::{AgentCredential, CredentialCheck, CredentialKind, SetCredential};

use super::credentials::{self, Credential};
use crate::api::{ApiResult, AppError};
use crate::auth::Caller;
use crate::SharedState;

/// Credentials belong to people. Today the owner is the only person; agent
/// identities run on someone's behalf and never hold one.
fn require_person(c: &Caller) -> ApiResult<()> {
    c.require_owner()
}

fn secret_key(state: &SharedState) -> ApiResult<&[u8; 32]> {
    state.cfg.agent.secret_key.as_ref().ok_or_else(|| {
        AppError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "set TEXDOJO_SECRET_KEY on the server (e.g. `openssl rand -hex 32`) so it can store Claude credentials",
        )
    })
}

pub async fn get_credential(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
) -> ApiResult<Json<AgentCredential>> {
    require_person(&c)?;
    Ok(Json(credentials::status(&state.db, &c.id).await?))
}

pub async fn put_credential(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Json(req): Json<SetCredential>,
) -> ApiResult<Json<AgentCredential>> {
    require_person(&c)?;
    let key = secret_key(&state)?;
    let secret = req.secret.trim().to_string();
    if secret.is_empty() || secret.len() > 4096 || secret.chars().any(char::is_whitespace) {
        return Err(AppError::new(
            StatusCode::BAD_REQUEST,
            "that doesn't look like a Claude token or API key",
        ));
    }
    let kind = req
        .kind
        .or_else(|| CredentialKind::detect(&secret))
        .ok_or_else(|| {
            AppError::new(
                StatusCode::BAD_REQUEST,
                "can't tell whether this is a subscription token or an API key; say which with `kind`",
            )
        })?;
    let cred = Credential { kind, secret };
    if req.verify.unwrap_or(true) {
        let check = credentials::check(&state.agent_http, &state.cfg.agent.upstream, &cred).await;
        if !check.ok {
            return Err(AppError::new(
                StatusCode::BAD_REQUEST,
                format!(
                    "the Claude API refused this credential ({}): {}",
                    check
                        .status
                        .map_or("no answer".to_string(), |s| s.to_string()),
                    check.message
                ),
            ));
        }
    }
    credentials::store(&state.db, key, &c.id, cred.kind, &cred.secret).await?;
    tracing::info!(identity = %c.name, kind = cred.kind.as_str(), "Claude credential stored");
    Ok(Json(credentials::status(&state.db, &c.id).await?))
}

pub async fn delete_credential(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
) -> ApiResult<Json<AgentCredential>> {
    require_person(&c)?;
    if !credentials::remove(&state.db, &c.id).await? {
        return Err(AppError::new(
            StatusCode::NOT_FOUND,
            "no Claude credential is stored",
        ));
    }
    Ok(Json(credentials::status(&state.db, &c.id).await?))
}

pub async fn test_credential(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
) -> ApiResult<Json<CredentialCheck>> {
    require_person(&c)?;
    let key = secret_key(&state)?;
    let cred = credentials::load(&state.db, key, &c.id)
        .await?
        .ok_or_else(|| AppError::new(StatusCode::NOT_FOUND, "no Claude credential is stored"))?;
    Ok(Json(
        credentials::check(&state.agent_http, &state.cfg.agent.upstream, &cred).await,
    ))
}

// ---------------------------------------------------------------- runs

use std::collections::VecDeque;
use std::convert::Infallible;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{Path, Query};
use axum::http::{header, HeaderMap, HeaderValue};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::Value;
use texdojo_api::{AgentRun, RunMessage, RunModel, RunStatus, StartRun};
use tokio::sync::broadcast;

use super::runs::{self, RunRow};
use crate::docs;

/// Who may see a run: the owner, and the person who started it.
async fn load_run(state: &SharedState, c: &Caller, rid: &str) -> ApiResult<RunRow> {
    let row = runs::get_row(&state.db, rid)
        .await?
        .ok_or_else(|| AppError::new(StatusCode::NOT_FOUND, "no such run"))?;
    if !(c.is_owner() || row.requested_by == c.id) {
        return Err(AppError::new(StatusCode::NOT_FOUND, "no such run"));
    }
    Ok(row)
}

fn live(state: &SharedState, rid: &str) -> ApiResult<std::sync::Arc<runs::RunHandle>> {
    state.agent_runs.get(rid).ok_or_else(|| {
        AppError::new(
            StatusCode::CONFLICT,
            "this run has finished; start a new run to continue the conversation",
        )
    })
}

pub async fn start_run(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    Json(req): Json<StartRun>,
) -> ApiResult<(StatusCode, Json<AgentRun>)> {
    let d = docs::load(&state, &c, &id).await?;
    if d.archived {
        return Err(AppError::new(
            StatusCode::CONFLICT,
            "the document is archived",
        ));
    }
    let run = runs::start(&state, &c, &d, req).await?;
    Ok((StatusCode::CREATED, Json(run)))
}

#[derive(Deserialize, Default)]
pub struct RunsQuery {
    document: Option<String>,
    status: Option<String>,
    limit: Option<i64>,
}

pub async fn list_runs(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Query(q): Query<RunsQuery>,
) -> ApiResult<Json<Vec<AgentRun>>> {
    let doc = match &q.document {
        Some(d) => Some(docs::load(&state, &c, d).await?.id),
        None => None,
    };
    let statuses: Vec<RunStatus> = q
        .status
        .as_deref()
        .map(|s| s.split(',').map(RunStatus::parse).collect())
        .unwrap_or_default();
    let mut out = Vec::new();
    for r in runs::list_rows(
        &state.db,
        doc.as_deref(),
        q.limit.unwrap_or(100).clamp(1, 500),
    )
    .await?
    {
        if !(c.is_owner() || r.requested_by == c.id) {
            continue;
        }
        if !statuses.is_empty() && !statuses.contains(&RunStatus::parse(&r.status)) {
            continue;
        }
        out.push(runs::to_api(&state, &r).await?);
    }
    Ok(Json(out))
}

pub async fn get_run(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(rid): Path<String>,
) -> ApiResult<Json<AgentRun>> {
    let r = load_run(&state, &c, &rid).await?;
    Ok(Json(runs::to_api(&state, &r).await?))
}

pub async fn run_message(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(rid): Path<String>,
    Json(m): Json<RunMessage>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    load_run(&state, &c, &rid).await?;
    let h = live(&state, &rid)?;
    let head = crate::db::get_document(&state.db, &h.document_id)
        .await?
        .and_then(|d| d.head);
    let mut note = None;
    if h.idle() {
        if h.auto_accept.load(std::sync::atomic::Ordering::SeqCst) {
            // Between turns in accept-edits mode, catch up with main before Claude reads /work.
            crate::sessions::follow_main(&state, &h.session_id).await?;
        }
        *h.turn_main.lock().unwrap() = head;
    } else {
        // Mid-turn: say which files the owner changed on main since the turn began. Claude's
        // /work doesn't have those edits yet; they merge when the turn ends.
        let since = h.turn_main.lock().unwrap().clone();
        if let (Some(from), Some(to)) = (since, head) {
            let paths = changed_since(&state, &h.document_id, &from, &to)
                .await
                .unwrap_or_default();
            if !paths.is_empty() {
                note = Some(format!(
                    "[TeX dojo] Since this turn began, {} changed {} on the main line. Your /work doesn't have those edits yet; they merge with yours when this turn ends. Avoid rewriting the lines they touched, or there will be a clash to resolve.",
                    state.cfg.owner_name,
                    paths.join(", ")
                ));
            }
        }
    }
    let queued = h.message_with_note(&m.text, note.as_deref())?;
    Ok((
        StatusCode::ACCEPTED,
        Json(serde_json::json!({"queued": queued})),
    ))
}

/// Files that differ between two main-line commits.
async fn changed_since(
    state: &SharedState,
    doc: &str,
    from: &str,
    to: &str,
) -> anyhow::Result<Vec<String>> {
    if from == to {
        return Ok(vec![]);
    }
    let (from, to) = (git2::Oid::from_str(from)?, git2::Oid::from_str(to)?);
    crate::docs::with_repo(state, doc, move |repo| {
        let a = crate::gitrepo::tree_of(repo, from)?;
        let b = crate::gitrepo::tree_of(repo, to)?;
        crate::gitrepo::changed_paths(repo, Some(a), b)
    })
    .await
}

pub async fn run_interrupt(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(rid): Path<String>,
) -> ApiResult<StatusCode> {
    load_run(&state, &c, &rid).await?;
    live(&state, &rid)?.interrupt();
    Ok(StatusCode::ACCEPTED)
}

pub async fn run_stop(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(rid): Path<String>,
) -> ApiResult<StatusCode> {
    load_run(&state, &c, &rid).await?;
    live(&state, &rid)?.stop();
    Ok(StatusCode::ACCEPTED)
}

pub async fn run_model(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(rid): Path<String>,
    Json(m): Json<RunModel>,
) -> ApiResult<StatusCode> {
    load_run(&state, &c, &rid).await?;
    if m.model.as_deref().is_some_and(|x| !runs::valid_model(x)) {
        return Err(AppError::new(StatusCode::BAD_REQUEST, "invalid model name"));
    }
    if m.effort.as_deref().is_some_and(|e| !runs::valid_effort(e)) {
        return Err(AppError::new(
            StatusCode::BAD_REQUEST,
            "effort is one of low, medium, high, xhigh, max",
        ));
    }
    if m.model.is_none() && m.effort.is_none() {
        return Err(AppError::new(
            StatusCode::BAD_REQUEST,
            "give a model or an effort",
        ));
    }
    live(&state, &rid)?.set_model(m.model.as_deref(), m.effort.as_deref());
    Ok(StatusCode::ACCEPTED)
}

pub async fn run_accept(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(rid): Path<String>,
    Json(a): Json<texdojo_api::RunAccept>,
) -> ApiResult<Json<AgentRun>> {
    c.require_owner()?;
    let r = load_run(&state, &c, &rid).await?;
    runs::set_accept(&state, &r, a.mode).await?;
    let r = runs::get_row(&state.db, &rid).await?.unwrap_or(r);
    Ok(Json(runs::to_api(&state, &r).await?))
}

pub async fn run_title(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(rid): Path<String>,
    Json(t): Json<texdojo_api::RunTitle>,
) -> ApiResult<Json<AgentRun>> {
    let r = load_run(&state, &c, &rid).await?;
    runs::set_title(&state, &r, &t.title).await?;
    let r = runs::get_row(&state.db, &rid).await?.unwrap_or(r);
    Ok(Json(runs::to_api(&state, &r).await?))
}

pub async fn run_turns(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(rid): Path<String>,
) -> ApiResult<Json<Vec<texdojo_api::RunTurn>>> {
    load_run(&state, &c, &rid).await?;
    Ok(Json(runs::list_turns(&state, &rid).await?))
}

pub async fn turn_revert(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path((rid, turn)): Path<(String, u32)>,
) -> ApiResult<Json<texdojo_api::RunTurn>> {
    let r = load_run(&state, &c, &rid).await?;
    Ok(Json(runs::revert_turn(&state, &c, &r, turn).await?))
}

pub async fn turn_reviewed(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path((rid, turn)): Path<(String, u32)>,
) -> ApiResult<StatusCode> {
    c.require_owner()?;
    let r = load_run(&state, &c, &rid).await?;
    runs::mark_reviewed(&state, &r, turn).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize, Default)]
pub struct EventsQuery {
    after: Option<u64>,
}

/// How often an idle event stream sends a keepalive (nginx closes quiet
/// connections after 60 seconds by default).
const KEEPALIVE: Duration = Duration::from_secs(20);

struct Follow {
    queue: VecDeque<Value>,
    rx: Option<broadcast::Receiver<std::sync::Arc<Value>>>,
    last: u64,
    path: std::path::PathBuf,
    done: bool,
    sse: bool,
}

fn frame(v: &Value, sse: bool) -> Bytes {
    let json = serde_json::to_string(v).unwrap_or_default();
    if sse {
        let kind = v["type"].as_str().unwrap_or("message");
        match v["seq"].as_u64() {
            Some(seq) => Bytes::from(format!("id: {seq}\nevent: {kind}\ndata: {json}\n\n")),
            None => Bytes::from(format!("event: {kind}\ndata: {json}\n\n")),
        }
    } else {
        Bytes::from(format!("{json}\n"))
    }
}

/// Replays a run's events after `after`, then follows it live until it ends.
/// ndjson by default; server-sent events with `Accept: text/event-stream`
/// (which also honors `Last-Event-ID`).
pub async fn run_events(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(rid): Path<String>,
    Query(q): Query<EventsQuery>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    load_run(&state, &c, &rid).await?;
    let sse = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("text/event-stream"));
    let after = q.after.or_else(|| {
        headers
            .get("last-event-id")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse().ok())
    });
    let path = runs::transcript_path(&state, &rid);
    // Subscribe before reading the file, so nothing falls between the two.
    let rx = state.agent_runs.get(&rid).map(|h| h.subscribe());
    let replay = runs::read_events(&path, after.unwrap_or(0))?;
    let follow = Follow {
        queue: replay.into(),
        rx,
        last: after.unwrap_or(0),
        path,
        done: false,
        sse,
    };
    let stream = futures_util::stream::unfold(follow, |mut f| async move {
        loop {
            if let Some(v) = f.queue.pop_front() {
                let seq = v["seq"].as_u64().unwrap_or(0);
                if seq <= f.last {
                    continue;
                }
                f.last = seq;
                if v["type"] == "done" {
                    f.done = true;
                    f.rx = None;
                }
                let b = frame(&v, f.sse);
                return Some((Ok::<_, Infallible>(b), f));
            }
            if f.done {
                return None;
            }
            let rx = f.rx.as_mut()?;
            match tokio::time::timeout(KEEPALIVE, rx.recv()).await {
                Err(_) => {
                    let ping = if f.sse {
                        Bytes::from_static(b": keepalive\n\n")
                    } else {
                        Bytes::from_static(b"{\"type\":\"keepalive\"}\n")
                    };
                    return Some((Ok(ping), f));
                }
                Ok(Ok(v)) => f.queue.push_back((*v).clone()),
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => {
                    f.queue
                        .extend(runs::read_events(&f.path, f.last).unwrap_or_default());
                }
                Ok(Err(broadcast::error::RecvError::Closed)) => {
                    f.queue
                        .extend(runs::read_events(&f.path, f.last).unwrap_or_default());
                    f.rx = None;
                    if f.queue.is_empty() {
                        return None;
                    }
                }
            }
        }
    });
    let mut h = HeaderMap::new();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(if sse {
            "text/event-stream"
        } else {
            texdojo_api::NDJSON
        }),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    h.insert("x-accel-buffering", HeaderValue::from_static("no"));
    Ok((h, Body::from_stream(stream)).into_response())
}

// ---------------------------------------------------------------- usage

#[derive(Deserialize, Default)]
pub struct UsageQuery {
    /// RFC 3339 time, or a number of days back (`7d`). Default: 30 days.
    since: Option<String>,
}

/// Claude usage by requester, document and model. Owners see everyone's;
/// others see their own.
pub async fn usage(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Query(q): Query<UsageQuery>,
) -> ApiResult<Json<texdojo_api::UsageReport>> {
    let since = parse_since(q.since.as_deref()).ok_or_else(|| {
        AppError::new(
            StatusCode::BAD_REQUEST,
            "since must be an RFC 3339 time or a number of days like 7d",
        )
    })?;
    let who = (!c.is_owner()).then(|| c.id.clone());
    Ok(Json(
        runs::usage_report(&state.db, &since, who.as_deref()).await?,
    ))
}

fn parse_since(s: Option<&str>) -> Option<String> {
    use time::format_description::well_known::Rfc3339;
    let t = match s.map(str::trim) {
        None | Some("") => time::OffsetDateTime::now_utc() - time::Duration::days(30),
        Some(d) if d.ends_with('d') => {
            let n: i64 = d.trim_end_matches('d').parse().ok()?;
            time::OffsetDateTime::now_utc() - time::Duration::days(n.clamp(0, 36_500))
        }
        Some(t) => time::OffsetDateTime::parse(t, &Rfc3339).ok()?,
    };
    t.to_offset(time::UtcOffset::UTC).format(&Rfc3339).ok()
}

#[cfg(test)]
mod usage_tests {
    #[test]
    fn since_forms() {
        assert!(super::parse_since(None).is_some());
        assert!(super::parse_since(Some("7d")).is_some());
        assert_eq!(
            super::parse_since(Some("2026-12-01T00:00:00+01:00")).as_deref(),
            Some("2026-11-30T23:00:00Z")
        );
        assert!(super::parse_since(Some("last week")).is_none());
    }
}
