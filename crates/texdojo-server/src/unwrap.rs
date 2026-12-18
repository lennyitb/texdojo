//! Joins prose lines that agents hard-wrap in `.tex` files.
//!
//! Models tend to break LaTeX prose at 70-80 columns. The editor always soft-wraps,
//! so those breaks only make the source harder to edit and diffs noisier. When an
//! agent's change is committed (a chat turn or an MCP call), the lines it added are
//! joined back into one line per paragraph.
//!
//! The join must never change the PDF. Inside a paragraph TeX reads an end of line
//! as one space, drops a line's leading spaces and its trailing ones, so
//! `a␠␠\n␠␠b` and `a b` give the same tokens. That holds wherever `^^M` keeps its
//! normal catcode and the line holds no comment, so a break is joined only when:
//!
//! - both lines were added by the agent (the owner's own breaks are never touched,
//!   except when the owner asks: [`unwrap_range`], the editor's `:Unwrap`),
//! - both are prose: in the document body, inside environments known to hold
//!   running text (not verbatim, code, tables, math displays, pictures or anything
//!   unknown), and neither begins or ends an environment or a display,
//! - the first line has no comment, doesn't end in `\\`, `\par` or a lone `\`, and
//!   isn't a structural command such as `\section{…}` on its own,
//! - the second line doesn't start with a structural command, `%`, `&`, a brace or
//!   a bracket,
//! - and the file never changes catcodes or line-end handling.
//!
//! [`same_tokens`] checks each result again before it is used.

use std::collections::HashSet;

/// Environments that hold running text: a break inside them is only a space.
const PROSE_ENVS: &[&str] = &[
    "document",
    "itemize",
    "enumerate",
    "description",
    "compactitem",
    "compactenum",
    "quote",
    "quotation",
    "abstract",
    "center",
    "flushleft",
    "flushright",
    "minipage",
    "figure",
    "figure*",
    "table",
    "table*",
    "marginfigure",
    "margintable",
    "wrapfigure",
    "proof",
    "theorem",
    "lemma",
    "corollary",
    "proposition",
    "conjecture",
    "definition",
    "remark",
    "remarks",
    "example",
    "examples",
    "exercise",
    "problem",
    "solution",
    "note",
    "notes",
    "claim",
    "fact",
    "observation",
    "question",
    "answer",
    "hypothesis",
    "assumption",
    "frame",
    "block",
    "alertblock",
    "exampleblock",
    "column",
    "columns",
    "multicols",
    "multicols*",
    "tcolorbox",
    "mdframed",
    "framed",
    "shaded",
    "fullwidth",
    "small",
    "footnotesize",
    "large",
];

/// Commands that read part of the line verbatim: a line using one is left alone.
const VERBATIM_CMDS: &[&str] = &[
    "verb",
    "Verb",
    "lstinline",
    "mintinline",
    "inputminted",
    "path",
    "url",
    "href",
];

/// Commands that change how lines are read: a file using one is left alone.
const CATCODE_CMDS: &[&str] = &[
    "catcode",
    "obeylines",
    "obeyspaces",
    "endlinechar",
    "ExplSyntaxOn",
    "DefineVerbatimEnvironment",
    "lstnewenvironment",
    "newminted",
    "newmintedfile",
    "VerbatimEnvironment",
];

/// Commands that run inside a sentence: a prose line can start with one.
const INLINE_CMDS: &[&str] = &[
    "emph",
    "textbf",
    "textit",
    "texttt",
    "textsc",
    "textsf",
    "textrm",
    "textup",
    "textsl",
    "textmd",
    "textnormal",
    "underline",
    "uline",
    "textsuperscript",
    "textsubscript",
    "cite",
    "citep",
    "citet",
    "citealt",
    "citeauthor",
    "citeyear",
    "parencite",
    "textcite",
    "autocite",
    "footcite",
    "ref",
    "eqref",
    "cref",
    "Cref",
    "autoref",
    "pageref",
    "nameref",
    "vref",
    "footnote",
    "sidenote",
    "marginnote",
    "mbox",
    "hbox",
    "ensuremath",
    "enquote",
    "ldots",
    "dots",
    "textellipsis",
    "LaTeX",
    "TeX",
    "LuaLaTeX",
    "XeLaTeX",
    "BibTeX",
    "eg",
    "ie",
    "etc",
    "si",
    "SI",
    "qty",
    "num",
    "unit",
    "ang",
    "SIrange",
    "numrange",
    "qtyrange",
    "ce",
    "gls",
    "Gls",
    "glspl",
    "Glspl",
    "acrshort",
    "acrlong",
    "acrfull",
    "ac",
    "Ac",
    "acp",
    "acs",
    "acl",
    "textendash",
    "textemdash",
    "textquoteleft",
    "textquoteright",
    "textdegree",
    "textpm",
    "times",
    "alpha",
    "beta",
    "gamma",
    "delta",
    "mu",
    "pi",
    "sigma",
    "lambda",
    "theta",
    "omega",
    "today",
    "thepage",
    "newblock",
    "hl",
    "st",
    "sout",
    "textcolor",
    "color",
    "nth",
];

/// Commands that may start a line that continues on the next one.
const LEAD_CMDS: &[&str] = &["item", "noindent", "indent", "bibitem"];

/// Joins the hard-wrapped prose lines among those `new` adds to `old` (None for a
/// new file). Returns the joined text, or None when nothing is joined or the file
/// is not one it handles.
pub fn unwrap_tex(old: Option<&str>, new: &str) -> Option<String> {
    if new.contains('\r') || file_changes_catcodes(new) {
        return None;
    }
    let n = new.split('\n').count();
    let added = added_lines(old, new, n)?;
    join_marked(new, &added).map(|(text, _)| text)
}

/// Joins the hard-wrapped prose lines from line `from` to line `to` (1-based,
/// inclusive; the whole file when None), the owner's lines included, with the same
/// rules as [`unwrap_tex`]: the PDF doesn't change. Returns the joined text and the
/// number of line breaks removed, or None when nothing is joined.
pub fn unwrap_range(text: &str, range: Option<(usize, usize)>) -> Option<(String, usize)> {
    if text.contains('\r') || file_changes_catcodes(text) {
        return None;
    }
    let n = text.split('\n').count();
    let (from, to) = range.unwrap_or((1, n));
    let marked: Vec<bool> = (1..=n).map(|l| l >= from && l <= to).collect();
    join_marked(text, &marked)
}

/// Joins consecutive marked prose lines that may be joined; checks the result keeps
/// TeX's tokens. Returns the text and the number of breaks removed.
fn join_marked(new: &str, marked: &[bool]) -> Option<(String, usize)> {
    let lines: Vec<&str> = new.split('\n').collect();
    let prose = prose_lines(&lines);
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut i = 0;
    while i < lines.len() {
        let mut cur = lines[i].trim_end().to_string();
        let mut last = i;
        while last + 1 < lines.len()
            && marked[last]
            && marked[last + 1]
            && prose[last]
            && prose[last + 1]
            && can_continue(lines[last])
            && can_join(lines[last + 1])
        {
            cur.push(' ');
            cur.push_str(lines[last + 1].trim());
            last += 1;
        }
        if last == i {
            // keep an untouched line byte for byte
            out.push(lines[i].to_string());
        } else {
            out.push(cur);
        }
        i = last + 1;
    }
    let joins = lines.len() - out.len();
    if joins == 0 {
        return None;
    }
    let result = out.join("\n");
    same_tokens(new, &result).then_some((result, joins))
}

/// Which lines of `new` the change added: all of them for a new file.
pub(crate) fn added_lines(old: Option<&str>, new: &str, n: usize) -> Option<Vec<bool>> {
    let Some(old) = old else {
        return Some(vec![true; n]);
    };
    let mut added = vec![false; n];
    let mut opts = git2::DiffOptions::new();
    opts.context_lines(0);
    let patch =
        git2::Patch::from_buffers(old.as_bytes(), None, new.as_bytes(), None, Some(&mut opts))
            .ok()?;
    for h in 0..patch.num_hunks() {
        let count = patch.num_lines_in_hunk(h).ok()?;
        for l in 0..count {
            let line = patch.line_in_hunk(h, l).ok()?;
            if line.origin() == '+' {
                if let Some(no) = line.new_lineno() {
                    if let Some(a) = added.get_mut(no as usize - 1) {
                        *a = true;
                    }
                }
            }
        }
    }
    Some(added)
}

/// For each line: true when it sits in running text and changes no environment.
pub(crate) fn prose_lines(lines: &[&str]) -> Vec<bool> {
    let prose_envs: HashSet<&str> = PROSE_ENVS.iter().copied().collect();
    let has_body = lines
        .iter()
        .any(|l| code_part(l).contains("\\begin{document}"));
    let mut in_body = !has_body;
    let mut stack: Vec<String> = Vec::new();
    let mut display = false;
    let mut out = Vec::with_capacity(lines.len());
    for line in lines {
        let code = code_part(line);
        let region_ok =
            in_body && !display && stack.iter().all(|e| prose_envs.contains(e.as_str()));
        let mut changes = false;
        for (kind, name) in env_marks(code) {
            changes = true;
            if kind == "begin" {
                if name == "document" {
                    in_body = true;
                }
                stack.push(name);
            } else {
                if let Some(pos) = stack.iter().rposition(|e| *e == name) {
                    stack.truncate(pos);
                }
                if name == "document" {
                    in_body = false;
                }
            }
        }
        let toggles = code.matches("$$").count() % 2 == 1;
        if toggles {
            display = !display;
        }
        let (opens, closes) = (has_symbol(code, '['), has_symbol(code, ']'));
        if opens || closes || code.contains("$$") {
            changes = true;
            if opens && !closes {
                display = true;
            } else if closes && !opens {
                display = false;
            }
        }
        let verbatim = commands(code).any(|c| VERBATIM_CMDS.contains(&c));
        out.push(region_ok && !changes && !verbatim && !display);
    }
    out
}

/// True when a break after this line can be joined.
fn can_continue(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty() || code_part(line).len() != line.len() {
        return false; // blank, or holds a comment
    }
    if t.ends_with('\\') || ends_with_break(t) {
        return false;
    }
    match first_command(t) {
        None => true,
        Some(c) if INLINE_CMDS.contains(&c) || LEAD_CMDS.contains(&c) => true,
        // a structural command whose argument runs on, like `\caption{Long`
        Some(_) => brace_depth(t) > 0,
    }
}

/// True when this line can be joined onto the one before.
fn can_join(line: &str) -> bool {
    let t = line.trim();
    let Some(first) = t.chars().next() else {
        return false;
    };
    if matches!(first, '%' | '&' | '{' | '}' | '[' | ']') {
        return false;
    }
    if first == '\\' {
        if t.starts_with("\\(") || t.starts_with("\\,") || t.starts_with("\\ ") {
            return true;
        }
        return match first_command(t) {
            Some(c) => INLINE_CMDS.contains(&c),
            None => {
                // a control symbol like \% or \&
                matches!(t[1..].chars().next(), Some('%' | '&' | '$' | '#' | '_'))
            }
        };
    }
    true
}

/// Ends in a forced break: `\\`, `\\*`, `\\[2pt]`, `\newline`, `\linebreak`, `\par`.
fn ends_with_break(t: &str) -> bool {
    let mut s = t;
    if s.ends_with(']') {
        if let Some(open) = s.rfind('[') {
            s = s[..open].trim_end();
        }
    }
    let s = s.strip_suffix('*').unwrap_or(s);
    s.ends_with("\\\\")
        || [
            "\\newline",
            "\\linebreak",
            "\\par",
            "\\break",
            "\\pagebreak",
            "\\newpage",
        ]
        .iter()
        .any(|b| s.ends_with(b))
}

/// True when the code holds the control symbol `\c` (so `\[` but not `\\[2pt]`).
fn has_symbol(code: &str, c: char) -> bool {
    let mut escaped = false;
    for ch in code.chars() {
        if escaped {
            if ch == c {
                return true;
            }
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        }
    }
    false
}

/// The name of the control word a trimmed line starts with.
fn first_command(t: &str) -> Option<&str> {
    let rest = t.strip_prefix('\\')?;
    let end = rest
        .find(|c: char| !c.is_ascii_alphabetic() && c != '@')
        .unwrap_or(rest.len());
    (end > 0).then(|| &rest[..end])
}

/// The control words in some code.
fn commands(code: &str) -> impl Iterator<Item = &str> {
    code.match_indices('\\').filter_map(move |(i, _)| {
        let rest = &code[i + 1..];
        let end = rest
            .find(|c: char| !c.is_ascii_alphabetic())
            .unwrap_or(rest.len());
        (end > 0).then(|| &rest[..end])
    })
}

/// `{` minus `}` (unescaped) in a line.
fn brace_depth(t: &str) -> i32 {
    let mut depth = 0;
    let mut escaped = false;
    for c in t.chars() {
        match c {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '{' => depth += 1,
            '}' => depth -= 1,
            _ => {}
        }
    }
    depth
}

/// The line up to its comment (an unescaped `%`).
pub(crate) fn code_part(line: &str) -> &str {
    let mut escaped = false;
    for (i, c) in line.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '%' => return &line[..i],
            _ => {}
        }
    }
    line
}

/// The `\begin{x}` and `\end{x}` in some code, in order.
fn env_marks(code: &str) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    let mut rest = code;
    loop {
        let b = rest.find("\\begin");
        let e = rest.find("\\end");
        let (at, kind, len) = match (b, e) {
            (Some(b), Some(e)) if b < e => (b, "begin", 6),
            (Some(b), None) => (b, "begin", 6),
            (_, Some(e)) => (e, "end", 4),
            (None, None) => break,
        };
        rest = &rest[at + len..];
        let r = rest.trim_start();
        if let Some(r) = r.strip_prefix('{') {
            if let Some(close) = r.find('}') {
                out.push((kind, r[..close].trim().to_string()));
                rest = &r[close + 1..];
                continue;
            }
        }
        // `\begin` without a name, or a longer word such as \endgroup
        out.push((kind, "?".to_string()));
    }
    out
}

/// True when the file changes how TeX reads lines anywhere (outside comments).
fn file_changes_catcodes(text: &str) -> bool {
    text.split('\n')
        .any(|l| commands(code_part(l)).any(|c| CATCODE_CMDS.contains(&c)))
}

/// The tokens TeX reads in running text, roughly: every whitespace run holding at
/// most one line end is one space, a run with a blank line is a paragraph break,
/// and spaces at the ends of the text don't count. A join must keep these equal.
pub fn same_tokens(a: &str, b: &str) -> bool {
    squash(a) == squash(b)
}

fn squash(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut ws_newlines: Option<usize> = None;
    for c in s.chars() {
        if c == ' ' || c == '\t' || c == '\n' {
            let n = ws_newlines.get_or_insert(0);
            if c == '\n' {
                *n += 1;
            }
            continue;
        }
        if let Some(n) = ws_newlines.take() {
            if !out.is_empty() {
                out.push_str(if n >= 2 { "\n\n" } else { " " });
            }
        }
        out.push(c);
    }
    out
}

/// True for a file the unwrap looks at: `.tex` sources, not snippet boards.
pub fn handles_path(path: &str) -> bool {
    path.ends_with(".tex") && !path.starts_with(".snippets/") && !path.contains("/.")
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOC: &str = "\\documentclass{article}\n\\begin{document}\n";

    fn run(body: &str) -> String {
        let text = format!("{DOC}{body}\\end{{document}}\n");
        unwrap_tex(None, &text)
            .unwrap_or(text)
            .strip_prefix(DOC)
            .unwrap()
            .strip_suffix("\\end{document}\n")
            .unwrap()
            .to_string()
    }

    #[test]
    fn joins_a_wrapped_paragraph() {
        assert_eq!(
            run("This is a long sentence that\n  an agent broke at seventy\ncolumns.\n\nNext one.\n"),
            "This is a long sentence that an agent broke at seventy columns.\n\nNext one.\n"
        );
    }

    #[test]
    fn keeps_intentional_breaks() {
        let body = "\\section{Intro}\nText starts here\nand runs on.\n\\begin{itemize}\n\\item One that\nwraps.\n\\item Two\n\\end{itemize}\nLine one\\\\\nline two\nA comment % here\nafter it\n\\[\nx = 1\n\\]\nthen\n\\label{x}\nend\n";
        assert_eq!(
            run(body),
            "\\section{Intro}\nText starts here and runs on.\n\\begin{itemize}\n\\item One that wraps.\n\\item Two\n\\end{itemize}\nLine one\\\\\nline two A comment % here\nafter it\n\\[\nx = 1\n\\]\nthen\n\\label{x}\nend\n"
        );
    }

    #[test]
    fn leaves_verbatim_math_and_tables() {
        for env in [
            "verbatim",
            "lstlisting",
            "minted",
            "tabular",
            "align",
            "equation",
            "tikzpicture",
            "myenv",
        ] {
            let body = format!("\\begin{{{env}}}\nsome text\nmore text\n\\end{{{env}}}\n");
            assert_eq!(run(&body), body, "{env}");
        }
    }

    #[test]
    fn joins_inline_commands_and_captions() {
        assert_eq!(
            run("as shown by\n\\cite{x} and\n\\emph{this}.\n\\caption{A long caption\nthat wraps.}\n"),
            "as shown by \\cite{x} and \\emph{this}.\n\\caption{A long caption that wraps.}\n"
        );
    }

    #[test]
    fn only_lines_the_change_added() {
        let old = format!("{DOC}Owner wrapped\nthis on purpose.\n\\end{{document}}\n");
        let new = format!(
            "{DOC}Owner wrapped\nthis on purpose.\n\nAgent text that\nis wrapped.\n\\end{{document}}\n"
        );
        let got = unwrap_tex(Some(&old), &new).unwrap();
        assert_eq!(
            got,
            format!(
                "{DOC}Owner wrapped\nthis on purpose.\n\nAgent text that is wrapped.\n\\end{{document}}\n"
            )
        );
        assert_eq!(unwrap_tex(Some(&got), &got), None);
    }

    #[test]
    fn skips_preamble_and_catcode_files() {
        let text = "\\documentclass{article}\n\\title{A long\ntitle}\n\\begin{document}\nx\n\\end{document}\n";
        assert_eq!(unwrap_tex(None, text), None);
        let text = "\\begin{document}\n\\catcode`\\^^M=13\na\nb\n\\end{document}\n";
        assert_eq!(unwrap_tex(None, text), None);
        assert!(!handles_path(".snippets/fig.tex"));
        assert!(handles_path("chapters/intro.tex"));
        assert!(!handles_path("class.cls"));
    }

    #[test]
    fn keeps_verb_lines_and_display_dollars() {
        let body = "use \\verb|x|\nhere\n$$\na\nb\n$$\n";
        assert_eq!(run(body), body);
    }

    #[test]
    fn range_joins_the_owners_lines_only_inside_it() {
        let text = format!("{DOC}One\ntwo\nthree\n\nFour\nfive\n\\end{{document}}\n");
        let (all, n) = unwrap_range(&text, None).unwrap();
        assert_eq!(
            all,
            format!("{DOC}One two three\n\nFour five\n\\end{{document}}\n")
        );
        assert_eq!(n, 3);
        // lines 3-4 of the file are "One" and "two"
        let (part, n) = unwrap_range(&text, Some((3, 4))).unwrap();
        assert_eq!(
            part,
            format!("{DOC}One two\nthree\n\nFour\nfive\n\\end{{document}}\n")
        );
        assert_eq!(n, 1);
        assert_eq!(unwrap_range(&text, Some((5, 5))), None);
        assert_eq!(unwrap_range(&all, None), None);
    }
}
