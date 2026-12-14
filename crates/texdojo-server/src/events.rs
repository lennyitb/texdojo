//! Each document's change feed: tells connected clients (the editor) that main moved
//! or a build ended, whoever caused it (the editor, the CLI, MCP, SSH, agent runs).

use std::collections::VecDeque;
use std::convert::Infallible;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, HeaderValue};
use axum::response::{IntoResponse, Response};
use axum::Extension;
use texdojo_api::{BuildBy, BuildStatus, DocEvent, NDJSON};
use tokio::sync::broadcast;

use crate::api::ApiResult;
use crate::auth::Caller;
use crate::docs::{self, with_repo};
use crate::{gitrepo, SharedState};

const KEEPALIVE: Duration = Duration::from_secs(20);

/// The server-wide bus: every document's events, tagged with its id.
pub type Bus = broadcast::Sender<(String, DocEvent)>;

pub fn bus() -> Bus {
    broadcast::channel(256).0
}

pub fn head_moved(state: &SharedState, doc_id: &str, commit: &str, editor: &str) {
    let _ = state.doc_events.send((
        doc_id.to_string(),
        DocEvent::Head {
            commit: Some(commit.to_string()),
            editor: Some(editor.to_string()),
        },
    ));
}

#[cfg(test)]
pub fn build_ended(
    state: &SharedState,
    doc_id: &str,
    build_id: &str,
    commit: &str,
    status: BuildStatus,
) {
    build_event(state, doc_id, build_id, commit, status, None, None, None);
}

/// A build started (`Running`) or ended, with who started it.
#[allow(clippy::too_many_arguments)]
pub fn build_event(
    state: &SharedState,
    doc_id: &str,
    build_id: &str,
    commit: &str,
    status: BuildStatus,
    by: Option<&BuildBy>,
    on_main: Option<bool>,
    error: Option<String>,
) {
    let _ = state.doc_events.send((
        doc_id.to_string(),
        DocEvent::Build {
            build_id: build_id.to_string(),
            commit: commit.to_string(),
            status,
            by: by.cloned(),
            on_main,
            error,
        },
    ));
}

/// Claude looked at a page (or a board's snippet).
pub fn viewed(
    state: &SharedState,
    doc_id: &str,
    by: BuildBy,
    commit: Option<String>,
    page: Option<u32>,
    board: Option<(String, String)>,
) {
    let (board, snippet) = match board {
        Some((b, s)) => (Some(b), Some(s)),
        None => (None, None),
    };
    let _ = state.doc_events.send((
        doc_id.to_string(),
        DocEvent::View {
            by,
            commit,
            page,
            board,
            snippet,
        },
    ));
}

pub fn board_built(state: &SharedState, doc_id: &str, name: &str, commit: &str, ok: bool) {
    let _ = state.doc_events.send((
        doc_id.to_string(),
        DocEvent::Board {
            name: name.to_string(),
            commit: commit.to_string(),
            ok,
        },
    ));
}

async fn current_head(state: &SharedState, doc_id: &str) -> Option<String> {
    with_repo(state, doc_id, gitrepo::head)
        .await
        .ok()
        .flatten()
        .map(|c| c.to_string())
}

struct Follow {
    state: SharedState,
    doc: String,
    rx: broadcast::Receiver<(String, DocEvent)>,
    queue: VecDeque<DocEvent>,
    /// The last head sent, to skip repeats and to catch moves the bus missed.
    head: Option<String>,
}

impl Follow {
    /// Queues a `head` line if main is not where the client last heard it was.
    async fn check_head(&mut self) {
        let now = current_head(&self.state, &self.doc).await;
        if now != self.head {
            self.head = now.clone();
            self.queue.push_back(DocEvent::Head {
                commit: now,
                editor: None,
            });
        }
    }
}

/// `GET /documents/{id}/events`: the document's change feed, as ndjson, until the
/// client hangs up.
pub async fn follow(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let d = docs::load(&state, &c, &id).await?;
    // Subscribe before reading the head, so a move between the two is not lost.
    let rx = state.doc_events.subscribe();
    let head = current_head(&state, &d.id).await;
    let f = Follow {
        state: state.clone(),
        doc: d.id.clone(),
        rx,
        queue: VecDeque::from([DocEvent::Head {
            commit: head.clone(),
            editor: None,
        }]),
        head,
    };
    let stream = futures_util::stream::unfold(f, |mut f| async move {
        loop {
            if let Some(ev) = f.queue.pop_front() {
                let mut line = serde_json::to_vec(&ev).unwrap_or_default();
                line.push(b'\n');
                return Some((Ok::<_, Infallible>(Bytes::from(line)), f));
            }
            match tokio::time::timeout(KEEPALIVE, f.rx.recv()).await {
                Err(_) => {
                    // Quiet for a while: make sure no move slipped past the bus.
                    f.check_head().await;
                    if f.queue.is_empty() {
                        f.queue.push_back(DocEvent::Keepalive);
                    }
                }
                Ok(Ok((doc, ev))) if doc == f.doc => match &ev {
                    DocEvent::Head { commit, .. } => {
                        if *commit != f.head {
                            f.head = commit.clone();
                            f.queue.push_back(ev);
                        }
                    }
                    _ => f.queue.push_back(ev),
                },
                Ok(Ok(_)) => {}
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => f.check_head().await,
                Ok(Err(broadcast::error::RecvError::Closed)) => return None,
            }
        }
    });
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(NDJSON));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
    Ok((headers, Body::from_stream(stream)).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;
    use texdojo_api::CreateDocument;

    async fn next(body: &mut axum::body::BodyDataStream) -> DocEvent {
        let b = tokio::time::timeout(Duration::from_secs(5), body.next())
            .await
            .expect("an event in time")
            .unwrap()
            .unwrap();
        serde_json::from_slice(&b).unwrap()
    }

    #[tokio::test]
    async fn feed_reports_head_moves_and_builds() {
        let (state, _dir) = crate::test_state(|_| {}).await;
        let owner = crate::auth::owner(&state).await;
        let d = docs::create(
            &state,
            &owner,
            CreateDocument {
                title: "Feed".into(),
                slug: Some("feed".into()),
                engine: None,
                main: None,
                tags: vec![],
                template: None,
            },
        )
        .await
        .unwrap_or_else(|_| panic!("create"));
        let first = d.head.clone().or(current_head(&state, &d.id).await);
        let r = follow(
            State(state.clone()),
            Extension(owner.clone()),
            Path("feed".into()),
        )
        .await
        .unwrap_or_else(|_| panic!("follow"));
        let mut body = r.into_body().into_data_stream();
        assert_eq!(
            next(&mut body).await,
            DocEvent::Head {
                commit: first.clone(),
                editor: None
            }
        );

        // Another document's change is not on this feed; this one's is, once.
        build_ended(&state, "someone-else", "b0", "x", BuildStatus::Ok);
        let c2 = docs::restore(&state, &owner, &d, first.as_deref().unwrap())
            .await
            .unwrap_or_else(|_| panic!("restore"));
        match next(&mut body).await {
            DocEvent::Head { commit, editor } => {
                assert_eq!(commit, Some(c2.to_string()));
                assert_eq!(editor.as_deref(), Some(owner.name.as_str()));
            }
            e => panic!("{e:?}"),
        }
        build_ended(&state, &d.id, "b1", &c2.to_string(), BuildStatus::Ok);
        assert_eq!(
            next(&mut body).await,
            DocEvent::Build {
                build_id: "b1".into(),
                commit: c2.to_string(),
                status: BuildStatus::Ok,
                by: None,
                on_main: None,
                error: None,
            }
        );
    }
}
