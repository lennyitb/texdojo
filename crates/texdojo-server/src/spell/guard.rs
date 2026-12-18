//! Agents can't commit new misspellings.
//!
//! When Claude's change adds a word the American dictionary doesn't know (British
//! spellings included) to a prose line of a `.tex` file, the change is held back and
//! Claude is told which words to fix. Only lines it added count, the same way the
//! unwrap step picks lines, and a word already somewhere in the old file is let be:
//! Claude never has to fix the owner's typos. A word that is meant (a name, a part
//! number) goes through once it is in texdojo.toml under `[spell] words`.
//!
//! Where it applies: MCP edits are refused before they are written; an MCP shell
//! call's changes stay uncommitted until they are fixed; a chat turn's agent is told
//! after each edit and can't end its turn while new ones remain (agent/agentd.mjs).

use std::collections::HashSet;

use git2::Oid;

use super::{tex, Speller, Verdict};
use crate::gitrepo::NewFile;

/// Most misspellings named at once.
const MOST: usize = 20;

/// One new misspelling.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Typo {
    pub path: String,
    /// 1-based.
    pub line: usize,
    pub word: String,
    /// The American spelling, when this one is British.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub british: Option<String>,
    pub suggestions: Vec<String>,
}

/// True for a file the guard reads: `.tex` sources, not snippet boards.
pub fn handles_path(path: &str) -> bool {
    crate::unwrap::handles_path(path)
}

/// Words that are fine anyway: the document's `[spell] words` and the owner's own.
pub fn allowed_words(data_dir: &std::path::Path, toml_text: Option<&str>) -> HashSet<String> {
    super::document_words(toml_text)
        .into_iter()
        .chain(super::personal_words(data_dir, crate::db::OWNER_ID))
        .collect()
}

/// New misspellings in the prose lines `new` adds to `old` (None: a new file).
pub fn new_typos(
    speller: &Speller,
    path: &str,
    old: Option<&str>,
    new: &str,
    allowed: &HashSet<String>,
) -> Vec<Typo> {
    if !handles_path(path) || new.contains('\r') {
        return Vec::new();
    }
    let n = new.split('\n').count();
    let Some(added) = crate::unwrap::added_lines(old, new, n) else {
        return Vec::new();
    };
    let before: HashSet<String> = old
        .map(|o| {
            o.split(|c: char| !(c.is_alphabetic() || c == '\'' || c == '’'))
                .filter(|w| !w.is_empty())
                .map(|w| w.trim_matches(['\'', '’']).to_lowercase())
                .collect()
        })
        .unwrap_or_default();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (line, word) in tex::text_words(new) {
        if !added.get(line).copied().unwrap_or(false)
            || before.contains(&word.to_lowercase())
            || !seen.insert(word.clone())
        {
            continue;
        }
        let (british, suggestions) = match speller.verdict(&word, allowed) {
            None => return Vec::new(), // no checker: nothing to say
            Some(Verdict::Ok) => continue,
            Some(Verdict::Bad(s)) => (None, s),
            Some(Verdict::British(us)) => (Some(us), Vec::new()),
        };
        out.push(Typo {
            path: path.to_string(),
            line: line + 1,
            word,
            british,
            suggestions: suggestions.into_iter().take(3).collect(),
        });
        if out.len() >= MOST {
            break;
        }
    }
    out
}

/// New misspellings in the files of a save, against the commit `tip`.
pub fn files_typos(
    speller: &Speller,
    data_dir: &std::path::Path,
    repo: &git2::Repository,
    tip: Oid,
    files: &[NewFile],
) -> Vec<Typo> {
    let toml_text = files
        .iter()
        .find(|f| f.path == crate::manifest::FILE)
        .and_then(|f| std::str::from_utf8(&f.data).ok());
    let allowed = allowed_words(data_dir, toml_text);
    let mut out = Vec::new();
    for f in files {
        if !handles_path(&f.path) {
            continue;
        }
        let Ok(new) = std::str::from_utf8(&f.data) else {
            continue;
        };
        let old = crate::gitrepo::read_file(repo, tip, &f.path)
            .ok()
            .flatten()
            .and_then(|d| String::from_utf8(d).ok());
        if old.as_deref() == Some(new) {
            continue;
        }
        out.extend(new_typos(speller, &f.path, old.as_deref(), new, &allowed));
        if out.len() >= MOST {
            out.truncate(MOST);
            break;
        }
    }
    out
}

/// The words, for the model: where each is and what it should be.
pub fn describe(typos: &[Typo]) -> String {
    typos
        .iter()
        .map(|t| {
            let fix = match (&t.british, t.suggestions.as_slice()) {
                (Some(us), _) => format!("British spelling; American: {us}"),
                (None, []) => "not in the dictionary".to_string(),
                (None, s) => format!("did you mean {}?", s.join(", ")),
            };
            format!("- \"{}\" ({}:{}): {fix}", t.word, t.path, t.line)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// What Claude is told to do about them.
pub const HOW_TO_FIX: &str = "Documents here use American English. Fix these spellings. If a \
word is meant as written (a name, a part number, a technical term), add it to texdojo.toml \
under [spell] words = [\"...\"] instead.";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_new_words_in_added_prose() {
        let s = Speller::new("aspell");
        if !s.available() {
            eprintln!("aspell is not installed; skipping");
            return;
        }
        let none = HashSet::new();
        let old = "\\begin{document}\nThe teh old typo stays.\n\\end{document}\n";
        let new = "\\begin{document}\nThe teh old typo stays.\nA seperate colour \\ref{fig:sirkit}, teh.\n% a comentt\n\\end{document}\n";
        let t = new_typos(&s, "main.tex", Some(old), new, &none);
        let words: Vec<&str> = t.iter().map(|t| t.word.as_str()).collect();
        assert_eq!(words, ["seperate", "colour"]);
        assert_eq!(t[0].line, 3);
        assert_eq!(t[0].suggestions[0], "separate");
        assert_eq!(t[1].british.as_deref(), Some("color"));
        let allowed: HashSet<String> = ["seperate".to_string()].into();
        assert_eq!(new_typos(&s, "main.tex", Some(old), new, &allowed).len(), 1);
        assert!(new_typos(&s, "notes.md", None, "seperate", &none).is_empty());
        assert!(describe(&t).contains("American: color"));
    }
}
