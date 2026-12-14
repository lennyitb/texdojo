//! What agents' builds look like from outside: who started each build, its log while it
//! runs, the end-of-work build after an agent's edits, and telling the agent when a
//! build it started fails.
//!
//! The editor follows all of this on the change feed (`build` lines with `by`, `view`
//! lines), so the owner watches Claude's builds in the preview as they run.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use axum::extract::{Path, State};
use axum::response::Response;
use axum::Extension;
use git2::Oid;
use texdojo_api::{BuildBy, BuildStatus, Event, Stream};
use tokio::sync::{broadcast, mpsc};
use tracing::warn;

use crate::api::{event_stream, ApiResult, AppError};
use crate::auth::Caller;
use crate::db::{self, BuildRow, DocRow, SessionRow};
use crate::docs::{self, with_repo};
use crate::{gitrepo, SharedState};

/// How long an MCP connection stays quiet before its edits count as done and main builds.
pub const QUIET: Duration = Duration::from_secs(15);
/// The longest a view waits for a build of the caller's work to finish.
const WAIT_LIMIT: Duration = Duration::from_secs(600);

/// Who a build is for: what the change feed shows, and what TeX dojo needs to reach
/// back to them.
#[derive(Debug, Clone, Default)]
pub struct By {
    pub public: BuildBy,
    /// The identity that started it (MCP notices go to its next tool call).
    pub identity: Option<String>,
    /// Tell the agent if this build fails: it did not wait for the result.
    pub notify: bool,
}

impl By {
    /// A build someone asked for over the API (the editor, the CLI).
    pub fn caller(c: &Caller) -> By {
        By {
            public: BuildBy {
                name: Some(c.name.clone()),
                agent: c.kind == texdojo_api::IdentityKind::Agent,
                ..Default::default()
            },
            identity: Some(c.id.clone()),
            notify: false,
        }
    }

    /// A build for an agent session (a chat, an MCP connection, an agent's SSH session).
    pub async fn session(state: &SharedState, s: &SessionRow) -> By {
        let ident = db::get_identity(&state.db, &s.identity_id)
            .await
            .ok()
            .flatten();
        let agent = s.agent
            || s.mcp
            || ident
                .as_ref()
                .is_some_and(|i| i.kind() == texdojo_api::IdentityKind::Agent);
        By {
            public: BuildBy {
                name: ident.map(|i| i.name),
                agent,
                auto: false,
                session: Some(s.id.clone()),
                run: state.agent_runs.run_in_session(&s.id),
            },
            identity: Some(s.identity_id.clone()),
            notify: false,
        }
    }

    pub fn notifying(mut self) -> By {
        self.notify = true;
        self
    }

    pub fn auto(mut self) -> By {
        self.public.auto = true;
        self
    }
}

/// A running build's log so far, for `GET .../builds/{bid}/log`.
struct LiveLog {
    doc: String,
    text: Mutex<String>,
    tx: broadcast::Sender<Event>,
}

/// A build asked for and not finished yet: queued behind another, or running.
struct InFlight {
    id: u64,
    doc: String,
    commit: String,
    by: Option<String>,
}

#[derive(Default)]
pub struct Activity {
    logs: Mutex<HashMap<String, Arc<LiveLog>>>,
    flight: Mutex<Vec<InFlight>>,
    next: Mutex<u64>,
    /// Notes for MCP identities, put in front of their next tool result.
    notices: Mutex<HashMap<String, Vec<String>>>,
    /// The latest file-changing MCP call per (document, identity), for the quiet build.
    quiet: Mutex<HashMap<(String, String), Instant>>,
}

/// Removes its build from the in-flight list when dropped.
pub struct FlightGuard {
    state: SharedState,
    id: u64,
}

impl Drop for FlightGuard {
    fn drop(&mut self) {
        self.state
            .activity
            .flight
            .lock()
            .unwrap()
            .retain(|f| f.id != self.id);
    }
}

impl Activity {
    /// Records a build of `commit` as asked for until the guard drops.
    pub fn in_flight(
        state: &SharedState,
        doc: &str,
        commit: &str,
        by: Option<&str>,
    ) -> FlightGuard {
        let id = {
            let mut n = state.activity.next.lock().unwrap();
            *n += 1;
            *n
        };
        state.activity.flight.lock().unwrap().push(InFlight {
            id,
            doc: doc.to_string(),
            commit: commit.to_string(),
            by: by.map(str::to_string),
        });
        FlightGuard {
            state: state.clone(),
            id,
        }
    }

    /// Who is building the document now, if anyone ("Claude Code"), for a queued build's note.
    pub fn builder(&self, doc: &str) -> Option<String> {
        self.flight
            .lock()
            .unwrap()
            .iter()
            .find(|f| f.doc == doc)
            .map(|f| f.by.clone().unwrap_or_else(|| "someone".into()))
    }

    fn building_any(&self, doc: &str, commits: &[String]) -> bool {
        self.flight
            .lock()
            .unwrap()
            .iter()
            .any(|f| f.doc == doc && commits.contains(&f.commit))
    }

    pub fn notice(&self, identity: &str, text: String) {
        let mut n = self.notices.lock().unwrap();
        let v = n.entry(identity.to_string()).or_default();
        v.push(text);
        if v.len() > 5 {
            v.remove(0);
        }
    }

    pub fn take_notices(&self, identity: &str) -> Vec<String> {
        self.notices
            .lock()
            .unwrap()
            .remove(identity)
            .unwrap_or_default()
    }
}

/// Passes a build's events through, keeping its log for followers while it runs.
pub fn tap(
    state: &SharedState,
    doc_id: &str,
    mut rx: mpsc::UnboundedReceiver<Event>,
) -> mpsc::UnboundedReceiver<Event> {
    let (tx, out) = mpsc::unbounded_channel();
    let state = state.clone();
    let doc = doc_id.to_string();
    tokio::spawn(async move {
        let mut live: Option<(String, Arc<LiveLog>)> = None;
        while let Some(ev) = rx.recv().await {
            match &ev {
                Event::Started { build_id, .. } => {
                    let l = Arc::new(LiveLog {
                        doc: doc.clone(),
                        text: Mutex::new(String::new()),
                        tx: broadcast::channel(512).0,
                    });
                    state
                        .activity
                        .logs
                        .lock()
                        .unwrap()
                        .insert(build_id.clone(), l.clone());
                    live = Some((build_id.clone(), l));
                }
                Event::Log { text, .. } => {
                    if let Some((_, l)) = &live {
                        let mut t = l.text.lock().unwrap();
                        if t.len() < 4 * 1024 * 1024 {
                            t.push_str(text);
                        }
                    }
                }
                _ => {}
            }
            if let Some((_, l)) = &live {
                let _ = l.tx.send(ev.clone());
            }
            let end = matches!(ev, Event::Done { .. } | Event::Error { .. });
            let _ = tx.send(ev);
            if end {
                if let Some((id, _)) = live.take() {
                    state.activity.logs.lock().unwrap().remove(&id);
                }
            }
        }
        if let Some((id, _)) = live.take() {
            state.activity.logs.lock().unwrap().remove(&id);
        }
    });
    out
}

/// `GET /documents/{id}/builds/{bid}/log`: a running build's log so far, then the rest as
/// it comes (the same ndjson events as a build the caller started). 404 once it ended:
/// the document's outputs carry the last build's log.
pub async fn follow_log(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path((id, bid)): Path<(String, String)>,
) -> ApiResult<Response> {
    let doc = docs::load(&state, &c, &id).await?;
    let l = state
        .activity
        .logs
        .lock()
        .unwrap()
        .get(&bid)
        .cloned()
        .filter(|l| l.doc == doc.id)
        .ok_or_else(|| {
            AppError::new(
                axum::http::StatusCode::NOT_FOUND,
                "that build is not running",
            )
        })?;
    // subscribe before copying the text so nothing falls between the two
    let mut sub = l.tx.subscribe();
    let so_far = l.text.lock().unwrap().clone();
    let (tx, rx) = mpsc::unbounded_channel();
    let _ = tx.send(Event::Started {
        build_id: bid.clone(),
        commit: String::new(),
    });
    if !so_far.is_empty() {
        let _ = tx.send(Event::Log {
            stream: Stream::Stdout,
            text: so_far,
        });
    }
    tokio::spawn(async move {
        loop {
            match sub.recv().await {
                Ok(ev) => {
                    let end = matches!(ev, Event::Done { .. } | Event::Error { .. });
                    if tx.send(ev).is_err() || end {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });
    Ok(event_stream(rx))
}

/// Waits (up to 10 minutes) while a build of any of `commits` is queued or running.
pub async fn wait_for_builds(state: &SharedState, doc: &str, commits: &[Oid]) -> bool {
    let commits: Vec<String> = commits.iter().map(|c| c.to_string()).collect();
    let started = Instant::now();
    let mut waited = false;
    while state.activity.building_any(doc, &commits) {
        if started.elapsed() > WAIT_LIMIT {
            break;
        }
        waited = true;
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
    waited
}

/// The newest build with a PDF of `tips` or of a commit before one of them: the caller's
/// own work, never another chat's unmerged branch.
pub async fn pick_build(state: &SharedState, doc_id: &str, tips: Vec<Oid>) -> Option<BuildRow> {
    let builds = db::list_builds(&state.db, doc_id, 50).await.ok()?;
    let candidates: Vec<(usize, String)> = builds
        .iter()
        .enumerate()
        .filter(|(_, b)| b.pdf_path.is_some())
        .map(|(i, b)| (i, b.commit_sha.clone()))
        .collect();
    let pick = with_repo(state, doc_id, move |repo| -> Result<Option<usize>> {
        for (i, c) in candidates {
            let Ok(oid) = Oid::from_str(&c) else { continue };
            for t in &tips {
                if *t == oid || gitrepo::is_ancestor(repo, oid, *t).unwrap_or(false) {
                    return Ok(Some(i));
                }
            }
        }
        Ok(None)
    })
    .await
    .ok()
    .flatten()?;
    builds.into_iter().nth(pick)
}

/// A TeX error line: `! message` or, with -file-line-error, `./main.tex:12: message`.
/// Returns the message and, for the second form, where.
pub fn error_line(l: &str) -> Option<(String, Option<String>)> {
    if let Some(e) = l.strip_prefix('!') {
        return Some((e.trim().to_string(), None));
    }
    let (file, rest) = l.split_once(':')?;
    if file.is_empty() || file.contains(' ') || !file.contains('.') {
        return None;
    }
    let (line, msg) = rest.split_once(':')?;
    if line.is_empty() || !line.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let msg = msg.trim();
    if msg.is_empty() || msg.starts_with("==> Fatal error") {
        return None;
    }
    let file = file.strip_prefix("./").unwrap_or(file);
    Some((msg.to_string(), Some(format!("{file}:{line}"))))
}

/// The first TeX errors of a log, one line each, for a failure note.
pub fn first_errors(log: &str, max: usize) -> Vec<String> {
    let lines: Vec<&str> = log.lines().collect();
    let mut out = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        if out.len() >= max {
            break;
        }
        let Some((msg, at)) = error_line(l) else {
            continue;
        };
        let at = at.or_else(|| {
            // after "! ...", the "l.120 \foo" line says where
            lines[i + 1..(i + 6).min(lines.len())]
                .iter()
                .find(|l| l.starts_with("l."))
                .map(|l| {
                    let n: String = l[2..].chars().take_while(|c| c.is_ascii_digit()).collect();
                    format!("line {n}")
                })
        });
        out.push(match at {
            Some(a) => format!("{msg} ({a})"),
            None => msg,
        });
    }
    out
}

/// A build an agent started without waiting for it failed: tell that agent. A chat
/// mid-turn gets a message in its turn; a chat between turns gets a notice in its
/// transcript (the editor offers to fix it); an MCP connection reads it at the top of its
/// next tool result.
pub async fn build_failed(
    state: &SharedState,
    doc: &DocRow,
    by: &By,
    commit: &str,
    status: BuildStatus,
    errors: &[String],
) {
    if !by.notify {
        return;
    }
    let short = docs::short(commit);
    let what = match status {
        BuildStatus::Timeout => "timed out".to_string(),
        BuildStatus::Error => "could not run".to_string(),
        _ => "failed".to_string(),
    };
    let kind = if by.public.auto {
        "TeX dojo's build of your edits"
    } else {
        "Your build"
    };
    let mut text = format!("{kind} of {short} {what}");
    if errors.is_empty() {
        text.push_str(" (no TeX error in the log; see /run/texdojo/build.log).");
    } else {
        text.push_str(&format!(": {}.", errors.join("; ")));
    }
    if let Some(run) = by.public.run.as_deref() {
        if let Some(h) = state.agent_runs.get(run) {
            h.build_failed(&text, commit, errors);
            return;
        }
    }
    if by.public.session.is_some() && by.identity.is_some() {
        if let Some(id) = by.identity.as_deref() {
            state.activity.notice(
                id,
                format!("{text} (document {}) Fix it before reporting.", doc.slug),
            );
        }
    }
}

/// Notes an MCP connection's file change; once it has been quiet for [`QUIET`], main
/// builds unless a build of main's tip is queued, running or done already.
pub fn edited(state: &SharedState, doc: &DocRow, by: By) {
    let Some(ident) = by.identity.clone() else {
        return;
    };
    let key = (doc.id.clone(), ident);
    let stamp = Instant::now();
    state
        .activity
        .quiet
        .lock()
        .unwrap()
        .insert(key.clone(), stamp);
    let state = state.clone();
    let doc = doc.clone();
    tokio::spawn(async move {
        tokio::time::sleep(QUIET).await;
        {
            let mut q = state.activity.quiet.lock().unwrap();
            if q.get(&key) != Some(&stamp) {
                return; // a later edit restarted the wait
            }
            q.remove(&key);
        }
        if let Err(e) = quiet_build(&state, &doc, by).await {
            warn!(doc = %doc.id, "end-of-work build: {e:#}");
        }
    });
}

async fn quiet_build(state: &SharedState, doc: &DocRow, by: By) -> Result<()> {
    let Some(head) = with_repo(state, &doc.id, gitrepo::head).await? else {
        return Ok(());
    };
    if state.activity.building_any(&doc.id, &[head.to_string()]) {
        return Ok(());
    }
    let built = db::list_builds(&state.db, &doc.id, 10)
        .await?
        .iter()
        .any(|b| b.commit_sha == head.to_string());
    if built {
        return Ok(());
    }
    let fresh = db::get_document(&state.db, &doc.id)
        .await?
        .unwrap_or(doc.clone());
    match crate::builds::spawn_commit(state.clone(), fresh, head, by.auto().notifying()).await {
        Ok(mut rx) => {
            tokio::spawn(async move { while rx.recv().await.is_some() {} });
        }
        Err(e) => warn!(doc = %doc.id, "end-of-work build: {}", e.message()),
    }
    Ok(())
}

/// Whether `commit` is main's tip or behind it.
pub async fn on_main(state: &SharedState, doc_id: &str, commit: Oid) -> bool {
    with_repo(state, doc_id, move |repo| {
        Ok(match gitrepo::head(repo)? {
            Some(h) => h == commit || gitrepo::is_ancestor(repo, commit, h)?,
            None => false,
        })
    })
    .await
    .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_errors_names_lines() {
        let log = "x\n! Undefined control sequence.\nl.120 \\foo\n\n! Missing $ inserted.\n<inserted text>\n$\nl.7 a_b\n";
        assert_eq!(
            first_errors(log, 3),
            vec![
                "Undefined control sequence. (line 120)".to_string(),
                "Missing $ inserted. (line 7)".to_string()
            ]
        );
        assert_eq!(first_errors(log, 1).len(), 1);
        let fle = "file:line:error style messages enabled.\n./main.tex:12: Undefined control sequence.\nl.12 \\undefinedmacro\n./main.tex:12:  ==> Fatal error occurred, no output PDF file produced!\n";
        assert_eq!(
            first_errors(fle, 3),
            vec!["Undefined control sequence. (main.tex:12)".to_string()]
        );
    }
}
