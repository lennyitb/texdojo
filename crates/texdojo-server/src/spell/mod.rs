//! Spell checking: American English, by one long-lived Aspell process.
//!
//! The editor sends the words a reader sees (it knows LaTeX) and gets back the
//! unknown ones; suggestions come from Aspell's "bad-spellers" mode, which is the
//! best of the free checkers at finding the word you meant when you don't know how
//! it is spelled, taken turn about with its "ultra" mode, which is better at typos
//! (teh: the) and some sounds (nolij: knowledge). British spellings are errors too, labelled with the American form.
//! Words a document means (names, part numbers) live in its texdojo.toml under
//! `[spell] words`; words someone means everywhere live in their own list in the
//! data folder. Agents can't commit new misspellings ([`guard`]).
//!
//! Without the `aspell` program the server still runs: checks find nothing.

pub mod british;
pub mod guard;
pub mod routes;
pub mod tex;

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use tracing::{info, warn};

/// What the dictionary says about a word.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Ok,
    /// Unknown, with Aspell's suggestions, best first.
    Bad(Vec<String>),
    /// A British spelling; the American one.
    British(String),
}

/// Most suggestions kept per word.
const MAX_SUGGESTIONS: usize = 12;
/// Words cached before the cache starts over.
const CACHE_MAX: usize = 50_000;
/// After a failed start, how long before trying again.
const RETRY_AFTER: Duration = Duration::from_secs(60);

struct Aspell {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl Aspell {
    fn start(program: &str, (lang, mode): (&str, &str)) -> Result<Aspell> {
        let mut child = Command::new(program)
            .args([
                "-a",
                &format!("--lang={lang}"),
                "--encoding=utf-8",
                &format!("--sug-mode={mode}"),
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("starting {program}"))?;
        let input = child.stdin.take().context("aspell stdin")?;
        let mut output = BufReader::new(child.stdout.take().context("aspell stdout")?);
        let mut banner = String::new();
        output.read_line(&mut banner)?;
        if !banner.starts_with("@(#)") {
            bail!("aspell said {banner:?} instead of its banner");
        }
        Ok(Aspell {
            child,
            input,
            output,
        })
    }

    /// One word through the ispell pipe protocol.
    fn check(&mut self, word: &str) -> Result<Verdict> {
        // `^` keeps a word from being read as a pipe command
        writeln!(self.input, "^{word}")?;
        self.input.flush()?;
        let mut verdict = Verdict::Ok;
        loop {
            let mut line = String::new();
            if self.output.read_line(&mut line)? == 0 {
                bail!("aspell stopped");
            }
            let line = line.trim_end();
            if line.is_empty() {
                return Ok(verdict);
            }
            if let Some(rest) = line.strip_prefix("& ") {
                let list = rest.split_once(": ").map(|(_, l)| l).unwrap_or("");
                // "co lour" and "co-lour" only split the word: no help
                let joined = |s: &str| s.replace([' ', '-'], "").to_lowercase();
                let me = joined(word);
                verdict = Verdict::Bad(
                    list.split(", ")
                        .filter(|s| !s.is_empty() && joined(s) != me)
                        .map(str::to_string)
                        .take(MAX_SUGGESTIONS)
                        .collect(),
                );
            } else if line.starts_with("# ") {
                verdict = Verdict::Bad(Vec::new());
            }
        }
    }
}

impl Drop for Aspell {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The dictionaries: American, which decides, British, which tells a British
/// spelling from a misspelling, and American again with suggestions for typos.
const LANGS: [(&str, &str); 3] = [
    ("en_US", "bad-spellers"),
    ("en_GB", "bad-spellers"),
    ("en_US", "ultra"),
];
const US: usize = 0;
const GB: usize = 1;
const TYPO: usize = 2;

type Slot = (Option<Aspell>, Option<Instant>);

/// The server's checker. Calls block: run them off the async threads.
pub struct Speller {
    program: String,
    process: [Mutex<Slot>; 3],
    cache: [Mutex<HashMap<String, Verdict>>; 3],
    /// Sessions whose last MCP save was held back for misspellings: their /work has
    /// changes not on the branch, so it isn't brought up to main until they're fixed.
    pub held: Mutex<HashSet<String>>,
}

impl Default for Speller {
    fn default() -> Self {
        Speller::new(std::env::var("TEXDOJO_ASPELL").unwrap_or_else(|_| "aspell".into()))
    }
}

impl Speller {
    pub fn new(program: impl Into<String>) -> Speller {
        Speller {
            program: program.into(),
            process: std::array::from_fn(|_| Mutex::new((None, None))),
            cache: std::array::from_fn(|_| Mutex::new(HashMap::new())),
            held: Mutex::new(HashSet::new()),
        }
    }

    /// The American dictionary's own answer for one word.
    fn raw(&self, word: &str) -> Option<Verdict> {
        self.raw_in(US, word)
    }

    /// A dictionary's own answer for one word (no word lists, no British check).
    fn raw_in(&self, lang: usize, word: &str) -> Option<Verdict> {
        if let Some(v) = self.cache[lang].lock().unwrap().get(word) {
            return Some(v.clone());
        }
        let mut p = self.process[lang].lock().unwrap();
        if p.0.is_none() {
            if p.1.is_some_and(|t| t.elapsed() < RETRY_AFTER) {
                return None;
            }
            match Aspell::start(&self.program, LANGS[lang]) {
                Ok(a) => {
                    info!("spell checking with {} ({})", self.program, LANGS[lang].0);
                    *p = (Some(a), None);
                }
                Err(e) => {
                    warn!("spell checking ({}) is off: {e:#}", LANGS[lang].0);
                    *p = (None, Some(Instant::now()));
                    return None;
                }
            }
        }
        let v = match p.0.as_mut().map(|a| a.check(word)) {
            Some(Ok(v)) => v,
            Some(Err(e)) => {
                warn!("aspell: {e:#}; restarting it");
                *p = (None, None);
                return None;
            }
            None => return None,
        };
        drop(p);
        let mut c = self.cache[lang].lock().unwrap();
        if c.len() >= CACHE_MAX {
            c.clear();
        }
        c.insert(word.to_string(), v.clone());
        Some(v)
    }

    /// True when Aspell runs (starting it if needed).
    pub fn available(&self) -> bool {
        self.raw("the").is_some()
    }

    /// The verdict on a word, with British spellings told apart. A word in `allowed`
    /// (as written, or in lower case) is always fine. `None` when there is no checker.
    pub fn verdict(&self, word: &str, allowed: &HashSet<String>) -> Option<Verdict> {
        if allowed.contains(word) || allowed.contains(&word.to_lowercase()) {
            return Some(Verdict::Ok);
        }
        // curly apostrophes as straight ones, which the dictionary knows
        let plain = word.replace('’', "'");
        let v = self.raw(&plain)?;
        let Verdict::Bad(suggestions) = v else {
            return Some(Verdict::Ok);
        };
        // British only when the British dictionary knows it: "sence" is no British "sense"
        if self.raw_in(GB, &plain) != Some(Verdict::Ok) {
            return Some(Verdict::Bad(suggestions));
        }
        let mut american = british::american_candidates(&plain);
        // the dictionary's own first guess often is the American form (theatre: theater)
        american.extend(suggestions.first().cloned());
        for us in american {
            if self.raw(&us) == Some(Verdict::Ok) {
                return Some(Verdict::British(us));
            }
        }
        // British, with no American form found: still wrong here
        Some(Verdict::Bad(suggestions))
    }

    /// Suggestions for a word, best first: the American form first for a British one.
    pub fn suggestions(&self, word: &str) -> Option<Vec<String>> {
        match self.verdict(word, &HashSet::new())? {
            Verdict::Ok => Some(Vec::new()),
            Verdict::Bad(s) => {
                let typos = match self.raw_in(TYPO, &word.replace('’', "'")) {
                    Some(Verdict::Bad(t)) => t,
                    _ => Vec::new(),
                };
                Some(take_turns(&typos, &s))
            }
            Verdict::British(us) => {
                let mut s = vec![us.clone()];
                if let Some(Verdict::Bad(more)) = self.raw(&word.replace('’', "'")) {
                    s.extend(more.into_iter().filter(|m| *m != us));
                }
                s.truncate(MAX_SUGGESTIONS);
                Some(s)
            }
        }
    }
}

/// Both lists, a word from each in turn (`a` first), each word once.
fn take_turns(a: &[String], b: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for i in 0..a.len().max(b.len()) {
        for w in [a.get(i), b.get(i)].into_iter().flatten() {
            if !out.contains(w) {
                out.push(w.clone());
            }
        }
    }
    out.truncate(MAX_SUGGESTIONS);
    out
}

// ---------------------------------------------------------------- word lists

/// The words of a document's `[spell] words` in its texdojo.toml.
pub fn document_words(toml_text: Option<&str>) -> Vec<String> {
    toml_text
        .and_then(|t| toml::from_str::<toml::Value>(t).ok())
        .and_then(|v| {
            v.get("spell")?.get("words")?.as_array().map(|a| {
                a.iter()
                    .filter_map(|w| w.as_str().map(str::to_string))
                    .collect()
            })
        })
        .unwrap_or_default()
}

/// texdojo.toml with `word` added to (or taken from) `[spell] words`, the rest as written.
pub fn set_document_word(text: &str, word: &str, remove: bool) -> Result<String> {
    let mut doc: toml_edit::DocumentMut = text.parse().context("texdojo.toml")?;
    if !doc.contains_key("spell") {
        if remove {
            return Ok(text.to_string());
        }
        doc["spell"] = toml_edit::table();
    }
    let spell = doc["spell"]
        .as_table_mut()
        .context("texdojo.toml: spell is not a table")?;
    if !spell.contains_key("words") {
        spell["words"] = toml_edit::value(toml_edit::Array::new());
    }
    let words = spell["words"]
        .as_array_mut()
        .context("texdojo.toml: [spell] words is not a list")?;
    let has = words.iter().any(|w| w.as_str() == Some(word));
    if remove {
        words.retain(|w| w.as_str() != Some(word));
    } else if !has {
        words.push(word);
    }
    Ok(doc.to_string())
}

/// Where someone's own words are kept: one word a line.
fn personal_path(data_dir: &std::path::Path, identity: &str) -> PathBuf {
    let safe: String = identity
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    data_dir.join("spell").join(format!("{safe}.txt"))
}

/// Someone's own words.
pub fn personal_words(data_dir: &std::path::Path, identity: &str) -> Vec<String> {
    std::fs::read_to_string(personal_path(data_dir, identity))
        .map(|t| {
            t.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Adds a word to (or takes it from) someone's own words. Returns the list.
pub fn set_personal_word(
    data_dir: &std::path::Path,
    identity: &str,
    word: &str,
    remove: bool,
) -> Result<Vec<String>> {
    let path = personal_path(data_dir, identity);
    let mut words = personal_words(data_dir, identity);
    words.retain(|w| w != word);
    if !remove {
        words.push(word.to_string());
    }
    words.sort();
    std::fs::create_dir_all(path.parent().context("no folder")?)?;
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, words.join("\n") + "\n")?;
    std::fs::rename(&tmp, &path)?;
    Ok(words)
}

/// A word that may go in a list: letters and apostrophes or hyphens, up to 60.
pub fn valid_word(w: &str) -> bool {
    !w.is_empty()
        && w.chars().count() <= 60
        && w.chars().any(char::is_alphabetic)
        && w.chars()
            .all(|c| c.is_alphabetic() || c == '\'' || c == '’' || c == '-')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn speller() -> Option<Speller> {
        let s = Speller::new("aspell");
        s.available().then_some(s)
    }

    #[test]
    fn checks_words() {
        let Some(s) = speller() else {
            eprintln!("aspell is not installed; skipping");
            return;
        };
        let none = HashSet::new();
        assert_eq!(s.verdict("separate", &none), Some(Verdict::Ok));
        assert_eq!(s.verdict("don't", &none), Some(Verdict::Ok));
        assert_eq!(s.verdict("don’t", &none), Some(Verdict::Ok));
        match s.verdict("seperate", &none) {
            Some(Verdict::Bad(sugg)) => assert_eq!(sugg[0], "separate"),
            v => panic!("{v:?}"),
        }
        assert_eq!(
            s.verdict("colour", &none),
            Some(Verdict::British("color".into()))
        );
        assert_eq!(
            s.verdict("travelled", &none),
            Some(Verdict::British("traveled".into()))
        );
        assert_eq!(
            s.verdict("organisation", &none),
            Some(Verdict::British("organization".into()))
        );
        let allowed: HashSet<String> = ["lennylab".to_string()].into();
        assert_eq!(s.verdict("lennylab", &allowed), Some(Verdict::Ok));
        assert_eq!(s.suggestions("centre").unwrap()[0], "center");
        // typos from ultra mode, sounds from bad-spellers, taking turns
        assert_eq!(s.suggestions("teh").unwrap()[0], "the");
        assert_eq!(s.suggestions("seperate").unwrap()[0], "separate");
        assert!(s.suggestions("nolij").unwrap()[..3].contains(&"knowledge".to_string()));
        assert!(matches!(s.verdict("sence", &none), Some(Verdict::Bad(_))));
    }

    #[test]
    fn edits_word_lists() {
        let t = "[python]\npackages = []  # keep\n";
        let t2 = set_document_word(t, "lennylab", false).unwrap();
        assert!(t2.contains("# keep"));
        assert_eq!(document_words(Some(&t2)), ["lennylab"]);
        let t3 = set_document_word(&t2, "Phelan", false).unwrap();
        assert_eq!(document_words(Some(&t3)), ["lennylab", "Phelan"]);
        let t4 = set_document_word(&t3, "lennylab", true).unwrap();
        assert_eq!(document_words(Some(&t4)), ["Phelan"]);
        assert!(crate::manifest::Manifest::parse(&t4).is_ok());

        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            set_personal_word(dir.path(), "owner", "ohm", false).unwrap(),
            ["ohm"]
        );
        set_personal_word(dir.path(), "owner", "farad", false).unwrap();
        assert_eq!(personal_words(dir.path(), "owner"), ["farad", "ohm"]);
        set_personal_word(dir.path(), "owner", "ohm", true).unwrap();
        assert_eq!(personal_words(dir.path(), "owner"), ["farad"]);
        assert!(valid_word("don't") && valid_word("well-known") && !valid_word("a b"));
    }
}
