//! Identities: the owner and named agents, each with a token and SSH keys,
//! and the document scope each agent may open.

use axum::extract::{Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use texdojo_api::IdentityKind;

use crate::api::AppError;
use crate::db::{self, DocRow, IdentityRow};
use crate::gitrepo::Author;
use crate::SharedState;

/// Who is making a request.
#[derive(Debug, Clone)]
pub struct Caller {
    pub id: String,
    pub name: String,
    pub kind: IdentityKind,
    pub documents: Vec<String>,
}

impl Caller {
    pub fn from_row(r: &IdentityRow) -> Caller {
        Caller {
            id: r.id.clone(),
            name: r.name.clone(),
            kind: r.kind(),
            documents: r.documents(),
        }
    }

    pub fn is_owner(&self) -> bool {
        self.kind == IdentityKind::Owner
    }

    /// Whether this identity may open `doc`.
    pub fn may_open(&self, doc: &DocRow) -> bool {
        self.is_owner()
            || self
                .documents
                .iter()
                .any(|d| d == "*" || d == &doc.id || d == &doc.slug)
    }

    /// Commit author for this identity's changes.
    pub fn author(&self, state: &SharedState, session: Option<&str>) -> Author {
        match self.kind {
            IdentityKind::Owner => Author {
                name: state.cfg.owner_name.clone(),
                email: state.cfg.owner_email.clone(),
                trailers: vec![],
            },
            IdentityKind::Agent => {
                let mut trailers = vec![("Agent".to_string(), self.name.clone())];
                if let Some(s) = session {
                    trailers.push(("Session".to_string(), s.to_string()));
                }
                Author {
                    name: self.name.clone(),
                    email: format!("{}@agent.texdojo", self.name),
                    trailers,
                }
            }
        }
    }

    pub fn require_owner(&self) -> Result<(), AppError> {
        if self.is_owner() {
            Ok(())
        } else {
            Err(AppError::new(
                StatusCode::FORBIDDEN,
                "only the owner can do this",
            ))
        }
    }
}

pub fn hash_token(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

/// A new random agent token.
pub fn new_token() -> String {
    format!(
        "tdj_{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

/// Agent names double as commit authors and SSH-facing labels.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 40
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
}

pub async fn owner(state: &SharedState) -> Caller {
    Caller {
        id: db::OWNER_ID.into(),
        name: state.cfg.owner_name.clone(),
        kind: IdentityKind::Owner,
        documents: vec!["*".into()],
    }
}

/// Resolves the bearer token to an identity and stores it as a request extension.
pub async fn middleware(
    State(state): State<SharedState>,
    mut req: Request,
    next: Next,
) -> Response {
    let caller = match &state.cfg.token {
        None => Some(owner(&state).await),
        Some(owner_token) => {
            let given = req
                .headers()
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("Bearer "))
                .unwrap_or("")
                .trim()
                .to_string();
            if given.is_empty() {
                None
            } else if bool::from(given.as_bytes().ct_eq(owner_token.as_bytes())) {
                Some(owner(&state).await)
            } else {
                match db::identity_by_token_hash(&state.db, &hash_token(&given)).await {
                    Ok(Some(row)) => Some(Caller::from_row(&row)),
                    _ => None,
                }
            }
        }
    };
    match caller {
        Some(c) => {
            req.extensions_mut().insert(c);
            next.run(req).await
        }
        None => {
            AppError::new(StatusCode::UNAUTHORIZED, "missing or wrong bearer token").into_response()
        }
    }
}

/// Parses an OpenSSH public key line: `(fingerprint, algorithm, comment, normalized line)`.
pub fn parse_public_key(line: &str) -> anyhow::Result<(String, String, String, String)> {
    use russh::keys::{HashAlg, PublicKey};
    let key = PublicKey::from_openssh(line.trim())
        .map_err(|e| anyhow::anyhow!("not an OpenSSH public key: {e}"))?;
    let fp = key.fingerprint(HashAlg::Sha256).to_string();
    let alg = key.algorithm().to_string();
    let comment = key.comment().to_string();
    let normalized = key
        .to_openssh()
        .map_err(|e| anyhow::anyhow!("encoding key: {e}"))?;
    Ok((fp, alg, comment, normalized))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_keys() {
        assert!(valid_name("claude-1"));
        assert!(!valid_name("a b"));
        assert!(!valid_name(""));
        let line = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl me@laptop";
        let (fp, alg, comment, _) = parse_public_key(line).unwrap();
        assert!(fp.starts_with("SHA256:"));
        assert_eq!(alg, "ssh-ed25519");
        assert_eq!(comment, "me@laptop");
        assert!(parse_public_key("nope").is_err());
        assert!(new_token().starts_with("tdj_"));
    }
}
