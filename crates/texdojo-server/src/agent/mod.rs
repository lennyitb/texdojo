//! The Claude agent harness: stored credentials, the model gateway that agent
//! containers talk to, and per-run grants that tie each gateway call to a run,
//! the person who asked for it, and that run's limits.

pub mod credentials;
pub mod gateway;
pub mod naming;
pub mod pricing;
pub mod routes;
pub mod runs;
pub mod toolchain;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use texdojo_api::CredentialKind;

use crate::auth::hash_token;

/// Where session containers mount the agent toolchain.
pub const TOOLCHAIN_DIR: &str = "/opt/texdojo-agent";
/// The agent's home folder: Claude Code's settings and conversation files, kept
/// per session so a later run (or a restarted container) can resume.
pub const AGENT_HOME: &str = "/home/texdojo";

/// What a run may spend, checked by the gateway before every call.
#[derive(Debug, Clone, Copy)]
pub struct Budget {
    /// Uncached input + cache writes + output tokens.
    pub max_tokens: u64,
    /// Estimated dollars; only enforced when the credential is an API key.
    pub max_usd: f64,
}

/// What a run has used so far.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Spent {
    pub calls: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub web_searches: u64,
    pub cost_usd: f64,
}

impl Spent {
    /// The tokens that count against a run's token limit. Cache reads are left
    /// out: an agent rereads its whole context every turn, cheaply.
    pub fn counted_tokens(&self) -> u64 {
        self.input_tokens + self.cache_write_tokens + self.output_tokens
    }

    pub fn add(&mut self, u: &pricing::Usage, cost: f64) {
        self.calls += 1;
        self.input_tokens += u.input_tokens;
        self.output_tokens += u.output_tokens;
        self.cache_read_tokens += u.cache_read_tokens;
        self.cache_write_tokens += u.cache_write_5m + u.cache_write_1h;
        self.web_searches += u.web_searches;
        self.cost_usd += cost;
    }
}

/// Which limit stopped a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitHit {
    Tokens,
    Dollars,
}

impl LimitHit {
    pub fn as_str(self) -> &'static str {
        match self {
            LimitHit::Tokens => "tokens",
            LimitHit::Dollars => "dollars",
        }
    }
}

/// One run's right to use the gateway. The container only ever sees the
/// placeholder token; the gateway maps it back to this.
#[derive(Debug)]
pub struct Grant {
    pub run_id: String,
    pub document_id: String,
    /// The identity whose credential pays for the run.
    pub requester_id: String,
    pub budget: Budget,
    pub spent: Mutex<Spent>,
}

impl Grant {
    /// The limit this run has reached, if any.
    pub fn limit_hit(&self, kind: CredentialKind) -> Option<LimitHit> {
        let s = *self.spent.lock().unwrap();
        if s.counted_tokens() >= self.budget.max_tokens {
            Some(LimitHit::Tokens)
        } else if kind == CredentialKind::ApiKey && s.cost_usd >= self.budget.max_usd {
            Some(LimitHit::Dollars)
        } else {
            None
        }
    }
}

/// Live grants by the hash of their placeholder token.
#[derive(Default)]
pub struct Grants {
    by_hash: Mutex<HashMap<String, Arc<Grant>>>,
}

impl Grants {
    /// Issues a placeholder token for a run. Usage already spent (say, before a
    /// restart) carries over so limits hold across agentd restarts.
    pub fn issue(&self, grant: Grant) -> (String, Arc<Grant>) {
        let token = format!(
            "tdr_{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        let grant = Arc::new(grant);
        self.by_hash
            .lock()
            .unwrap()
            .insert(hash_token(&token), grant.clone());
        (token, grant)
    }

    pub fn lookup(&self, token: &str) -> Option<Arc<Grant>> {
        if !token.starts_with("tdr_") {
            return None;
        }
        self.by_hash
            .lock()
            .unwrap()
            .get(&hash_token(token))
            .cloned()
    }

    /// Ends every token of a run; later calls with them are refused.
    pub fn revoke_run(&self, run_id: &str) {
        self.by_hash
            .lock()
            .unwrap()
            .retain(|_, g| g.run_id != run_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grant(max_tokens: u64, max_usd: f64) -> Grant {
        Grant {
            run_id: "r1".into(),
            document_id: "d".into(),
            requester_id: "owner".into(),
            budget: Budget {
                max_tokens,
                max_usd,
            },
            spent: Mutex::new(Spent::default()),
        }
    }

    #[test]
    fn grants_issue_lookup_revoke() {
        let g = Grants::default();
        let (tok, _) = g.issue(grant(10, 1.0));
        assert!(tok.starts_with("tdr_"));
        assert_eq!(g.lookup(&tok).unwrap().run_id, "r1");
        assert!(g.lookup("tdr_nope").is_none());
        assert!(g.lookup("sk-ant-api03-x").is_none());
        g.revoke_run("r1");
        assert!(g.lookup(&tok).is_none());
    }

    #[test]
    fn limits() {
        let g = grant(1000, 1.0);
        assert_eq!(g.limit_hit(CredentialKind::ApiKey), None);
        let u = pricing::Usage {
            input_tokens: 10,
            output_tokens: 10,
            cache_read_tokens: 100_000,
            ..Default::default()
        };
        g.spent.lock().unwrap().add(&u, 2.0);
        // Cache reads don't count toward tokens; dollars only bind API keys.
        assert_eq!(g.limit_hit(CredentialKind::Oauth), None);
        assert_eq!(g.limit_hit(CredentialKind::ApiKey), Some(LimitHit::Dollars));
        let u = pricing::Usage {
            output_tokens: 990,
            ..Default::default()
        };
        g.spent.lock().unwrap().add(&u, 0.0);
        assert_eq!(g.limit_hit(CredentialKind::Oauth), Some(LimitHit::Tokens));
    }
}
