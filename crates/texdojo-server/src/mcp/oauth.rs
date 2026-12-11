//! OAuth 2.1 for the MCP endpoint, as claude.ai's custom connectors and Claude Code
//! expect it: protected resource metadata (RFC 9728), authorization server metadata
//! (RFC 8414), dynamic client registration (RFC 7591), authorization code with PKCE
//! (S256 only), and rotating refresh tokens.
//!
//! The consent page asks for the owner token, so only the owner can connect a client.
//! Each approved connection is a grant tied to an agent identity, whose name is the
//! commit author of everything done through it.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::Result;
use axum::extract::{Form, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::Json;
use base64::Engine as _;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use texdojo_api::IdentityKind;

use crate::auth::{self, hash_token, Caller};
use crate::db::{self, IdentityRow};
use crate::SharedState;

pub const SCOPE: &str = "texdojo";
const ACCESS_SECS: i64 = 3600;
const REFRESH_SECS: i64 = 30 * 24 * 3600;
const CODE_SECS: i64 = 300;
/// A refresh token presented again within this window is a client retry, not theft.
const REUSE_GRACE_SECS: i64 = 60;
const MAX_CLIENTS: i64 = 500;

fn unix_now() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}

/// The public URL of the server, base path included, without a trailing slash.
pub fn public_base(state: &SharedState, headers: &HeaderMap) -> String {
    if let Some(u) = &state.cfg.public_url {
        return u.clone();
    }
    let h = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.split(',').next().unwrap_or("").trim().to_string())
            .filter(|v| !v.is_empty())
    };
    let proto = h("x-forwarded-proto").unwrap_or_else(|| "http".into());
    let host = h("x-forwarded-host")
        .or_else(|| h("host"))
        .unwrap_or_else(|| "localhost".into());
    format!("{proto}://{host}{}", state.cfg.base_path)
}

/// Where the protected resource metadata lives, for the `WWW-Authenticate` header.
pub fn resource_metadata_url(state: &SharedState, headers: &HeaderMap) -> String {
    format!(
        "{}/.well-known/oauth-protected-resource/mcp",
        public_base(state, headers)
    )
}

/// The 401 that starts sign-in.
pub fn challenge(state: &SharedState, headers: &HeaderMap, error: Option<&str>) -> Response {
    let mut v = format!(
        "Bearer resource_metadata=\"{}\", scope=\"{SCOPE}\"",
        resource_metadata_url(state, headers)
    );
    if let Some(e) = error {
        v.push_str(&format!(", error=\"{e}\""));
    }
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, v)],
        Json(json!({"error": "unauthorized", "error_description": "sign in to TeX dojo first"})),
    )
        .into_response()
}

// ---------------------------------------------------------------- metadata

pub async fn protected_resource(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    let base = public_base(&state, &headers);
    Json(json!({
        "resource": format!("{base}/mcp"),
        "authorization_servers": [base],
        "scopes_supported": [SCOPE],
        "bearer_methods_supported": ["header"],
        "resource_name": "TeX dojo",
    }))
    .into_response()
}

pub async fn authorization_server(
    State(state): State<SharedState>,
    headers: HeaderMap,
) -> Response {
    let base = public_base(&state, &headers);
    Json(json!({
        "issuer": base,
        "authorization_endpoint": format!("{base}/oauth/authorize"),
        "token_endpoint": format!("{base}/oauth/token"),
        "registration_endpoint": format!("{base}/oauth/register"),
        "revocation_endpoint": format!("{base}/oauth/revoke"),
        "scopes_supported": [SCOPE],
        "response_types_supported": ["code"],
        "response_modes_supported": ["query"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "token_endpoint_auth_methods_supported": ["none"],
        "revocation_endpoint_auth_methods_supported": ["none"],
        "code_challenge_methods_supported": ["S256"],
    }))
    .into_response()
}

// ---------------------------------------------------------------- errors

fn oauth_error(code: StatusCode, error: &str, description: &str) -> Response {
    (
        code,
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({"error": error, "error_description": description})),
    )
        .into_response()
}

fn server_error(e: impl std::fmt::Display) -> Response {
    tracing::warn!("oauth: {e}");
    oauth_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "server_error",
        "the server could not finish the request",
    )
}

// ---------------------------------------------------------------- registration

/// Redirect URIs a client may register: https anywhere, or http on a loopback host.
fn valid_redirect(uri: &str) -> bool {
    let Ok(u) = reqwest::Url::parse(uri) else {
        return false;
    };
    if uri.len() > 500 || u.fragment().is_some() {
        return false;
    }
    match u.scheme() {
        "https" => u.host_str().is_some(),
        "http" => is_loopback(&u),
        _ => false,
    }
}

fn is_loopback(u: &reqwest::Url) -> bool {
    matches!(u.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
}

/// Whether `given` matches a registered redirect URI. Loopback URIs match on any port
/// (RFC 8252 7.3), which Claude Code's per-session ports need.
pub fn redirect_allowed(registered: &[String], given: &str) -> bool {
    if registered.iter().any(|r| r == given) {
        return true;
    }
    let Ok(g) = reqwest::Url::parse(given) else {
        return false;
    };
    if g.scheme() != "http" || !is_loopback(&g) {
        return false;
    }
    registered.iter().any(|r| {
        let Ok(r) = reqwest::Url::parse(r) else {
            return false;
        };
        r.scheme() == "http"
            && r.host_str() == g.host_str()
            && r.path() == g.path()
            && r.query() == g.query()
    })
}

#[derive(Deserialize)]
pub struct RegisterRequest {
    #[serde(default)]
    redirect_uris: Vec<String>,
    #[serde(default)]
    client_name: Option<String>,
}

pub async fn register(
    State(state): State<SharedState>,
    Json(req): Json<RegisterRequest>,
) -> Response {
    if req.redirect_uris.is_empty()
        || req.redirect_uris.len() > 10
        || !req.redirect_uris.iter().all(|u| valid_redirect(u))
    {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_redirect_uri",
            "redirect_uris must be 1-10 https URLs or http loopback URLs",
        );
    }
    let name: String = req
        .client_name
        .unwrap_or_else(|| "MCP client".into())
        .chars()
        .filter(|c| !c.is_control())
        .take(80)
        .collect();
    let r: Result<Response> = async {
        // unauthenticated registrations: drop old unused ones before refusing new ones
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM oauth_clients")
            .fetch_one(&state.db)
            .await?;
        if count >= MAX_CLIENTS {
            let cutoff = db::rfc3339(unix_now() - 24 * 3600);
            sqlx::query(
                "DELETE FROM oauth_clients WHERE created_at < ?
                 AND id NOT IN (SELECT client_id FROM oauth_grants)",
            )
            .bind(cutoff)
            .execute(&state.db)
            .await?;
            let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM oauth_clients")
                .fetch_one(&state.db)
                .await?;
            if count >= MAX_CLIENTS {
                return Ok(oauth_error(
                    StatusCode::TOO_MANY_REQUESTS,
                    "temporarily_unavailable",
                    "too many registered clients; try again tomorrow",
                ));
            }
        }
        let id = format!("tdc_{}", db::new_id());
        sqlx::query(
            "INSERT INTO oauth_clients (id, name, redirect_uris, created_at) VALUES (?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(&name)
        .bind(serde_json::to_string(&req.redirect_uris)?)
        .bind(db::now())
        .execute(&state.db)
        .await?;
        Ok((
            StatusCode::CREATED,
            [(header::CACHE_CONTROL, "no-store")],
            Json(json!({
                "client_id": id,
                "client_id_issued_at": unix_now(),
                "client_name": name,
                "redirect_uris": req.redirect_uris,
                "grant_types": ["authorization_code", "refresh_token"],
                "response_types": ["code"],
                "token_endpoint_auth_method": "none",
                "scope": SCOPE,
            })),
        )
            .into_response())
    }
    .await;
    r.unwrap_or_else(server_error)
}

struct Client {
    id: String,
    name: String,
    redirect_uris: Vec<String>,
}

async fn client(state: &SharedState, id: &str) -> Result<Option<Client>> {
    let row: Option<(String, String, String)> =
        sqlx::query_as("SELECT id, name, redirect_uris FROM oauth_clients WHERE id = ?")
            .bind(id)
            .fetch_optional(&state.db)
            .await?;
    Ok(row.map(|(id, name, uris)| Client {
        id,
        name,
        redirect_uris: serde_json::from_str(&uris).unwrap_or_default(),
    }))
}

// ---------------------------------------------------------------- authorize

#[derive(Deserialize, Default, Clone)]
pub struct AuthorizeParams {
    #[serde(default)]
    response_type: String,
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    redirect_uri: String,
    #[serde(default)]
    code_challenge: String,
    #[serde(default)]
    code_challenge_method: String,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    resource: Option<String>,
}

#[derive(Deserialize, Default)]
pub struct ConsentForm {
    #[serde(flatten)]
    params: AuthorizeParams,
    #[serde(default)]
    owner_token: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    decision: String,
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn page(title: &str, body: &str) -> Response {
    (
        [
            (header::X_FRAME_OPTIONS, "DENY"),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'",
            ),
            (header::CACHE_CONTROL, "no-store"),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        Html(format!(
            r#"<!DOCTYPE html><html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{t}</title>
<style>
body{{font:16px/1.5 system-ui,sans-serif;max-width:34rem;margin:3rem auto;padding:0 1.2rem;color:#222;background:#faf8f5}}
h1{{font-size:1.4rem;margin-bottom:.3rem}} .host{{font-family:ui-monospace,monospace;background:#eee;padding:0 .3rem;border-radius:3px}}
.warn{{background:#fff4e0;border:1px solid #f0c27a;padding:.7rem 1rem;border-radius:6px}}
.err{{background:#fde8e8;border:1px solid #e9a0a0;padding:.7rem 1rem;border-radius:6px}}
label{{display:block;margin-top:1rem;font-weight:600}} input[type=text],input[type=password]{{width:100%;box-sizing:border-box;padding:.5rem;font-size:1rem;border:1px solid #bbb;border-radius:5px}}
.hint{{color:#666;font-size:.9rem;margin:.2rem 0 0}} .buttons{{margin-top:1.5rem;display:flex;gap:.8rem}}
button{{font-size:1rem;padding:.55rem 1.2rem;border-radius:6px;border:1px solid #888;background:#fff;cursor:pointer}}
button.allow{{background:#b3261e;color:#fff;border-color:#b3261e}}
</style></head><body>{body}</body></html>"#,
            t = esc(title)
        )),
    )
        .into_response()
}

fn error_page(msg: &str) -> Response {
    let mut r = page(
        "TeX dojo: can't connect",
        &format!(
            "<h1>TeX dojo can't connect this app</h1><p class=\"err\">{}</p>",
            esc(msg)
        ),
    );
    *r.status_mut() = StatusCode::BAD_REQUEST;
    r
}

/// Sends the browser back to the client with `params` added to the redirect URI.
fn back_to_client(redirect_uri: &str, params: &[(&str, &str)]) -> Response {
    let Ok(mut u) = reqwest::Url::parse(redirect_uri) else {
        return error_page("the app's redirect address is not a URL");
    };
    {
        let mut q = u.query_pairs_mut();
        for (k, v) in params {
            q.append_pair(k, v);
        }
    }
    Redirect::to(u.as_str()).into_response()
}

/// A connection name from the client's own name: `Claude` -> `claude`.
fn suggest_name(client_name: &str, redirect_uri: &str) -> String {
    let host_is_loopback = reqwest::Url::parse(redirect_uri)
        .map(|u| is_loopback(&u))
        .unwrap_or(false);
    let mut n: String = client_name
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .split('-')
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    if n.is_empty() {
        n = "mcp".into();
    }
    if host_is_loopback && !n.contains("code") {
        n.push_str("-code");
    } else if redirect_uri.starts_with("https://claude.ai/") && n == "claude" {
        n = "claude-ai".into();
    }
    n.truncate(40);
    n
}

/// Checks what can be checked before showing the consent page. `Err` is the response
/// to send instead: an error page while the redirect URI is not trusted, a redirect
/// with an OAuth error once it is.
async fn check_params(
    state: &SharedState,
    p: &AuthorizeParams,
) -> std::result::Result<Client, Response> {
    let c = match client(state, &p.client_id).await {
        Ok(Some(c)) => c,
        Ok(None) => {
            return Err(error_page(
                "this app is not registered with TeX dojo (unknown client_id); remove the connector and add it again",
            ))
        }
        Err(e) => return Err(server_error(e)),
    };
    if !redirect_allowed(&c.redirect_uris, &p.redirect_uri) {
        return Err(error_page(
            "the app asked to return to an address it did not register",
        ));
    }
    let st = p.state.clone().unwrap_or_default();
    let fail = |error: &str, desc: &str| {
        let mut v = vec![("error", error), ("error_description", desc)];
        if !st.is_empty() {
            v.push(("state", st.as_str()));
        }
        back_to_client(&p.redirect_uri, &v)
    };
    if p.response_type != "code" {
        return Err(fail("unsupported_response_type", "only response_type=code"));
    }
    if p.code_challenge.len() < 43 || p.code_challenge_method != "S256" {
        return Err(fail(
            "invalid_request",
            "PKCE with code_challenge_method=S256 is required",
        ));
    }
    if let Some(s) = &p.scope {
        if !s
            .split_whitespace()
            .all(|x| x == SCOPE || x == "offline_access")
        {
            return Err(fail("invalid_scope", "the only scope is texdojo"));
        }
    }
    Ok(c)
}

fn consent_page(
    state: &SharedState,
    p: &AuthorizeParams,
    c: &Client,
    name: &str,
    error: Option<&str>,
) -> Response {
    let host = reqwest::Url::parse(&p.redirect_uri)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_default();
    let loopback = reqwest::Url::parse(&p.redirect_uri)
        .map(|u| is_loopback(&u))
        .unwrap_or(false);
    let hidden = |k: &str, v: &str| {
        format!(
            "<input type=\"hidden\" name=\"{}\" value=\"{}\">",
            esc(k),
            esc(v)
        )
    };
    let mut fields = String::new();
    for (k, v) in [
        ("response_type", p.response_type.as_str()),
        ("client_id", p.client_id.as_str()),
        ("redirect_uri", p.redirect_uri.as_str()),
        ("code_challenge", p.code_challenge.as_str()),
        ("code_challenge_method", p.code_challenge_method.as_str()),
        ("state", p.state.as_deref().unwrap_or("")),
        ("scope", p.scope.as_deref().unwrap_or("")),
        ("resource", p.resource.as_deref().unwrap_or("")),
    ] {
        fields.push_str(&hidden(k, v));
    }
    let token_field = if state.cfg.token.is_some() {
        "<label for=\"t\">Owner token</label>
<input id=\"t\" type=\"password\" name=\"owner_token\" autocomplete=\"current-password\" required>
<p class=\"hint\">The server's TEXDOJO_TOKEN. Only the owner can connect apps.</p>"
    } else {
        "<p class=\"warn\">Authentication is off on this server (TEXDOJO_NO_AUTH), so anyone who reaches this page can connect.</p>"
    };
    let loopback_warn = if loopback {
        "<p class=\"warn\">This app returns to your own computer (a local address). Only continue if you just started this from Claude Code or another app on this machine.</p>"
    } else {
        ""
    };
    let err = error
        .map(|e| format!("<p class=\"err\">{}</p>", esc(e)))
        .unwrap_or_default();
    page(
        "Connect to TeX dojo",
        &format!(
            r#"<h1>Connect “{name}” to TeX dojo?</h1>
<p>The app will return to <span class="host">{host}</span>.</p>
<p class="warn">It gets a <b>full shell</b> inside the sandbox of every document this connection may open, and can create documents, edit files and compile. Its edits are committed under the name below and merged into each document's main line. It can't delete, restore, tag, approve shell escape or manage access.</p>
{loopback_warn}{err}
<form method="post">
{fields}
<label for="n">Connection name</label>
<input id="n" type="text" name="name" value="{name_v}" pattern="[A-Za-z0-9._-]{{1,40}}" required>
<p class="hint">Shown as the author of its commits. Reusing a name shares that identity.</p>
{token_field}
<div class="buttons"><button class="allow" name="decision" value="allow">Allow</button>
<button name="decision" value="deny" formnovalidate>Deny</button></div>
</form>"#,
            name = esc(&c.name),
            host = esc(&host),
            name_v = esc(name),
        ),
    )
}

pub async fn authorize_page(
    State(state): State<SharedState>,
    Query(p): Query<AuthorizeParams>,
) -> Response {
    let c = match check_params(&state, &p).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    let name = suggest_name(&c.name, &p.redirect_uri);
    consent_page(&state, &p, &c, &name, None)
}

/// Wrong owner tokens: after 10 in 10 minutes, the consent form stops checking for 10 minutes.
#[derive(Default)]
pub struct Throttle(Mutex<Vec<Instant>>);

impl Throttle {
    fn locked(&self) -> bool {
        let mut v = self.0.lock().unwrap();
        v.retain(|t| t.elapsed() < Duration::from_secs(600));
        v.len() >= 10
    }
    fn fail(&self) {
        self.0.lock().unwrap().push(Instant::now());
    }
}

pub async fn authorize_submit(
    State(state): State<SharedState>,
    Form(f): Form<ConsentForm>,
) -> Response {
    let p = f.params.clone();
    let c = match check_params(&state, &p).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    let mut back: Vec<(&str, &str)> = Vec::new();
    let st = p.state.clone().unwrap_or_default();
    if !st.is_empty() {
        back.push(("state", st.as_str()));
    }
    if f.decision != "allow" {
        let mut v = vec![
            ("error", "access_denied"),
            ("error_description", "the owner said no"),
        ];
        v.extend(back);
        return back_to_client(&p.redirect_uri, &v);
    }
    let name = f.name.trim().to_string();
    if let Some(owner_token) = &state.cfg.token {
        if state.mcp_throttle.locked() {
            return consent_page(
                &state,
                &p,
                &c,
                &name,
                Some("Too many wrong tokens. Wait 10 minutes and try again."),
            );
        }
        if !bool::from(
            f.owner_token
                .trim()
                .as_bytes()
                .ct_eq(owner_token.as_bytes()),
        ) {
            state.mcp_throttle.fail();
            tracing::warn!(client = %c.name, "MCP consent: wrong owner token");
            tokio::time::sleep(Duration::from_secs(1)).await;
            return consent_page(&state, &p, &c, &name, Some("That is not the owner token."));
        }
    }
    if !auth::valid_name(&name) {
        return consent_page(
            &state,
            &p,
            &c,
            &name,
            Some("Use 1-40 letters, digits, '-', '_' or '.' for the name."),
        );
    }
    let r: Result<std::result::Result<String, String>> = async {
        let identity = match db::get_identity(&state.db, &name).await? {
            Some(i) if i.kind() == IdentityKind::Owner => {
                return Ok(Err("That name belongs to the owner; pick another.".into()))
            }
            Some(i) => i,
            None => {
                let row = IdentityRow {
                    id: db::new_id(),
                    name: name.clone(),
                    kind: "agent".into(),
                    token_hash: None,
                    documents: serde_json::to_string(&["*"])?,
                    created_at: db::now(),
                };
                db::insert_identity(&state.db, &row).await?;
                row
            }
        };
        let grant = db::new_id();
        sqlx::query(
            "INSERT INTO oauth_grants (id, client_id, identity_id, created_at) VALUES (?, ?, ?, ?)",
        )
        .bind(&grant)
        .bind(&c.id)
        .bind(&identity.id)
        .bind(db::now())
        .execute(&state.db)
        .await?;
        let code = format!("tdo_{}", db::new_id());
        sqlx::query(
            "INSERT INTO oauth_codes (code_hash, grant_id, client_id, redirect_uri, code_challenge, expires_at)
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(hash_token(&code))
        .bind(&grant)
        .bind(&c.id)
        .bind(&p.redirect_uri)
        .bind(&p.code_challenge)
        .bind(unix_now() + CODE_SECS)
        .execute(&state.db)
        .await?;
        tracing::info!(client = %c.name, identity = %identity.name, "MCP connection approved");
        Ok(Ok(code))
    }
    .await;
    match r {
        Ok(Ok(code)) => {
            let mut v = vec![("code", code.as_str())];
            v.extend(back);
            back_to_client(&p.redirect_uri, &v)
        }
        Ok(Err(msg)) => consent_page(&state, &p, &c, &name, Some(&msg)),
        Err(e) => server_error(e),
    }
}

// ---------------------------------------------------------------- tokens

fn pkce_ok(verifier: &str, challenge: &str) -> bool {
    if verifier.len() < 43 || verifier.len() > 128 {
        return false;
    }
    let digest = Sha256::digest(verifier.as_bytes());
    let computed = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);
    bool::from(computed.as_bytes().ct_eq(challenge.as_bytes()))
}

async fn issue(state: &SharedState, grant: &str) -> Result<Response> {
    let access = format!("tdm_{}{}", db::new_id(), db::new_id());
    let refresh = format!("tdr_{}{}", db::new_id(), db::new_id());
    let now = unix_now();
    for (tok, kind, exp) in [
        (&access, "access", now + ACCESS_SECS),
        (&refresh, "refresh", now + REFRESH_SECS),
    ] {
        sqlx::query(
            "INSERT INTO oauth_tokens (token_hash, grant_id, kind, expires_at) VALUES (?, ?, ?, ?)",
        )
        .bind(hash_token(tok))
        .bind(grant)
        .bind(kind)
        .bind(exp)
        .execute(&state.db)
        .await?;
    }
    Ok((
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::PRAGMA, "no-cache"),
        ],
        Json(json!({
            "access_token": access,
            "token_type": "Bearer",
            "expires_in": ACCESS_SECS,
            "refresh_token": refresh,
            "scope": SCOPE,
        })),
    )
        .into_response())
}

async fn revoke_grant(state: &SharedState, grant: &str) -> Result<()> {
    sqlx::query("UPDATE oauth_grants SET revoked_at = ? WHERE id = ? AND revoked_at IS NULL")
        .bind(db::now())
        .bind(grant)
        .execute(&state.db)
        .await?;
    sqlx::query("DELETE FROM oauth_tokens WHERE grant_id = ?")
        .bind(grant)
        .execute(&state.db)
        .await?;
    Ok(())
}

pub async fn token(
    State(state): State<SharedState>,
    Form(f): Form<HashMap<String, String>>,
) -> Response {
    let get = |k: &str| f.get(k).map(String::as_str).unwrap_or("");
    let r: Result<Response> = async {
        let now = unix_now();
        sqlx::query("DELETE FROM oauth_codes WHERE expires_at < ?")
            .bind(now)
            .execute(&state.db)
            .await?;
        sqlx::query("DELETE FROM oauth_tokens WHERE expires_at < ?")
            .bind(now - 24 * 3600)
            .execute(&state.db)
            .await?;
        match get("grant_type") {
            "authorization_code" => {
                let row: Option<(String, String, String, String, i64)> = sqlx::query_as(
                    "DELETE FROM oauth_codes WHERE code_hash = ?
                     RETURNING grant_id, client_id, redirect_uri, code_challenge, expires_at",
                )
                .bind(hash_token(get("code")))
                .fetch_optional(&state.db)
                .await?;
                let Some((grant, client_id, redirect_uri, challenge, exp)) = row else {
                    return Ok(oauth_error(StatusCode::BAD_REQUEST, "invalid_grant", "unknown or used code"));
                };
                let bad = exp < now
                    || (!get("client_id").is_empty() && get("client_id") != client_id)
                    || get("redirect_uri") != redirect_uri
                    || !pkce_ok(get("code_verifier"), &challenge);
                if bad {
                    revoke_grant(&state, &grant).await?;
                    return Ok(oauth_error(
                        StatusCode::BAD_REQUEST,
                        "invalid_grant",
                        "the code, redirect_uri, client_id or code_verifier does not match",
                    ));
                }
                issue(&state, &grant).await
            }
            "refresh_token" => {
                let row: Option<(String, i64, i64, Option<String>, String)> = sqlx::query_as(
                    "SELECT t.grant_id, t.expires_at, t.used, g.revoked_at, g.client_id
                     FROM oauth_tokens t JOIN oauth_grants g ON g.id = t.grant_id
                     WHERE t.token_hash = ? AND t.kind = 'refresh'",
                )
                .bind(hash_token(get("refresh_token")))
                .fetch_optional(&state.db)
                .await?;
                let Some((grant, exp, used, revoked, client_id)) = row else {
                    return Ok(oauth_error(StatusCode::BAD_REQUEST, "invalid_grant", "unknown refresh token"));
                };
                if revoked.is_some() || exp < now {
                    return Ok(oauth_error(StatusCode::BAD_REQUEST, "invalid_grant", "the refresh token expired or was revoked"));
                }
                if !get("client_id").is_empty() && get("client_id") != client_id {
                    return Ok(oauth_error(StatusCode::BAD_REQUEST, "invalid_grant", "the refresh token belongs to another client"));
                }
                if used > 0 {
                    if now - used > REUSE_GRACE_SECS {
                        // an old refresh token came back: someone else may hold it
                        tracing::warn!(grant = %grant, "MCP refresh token reused; revoking the connection");
                        revoke_grant(&state, &grant).await?;
                    }
                    return Ok(oauth_error(StatusCode::BAD_REQUEST, "invalid_grant", "the refresh token was already used"));
                }
                let taken = sqlx::query(
                    "UPDATE oauth_tokens SET used = ? WHERE token_hash = ? AND used = 0",
                )
                .bind(now)
                .bind(hash_token(get("refresh_token")))
                .execute(&state.db)
                .await?
                .rows_affected();
                if taken == 0 {
                    return Ok(oauth_error(StatusCode::BAD_REQUEST, "invalid_grant", "the refresh token was already used"));
                }
                issue(&state, &grant).await
            }
            _ => Ok(oauth_error(
                StatusCode::BAD_REQUEST,
                "unsupported_grant_type",
                "use authorization_code or refresh_token",
            )),
        }
    }
    .await;
    r.unwrap_or_else(server_error)
}

/// RFC 7009: revoking a token ends its whole connection.
pub async fn revoke(
    State(state): State<SharedState>,
    Form(f): Form<HashMap<String, String>>,
) -> Response {
    let tok = f.get("token").cloned().unwrap_or_default();
    let grant: Option<String> =
        sqlx::query_scalar("SELECT grant_id FROM oauth_tokens WHERE token_hash = ?")
            .bind(hash_token(&tok))
            .fetch_optional(&state.db)
            .await
            .ok()
            .flatten();
    if let Some(g) = grant {
        if let Err(e) = revoke_grant(&state, &g).await {
            return server_error(e);
        }
    }
    StatusCode::OK.into_response()
}

// ---------------------------------------------------------------- bearer tokens

/// The caller behind an MCP bearer token: the owner token, an agent token, or an
/// OAuth access token. With authentication off, everyone is the owner.
pub async fn caller(state: &SharedState, headers: &HeaderMap) -> Option<Caller> {
    let given = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| {
            v.strip_prefix("Bearer ")
                .or_else(|| v.strip_prefix("bearer "))
        })
        .unwrap_or("")
        .trim()
        .to_string();
    let Some(owner_token) = &state.cfg.token else {
        return Some(auth::owner(state).await);
    };
    if given.is_empty() {
        return None;
    }
    if bool::from(given.as_bytes().ct_eq(owner_token.as_bytes())) {
        return Some(auth::owner(state).await);
    }
    let hash = hash_token(&given);
    if given.starts_with("tdm_") {
        let row: Option<(String, String)> = sqlx::query_as(
            "SELECT g.id, g.identity_id FROM oauth_tokens t JOIN oauth_grants g ON g.id = t.grant_id
             WHERE t.token_hash = ? AND t.kind = 'access' AND t.expires_at > ? AND g.revoked_at IS NULL",
        )
        .bind(&hash)
        .bind(unix_now())
        .fetch_optional(&state.db)
        .await
        .ok()
        .flatten();
        let (grant, identity) = row?;
        let _ = sqlx::query("UPDATE oauth_grants SET last_used_at = ? WHERE id = ?")
            .bind(db::now())
            .bind(&grant)
            .execute(&state.db)
            .await;
        let row = db::get_identity(&state.db, &identity).await.ok()??;
        return Some(Caller::from_row(&row));
    }
    match db::identity_by_token_hash(&state.db, &hash).await {
        Ok(Some(row)) => Some(Caller::from_row(&row)),
        _ => None,
    }
}

// ---------------------------------------------------------------- connections (owner API)

pub async fn list_connections(state: &SharedState) -> Result<Vec<Value>> {
    type Row = (
        String,
        String,
        String,
        String,
        Option<String>,
        Option<String>,
    );
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT g.id, COALESCE(i.name, g.identity_id), COALESCE(c.name, g.client_id),
                    g.created_at, g.last_used_at, g.revoked_at
             FROM oauth_grants g
             LEFT JOIN identities i ON i.id = g.identity_id
             LEFT JOIN oauth_clients c ON c.id = g.client_id
             ORDER BY g.created_at DESC",
    )
    .fetch_all(&state.db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, identity, client, created, used, revoked)| {
            json!({
                "id": id,
                "identity": identity,
                "client": client,
                "created_at": created,
                "last_used_at": used,
                "revoked_at": revoked,
            })
        })
        .collect())
}

/// Revokes a connection by grant id, or every connection of an identity name.
pub async fn revoke_connections(state: &SharedState, key: &str) -> Result<usize> {
    let grants: Vec<String> = sqlx::query_scalar(
        "SELECT g.id FROM oauth_grants g LEFT JOIN identities i ON i.id = g.identity_id
         WHERE g.revoked_at IS NULL AND (g.id = ? OR i.name = ?)",
    )
    .bind(key)
    .bind(key)
    .fetch_all(&state.db)
    .await?;
    for g in &grants {
        revoke_grant(state, g).await?;
    }
    Ok(grants.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redirects() {
        assert!(valid_redirect("https://claude.ai/api/mcp/auth_callback"));
        assert!(valid_redirect("http://localhost:3118/callback"));
        assert!(!valid_redirect("http://evil.example/callback"));
        assert!(!valid_redirect("javascript:alert(1)"));
        let reg = vec![
            "https://claude.ai/api/mcp/auth_callback".to_string(),
            "http://localhost/callback".to_string(),
        ];
        assert!(redirect_allowed(
            &reg,
            "https://claude.ai/api/mcp/auth_callback"
        ));
        assert!(redirect_allowed(&reg, "http://localhost:45678/callback"));
        assert!(!redirect_allowed(&reg, "http://localhost:45678/other"));
        assert!(!redirect_allowed(&reg, "http://127.0.0.1:45678/callback"));
        assert!(!redirect_allowed(
            &reg,
            "https://claude.ai.evil.example/api/mcp/auth_callback"
        ));
    }

    #[test]
    fn pkce() {
        assert!(pkce_ok(
            "texdojo-verifier-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx",
            "bJ2oNxvZSXt_FsnrO2ndl4C92r2USPNPzGuzBuGkhZc"
        ));
        assert!(!pkce_ok(
            "texdojo-verifier-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx",
            "nope"
        ));
    }

    #[test]
    fn names() {
        assert_eq!(
            suggest_name("Claude", "https://claude.ai/api/mcp/auth_callback"),
            "claude-ai"
        );
        assert_eq!(
            suggest_name("Claude Code (texdojo)", "http://localhost:3333/callback"),
            "claude-code-texdojo"
        );
        assert_eq!(suggest_name("", "https://x.example/cb"), "mcp");
    }
}
