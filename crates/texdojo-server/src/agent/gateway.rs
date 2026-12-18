//! The model gateway: the only thing agent containers can reach. It accepts
//! Claude API calls carrying a run's placeholder token, checks the run's limits,
//! swaps in the requester's real credential, streams the answer back and counts
//! what it cost.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};

use anyhow::{Context, Result};
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::Router;
use futures_util::{Stream, StreamExt};
use texdojo_api::CredentialKind;
use tracing::{info, warn};

use super::credentials::{self, Credential};
use super::pricing::{self, Usage};
use super::Grant;
use crate::{db, SharedState};

/// Subscription tokens are only accepted for Claude Code, which opens its
/// system prompt with this line.
pub const CLAUDE_CODE_SYSTEM: &str = "You are Claude Code, Anthropic's official CLI for Claude.";

/// The beta flag that lets a subscription token call the Messages API.
const OAUTH_BETA: &str = "oauth-2025-04-20";

/// Largest request body accepted from an agent (images and long contexts).
const MAX_REQUEST_BYTES: usize = 64 * 1024 * 1024;

/// Largest non-streaming response kept around to read its usage.
const MAX_JSON_TAP: usize = 16 * 1024 * 1024;

/// Request headers that never pass through: credentials, hop-by-hop headers,
/// and encodings (responses must stay readable for usage counting).
const DROP_REQUEST: &[&str] = &[
    "host",
    "authorization",
    "x-api-key",
    "cookie",
    "connection",
    "keep-alive",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "content-length",
    "accept-encoding",
];

const DROP_RESPONSE: &[&str] = &[
    "connection",
    "keep-alive",
    "transfer-encoding",
    "content-length",
    "set-cookie",
    "trailer",
    "upgrade",
];

/// The HTTP client the gateway and credential checks use.
pub fn http_client(cfg: &crate::config::AgentConfig) -> Result<reqwest::Client> {
    let mut b = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(30))
        .pool_idle_timeout(std::time::Duration::from_secs(60))
        .user_agent(concat!("texdojo-gateway/", env!("CARGO_PKG_VERSION")));
    if let Some(path) = &cfg.upstream_ca {
        let pem = std::fs::read(path)
            .with_context(|| format!("reading TEXDOJO_AGENT_UPSTREAM_CA {}", path.display()))?;
        for cert in reqwest::Certificate::from_pem_bundle(&pem)
            .context("TEXDOJO_AGENT_UPSTREAM_CA is not a PEM bundle")?
        {
            b = b.add_root_certificate(cert);
        }
    }
    Ok(b.build()?)
}

/// Puts the real credential on an upstream request. `beta` is the caller's
/// `anthropic-beta` header, which a subscription token extends with its own flag.
pub fn authorize(
    rb: reqwest::RequestBuilder,
    cred: &Credential,
    beta: Option<&str>,
) -> reqwest::RequestBuilder {
    match cred.kind {
        CredentialKind::ApiKey => {
            let rb = rb.header("x-api-key", &cred.secret);
            match beta {
                Some(b) if !b.is_empty() => rb.header("anthropic-beta", b),
                _ => rb,
            }
        }
        CredentialKind::Oauth => rb
            .bearer_auth(&cred.secret)
            .header("anthropic-beta", merge_beta(beta, OAUTH_BETA)),
    }
}

fn merge_beta(beta: Option<&str>, add: &str) -> String {
    let mut flags: Vec<&str> = beta
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if !flags.contains(&add) {
        flags.push(add);
    }
    flags.join(",")
}

/// An error in the Claude API's own shape, so Claude Code reports it plainly.
fn api_error(status: StatusCode, kind: &str, message: impl Into<String>) -> Response {
    let body = serde_json::json!({
        "type": "error",
        "error": {"type": kind, "message": message.into()},
    });
    (status, axum::Json(body)).into_response()
}

fn presented_token(headers: &HeaderMap) -> Option<&str> {
    if let Some(k) = headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
        return Some(k.trim());
    }
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
}

pub fn router(state: SharedState) -> Router {
    Router::new()
        .route("/v1/messages", post(forward))
        .route("/v1/messages/count_tokens", post(forward))
        .route("/texdojo/spell", post(spell))
        .fallback(|| async {
            api_error(
                StatusCode::NOT_FOUND,
                "not_found_error",
                "the TeX dojo gateway only serves /v1/messages and /texdojo/spell",
            )
        })
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES))
        .with_state(state)
}

/// Runs the gateway until the server stops.
pub async fn serve(state: SharedState) -> Result<()> {
    let Some(listen) = state.cfg.agent.gateway_listen.clone() else {
        return Ok(());
    };
    let listener = tokio::net::TcpListener::bind(&listen)
        .await
        .with_context(|| format!("binding the agent gateway on {listen}"))?;
    info!("agent model gateway listening on {listen}");
    axum::serve(listener, router(state)).await?;
    Ok(())
}

/// agentd's spelling hook: the new misspellings in the run's working copy since its
/// last commit, and what to tell Claude about them (src/spell/guard.rs).
async fn spell(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    let Some(grant) = presented_token(&headers).and_then(|t| state.agent_grants.lookup(t)) else {
        return api_error(
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            "unknown or expired TeX dojo run token",
        );
    };
    let Some(run) = state.agent_runs.get(&grant.run_id) else {
        return api_error(
            StatusCode::NOT_FOUND,
            "not_found_error",
            "the run has ended",
        );
    };
    match crate::sessions::work_typos(&state, &run.session_id).await {
        Ok(typos) => {
            let message = (!typos.is_empty()).then(|| {
                format!(
                    "These words you added to the document's prose are misspelled or British:\n{}\n{}",
                    crate::spell::guard::describe(&typos),
                    crate::spell::guard::HOW_TO_FIX
                )
            });
            axum::Json(serde_json::json!({ "typos": typos, "message": message })).into_response()
        }
        Err(e) => {
            warn!(run = %grant.run_id, "spelling check: {e:#}");
            axum::Json(serde_json::json!({ "typos": [], "message": null })).into_response()
        }
    }
}

async fn forward(
    State(state): State<SharedState>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(grant) = presented_token(&headers).and_then(|t| state.agent_grants.lookup(t)) else {
        return api_error(
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            "unknown or expired TeX dojo run token",
        );
    };
    let Some(key) = state.cfg.agent.secret_key.as_ref() else {
        return api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "api_error",
            "the TeX dojo server has no TEXDOJO_SECRET_KEY, so it holds no Claude credential",
        );
    };
    let cred = match credentials::load(&state.db, key, &grant.requester_id).await {
        Ok(Some(c)) => c,
        Ok(None) => {
            return api_error(
                StatusCode::FORBIDDEN,
                "permission_error",
                "no Claude credential is stored for the person who started this run; run `texdojo agent login`",
            )
        }
        Err(e) => {
            warn!(run = %grant.run_id, "loading credential: {e:#}");
            return api_error(StatusCode::INTERNAL_SERVER_ERROR, "api_error", format!("{e:#}"));
        }
    };
    if let Some(hit) = grant.limit_hit(cred.kind) {
        return api_error(
            StatusCode::FORBIDDEN,
            "permission_error",
            format!("this TeX dojo run reached its {} limit", hit.as_str()),
        );
    }

    let path = uri.path_and_query().map(|p| p.as_str()).unwrap_or("/");
    let counted = uri.path() == "/v1/messages";
    let mut rb = state
        .agent_http
        .post(format!("{}{path}", state.cfg.agent.upstream))
        .body(body);
    for (name, value) in headers.iter() {
        let n = name.as_str();
        if DROP_REQUEST.contains(&n) || n == "anthropic-beta" || n.starts_with("proxy-") {
            continue;
        }
        rb = rb.header(name, value);
    }
    let beta = headers.get("anthropic-beta").and_then(|v| v.to_str().ok());
    let rb = authorize(rb, &cred, beta);

    let resp = match rb.send().await {
        Ok(r) => r,
        Err(e) => {
            warn!(run = %grant.run_id, "gateway upstream: {e}");
            return api_error(
                StatusCode::BAD_GATEWAY,
                "api_error",
                format!("the TeX dojo gateway could not reach the Claude API: {e}"),
            );
        }
    };
    let status = resp.status();
    let mut out = Response::builder().status(status.as_u16());
    let mut sse = false;
    for (name, value) in resp.headers().iter() {
        if DROP_RESPONSE.contains(&name.as_str()) {
            continue;
        }
        if name == "content-type" {
            sse = value
                .to_str()
                .is_ok_and(|v| v.starts_with("text/event-stream"));
        }
        if let (Ok(n), Ok(v)) = (
            HeaderName::from_bytes(name.as_str().as_bytes()),
            HeaderValue::from_bytes(value.as_bytes()),
        ) {
            out = out.header(n, v);
        }
    }

    let finish = Finish {
        state: state.clone(),
        grant: grant.clone(),
        kind: cred.kind,
        status: status.as_u16(),
        record: counted,
    };
    let tap = Tap {
        inner: Box::pin(resp.bytes_stream()),
        sse,
        buf: Vec::new(),
        usage: Usage::default(),
        overflow: false,
        finish: Some(finish),
    };
    out.body(Body::from_stream(tap))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// What to record once a response has been fully passed on (or abandoned).
struct Finish {
    state: SharedState,
    grant: Arc<Grant>,
    kind: CredentialKind,
    status: u16,
    record: bool,
}

/// Passes the upstream body through untouched while reading its usage.
struct Tap {
    inner: Pin<Box<dyn Stream<Item = reqwest::Result<Bytes>> + Send>>,
    sse: bool,
    buf: Vec<u8>,
    usage: Usage,
    overflow: bool,
    finish: Option<Finish>,
}

impl Tap {
    fn feed(&mut self, chunk: &[u8]) {
        if self.sse {
            self.buf.extend_from_slice(chunk);
            while let Some(i) = self.buf.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = self.buf.drain(..=i).collect();
                let line = String::from_utf8_lossy(&line);
                if let Some(data) = line.trim_end().strip_prefix("data:") {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(data.trim()) {
                        self.usage.apply_event(&v);
                    }
                }
            }
        } else if !self.overflow {
            if self.buf.len() + chunk.len() > MAX_JSON_TAP {
                self.overflow = true;
                self.buf = Vec::new();
            } else {
                self.buf.extend_from_slice(chunk);
            }
        }
    }
}

impl Stream for Tap {
    type Item = reqwest::Result<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
        let polled = self.inner.poll_next_unpin(cx);
        if let Poll::Ready(Some(Ok(chunk))) = &polled {
            let chunk = chunk.clone();
            self.feed(&chunk);
        }
        polled
    }
}

impl Drop for Tap {
    fn drop(&mut self) {
        let Some(f) = self.finish.take() else { return };
        if !self.sse && !self.overflow && !self.buf.is_empty() {
            if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&self.buf) {
                self.usage.apply_message(&v);
            }
        }
        let usage = std::mem::take(&mut self.usage);
        if !f.record || usage.is_empty() {
            return;
        }
        let cost = pricing::cost_usd(&usage);
        let total = {
            let mut s = f.grant.spent.lock().unwrap();
            s.add(&usage, cost);
            *s
        };
        info!(
            run = %f.grant.run_id,
            model = %usage.model,
            status = f.status,
            input = usage.input_tokens,
            output = usage.output_tokens,
            cache_read = usage.cache_read_tokens,
            run_tokens = total.counted_tokens(),
            run_usd = format!("{:.4}", total.cost_usd),
            "agent model call"
        );
        tokio::spawn(async move {
            if let Err(e) = record(&f, &usage, cost).await {
                warn!(run = %f.grant.run_id, "recording agent usage: {e:#}");
            }
        });
    }
}

async fn record(f: &Finish, u: &Usage, cost: f64) -> Result<()> {
    sqlx::query(
        "INSERT INTO agent_usage (run_id, requester_id, document_id, model, credential_kind, status,
           input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, web_searches, cost_usd, at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&f.grant.run_id)
    .bind(&f.grant.requester_id)
    .bind(&f.grant.document_id)
    .bind(&u.model)
    .bind(f.kind.as_str())
    .bind(f.status as i64)
    .bind(u.input_tokens as i64)
    .bind(u.output_tokens as i64)
    .bind(u.cache_read_tokens as i64)
    .bind((u.cache_write_5m + u.cache_write_1h) as i64)
    .bind(u.web_searches as i64)
    .bind(cost)
    .bind(db::now())
    .execute(&f.state.db)
    .await?;
    credentials::touch(&f.state.db, &f.grant.requester_id).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::IntoFuture;

    #[test]
    fn beta_merging() {
        assert_eq!(merge_beta(None, OAUTH_BETA), OAUTH_BETA);
        assert_eq!(
            merge_beta(Some("claude-code-20250219, effort-2025-11-24"), OAUTH_BETA),
            "claude-code-20250219,effort-2025-11-24,oauth-2025-04-20"
        );
        assert_eq!(merge_beta(Some("oauth-2025-04-20"), OAUTH_BETA), OAUTH_BETA);
    }

    #[test]
    fn tokens_from_either_header() {
        let mut h = HeaderMap::new();
        h.insert("authorization", HeaderValue::from_static("Bearer tdr_abc"));
        assert_eq!(presented_token(&h), Some("tdr_abc"));
        h.insert("x-api-key", HeaderValue::from_static("tdr_def"));
        assert_eq!(presented_token(&h), Some("tdr_def"));
    }

    /// A fake Claude API that records the auth it was given and streams a reply.
    async fn mock_upstream() -> (String, Arc<std::sync::Mutex<Vec<(String, String, String)>>>) {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let s2 = seen.clone();
        let app = Router::new().route(
            "/v1/messages",
            post(move |headers: HeaderMap| {
                let seen = s2.clone();
                async move {
                    let h = |k: &str| {
                        headers
                            .get(k)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_string()
                    };
                    seen.lock().unwrap().push((h("authorization"), h("x-api-key"), h("anthropic-beta")));
                    let sse = concat!(
                        "event: message_start\n",
                        "data: {\"type\":\"message_start\",\"message\":{\"model\":\"claude-opus-5-5\",\"usage\":{\"input_tokens\":100,\"output_tokens\":1,\"cache_read_input_tokens\":1000}}}\n\n",
                        "event: message_delta\n",
                        "data: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":50}}\n\n",
                        "event: message_stop\n",
                        "data: {\"type\":\"message_stop\"}\n\n",
                    );
                    ([("content-type", "text/event-stream")], sse)
                }
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        (format!("http://{addr}"), seen)
    }

    #[tokio::test]
    async fn swaps_credentials_counts_usage_and_enforces_limits() {
        let (upstream, seen) = mock_upstream().await;
        let (state, _dir) = crate::test_state(|c| c.agent.upstream = upstream.clone()).await;
        let key = *state.cfg.agent.secret_key.as_ref().unwrap();
        credentials::store(
            &state.db,
            &key,
            crate::db::OWNER_ID,
            CredentialKind::Oauth,
            "sk-ant-oat01-realsecretvalue-xyz",
        )
        .await
        .unwrap();
        let (token, grant) = state.agent_grants.issue(Grant {
            run_id: "run1".into(),
            document_id: "doc1".into(),
            requester_id: crate::db::OWNER_ID.into(),
            budget: super::super::Budget {
                max_tokens: 200,
                max_usd: 1.0,
            },
            spent: Default::default(),
        });

        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gw = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(axum::serve(l, router(state.clone())).into_future());
        let http = reqwest::Client::new();
        let call = |tok: &str| {
            http.post(format!("{gw}/v1/messages?beta=true"))
                .header("x-api-key", tok)
                .header("anthropic-beta", "claude-code-20250219")
                .header("content-type", "application/json")
                .body("{}")
                .send()
        };

        // Unknown tokens never reach the upstream.
        assert_eq!(call("tdr_wrong").await.unwrap().status(), 401);
        assert_eq!(
            call("sk-ant-oat01-realsecretvalue-xyz")
                .await
                .unwrap()
                .status(),
            401
        );
        assert!(seen.lock().unwrap().is_empty());

        let resp = call(&token).await.unwrap();
        assert_eq!(resp.status(), 200);
        let text = resp.text().await.unwrap();
        assert!(text.contains("message_stop"));
        {
            let seen = seen.lock().unwrap();
            let (auth, api_key, beta) = &seen[0];
            assert_eq!(auth, "Bearer sk-ant-oat01-realsecretvalue-xyz");
            assert_eq!(api_key, "");
            assert_eq!(beta, "claude-code-20250219,oauth-2025-04-20");
        }
        // Usage lands once the body is done; give the recorder a moment.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let spent = *grant.spent.lock().unwrap();
        assert_eq!(spent.calls, 1);
        assert_eq!(spent.input_tokens, 100);
        assert_eq!(spent.output_tokens, 50);
        assert_eq!(spent.cache_read_tokens, 1000);
        let (n, out): (i64, i64) = sqlx::query_as(
            "SELECT COUNT(*), COALESCE(SUM(output_tokens), 0) FROM agent_usage WHERE run_id = 'run1'",
        )
        .fetch_one(&state.db)
        .await
        .unwrap();
        assert_eq!((n, out), (1, 50));
        assert!(credentials::status(&state.db, crate::db::OWNER_ID)
            .await
            .unwrap()
            .last_used_at
            .is_some());

        // A second call pushes the run past 200 tokens; the third is refused.
        assert!(call(&token)
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
            .contains("message_stop"));
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let r = call(&token).await.unwrap();
        assert_eq!(r.status(), 403);
        assert!(r.text().await.unwrap().contains("tokens limit"));
        assert_eq!(seen.lock().unwrap().len(), 2);

        // Revoked runs are refused outright.
        state.agent_grants.revoke_run("run1");
        assert_eq!(call(&token).await.unwrap().status(), 401);
    }

    /// Against the real Claude API: `TEXDOJO_TEST_OAUTH_TOKEN=... cargo test real_api -- --ignored`.
    /// With `TEXDOJO_TEST_HOLD_SECS`, the gateway stays up on 0.0.0.0:8791 and prints a run
    /// token, so a real Claude Code container can be pointed at it.
    #[tokio::test]
    #[ignore]
    async fn real_api() {
        let secret = std::env::var("TEXDOJO_TEST_OAUTH_TOKEN").expect("TEXDOJO_TEST_OAUTH_TOKEN");
        let (state, _dir) = crate::test_state(|c| {
            c.agent.upstream_ca = std::env::var("TEXDOJO_AGENT_UPSTREAM_CA")
                .ok()
                .map(Into::into);
        })
        .await;
        let key = *state.cfg.agent.secret_key.as_ref().unwrap();
        let kind = CredentialKind::detect(&secret).unwrap();
        let cred = Credential {
            kind,
            secret: secret.clone(),
        };
        let check = credentials::check(&state.agent_http, &state.cfg.agent.upstream, &cred).await;
        assert!(check.ok, "{check:?}");
        credentials::store(&state.db, &key, crate::db::OWNER_ID, kind, &secret)
            .await
            .unwrap();
        let (token, grant) = state.agent_grants.issue(Grant {
            run_id: "real".into(),
            document_id: "doc".into(),
            requester_id: crate::db::OWNER_ID.into(),
            budget: super::super::Budget {
                max_tokens: 2_000_000,
                max_usd: 1.0,
            },
            spent: Default::default(),
        });
        let l = tokio::net::TcpListener::bind("0.0.0.0:8791").await.unwrap();
        tokio::spawn(axum::serve(l, router(state.clone())).into_future());
        let body = serde_json::json!({
            "model": "claude-haiku-5-5", "max_tokens": 16, "stream": true,
            "system": CLAUDE_CODE_SYSTEM,
            "messages": [{"role": "user", "content": "Reply with the word ok."}],
        });
        let r = reqwest::Client::new()
            .post("http://127.0.0.1:8791/v1/messages")
            .header("x-api-key", &token)
            .header("anthropic-version", "2023-06-01")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        let text = r.text().await.unwrap();
        assert!(text.contains("message_stop"), "{text}");
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let spent = *grant.spent.lock().unwrap();
        assert!(
            spent.input_tokens > 0 && spent.output_tokens > 0,
            "{spent:?}"
        );
        if let Ok(secs) = std::env::var("TEXDOJO_TEST_HOLD_SECS") {
            println!("RUN_TOKEN={token}");
            tokio::time::sleep(std::time::Duration::from_secs(secs.parse().unwrap())).await;
            println!("SPENT={:?}", *grant.spent.lock().unwrap());
        }
    }
}
