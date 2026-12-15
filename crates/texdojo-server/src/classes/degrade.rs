//! Graceful degradation for specimens: when part of a specimen fails in a class, set
//! the rest and put a "skipped" box where the failing part was.
//!
//! A specimen's body is split into parts at `\section`/`\chapter` lines and at
//! `% specimen-part: NAME` markers; whatever comes before the first of those is the
//! opening (title block, abstract). An error that TeX reports at a line of the specimen
//! skips the part holding that line. An error in the preamble comments out that one
//! line. Skipped lines are blanked rather than removed, so line numbers stay put from one
//! round to the next. Errors anywhere else (the class itself, `\end{document}`, the
//! bibliography) are left as errors: they aren't the specimen's to hide.
//!
//! Before the opening is skipped, it is tried once with its author list simplified
//! ([`soften`]), since `\and` and `\thanks` are what most often break a title block.

use texdojo_api::SpecimenProblem;

/// One part of a specimen's body. Lines count from 1 and are inclusive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part {
    pub name: String,
    pub first: usize,
    pub last: usize,
}

/// What an error at one line of a specimen should do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Skip {
    /// Blank a part of the body.
    Part(Part),
    /// Comment out one preamble line.
    Line(usize),
}

impl Skip {
    pub fn label(&self) -> String {
        match self {
            Skip::Part(p) => p.name.clone(),
            Skip::Line(n) => format!("preamble line {n}"),
        }
    }
}

const MARKER: &str = "% specimen-part:";

fn begin_line(lines: &[&str]) -> Option<usize> {
    lines
        .iter()
        .position(|l| l.trim_start().starts_with("\\begin{document}"))
}

fn end_line(lines: &[&str]) -> Option<usize> {
    lines
        .iter()
        .rposition(|l| l.trim_start().starts_with("\\end{document}"))
}

/// `\section*{Error analysis}` → `Error analysis`; `None` when the line starts no part.
fn heading(line: &str) -> Option<String> {
    let t = line.trim_start();
    if let Some(m) = t.strip_prefix(MARKER) {
        let m = m.trim();
        return Some(if m.is_empty() {
            "part".into()
        } else {
            m.into()
        });
    }
    let rest = ["\\section", "\\chapter"]
        .iter()
        .find_map(|c| t.strip_prefix(c))?;
    let rest = rest.strip_prefix('*').unwrap_or(rest);
    if !rest.starts_with(['{', '[']) {
        return None;
    }
    // The title: the brace group after any [short title], up to its close.
    let rest = match rest.strip_prefix('[') {
        Some(r) => r.split_once(']').map(|(_, r)| r).unwrap_or(""),
        None => rest,
    };
    let mut depth = 0i32;
    let mut title = String::new();
    for c in rest.strip_prefix('{').unwrap_or(rest).chars() {
        match c {
            '{' => depth += 1,
            '}' if depth == 0 => break,
            '}' => depth -= 1,
            _ => {}
        }
        title.push(c);
    }
    let title = plain(&title);
    Some(if title.is_empty() {
        "untitled section".into()
    } else {
        title
    })
}

/// The parts of a specimen's body, in order.
pub fn parts(text: &str) -> Vec<Part> {
    let lines: Vec<&str> = text.lines().collect();
    let (Some(b), Some(e)) = (begin_line(&lines), end_line(&lines)) else {
        return vec![];
    };
    if e <= b + 1 {
        return vec![];
    }
    let mut out: Vec<Part> = Vec::new();
    let mut cur = Part {
        name: "opening".into(),
        first: b + 2,
        last: b + 1,
    };
    for (i, l) in lines.iter().enumerate().take(e).skip(b + 1) {
        let n = i + 1;
        if let Some(name) = heading(l) {
            if cur.last >= cur.first {
                out.push(cur);
            }
            cur = Part {
                name,
                first: n,
                last: n,
            };
        } else {
            cur.last = n;
        }
    }
    if cur.last >= cur.first {
        out.push(cur);
    }
    out
}

/// What to do about an error at `line` of the specimen, or `None` when it can't be
/// skipped (the `\documentclass` and `\begin`/`\end{document}` lines, or past the end).
pub fn skip_for(text: &str, line: usize) -> Option<Skip> {
    let lines: Vec<&str> = text.lines().collect();
    let b = begin_line(&lines)?;
    if line == 0 || line > lines.len() {
        return None;
    }
    if line <= b {
        let l = lines[line - 1].trim_start();
        if l.starts_with("\\documentclass") || l.starts_with('%') || l.is_empty() {
            return None;
        }
        return Some(Skip::Line(line));
    }
    parts(text)
        .into_iter()
        .find(|p| p.first <= line && line <= p.last)
        .map(Skip::Part)
}

/// The specimen with `skip` applied: the part's first line becomes a
/// `\SpecimenSkipped` box and the rest `%`, or the preamble line a comment.
pub fn apply(text: &str, skip: &Skip, reason: &str) -> String {
    let trailing = text.ends_with('\n');
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    match skip {
        Skip::Line(n) => {
            if let Some(l) = lines.get_mut(n - 1) {
                *l = format!("% skipped by TeX dojo: {l}");
            }
        }
        Skip::Part(p) => {
            for n in p.first..=p.last {
                if let Some(l) = lines.get_mut(n - 1) {
                    *l = if n == p.first {
                        format!(
                            "\\SpecimenSkipped{{{}}}{{{}}}",
                            plain(&p.name),
                            plain(reason)
                        )
                    } else {
                        "%".into()
                    };
                }
            }
        }
    }
    let mut out = lines.join("\n");
    if trailing {
        out.push('\n');
    }
    out
}

/// The opening with its author list simplified, for classes that set the author
/// somewhere `\and` and `\thanks` can't go (a TikZ node, a running head): `\and`
/// becomes a comma and `\thanks{...}` is dropped, in the preamble and the opening.
/// `None` when there is nothing to simplify.
pub fn soften(text: &str) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    let b = begin_line(&lines)?;
    let opening_end = parts(text)
        .first()
        .filter(|p| p.name == "opening")
        .map(|p| p.last)
        .unwrap_or(b + 1);
    let mut changed = false;
    let mut out: Vec<String> = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        if i < opening_end && !l.trim_start().starts_with('%') {
            let mut t = drop_command(l, "\\thanks");
            t = replace_and(&t);
            if t != *l {
                changed = true;
            }
            out.push(t);
        } else {
            out.push(l.to_string());
        }
    }
    let mut s = out.join("\n");
    if text.ends_with('\n') {
        s.push('\n');
    }
    changed.then_some(s)
}

/// `A \and B` → `A, B`; `\andover` and the like are left alone.
fn replace_and(line: &str) -> String {
    let mut out = String::new();
    let mut rest = line;
    while let Some(i) = rest.find("\\and") {
        let after = &rest[i + 4..];
        if after.starts_with(|c: char| c.is_ascii_alphabetic() || c == '@') {
            out.push_str(&rest[..i + 4]);
        } else {
            out.push_str(rest[..i].trim_end());
            out.push(',');
            if !after.is_empty() && !after.starts_with(char::is_whitespace) {
                out.push(' ');
            }
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// `a\thanks{b {c}} d` → `a d`: drops a one-argument command whose argument closes
/// on the same line.
fn drop_command(line: &str, cmd: &str) -> String {
    let mut out = String::new();
    let mut rest = line;
    while let Some(i) = rest.find(cmd) {
        let after = &rest[i + cmd.len()..];
        let Some(body) = after.strip_prefix('{') else {
            out.push_str(&rest[..i + cmd.len()]);
            rest = after;
            continue;
        };
        let mut depth = 0i32;
        let mut end = None;
        for (j, c) in body.char_indices() {
            match c {
                '{' => depth += 1,
                '}' if depth == 0 => {
                    end = Some(j);
                    break;
                }
                '}' => depth -= 1,
                _ => {}
            }
        }
        match end {
            Some(j) => {
                out.push_str(&rest[..i]);
                rest = &body[j + 1..];
            }
            None => {
                out.push_str(&rest[..i + cmd.len()]);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Text that is safe to set in TeX: letters, digits, spaces and plain punctuation.
pub fn plain(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        let c = if c.is_alphanumeric() || " .,:;()'-/+=<>!?".contains(c) {
            c
        } else {
            ' '
        };
        if c == ' ' && (out.is_empty() || out.ends_with(' ')) {
            continue;
        }
        out.push(c);
    }
    let out = out.trim().to_string();
    if out.chars().count() > 160 {
        out.chars().take(157).collect::<String>() + "..."
    } else {
        out
    }
}

/// Works out, run by run, what to leave out of one specimen file.
pub struct Degrader {
    file: String,
    text: String,
    /// What to leave out, why (for the box) and the problem it reports.
    skips: Vec<(Skip, String, SpecimenProblem)>,
    softened: Option<SpecimenProblem>,
}

impl Degrader {
    /// `file` is the specimen's name as errors give it (`math.tex`); `text` what it holds.
    pub fn new(file: &str, text: &str) -> Self {
        Degrader {
            file: file.into(),
            text: text.into(),
            skips: vec![],
            softened: None,
        }
    }

    /// The specimen as the next run should have it.
    pub fn current(&self) -> String {
        let mut t = if self.softened.is_some() {
            soften(&self.text).unwrap_or_else(|| self.text.clone())
        } else {
            self.text.clone()
        };
        for (sk, why, _) in &self.skips {
            t = apply(&t, sk, why);
        }
        t
    }

    /// Takes a failed run's errors; true when there is something new to try.
    pub fn learn(&mut self, errors: &[SpecimenProblem]) -> bool {
        // Opening errors in a run that already had the simplified author list skip it.
        let tried_soft = self.softened.is_some();
        let mut added = false;
        for e in errors {
            let Some((f, line)) = e.at.as_deref().and_then(|a| a.rsplit_once(':')) else {
                continue;
            };
            let Ok(line) = line.parse::<usize>() else {
                continue;
            };
            if f != self.file {
                continue;
            }
            let Some(sk) = skip_for(&self.text, line) else {
                continue;
            };
            if self.skips.iter().any(|(s, _, _)| *s == sk) {
                continue;
            }
            let why = e
                .message
                .split(" (l.")
                .next()
                .unwrap_or(&e.message)
                .trim()
                .to_string();
            let in_opening = match &sk {
                Skip::Line(_) => true,
                Skip::Part(p) => p.name == "opening",
            };
            if in_opening && !tried_soft {
                if self.softened.is_none() && soften(&self.text).is_some() {
                    self.softened = Some(SpecimenProblem {
                        page: e.page,
                        at: e.at.clone(),
                        message: format!("author list: \\and and \\thanks left out ({why})"),
                    });
                    added = true;
                    continue;
                }
                if self.softened.is_some() {
                    // the simplified opening gets a run of its own first
                    continue;
                }
            }
            self.skips.push((
                sk.clone(),
                why.clone(),
                SpecimenProblem {
                    page: e.page,
                    at: e.at.clone(),
                    message: format!("{}: {why}", sk.label()),
                },
            ));
            added = true;
        }
        added
    }

    /// What was left out, for the result.
    pub fn skipped(&self) -> Vec<SpecimenProblem> {
        self.softened
            .iter()
            .cloned()
            .chain(self.skips.iter().map(|(_, _, p)| p.clone()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: &str = "% Specimen: t\n\\usepackage{x}\n\\title{T}\n\\begin{document}\n\\maketitle\n\\begin{abstract}\nA\n\\end{abstract}\n\n\\section{Method}\nB\n\\section*{Results \\& {more}}\nC\n% specimen-part: Table\nD\n\\end{document}\n";

    #[test]
    fn splits_into_parts() {
        let p = parts(S);
        let names: Vec<_> = p.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["opening", "Method", "Results more", "Table"]);
        assert_eq!((p[0].first, p[0].last), (5, 9));
        assert_eq!((p[1].first, p[1].last), (10, 11));
        assert_eq!((p[3].first, p[3].last), (14, 15));
    }

    #[test]
    fn picks_what_to_skip() {
        assert_eq!(skip_for(S, 2), Some(Skip::Line(2)));
        assert_eq!(skip_for(S, 1), None);
        assert_eq!(skip_for(S, 4), None);
        assert_eq!(skip_for(S, 16), None);
        assert_eq!(skip_for(S, 99), None);
        match skip_for(S, 11) {
            Some(Skip::Part(p)) => assert_eq!(p.name, "Method"),
            o => panic!("{o:?}"),
        }
    }

    #[test]
    fn softens_author_lists() {
        let t = "\\author{Ada\\thanks{Corr {x}.} \\and Ben \\and\nChen\\thanks{Now at Y.}}\n\\begin{document}\n\\maketitle\n\\section{A}\nB \\and C\n\\end{document}\n";
        let s = soften(t).unwrap();
        assert!(s.starts_with("\\author{Ada, Ben,\nChen}\n"), "{s}");
        assert!(s.contains("B \\and C"));
        assert_eq!(s.lines().count(), t.lines().count());
        assert_eq!(soften(&s), None);
    }

    #[test]
    fn applies_skips_keeping_lines() {
        let s = skip_for(S, 11).unwrap();
        let out = apply(S, &s, "Undefined control sequence. (l.11 \\foo{#1})");
        assert_eq!(out.lines().count(), S.lines().count());
        assert!(out.contains(
            "\\SpecimenSkipped{Method}{Undefined control sequence. (l.11 foo 1 )}\n%\n\\section*"
        ));
        let out = apply(S, &Skip::Line(2), "x");
        assert!(out.contains("\n% skipped by TeX dojo: \\usepackage{x}\n"));
        // the parts are the same after a skip, so later rounds line up
        assert_eq!(parts(&out), parts(S));
    }
    fn err(at: &str, msg: &str) -> SpecimenProblem {
        SpecimenProblem {
            page: Some(1),
            at: Some(at.into()),
            message: msg.into(),
        }
    }

    #[test]
    fn degrades_run_by_run() {
        let t = "\\author{A \\and B}\n\\begin{document}\n\\maketitle\n\\section{One}\nx\n\\section{Two}\ny\n\\end{document}\n";
        let mut d = Degrader::new("s.tex", t);
        assert_eq!(d.current(), t);
        // an error in the class, one at \end{document}: nothing to do
        assert!(!d.learn(&[err("twocol.cls:4", "Undefined"), err("s.tex:8", "x")]));
        // title block and section Two fail: soften first, skip Two
        assert!(d.learn(&[
            err("s.tex:3", "Misplaced \\cr. (l.3 \\maketitle)"),
            err("s.tex:7", "Undefined control sequence. (l.7 y)")
        ]));
        let c = d.current();
        assert!(c.starts_with("\\author{A, B}\n"), "{c}");
        assert!(
            c.contains("\\SpecimenSkipped{Two}{Undefined control sequence.}\n%\n\\end{document}"),
            "{c}"
        );
        // the title block still fails: now it is skipped
        assert!(d.learn(&[err("s.tex:3", "Misplaced \\cr.")]));
        assert!(d
            .current()
            .contains("\\begin{document}\n\\SpecimenSkipped{opening}"));
        // the same error again: nothing new
        assert!(!d.learn(&[err("s.tex:3", "Misplaced \\cr.")]));
        let s = d.skipped();
        assert_eq!(s.len(), 3);
        assert!(s[0].message.starts_with("author list"));
        assert_eq!(s[1].message, "Two: Undefined control sequence.");
        assert_eq!(s[2].message, "opening: Misplaced \\cr.");
    }
}
