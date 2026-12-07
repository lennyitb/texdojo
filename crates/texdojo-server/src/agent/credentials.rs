//! Claude credentials, one per identity, encrypted at rest with
//! TEXDOJO_SECRET_KEY. The secret leaves this module only on its way to the
//! Claude API, inside the gateway; agent containers never see it.

use anyhow::{bail, Context, Result};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use sqlx::SqlitePool;
use texdojo_api::{AgentCredential, CredentialCheck, CredentialKind};

use crate::db;

/// A decrypted credential.
pub struct Credential {
    pub kind: CredentialKind,
    pub secret: String,
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Credential({:?}, {})", self.kind, hint(&self.secret))
    }
}

/// `sk-ant-oat01-…Xy9z`: enough to tell credentials apart, not to use one.
pub fn hint(secret: &str) -> String {
    let chars: Vec<char> = secret.chars().collect();
    if chars.len() < 24 {
        return "…".into();
    }
    let head: String = chars[..13].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}…{tail}")
}

fn nonce() -> [u8; 24] {
    let mut n = [0u8; 24];
    n[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    n[16..].copy_from_slice(&uuid::Uuid::new_v4().as_bytes()[..8]);
    n
}

fn aad(identity: &str, kind: CredentialKind) -> Vec<u8> {
    format!("texdojo-credential:{identity}:{}", kind.as_str()).into_bytes()
}

/// `nonce || ciphertext`, bound to the identity and kind.
pub fn seal(key: &[u8; 32], identity: &str, kind: CredentialKind, secret: &str) -> Result<Vec<u8>> {
    let cipher = XChaCha20Poly1305::new(key.into());
    let n = nonce();
    let ct = cipher
        .encrypt(
            XNonce::from_slice(&n),
            Payload {
                msg: secret.as_bytes(),
                aad: &aad(identity, kind),
            },
        )
        .map_err(|_| anyhow::anyhow!("encrypting the credential failed"))?;
    let mut out = n.to_vec();
    out.extend_from_slice(&ct);
    Ok(out)
}

pub fn open(key: &[u8; 32], identity: &str, kind: CredentialKind, sealed: &[u8]) -> Result<String> {
    if sealed.len() < 24 + 16 {
        bail!("stored credential is truncated");
    }
    let cipher = XChaCha20Poly1305::new(key.into());
    let pt = cipher
        .decrypt(
            XNonce::from_slice(&sealed[..24]),
            Payload {
                msg: &sealed[24..],
                aad: &aad(identity, kind),
            },
        )
        .map_err(|_| {
            anyhow::anyhow!(
                "the stored credential can't be decrypted; TEXDOJO_SECRET_KEY changed? Run `texdojo agent login` again"
            )
        })?;
    String::from_utf8(pt).context("stored credential is not text")
}

#[derive(sqlx::FromRow)]
struct Row {
    kind: String,
    secret: Vec<u8>,
    hint: String,
    created_at: String,
    last_used_at: Option<String>,
}

pub async fn status(pool: &SqlitePool, identity: &str) -> Result<AgentCredential> {
    let row: Option<Row> = sqlx::query_as(
        "SELECT kind, secret, hint, created_at, last_used_at FROM agent_credentials WHERE identity_id = ?",
    )
    .bind(identity)
    .fetch_optional(pool)
    .await?;
    Ok(match row {
        Some(r) => AgentCredential {
            configured: true,
            kind: CredentialKind::parse(&r.kind),
            hint: Some(r.hint),
            created_at: Some(r.created_at),
            last_used_at: r.last_used_at,
        },
        None => AgentCredential {
            configured: false,
            kind: None,
            hint: None,
            created_at: None,
            last_used_at: None,
        },
    })
}

pub async fn store(
    pool: &SqlitePool,
    key: &[u8; 32],
    identity: &str,
    kind: CredentialKind,
    secret: &str,
) -> Result<()> {
    let sealed = seal(key, identity, kind, secret)?;
    sqlx::query(
        "INSERT INTO agent_credentials (identity_id, kind, secret, hint, created_at, last_used_at)
         VALUES (?, ?, ?, ?, ?, NULL)
         ON CONFLICT (identity_id) DO UPDATE SET kind = excluded.kind, secret = excluded.secret,
           hint = excluded.hint, created_at = excluded.created_at, last_used_at = NULL",
    )
    .bind(identity)
    .bind(kind.as_str())
    .bind(sealed)
    .bind(hint(secret))
    .bind(db::now())
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn remove(pool: &SqlitePool, identity: &str) -> Result<bool> {
    let r = sqlx::query("DELETE FROM agent_credentials WHERE identity_id = ?")
        .bind(identity)
        .execute(pool)
        .await?;
    Ok(r.rows_affected() > 0)
}

/// The identity's decrypted credential, if it has one.
pub async fn load(pool: &SqlitePool, key: &[u8; 32], identity: &str) -> Result<Option<Credential>> {
    let row: Option<Row> = sqlx::query_as(
        "SELECT kind, secret, hint, created_at, last_used_at FROM agent_credentials WHERE identity_id = ?",
    )
    .bind(identity)
    .fetch_optional(pool)
    .await?;
    let Some(r) = row else { return Ok(None) };
    let kind = CredentialKind::parse(&r.kind).context("unknown credential kind")?;
    Ok(Some(Credential {
        kind,
        secret: open(key, identity, kind, &r.secret)?,
    }))
}

pub async fn touch(pool: &SqlitePool, identity: &str) -> Result<()> {
    sqlx::query("UPDATE agent_credentials SET last_used_at = ? WHERE identity_id = ?")
        .bind(db::now())
        .bind(identity)
        .execute(pool)
        .await?;
    Ok(())
}

/// Sends a tiny request with the credential. Subscription tokens are only
/// accepted with Claude Code's system prompt, so the check sends it too.
pub async fn check(http: &reqwest::Client, upstream: &str, cred: &Credential) -> CredentialCheck {
    let body = serde_json::json!({
        "model": "claude-haiku-5-5",
        "max_tokens": 8,
        "system": super::gateway::CLAUDE_CODE_SYSTEM,
        "messages": [{"role": "user", "content": "Reply with the word ok."}],
    });
    let req = super::gateway::authorize(
        http.post(format!("{upstream}/v1/messages"))
            .header("anthropic-version", "2023-06-01")
            .json(&body),
        cred,
        None,
    );
    match req.send().await {
        Ok(resp) => {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            let message = if status.is_success() {
                "the Claude API accepted the credential".to_string()
            } else {
                serde_json::from_str::<serde_json::Value>(&text)
                    .ok()
                    .and_then(|v| v["error"]["message"].as_str().map(String::from))
                    .unwrap_or_else(|| text.chars().take(200).collect())
            };
            CredentialCheck {
                ok: status.is_success(),
                kind: cred.kind,
                status: Some(status.as_u16()),
                message,
            }
        }
        Err(e) => CredentialCheck {
            ok: false,
            kind: cred.kind,
            status: None,
            message: format!("could not reach the Claude API: {e}"),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seal_and_open() {
        let key = [7u8; 32];
        let s = "sk-ant-oat01-abcdefghijklmnopqrstuvwxyz";
        let sealed = seal(&key, "owner", CredentialKind::Oauth, s).unwrap();
        assert!(!sealed.windows(10).any(|w| w == &s.as_bytes()[..10]));
        assert_eq!(
            open(&key, "owner", CredentialKind::Oauth, &sealed).unwrap(),
            s
        );
        // Bound to identity, kind and key.
        assert!(open(&key, "someone", CredentialKind::Oauth, &sealed).is_err());
        assert!(open(&key, "owner", CredentialKind::ApiKey, &sealed).is_err());
        assert!(open(&[8u8; 32], "owner", CredentialKind::Oauth, &sealed).is_err());
        // Fresh nonce each time.
        assert_ne!(
            sealed,
            seal(&key, "owner", CredentialKind::Oauth, s).unwrap()
        );
    }

    #[test]
    fn hints() {
        assert_eq!(
            hint("sk-ant-oat01-abcdefghijklmnopqrstuvwxyz"),
            "sk-ant-oat01-…wxyz"
        );
        assert_eq!(hint("short"), "…");
    }
}
