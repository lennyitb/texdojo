//! Short path names (slugs) suggested by Claude, for documents created without one.
//! Uses the caller's stored Claude credential, else the owner's; when neither is
//! there, the call fails or times out, the caller falls back to `slugify`.

use std::time::Duration;

use texdojo_api::valid_slug;
use tracing::{debug, warn};

use super::credentials;
use crate::{db, SharedState};

const MODEL: &str = "claude-haiku-5-5";
const TIMEOUT: Duration = Duration::from_secs(8);

const PROMPT: &str = "Suggest a short path name for a LaTeX document. It is used in URLs, \
folder names and as an SSH user name, so it must be 2-24 characters of lowercase a-z, 0-9 \
and hyphens, start with a letter, and be easy to type: prefer one or two short words (e.g. \
lab08, thesis, circuits-hw3, nsf-proposal). Drop filler words, dates spelled out and \
punctuation; keep meaningful numbers. Reply with the name only.";

/// Asks Claude for a slug for `title` (and, if given, the start of the document's
/// main file). `None` when there is no credential, the call fails, or the answer
/// isn't a valid slug.
pub async fn suggest_slug(
    state: &SharedState,
    caller_id: &str,
    title: &str,
    content: Option<&str>,
) -> Option<String> {
    if !state.cfg.agent.ai_slugs {
        return None;
    }
    let key = state.cfg.agent.secret_key.as_ref()?;
    let mut cred = None;
    for id in [caller_id, db::OWNER_ID] {
        match credentials::load(&state.db, key, id).await {
            Ok(Some(c)) => {
                cred = Some(c);
                break;
            }
            Ok(None) => {}
            Err(e) => debug!("credential for {id}: {e:#}"),
        }
    }
    let cred = cred?;
    let mut ask = format!("{PROMPT}\n\nTitle: {title}");
    if let Some(c) = content {
        let snippet: String = c.chars().take(1500).collect();
        ask.push_str(&format!("\n\nStart of the main file:\n{snippet}"));
    }
    let body = serde_json::json!({
        "model": MODEL,
        "max_tokens": 20,
        "system": super::gateway::CLAUDE_CODE_SYSTEM,
        "messages": [{"role": "user", "content": ask}],
    });
    let req = super::gateway::authorize(
        state
            .agent_http
            .post(format!("{}/v1/messages", state.cfg.agent.upstream))
            .header("anthropic-version", "2023-06-01")
            .timeout(TIMEOUT)
            .json(&body),
        &cred,
        None,
    );
    let resp = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            warn!("slug suggestion: {e}");
            return None;
        }
    };
    if !resp.status().is_success() {
        warn!("slug suggestion: Claude API answered {}", resp.status());
        return None;
    }
    let v: serde_json::Value = resp.json().await.ok()?;
    let text = v["content"]
        .as_array()?
        .iter()
        .filter_map(|b| b["text"].as_str())
        .collect::<String>();
    clean(&text)
}

/// The slug in Claude's answer, if it is one.
fn clean(answer: &str) -> Option<String> {
    let s = answer
        .trim()
        .trim_matches(|c: char| c == '`' || c == '"' || c == '\'' || c == '.')
        .trim()
        .to_string();
    (valid_slug(&s) && s.len() <= 24 && s.starts_with(|c: char| c.is_ascii_lowercase()))
        .then_some(s)
}

#[cfg(test)]
mod tests {
    use super::clean;

    #[test]
    fn cleans_answers() {
        assert_eq!(clean("lab08\n").as_deref(), Some("lab08"));
        assert_eq!(clean("`circuits-hw3`").as_deref(), Some("circuits-hw3"));
        assert_eq!(clean("Lab 08"), None);
        assert_eq!(clean("8-ball"), None);
        assert_eq!(clean("here is one: lab08"), None);
        assert_eq!(clean(&"a".repeat(30)), None);
    }
}
