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
