//! HTTP routes for spell checking in the editor.

use std::collections::HashSet;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Extension, Json, Router};
use serde::{Deserialize, Serialize};

use super::{valid_word, Verdict};
use crate::api::{ApiResult, AppError};
use crate::auth::Caller;
use crate::db::DocRow;
use crate::docs::{self, with_repo};
use crate::gitrepo::{self, NewFile};
use crate::SharedState;

/// Most words one check takes.
const MAX_WORDS: usize = 5000;

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/documents/{id}/spell/check", post(check))
        .route("/documents/{id}/spell/suggest", post(suggest))
        .route("/documents/{id}/spell/ask", post(ask))
        .route("/documents/{id}/spell/words", post(words))
}

#[derive(Deserialize)]
struct CheckRequest {
    words: Vec<String>,
}

#[derive(Serialize)]
struct Unknown {
    word: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    british: Option<String>,
}

#[derive(Serialize)]
struct CheckResult {
    /// False when the server has no checker: nothing is unknown then.
    available: bool,
    unknown: Vec<Unknown>,
}

#[derive(Deserialize)]
struct WordRequest {
    word: String,
    #[serde(default)]
    sentence: String,
}

#[derive(Serialize)]
struct SuggestResult {
    suggestions: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    british: Option<String>,
}

#[derive(Serialize)]
struct AskResult {
    /// Claude's guess at the word meant, or None when it had none (or no credential).
    word: Option<String>,
}

#[derive(Deserialize)]
struct WordsRequest {
    word: String,
    /// "document" (texdojo.toml's `[spell] words`) or "personal".
    scope: String,
    #[serde(default)]
    remove: bool,
}

#[derive(Serialize)]
struct WordsResult {
    scope: String,
    words: Vec<String>,
    /// The new main-line commit, for a document word.
    #[serde(skip_serializing_if = "Option::is_none")]
    commit: Option<String>,
}

fn bad(msg: impl Into<String>) -> AppError {
    AppError::new(StatusCode::BAD_REQUEST, msg)
}

/// The document's words on its main line and the caller's own.
async fn allowed(state: &SharedState, c: &Caller, d: &DocRow) -> ApiResult<HashSet<String>> {
    let toml = with_repo(state, &d.id, |repo| {
        Ok(match gitrepo::head(repo)? {
            Some(h) => gitrepo::read_file(repo, h, crate::manifest::FILE)?,
            None => None,
        })
    })
    .await?;
    let toml = toml.and_then(|t| String::from_utf8(t).ok());
    Ok(super::document_words(toml.as_deref())
        .into_iter()
        .chain(super::personal_words(&state.cfg.data_dir, &c.id))
        .collect())
}

async fn check(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    Json(req): Json<CheckRequest>,
) -> ApiResult<Json<CheckResult>> {
    let d = docs::load(&state, &c, &id).await?;
    if req.words.len() > MAX_WORDS {
        return Err(bad(format!("at most {MAX_WORDS} words a check")));
    }
    let allowed = allowed(&state, &c, &d).await?;
    let st = state.clone();
    let r = tokio::task::spawn_blocking(move || {
        let mut unknown = Vec::new();
        let mut seen = HashSet::new();
        for w in req.words {
            if w.chars().count() > 60 || !seen.insert(w.clone()) {
                continue;
            }
            match st.spell.verdict(&w, &allowed) {
                None => {
                    return CheckResult {
                        available: false,
                        unknown: Vec::new(),
                    }
                }
                Some(Verdict::Ok) => {}
                Some(Verdict::Bad(_)) => unknown.push(Unknown {
                    word: w,
                    british: None,
                }),
                Some(Verdict::British(us)) => unknown.push(Unknown {
                    word: w,
                    british: Some(us),
                }),
            }
        }
        CheckResult {
            available: true,
            unknown,
        }
    })
    .await
    .map_err(anyhow::Error::from)?;
    Ok(Json(r))
}

async fn suggest(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    Json(req): Json<WordRequest>,
) -> ApiResult<Json<SuggestResult>> {
    docs::load(&state, &c, &id).await?;
    if req.word.chars().count() > 60 {
        return Err(bad("word too long"));
    }
    let st = state.clone();
    let r = tokio::task::spawn_blocking(move || {
        let british = match st.spell.verdict(&req.word, &HashSet::new()) {
            Some(Verdict::British(us)) => Some(us),
            _ => None,
        };
        SuggestResult {
            suggestions: st.spell.suggestions(&req.word).unwrap_or_default(),
            british,
        }
    })
    .await
    .map_err(anyhow::Error::from)?;
    Ok(Json(r))
}

const ASK_PROMPT: &str = "A writer misspelled a word in a LaTeX document, most likely because \
they weren't sure how it is spelled. From the sentence, work out the word they meant. Reply \
with that word only, spelled correctly in American English, with the same capitalization as \
they wrote it. If you can't tell, reply with a single question mark.";

async fn ask(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    Json(req): Json<WordRequest>,
) -> ApiResult<Json<AskResult>> {
    docs::load(&state, &c, &id).await?;
    if req.word.chars().count() > 60 {
        return Err(bad("word too long"));
    }
    let st = state.clone();
    let word = req.word.clone();
    let guesses = tokio::task::spawn_blocking(move || st.spell.suggestions(&word))
        .await
        .map_err(anyhow::Error::from)?
        .unwrap_or_default();
    let sentence: String = req.sentence.chars().take(600).collect();
    let mut prompt = format!(
        "{ASK_PROMPT}\n\nSentence: {sentence}\nMisspelled word: {}",
        req.word
    );
    if !guesses.is_empty() {
        prompt.push_str(&format!(
            "\nA dictionary's guesses (often wrong): {}",
            guesses
                .iter()
                .take(8)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let answer = crate::agent::naming::haiku(&state, &c.id, &prompt, 20, "spelling").await;
    Ok(Json(AskResult {
        word: answer.and_then(|a| clean_answer(&a)),
    }))
}

/// The word in Claude's answer: one line, quotes and a final period dropped.
fn clean_answer(a: &str) -> Option<String> {
    let line = a.lines().map(str::trim).find(|l| !l.is_empty())?;
    let w = line
        .trim_matches(|c: char| {
            c == '"' || c == '\'' || c == '`' || c == '*' || c == '“' || c == '”'
        })
        .trim_end_matches('.')
        .trim();
    let ok = !w.is_empty()
        && w.chars().count() <= 40
        && w.split_whitespace().count() <= 3
        && w.split_whitespace().all(valid_word);
    ok.then(|| w.to_string())
}

async fn words(
    State(state): State<SharedState>,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    Json(req): Json<WordsRequest>,
) -> ApiResult<Json<WordsResult>> {
    let d = docs::load(&state, &c, &id).await?;
    let word = req.word.trim().to_string();
    if !valid_word(&word) {
        return Err(bad(format!("{word:?} is not a word")));
    }
    match req.scope.as_str() {
        "personal" => {
            let dir = state.cfg.data_dir.clone();
            let (who, w, remove) = (c.id.clone(), word.clone(), req.remove);
            let words = tokio::task::spawn_blocking(move || {
                super::set_personal_word(&dir, &who, &w, remove)
            })
            .await
            .map_err(anyhow::Error::from)??;
            Ok(Json(WordsResult {
                scope: req.scope,
                words,
                commit: None,
            }))
        }
        "document" => {
            if d.archived {
                return Err(AppError::new(
                    StatusCode::CONFLICT,
                    "the document is archived",
                ));
            }
            let (w, remove) = (word.clone(), req.remove);
            let msg = if remove {
                format!("Spelling: take \"{word}\" off the word list")
            } else {
                format!("Spelling: add \"{word}\" to the word list")
            };
            let commit = crate::classes::commit_on_main(
                &state,
                &d.id,
                c.author(&state, None),
                &c.name,
                move |repo, head| {
                    let text = match head {
                        Some(h) => gitrepo::read_file(repo, h, crate::manifest::FILE)?,
                        None => None,
                    }
                    .map(|t| String::from_utf8_lossy(&t).into_owned())
                    .unwrap_or_default();
                    let new = super::set_document_word(&text, &w, remove)?;
                    if new == text {
                        return Ok(None);
                    }
                    crate::manifest::Manifest::parse(&new)?;
                    Ok(Some((
                        vec![NewFile {
                            path: crate::manifest::FILE.into(),
                            data: new.into_bytes(),
                            executable: false,
                        }],
                        vec![],
                        msg,
                    )))
                },
            )
            .await
            .map_err(|e| bad(format!("{e:#}")))?;
            let toml = with_repo(&state, &d.id, |repo| {
                Ok(match gitrepo::head(repo)? {
                    Some(h) => gitrepo::read_file(repo, h, crate::manifest::FILE)?,
                    None => None,
                })
            })
            .await?
            .and_then(|t| String::from_utf8(t).ok());
            Ok(Json(WordsResult {
                scope: req.scope,
                words: super::document_words(toml.as_deref()),
                commit: commit.map(|c| c.to_string()),
            }))
        }
        _ => Err(bad("scope is \"document\" or \"personal\"")),
    }
}

#[cfg(test)]
mod tests {
    use super::clean_answer;

    #[test]
    fn answers() {
        assert_eq!(clean_answer("circuit\n").as_deref(), Some("circuit"));
        assert_eq!(clean_answer("\"Knowledge.\"").as_deref(), Some("Knowledge"));
        assert_eq!(clean_answer("?"), None);
        assert_eq!(clean_answer("The word is probably circuit, as in"), None);
    }
}
