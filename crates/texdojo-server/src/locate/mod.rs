//! Which PDF page a source line, label, figure or table landed on, so an agent can look
//! at the page its change is on instead of paging through the PDF.
//!
//! Each kept build also keeps its SyncTeX and .aux files beside its PDF
//! (`pdfs/<commit>.synctex.gz`, `pdfs/<commit>.aux`). A lookup reads the build the caller
//! is looking at (the one view_pdf shows) and maps the caller's line numbers back to that
//! build's version of the file, so edits made after the build don't skew the answer.
//!
//! Used by the MCP tools (`locate`, view_pdf's `at`, the compile summary) and the agent
//! shell (`texdojo where`, `texdojo view main.tex:412`, the `texdojo build` summary).

pub mod floats;
pub mod linemap;
pub mod synctex;

use std::collections::{BTreeSet, HashMap};
use std::path::Path;

use anyhow::Result;
use git2::Oid;

use crate::db::{self, BuildRow};
use crate::docs::{self, with_repo};
use crate::gitrepo;
use crate::SharedState;
use floats::{Aux, SrcFloat};
use linemap::LineMap;
use synctex::{pages_of, Hit, Index};

/// Largest SyncTeX file read (decompressed); a 300-page book is about 60 MB.
const MAX_SYNCTEX: u64 = 200 * 1024 * 1024;

// ---------------------------------------------------------------- keeping files per build

fn synctex_path(doc_dir: &Path, commit: &str) -> std::path::PathBuf {
    doc_dir.join("pdfs").join(format!("{commit}.synctex.gz"))
}

fn aux_path(doc_dir: &Path, commit: &str) -> std::path::PathBuf {
    doc_dir.join("pdfs").join(format!("{commit}.aux"))
}

/// Keeps a finished build's SyncTeX and .aux files (all of them, for \include) beside its
/// PDF. Best effort: a build without them still works, it just can't answer lookups.
pub fn keep(doc_dir: &Path, build_dir: &Path, stem: &str, commit: &str) {
    let r: Result<()> = (|| {
        std::fs::create_dir_all(doc_dir.join("pdfs"))?;
        let st = build_dir.join(format!("{stem}.synctex.gz"));
        if st.is_file() {
            let dest = synctex_path(doc_dir, commit);
            let tmp = dest.with_extension("tmp");
            std::fs::copy(&st, &tmp)?;
            std::fs::rename(&tmp, &dest)?;
        }
        let mut aux = String::new();
        for e in walkdir::WalkDir::new(build_dir)
            .max_depth(4)
            .sort_by_file_name()
            .into_iter()
            .flatten()
        {
            if e.file_type().is_file()
                && e.path().extension().is_some_and(|x| x == "aux")
                && e.metadata()
                    .map(|m| m.len() < 8 * 1024 * 1024)
                    .unwrap_or(false)
            {
                if let Ok(b) = std::fs::read(e.path()) {
                    aux.push_str(&String::from_utf8_lossy(&b));
                    aux.push('\n');
                }
            }
        }
        if !aux.is_empty() {
            std::fs::write(aux_path(doc_dir, commit), aux)?;
        }
        Ok(())
    })();
    if let Err(e) = r {
        tracing::warn!("keeping SyncTeX for {commit}: {e:#}");
    }
}

/// A build reused for another commit with the same files gets the same lookup files.
pub fn copy_kept(doc_dir: &Path, from: &str, to: &str) {
    if from == to {
        return;
    }
    for f in [synctex_path, aux_path] {
        let (a, b) = (f(doc_dir, from), f(doc_dir, to));
        if a.is_file() {
            let _ = std::fs::copy(&a, &b);
        }
    }
}

/// Removed with the build's PDF.
pub fn drop_kept(doc_dir: &Path, commit: &str) {
    let _ = std::fs::remove_file(synctex_path(doc_dir, commit));
    let _ = std::fs::remove_file(aux_path(doc_dir, commit));
}

// ---------------------------------------------------------------- a build, loaded

/// A figure or table of a build.
#[derive(Debug, Clone)]
pub struct Float {
    pub src: SrcFloat,
    pub number: Option<String>,
    pub pages: Vec<u32>,
    /// Where it starts on its first page.
    pub top: Option<Hit>,
    /// The page as printed, from the .aux, when SyncTeX had nothing.
    pub printed_page: Option<String>,
}

impl Float {
    /// "figure 3" / "table" (uncaptioned).
    pub fn name(&self) -> String {
        match &self.number {
            Some(n) => format!("{} {n}", self.src.kind),
            None => self.src.kind.to_string(),
        }
    }

    /// A key that follows a float across builds: its label, else its caption.
    fn key(&self) -> String {
        match (&self.src.label, &self.src.caption) {
            (Some(l), _) => format!("label:{l}"),
            (None, Some(c)) => format!("{}:{}", self.src.kind, floats::caption_key(c)),
            (None, None) => format!("{}@{}:{}", self.src.kind, self.src.file, self.src.begin),
        }
    }
}

pub struct Built {
    pub commit: String,
    main: String,
    ix: Index,
    aux: Aux,
    /// The build's .tex files, by path.
    files: HashMap<String, String>,
    /// Page heights in points, page 1 first (empty when the PDF couldn't be read).
    heights: Vec<f64>,
    pub floats: Vec<Float>,
}

/// What a lookup says, and the page to show for it.
#[derive(Debug, Clone, PartialEq)]
pub struct Answer {
    pub text: String,
    pub page: Option<u32>,
}

impl Answer {
    fn none(text: impl Into<String>) -> Answer {
        Answer {
            text: text.into(),
            page: None,
        }
    }
}

/// Loads what a lookup needs about `build`. `Ok(None)` when the build kept no SyncTeX
/// (it predates line lookups, or its PDF was pruned).
pub async fn load(
    state: &SharedState,
    doc: &db::DocRow,
    build: &BuildRow,
) -> Result<Option<Built>> {
    let dir = state.cfg.doc_dir(&doc.id);
    let st = synctex_path(&dir, &build.commit_sha);
    if !st.is_file() {
        return Ok(None);
    }
    let commit = Oid::from_str(&build.commit_sha)?;
    let files = with_repo(state, &doc.id, move |repo| {
        let mut m = HashMap::new();
        gitrepo::for_each_file(repo, commit, |p, data, _| {
            if p.ends_with(".tex") && data.len() < 4 * 1024 * 1024 {
                m.insert(p.to_string(), String::from_utf8_lossy(data).into_owned());
            }
            Ok(())
        })?;
        Ok(m)
    })
    .await?;
    let aux = aux_path(&dir, &build.commit_sha);
    let pdf = build.pdf_path.as_ref().map(|p| dir.join(p));
    let main = doc.main.clone();
    let sha = build.commit_sha.clone();
    let built = tokio::task::spawn_blocking(move || -> Result<Built> {
        let mut text = String::new();
        std::io::Read::read_to_string(
            &mut std::io::Read::take(
                flate2::read::GzDecoder::new(std::fs::File::open(&st)?),
                MAX_SYNCTEX,
            ),
            &mut text,
        )?;
        let ix = Index::parse(&text);
        drop(text);
        let aux = Aux::parse(&std::fs::read_to_string(&aux).unwrap_or_default());
        let heights = pdf
            .and_then(|p| std::fs::read(p).ok())
            .map(|b| page_heights(&b))
            .unwrap_or_default();
        Ok(Built::new(sha, main, ix, aux, files, heights))
    })
    .await??;
    Ok(Some(built))
}

fn page_heights(pdf: &[u8]) -> Vec<f64> {
    let Ok(doc) = lopdf::Document::load_mem(pdf) else {
        return vec![];
    };
    doc.get_pages()
        .values()
        .map(|id| {
            crate::snippets::page_box(&doc, *id)
                .map(|b| (b[3] - b[1]).abs())
                .unwrap_or(0.0)
        })
        .collect()
}

/// Paths in the order a reader meets them: the main file, then the rest by name.
fn ordered<'a>(main: &str, paths: impl Iterator<Item = &'a String>) -> Vec<String> {
    let mut v: Vec<String> = paths.cloned().collect();
    v.sort_by(|a, b| (a != main, a).cmp(&(b != main, b)));
    v
}

/// "pages 7-8, 12" / "page 7".
pub fn pages_text(pages: &[u32]) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut i = 0;
    while i < pages.len() {
        let mut j = i;
        while j + 1 < pages.len() && pages[j + 1] == pages[j] + 1 {
            j += 1;
        }
        parts.push(if j == i {
            pages[i].to_string()
        } else {
            format!("{}-{}", pages[i], pages[j])
        });
        i = j + 1;
    }
    format!(
        "{} {}",
        if pages.len() == 1 { "page" } else { "pages" },
        parts.join(", ")
    )
}

fn lines_text(ranges: &[(u32, u32)]) -> String {
    let mut parts: Vec<String> = ranges
        .iter()
        .take(4)
        .map(|(a, b)| {
            if a == b {
                a.to_string()
            } else {
                format!("{a}-{b}")
            }
        })
        .collect();
    if ranges.len() > 4 {
        parts.push("…".into());
    }
    format!(
        "{} {}",
        if ranges.len() == 1 && ranges[0].0 == ranges[0].1 {
            "line"
        } else {
            "lines"
        },
        parts.join(", ")
    )
}

/// What a lookup asks for.
#[derive(Debug, Clone, PartialEq)]
pub enum Target {
    /// Lines of a file (None: the main file), inclusive.
    Lines {
        file: Option<String>,
        from: u32,
        to: u32,
    },
    /// "figure 3", "table 2".
    Float { kind: &'static str, number: String },
    /// A \label name, or failing that words to look for.
    Label(String),
    /// Words of a caption or of the text.
    Words(String),
}

fn line_range(s: &str) -> Option<(u32, u32)> {
    let (a, b) = match s.split_once('-') {
        Some((a, b)) => (a.trim().parse().ok()?, b.trim().parse().ok()?),
        None => {
            let a = s.trim().parse().ok()?;
            (a, a)
        }
    };
    (a >= 1 && b >= a).then_some((a, b))
}

/// Reads "main.tex:412", "sec/intro.tex:40-60", "412", "figure 3", "fig:gain" or words.
pub fn parse_target(s: &str) -> Target {
    let s = s.trim().trim_matches('`');
    if let Some((a, b)) = line_range(s) {
        return Target::Lines {
            file: None,
            from: a,
            to: b,
        };
    }
    if let Some((file, lines)) = s.rsplit_once(':') {
        let file = file.trim();
        if let Some((a, b)) = line_range(lines) {
            if file.contains('.') && !file.contains(char::is_whitespace) {
                return Target::Lines {
                    file: Some(
                        file.trim_start_matches("/work/")
                            .trim_start_matches("./")
                            .to_string(),
                    ),
                    from: a,
                    to: b,
                };
            }
        }
    }
    let lower = s.to_lowercase();
    let mut words = lower.split_whitespace();
    if let (Some(w), Some(n), None) = (words.next(), words.next(), words.next()) {
        let kind = match w.trim_end_matches('.') {
            "figure" | "fig" | "figures" => Some("figure"),
            "table" | "tab" | "tables" => Some("table"),
            _ => None,
        };
        if let Some(kind) = kind {
            if n.chars().next().is_some_and(|c| c.is_ascii_alphanumeric()) {
                return Target::Float {
                    kind,
                    number: n.to_string(),
                };
            }
        }
    }
    let s = s
        .strip_prefix("\\label{")
        .and_then(|r| r.strip_suffix('}'))
        .unwrap_or(s);
    if !s.contains(char::is_whitespace) && !s.is_empty() {
        Target::Label(s.to_string())
    } else {
        Target::Words(s.to_string())
    }
}

impl Built {
    fn new(
        commit: String,
        main: String,
        ix: Index,
        aux: Aux,
        files: HashMap<String, String>,
        heights: Vec<f64>,
    ) -> Built {
        let mut b = Built {
            commit,
            main,
            ix,
            aux,
            files,
            heights,
            floats: vec![],
        };
        let mut used = Vec::new();
        let mut floats = Vec::new();
        for path in ordered(&b.main, b.files.keys()) {
            for src in floats::scan(&path, &b.files[&path]) {
                let number = b.aux.number(&src, &mut used);
                let found =
                    b.ix.tag(&path)
                        .and_then(|t| b.ix.range(t, src.begin, src.end));
                let pages = found
                    .as_ref()
                    .map(|f| pages_of(&f.hits))
                    .unwrap_or_default();
                let top = found.as_ref().and_then(|f| {
                    f.hits
                        .iter()
                        .filter(|h| Some(h.page) == pages.first().copied())
                        .min_by(|a, b| a.top.total_cmp(&b.top))
                        .copied()
                });
                let printed_page = if pages.is_empty() {
                    src.label
                        .as_ref()
                        .and_then(|l| b.aux.labels.get(l))
                        .map(|(_, p)| p.clone())
                } else {
                    None
                };
                floats.push(Float {
                    src,
                    number,
                    pages,
                    top,
                    printed_page,
                });
            }
        }
        b.floats = floats;
        b
    }

    pub fn pages(&self) -> u32 {
        (self.heights.len() as u32).max(self.ix.pages)
    }

    fn short(&self) -> &str {
        docs::short(&self.commit)
    }

    /// "about 35% down" for a hit, when the page height is known.
    fn position(&self, h: &Hit) -> String {
        match self.heights.get(h.page as usize - 1).filter(|x| **x > 0.0) {
            Some(height) => {
                let pct = (h.top.max(0.0) / height * 100.0).clamp(0.0, 100.0);
                if pct < 12.0 {
                    ", at the top".into()
                } else {
                    format!(", about {:.0}% down", (pct / 5.0).round() * 5.0)
                }
            }
            None => String::new(),
        }
    }

    /// The build's version of a path the caller gave (with or without folders).
    fn file_key(&self, file: &str) -> Option<String> {
        if self.files.contains_key(file) {
            return Some(file.to_string());
        }
        let suffix = format!("/{file}");
        let mut m = self.files.keys().filter(|k| k.ends_with(&suffix));
        let first = m.next()?.clone();
        m.next().is_none().then_some(first)
    }

    /// Files whose working-copy text a lookup of `t` needs.
    pub fn files_for(&self, t: &Target) -> Vec<String> {
        match t {
            Target::Lines { file, .. } => {
                vec![file.clone().unwrap_or_else(|| self.main.clone())]
            }
            _ => {
                let mut s: BTreeSet<String> =
                    self.floats.iter().map(|f| f.src.file.clone()).collect();
                if let Target::Label(l) = t {
                    if let Some((f, _)) = self.find_label(l) {
                        s.insert(f);
                    }
                }
                s.into_iter().collect()
            }
        }
    }

    fn find_label(&self, label: &str) -> Option<(String, u32)> {
        let needle = format!("\\label{{{label}}}");
        for path in ordered(&self.main, self.files.keys()) {
            for (i, l) in self.files[&path].lines().enumerate() {
                if floats::strip_comment(l).contains(&needle) {
                    return Some((path, i as u32 + 1));
                }
            }
        }
        None
    }

    /// A float's lines in the caller's copy: "main.tex:210-224".
    fn float_lines(&self, f: &Float, current: &HashMap<String, String>) -> String {
        let (mut a, mut b) = (f.src.begin, f.src.end);
        if let (Some(cur), Some(old)) = (current.get(&f.src.file), self.files.get(&f.src.file)) {
            let m = LineMap::new(old, cur);
            a = m.to_new(a).unwrap_or_else(|n| n + 1);
            b = m.to_new(b).unwrap_or(a).max(a);
        }
        format!("{}:{a}-{b}", f.src.file)
    }

    fn float_answer(&self, f: &Float, current: &HashMap<String, String>) -> Answer {
        let label = f
            .src
            .label
            .as_ref()
            .map(|l| format!("{l}, "))
            .unwrap_or_default();
        let lines = self.float_lines(f, current);
        if f.pages.is_empty() {
            return Answer::none(match &f.printed_page {
                Some(p) => format!(
                    "{} ({label}{lines}) is on the page numbered {p} (SyncTeX didn't place it).",
                    f.name()
                ),
                None => format!("{} ({label}{lines}) isn't in the PDF.", f.name()),
            });
        }
        let pos = f.top.map(|h| self.position(&h)).unwrap_or_default();
        Answer {
            text: format!(
                "{} ({label}{lines}) is on {}{pos}.",
                f.name(),
                pages_text(&f.pages)
            ),
            page: f.pages.first().copied(),
        }
    }

    /// Answers a lookup. `current` holds the caller's copies of `files_for(t)`.
    pub fn answer(&self, t: &Target, current: &HashMap<String, String>) -> Answer {
        match t {
            Target::Lines { file, from, to } => {
                let file = file.clone().unwrap_or_else(|| self.main.clone());
                self.lines(&file, *from, *to, current.get(&file))
            }
            Target::Float { kind, number } => {
                let n = number.trim_end_matches('.');
                if let Some(f) = self
                    .floats
                    .iter()
                    .find(|f| f.src.kind == *kind && f.number.as_deref() == Some(n))
                {
                    return self.float_answer(f, current);
                }
                if let Some(c) = self
                    .aux
                    .captions
                    .iter()
                    .find(|c| c.kind == *kind && c.number == n)
                {
                    return Answer::none(format!(
                        "{kind} {n} (\"{}\") is on the page numbered {}, but its source wasn't found.",
                        c.text.chars().take(60).collect::<String>(),
                        c.page
                    ));
                }
                Answer::none(format!(
                    "There is no {kind} {n} in the build of {} (only captioned figures and tables \
                     are numbered). {}",
                    self.short(),
                    self.float_summary()
                ))
            }
            Target::Label(l) => {
                if let Some(f) = self
                    .floats
                    .iter()
                    .find(|f| f.src.label.as_deref() == Some(l))
                {
                    return self.float_answer(f, current);
                }
                if let Some((file, line)) = self.find_label(l) {
                    let tag = self.ix.tag(&file);
                    let found = tag.and_then(|t| self.ix.forward(t, line, 8));
                    let shown = match (current.get(&file), self.files.get(&file)) {
                        (Some(c), Some(o)) => LineMap::new(o, c).to_new(line).unwrap_or(line),
                        _ => line,
                    };
                    return match found {
                        Some(f) => {
                            let pages = pages_of(&f.hits);
                            Answer {
                                text: format!(
                                    "\\label{{{l}}} ({file}:{shown}) is on {}{}.",
                                    pages_text(&pages[..1]),
                                    self.position(&f.hits[0])
                                ),
                                page: pages.first().copied(),
                            }
                        }
                        None => Answer::none(format!(
                            "\\label{{{l}}} ({file}:{shown}) is near nothing that was typeset."
                        )),
                    };
                }
                if let Some((n, p)) = self.aux.labels.get(l) {
                    return Answer::none(format!(
                        "\\label{{{l}}} is numbered {n} on the page numbered {p}, but its source \
                         line wasn't found."
                    ));
                }
                self.words(l, current)
            }
            Target::Words(w) => self.words(w, current),
        }
    }

    /// Captions containing the words, else source lines containing them.
    fn words(&self, w: &str, current: &HashMap<String, String>) -> Answer {
        let needle = floats::plain(w).to_lowercase();
        if needle.is_empty() {
            return Answer::none(
                "Give a file and line (main.tex:412), a label, \"figure 3\" or words to find.",
            );
        }
        let hits: Vec<&Float> = self
            .floats
            .iter()
            .filter(|f| {
                f.src
                    .caption
                    .as_ref()
                    .is_some_and(|c| c.to_lowercase().contains(&needle))
            })
            .collect();
        if !hits.is_empty() {
            let answers: Vec<Answer> = hits
                .iter()
                .take(5)
                .map(|f| self.float_answer(f, current))
                .collect();
            return Answer {
                text: answers
                    .iter()
                    .map(|a| a.text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
                page: answers.iter().find_map(|a| a.page),
            };
        }
        let mut found = Vec::new();
        for path in ordered(&self.main, self.files.keys()) {
            for (i, l) in self.files[&path].lines().enumerate() {
                if floats::plain(floats::strip_comment(l))
                    .to_lowercase()
                    .contains(&needle)
                {
                    found.push((path.clone(), i as u32 + 1));
                }
            }
        }
        if found.is_empty() {
            return Answer::none(format!(
                "No \\label, caption or line of the build of {} matches {w:?}.",
                self.short()
            ));
        }
        let mut out = Vec::new();
        for (file, line) in found.iter().take(5) {
            let mut a = self.lines(file, *line, *line, None);
            if let (Some(c), Some(o)) = (current.get(file), self.files.get(file)) {
                if let Ok(n) = LineMap::new(o, c).to_new(*line) {
                    a.text =
                        a.text
                            .replacen(&format!("{file}:{line} "), &format!("{file}:{n} "), 1);
                }
            }
            out.push(a);
        }
        let mut text = out
            .iter()
            .map(|a| a.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        if found.len() > 5 {
            text.push_str(&format!("\n({} more lines match.)", found.len() - 5));
        }
        Answer {
            text,
            page: out.iter().find_map(|a| a.page),
        }
    }

    /// Lines `from..=to` of `file` in the caller's copy (`current`), in this build.
    fn lines(&self, file: &str, from: u32, to: u32, current: Option<&String>) -> Answer {
        let what = if from == to {
            format!("{file}:{from}")
        } else {
            format!("{file}:{from}-{to}")
        };
        let Some(key) = self.file_key(file) else {
            return Answer::none(format!(
                "{file} isn't a .tex file of the build of {} (new since, or not part of the \
                 document); compile first if you just made it.",
                self.short()
            ));
        };
        let Some(tag) = self.ix.tag(&key) else {
            return Answer::none(format!(
                "Nothing from {key} is in the PDF built from {} (the document doesn't \\input it).",
                self.short()
            ));
        };
        let map = current
            .map(|c| LineMap::new(&self.files[&key], c))
            .unwrap_or_default();
        // the caller's lines in the build's numbering
        let mut built: Vec<u32> = Vec::new();
        let mut unbuilt = 0;
        let mut nearest = None;
        for l in from..=to {
            match map.to_old(l) {
                Ok(o) => built.push(o),
                Err(n) => {
                    unbuilt += 1;
                    nearest.get_or_insert(n);
                }
            }
        }
        if built.is_empty() {
            let n = nearest.unwrap_or(0);
            let near = (n > 0)
                .then(|| self.ix.forward(tag, n, 8))
                .flatten()
                .map(|f| {
                    format!(
                        " The line above it in that build is on {}{}.",
                        pages_text(&pages_of(&f.hits)[..1]),
                        self.position(&f.hits[0])
                    )
                });
            return Answer {
                text: format!(
                    "{what} changed after the build of {}, so the PDF doesn't show it yet: \
                     compile first.{}",
                    self.short(),
                    near.clone().unwrap_or_default()
                ),
                page: None,
            };
        }
        let (lo, hi) = (built[0], *built.last().unwrap());
        let found = if lo == hi {
            self.ix.forward(tag, lo, 8)
        } else {
            self.ix.range(tag, lo, hi)
        };
        let stale = if unbuilt > 0 {
            format!(
                " ({unbuilt} of those lines changed after the build of {}; compile to see them.)",
                self.short()
            )
        } else {
            String::new()
        };
        let inside = self
            .floats
            .iter()
            .find(|f| f.src.file == key && f.src.begin <= lo && lo <= f.src.end)
            .map(|f| {
                format!(
                    " It's inside {}{}.",
                    f.name(),
                    f.src
                        .label
                        .as_ref()
                        .map(|l| format!(" ({l})"))
                        .unwrap_or_default()
                )
            })
            .unwrap_or_default();
        let Some(f) = found else {
            return Answer::none(format!(
                "{what} sets nothing in the PDF built from {} (preamble, a comment, or code that \
                 typesets nothing), and no line near it does either.{stale}",
                self.short()
            ));
        };
        let pages = pages_of(&f.hits);
        let first = f
            .hits
            .iter()
            .filter(|h| h.page == pages[0])
            .min_by(|a, b| a.top.total_cmp(&b.top))
            .copied()
            .unwrap_or(f.hits[0]);
        let pos = self.position(&first);
        let text = if f.approximate && lo == hi && f.line != lo {
            let shown = map.to_new(f.line).unwrap_or(f.line);
            format!(
                "{what} sets no text itself; the nearest line that does ({shown}) is on {}{pos}.{inside}{stale}",
                pages_text(&pages)
            )
        } else if pages.len() > 1 {
            format!(
                "{what} is on {} (it starts on page {}{pos}).{inside}{stale}",
                pages_text(&pages),
                pages[0]
            )
        } else {
            format!("{what} is on {}{pos}.{inside}{stale}", pages_text(&pages))
        };
        Answer {
            text,
            page: Some(pages[0]),
        }
    }

    fn float_summary(&self) -> String {
        let n = |k: &str| {
            self.floats
                .iter()
                .filter(|f| f.src.kind == k && f.number.is_some())
                .count()
        };
        format!(
            "It has {} numbered figures and {} numbered tables.",
            n("figure"),
            n("table")
        )
    }

    /// Every figure and table, for `locate` with no target.
    pub fn float_list(&self, current: &HashMap<String, String>) -> String {
        if self.floats.is_empty() {
            return format!(
                "The build of {} has no figures or tables ({} pages).",
                self.short(),
                self.pages()
            );
        }
        let mut out = format!(
            "Figures and tables in the build of {} ({} pages):\n",
            self.short(),
            self.pages()
        );
        for f in &self.floats {
            let page = if f.pages.is_empty() {
                f.printed_page
                    .as_ref()
                    .map(|p| format!("page numbered {p}"))
                    .unwrap_or_else(|| "not in the PDF".into())
            } else {
                pages_text(&f.pages)
            };
            let caption = f
                .src
                .caption
                .as_ref()
                .map(|c| {
                    let mut c: String = c.chars().take(70).collect();
                    if c.len() < f.src.caption.as_ref().unwrap().len() {
                        c.push('…');
                    }
                    format!(" · \"{c}\"")
                })
                .unwrap_or_else(|| " · no caption".into());
            out.push_str(&format!(
                "- {} · {}{} · {page}{caption}\n",
                f.name(),
                f.src
                    .label
                    .as_ref()
                    .map(|l| format!("{l} · "))
                    .unwrap_or_default(),
                self.float_lines(f, current),
            ));
        }
        out
    }

    /// What moved between the previous build and this one: the pages the changed lines are
    /// on, figures and tables that changed page, and the page count.
    pub fn changes_since(&self, prev: &Built) -> Option<String> {
        let mut lines = Vec::new();
        for path in ordered(&self.main, self.files.keys()) {
            let new = &self.files[&path];
            let old = prev.files.get(&path).map(String::as_str).unwrap_or("");
            if old == new {
                continue;
            }
            let ranges = LineMap::new(old, new).changed();
            if ranges.is_empty() {
                continue;
            }
            let Some(tag) = self.ix.tag(&path) else {
                continue;
            };
            let mut hits = Vec::new();
            for (a, b) in &ranges {
                for l in *a..=*b {
                    hits.extend_from_slice(self.ix.exact(tag, l));
                }
                if hits.is_empty() && a == b {
                    if let Some(f) = self.ix.forward(tag, *a, 2) {
                        hits.extend(f.hits);
                    }
                }
            }
            let preamble = path == self.main
                && new
                    .lines()
                    .position(|l| l.contains("\\begin{document}"))
                    .is_some_and(|b| ranges.iter().any(|(a, _)| (*a as usize) <= b));
            let pages = pages_of(&hits);
            let mut line = format!("  {path} {}", lines_text(&ranges));
            if pages.is_empty() {
                line.push_str(": sets no text");
            } else {
                line.push_str(&format!(" → {}", pages_text(&pages)));
            }
            if preamble {
                line.push_str(" (includes the preamble, which can move anything)");
            }
            lines.push(line);
        }
        let mut moved = Vec::new();
        for f in &self.floats {
            let Some(p) = prev.floats.iter().find(|p| p.key() == f.key()) else {
                continue;
            };
            if let (Some(a), Some(b)) = (p.pages.first(), f.pages.first()) {
                if a != b {
                    moved.push(format!(
                        "  {}{} moved from page {a} to page {b}",
                        f.name(),
                        f.src
                            .label
                            .as_ref()
                            .map(|l| format!(" ({l})"))
                            .unwrap_or_default()
                    ));
                }
            }
        }
        if moved.len() > 5 {
            let n = moved.len() - 5;
            moved.truncate(5);
            moved.push(format!("  and {n} more figures/tables moved"));
        }
        if lines.is_empty() && moved.is_empty() {
            return None;
        }
        let mut out = format!("Changes since the build of {}:\n", prev.short());
        for l in lines.iter().take(8) {
            out.push_str(l);
            out.push('\n');
        }
        if lines.len() > 8 {
            out.push_str(&format!("  and {} more files\n", lines.len() - 8));
        }
        for m in moved {
            out.push_str(&m);
            out.push('\n');
        }
        let (a, b) = (prev.pages(), self.pages());
        if a != b && a > 0 && b > 0 {
            out.push_str(&format!("  The PDF went from {a} to {b} pages.\n"));
        }
        Some(out)
    }
}

// ---------------------------------------------------------------- service

/// The "what moved" summary for a build that just finished: compared with the newest
/// earlier kept build of an ancestor commit.
pub async fn after_build(state: &SharedState, doc: &db::DocRow, commit: Oid) -> Option<String> {
    let builds = db::list_builds(&state.db, &doc.id, 50).await.ok()?;
    let c = commit.to_string();
    let this = builds
        .iter()
        .find(|b| b.commit_sha == c && b.pdf_path.is_some())?
        .clone();
    let dir = state.cfg.doc_dir(&doc.id);
    let older: Vec<String> = builds
        .iter()
        .filter(|b| b.commit_sha != c && b.pdf_path.is_some())
        .filter(|b| synctex_path(&dir, &b.commit_sha).is_file())
        .map(|b| b.commit_sha.clone())
        .collect();
    let prev_sha = with_repo(state, &doc.id, move |repo| {
        for o in older {
            let Ok(oid) = Oid::from_str(&o) else { continue };
            if gitrepo::is_ancestor(repo, oid, commit).unwrap_or(false) {
                return Ok(Some(o));
            }
        }
        Ok(None)
    })
    .await
    .ok()
    .flatten()?;
    let prev = builds.iter().find(|b| b.commit_sha == prev_sha)?.clone();
    let new = load(state, doc, &this).await.ok().flatten()?;
    let old = load(state, doc, &prev).await.ok().flatten()?;
    new.changes_since(&old)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets() {
        use Target::*;
        assert_eq!(
            parse_target("main.tex:412"),
            Lines {
                file: Some("main.tex".into()),
                from: 412,
                to: 412
            }
        );
        assert_eq!(
            parse_target("/work/sec/a.tex:40-60"),
            Lines {
                file: Some("sec/a.tex".into()),
                from: 40,
                to: 60
            }
        );
        assert_eq!(
            parse_target("12"),
            Lines {
                file: None,
                from: 12,
                to: 12
            }
        );
        assert_eq!(
            parse_target("Figure 3"),
            Float {
                kind: "figure",
                number: "3".into()
            }
        );
        assert_eq!(
            parse_target("tab. 2.1"),
            Float {
                kind: "table",
                number: "2.1".into()
            }
        );
        assert_eq!(parse_target("fig:gain"), Label("fig:gain".into()));
        assert_eq!(parse_target("\\label{eq:1}"), Label("eq:1".into()));
        assert_eq!(parse_target("eq:12"), Label("eq:12".into()));
        assert_eq!(parse_target("gain margin"), Words("gain margin".into()));
    }

    #[test]
    fn page_lists() {
        assert_eq!(pages_text(&[7]), "page 7");
        assert_eq!(pages_text(&[7, 8, 9, 12]), "pages 7-9, 12");
        assert_eq!(lines_text(&[(3, 3)]), "line 3");
        assert_eq!(lines_text(&[(3, 5), (9, 9)]), "lines 3-5, 9");
    }

    /// A built document from text: one SyncTeX line box per source line that has a word.
    fn built(src: &str, words_on: &[(u32, u32)], aux: &str) -> Built {
        let mut st = String::from(
            "SyncTeX Version:1\nInput:1:/work/main.tex\nOutput:pdf\nMagnification:1000\nUnit:1\nX Offset:0\nY Offset:0\nContent:\n",
        );
        let pages: BTreeSet<u32> = words_on.iter().map(|(_, p)| *p).collect();
        for p in pages {
            st.push_str(&format!("{{{p}\n[1,1:0,0:30000000,50000000,0\n"));
            for (i, (l, _)) in words_on.iter().filter(|(_, q)| *q == p).enumerate() {
                let y = 5_000_000 + i as i64 * 1_000_000;
                st.push_str(&format!(
                    "(1,{l}:0,{y}:30000000,500000,100000\ng1,{l}:100,{y}\n)\n"
                ));
            }
            st.push_str(&format!("]\n}}{p}\n"));
        }
        st.push_str("Postamble:\n");
        let mut files = HashMap::new();
        files.insert("main.tex".to_string(), src.to_string());
        Built::new(
            "abcdef1234567890".into(),
            "main.tex".into(),
            Index::parse(&st),
            Aux::parse(aux),
            files,
            vec![792.0; 3],
        )
    }

    const SRC: &str = "\\documentclass{article}
\\begin{document}
First paragraph.

Second paragraph.
\\begin{figure}
\\includegraphics{x}
\\caption{The gain plot}
\\label{fig:gain}
\\end{figure}
Third.
\\end{document}
";
    const AUX: &str = "\\newlabel{fig:gain}{{1}{2}}\n\\@writefile{lof}{\\contentsline {figure}{\\numberline {1}{\\ignorespaces The gain plot}}{2}{}}\n";

    #[test]
    fn answers() {
        let b = built(SRC, &[(3, 1), (5, 1), (8, 2), (11, 1)], AUX);
        let none = HashMap::new();
        let a = b.answer(&parse_target("main.tex:5"), &none);
        assert_eq!(a.page, Some(1));
        assert!(a.text.starts_with("main.tex:5 is on page 1"), "{}", a.text);
        // the blank line 4 sets nothing: the nearest line below does
        let a = b.answer(&parse_target("4"), &none);
        assert!(a.text.contains("nearest line that does (5)"), "{}", a.text);
        // inside the figure, which floated to page 2
        let a = b.answer(&parse_target("main.tex:8"), &none);
        assert_eq!(a.page, Some(2));
        assert!(a.text.contains("inside figure 1 (fig:gain)"), "{}", a.text);
        for t in ["figure 1", "fig:gain", "gain plot"] {
            let a = b.answer(&parse_target(t), &none);
            assert_eq!(a.page, Some(2), "{t}: {}", a.text);
            assert!(
                a.text
                    .starts_with("figure 1 (fig:gain, main.tex:6-10) is on page 2"),
                "{t}: {}",
                a.text
            );
        }
        assert_eq!(b.answer(&parse_target("figure 2"), &none).page, None);
        let list = b.float_list(&none);
        assert!(
            list.contains("- figure 1 · fig:gain · main.tex:6-10 · page 2 · \"The gain plot\""),
            "{list}"
        );
    }

    #[test]
    fn edits_after_the_build() {
        let b = built(SRC, &[(3, 1), (5, 1), (8, 2), (11, 1)], AUX);
        // two lines added above the second paragraph in the working copy
        let cur = SRC.replacen("Second paragraph.", "New one.\n\nSecond paragraph.", 1);
        let mut current = HashMap::new();
        current.insert("main.tex".to_string(), cur);
        let a = b.answer(&parse_target("main.tex:7"), &current);
        assert!(a.text.starts_with("main.tex:7 is on page 1"), "{}", a.text);
        let a = b.answer(&parse_target("main.tex:5"), &current);
        assert_eq!(a.page, None);
        assert!(
            a.text.contains("changed after the build of abcdef1"),
            "{}",
            a.text
        );
        assert!(
            a.text.contains("line above it in that build is on page 1"),
            "{}",
            a.text
        );
        // the figure's lines follow the working copy
        let a = b.answer(&parse_target("fig:gain"), &current);
        assert!(a.text.contains("main.tex:8-12"), "{}", a.text);
    }

    #[test]
    fn changes_between_builds() {
        let prev = built(SRC, &[(3, 1), (5, 1), (8, 1), (11, 1)], AUX);
        let src = SRC.replacen("Third.", "Third, longer.", 1);
        let new = built(&src, &[(3, 1), (5, 1), (8, 2), (11, 2)], AUX);
        let s = new.changes_since(&prev).unwrap();
        assert!(s.contains("main.tex line 11 → page 2"), "{s}");
        assert!(
            s.contains("figure 1 (fig:gain) moved from page 1 to page 2"),
            "{s}"
        );
        assert!(
            s.contains("from 1 to 2 pages") || !s.contains("pages."),
            "{s}"
        );
        assert!(prev.changes_since(&prev).is_none());
    }
}
