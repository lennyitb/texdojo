//! Short names suggested by Claude: path names (slugs) for documents created without one,
//! and chat titles. Uses the caller's stored Claude credential, else the owner's; when
//! neither is there, or the call fails or times out, the caller falls back (`slugify`, the
//! prompt's first line).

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

const TITLE_PROMPT: &str = "Give this chat between a person and Claude, about a LaTeX \
document, a title of 2-6 words in sentence case that says what it is about (e.g. Fix figure \
spacing, Log axis for the sweep plot, Tighten the abstract). No quotes, no final period. Reply \
with the title only.";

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
    let mut ask = format!("{PROMPT}\n\nTitle: {title}");
    if let Some(c) = content {
        let snippet: String = c.chars().take(1500).collect();
        ask.push_str(&format!("\n\nStart of the main file:\n{snippet}"));
    }
    clean(&haiku(state, caller_id, &ask, 20, "slug suggestion").await?)
}

/// Asks Claude for a chat's title from its first prompt and the start of the reply. `None`
/// when titles are off, there is no credential, the call fails or the answer is no title.
pub async fn suggest_title(
    state: &SharedState,
    caller_id: &str,
    prompt: &str,
    reply: &str,
) -> Option<String> {
    if !state.cfg.agent.ai_titles {
        return None;
    }
    let p: String = prompt.chars().take(1500).collect();
    let r: String = reply.chars().take(1000).collect();
    let ask = format!("{TITLE_PROMPT}\n\nThe person wrote:\n{p}\n\nClaude replied:\n{r}");
    clean_title(&haiku(state, caller_id, &ask, 30, "chat title").await?)
}

/// One short call to the small model; its text, or `None`.
pub(crate) async fn haiku(
    state: &SharedState,
    caller_id: &str,
    ask: &str,
    max_tokens: u32,
    what: &str,
) -> Option<String> {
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
    let body = serde_json::json!({
        "model": MODEL,
        "max_tokens": max_tokens,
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
            warn!("{what}: {e}");
            return None;
        }
    };
    if !resp.status().is_success() {
        warn!("{what}: Claude API answered {}", resp.status());
        return None;
    }
    let v: serde_json::Value = resp.json().await.ok()?;
    let text = v["content"]
        .as_array()?
        .iter()
        .filter_map(|b| b["text"].as_str())
        .collect::<String>();
    Some(text)
}

/// The title in Claude's answer: one line, no quotes or final period, 1-8 words.
fn clean_title(answer: &str) -> Option<String> {
    let line = answer.lines().map(str::trim).find(|l| !l.is_empty())?;
    let t = line
        .trim_start_matches(|c: char| c == '#' || c.is_whitespace())
        .trim_start_matches("Title:")
        .trim()
        .trim_matches(|c: char| {
            c == '`' || c == '"' || c == '\'' || c == '*' || c == '“' || c == '”'
        })
        .trim_end_matches('.')
        .trim()
        .to_string();
    let words = t.split_whitespace().count();
    ((1..=8).contains(&words) && t.chars().count() <= 60).then_some(t)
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
    use super::{clean, clean_title};

    #[test]
    fn cleans_titles() {
        assert_eq!(
            clean_title("Fix figure spacing\n").as_deref(),
            Some("Fix figure spacing")
        );
        assert_eq!(
            clean_title("\"Log axis for the sweep plot.\"").as_deref(),
            Some("Log axis for the sweep plot")
        );
        assert_eq!(
            clean_title("Title: Tighten the abstract").as_deref(),
            Some("Tighten the abstract")
        );
        assert_eq!(clean_title(""), None);
        assert_eq!(clean_title(&"word ".repeat(12)), None);
    }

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
