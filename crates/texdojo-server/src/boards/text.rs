//! The text side of snippet boards: board files and their link line, finding a linked
//! figure in the document again, seeding a board from it and promoting a variant back.
//! Pure functions over strings, so the REST API, MCP and session commands share them.

use sha2::{Digest, Sha256};
use texdojo_api::{BoardLink, BOARDS_DIR};

/// The link line a linked board starts with.
pub const LINK_PREFIX: &str = "% texdojo-board:";
/// The line recording the last promotion.
pub const PROMOTED_PREFIX: &str = "% texdojo-promoted:";

/// Floats: a board made from one holds its body; promoting keeps caption, label, placement.
const FLOATS: &[&str] = &[
    "figure",
    "figure*",
    "marginfigure",
    "table",
    "table*",
    "margintable",
    "wrapfigure",
    "sidewaysfigure",
];
/// Other environments a board can be made from: the whole environment is the snippet.
const WHOLE: &[&str] = &[
    "equation",
    "equation*",
    "align",
    "align*",
    "gather",
    "gather*",
    "multline",
    "multline*",
    "flalign",
    "flalign*",
    "tikzpicture",
    "circuitikz",
];

fn tracked(env: &str) -> bool {
    FLOATS.contains(&env) || WHOLE.contains(&env)
}

pub fn is_float(env: &str) -> bool {
    FLOATS.contains(&env)
}

/// `.snippets/<name>.tex`.
pub fn board_path(name: &str) -> String {
    format!("{BOARDS_DIR}/{name}.tex")
}

/// The board name of a path in `.snippets/`, if it is a board file.
pub fn name_of_path(path: &str) -> Option<&str> {
    let rest = path.strip_prefix(BOARDS_DIR)?.strip_prefix('/')?;
    let name = rest.strip_suffix(".tex")?;
    valid_name(name).then_some(name)
}

/// 1-40 characters of a-z, 0-9 and `-`, not starting with `-`.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 40
        && !name.starts_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// A board name from free text (a label like `fig:Sweep_2` becomes `sweep-2`).
pub fn slugify(text: &str) -> String {
    let t = text
        .split_once(':')
        .map(|(_, r)| r)
        .filter(|r| !r.is_empty())
        .unwrap_or(text);
    let mut out = String::new();
    for c in t.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let out = out.trim_matches('-');
    let mut out: String = out.chars().take(40).collect();
    while out.ends_with('-') {
        out.pop();
    }
    out
}

// ------------------------------------------------------------------ link line

fn quote(v: &str) -> String {
    if v.is_empty() || v.contains(char::is_whitespace) || v.contains('"') {
        format!("\"{}\"", v.replace('"', "'"))
    } else {
        v.to_string()
    }
}

/// `key=value` pairs, values optionally in double quotes.
fn pairs(s: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = s.trim();
    while !rest.is_empty() {
        let Some(eq) = rest.find('=') else { break };
        let key = rest[..eq].trim().to_string();
        rest = &rest[eq + 1..];
        let value;
        if let Some(r) = rest.strip_prefix('"') {
            let end = r.find('"').unwrap_or(r.len());
            value = r[..end].to_string();
            rest = r.get(end + 1..).unwrap_or("");
        } else {
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            value = rest[..end].to_string();
            rest = &rest[end..];
        }
        out.push((key, value));
        rest = rest.trim_start();
    }
    out
}

/// The link a board's first lines record, if it is linked.
pub fn parse_link(board: &str) -> Option<BoardLink> {
    let mut link: Option<BoardLink> = None;
    let mut promoted = None;
    for l in board.lines().take(5) {
        if let Some(rest) = l.strip_prefix(LINK_PREFIX) {
            let mut b = BoardLink::default();
            for (k, v) in pairs(rest) {
                match k.as_str() {
                    "file" => b.file = v,
                    "label" => b.label = Some(v).filter(|v| !v.is_empty()),
                    "env" => b.env = v,
                    "line" => b.line = v.parse().unwrap_or(0),
                    "end" => b.end_line = v.parse().ok(),
                    "hash" => b.hash = v,
                    _ => {}
                }
            }
            if !b.file.is_empty() && !b.env.is_empty() {
                link = Some(b);
            }
        } else if let Some(rest) = l.strip_prefix(PROMOTED_PREFIX) {
            promoted = Some(rest.trim().to_string()).filter(|p| !p.is_empty());
        }
    }
    link.map(|mut l| {
        l.promoted = promoted;
        l
    })
}

/// The link line (and the promoted line, when there is one) for `link`.
pub fn link_lines(link: &BoardLink) -> String {
    let mut s = format!("{LINK_PREFIX} file={}", quote(&link.file));
    if let Some(l) = &link.label {
        s.push_str(&format!(" label={}", quote(l)));
    }
    s.push_str(&format!(" env={} line={}", quote(&link.env), link.line));
    if let Some(e) = link.end_line {
        s.push_str(&format!(" end={e}"));
    }
    s.push_str(&format!(" hash={}\n", link.hash));
    if let Some(p) = &link.promoted {
        s.push_str(&format!("{PROMOTED_PREFIX} {p}\n"));
    }
    s
}

/// `board` with its link lines replaced by `link`'s.
pub fn set_link(board: &str, link: &BoardLink) -> String {
    let mut out = link_lines(link);
    let mut head = true;
    for l in board.split_inclusive('\n') {
        if head && (l.starts_with(LINK_PREFIX) || l.starts_with(PROMOTED_PREFIX)) {
            continue;
        }
        head = false;
        out.push_str(l);
    }
    out
}

// ------------------------------------------------------------------ hashing

/// Hash of a body: whitespace at line ends and blank lines don't count.
pub fn body_hash(text: &str) -> String {
    let norm: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    hex::encode(Sha256::digest(norm.join("\n").as_bytes()))[..8].to_string()
}

// ------------------------------------------------------------------ environments

/// The part of a line before an unescaped `%`.
fn code(line: &str) -> &str {
    let b = line.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            b'%' => return &line[..i],
            _ => i += 1,
        }
    }
    line
}

/// `\begin{x}` / `\end{x}` occurrences in a line: (is_begin, env).
fn env_marks(line: &str) -> Vec<(bool, String)> {
    let c = code(line);
    let mut out = Vec::new();
    let mut i = 0;
    while i < c.len() {
        let rest = &c[i..];
        let (begin, skip) = if rest.starts_with("\\begin{") {
            (true, 7)
        } else if rest.starts_with("\\end{") {
            (false, 5)
        } else {
            i += rest.chars().next().map(char::len_utf8).unwrap_or(1);
            continue;
        };
        let after = &rest[skip..];
        if let Some(close) = after.find('}') {
            out.push((begin, after[..close].trim().to_string()));
            i += skip + close + 1;
        } else {
            break;
        }
    }
    out
}

/// A tracked environment: its name and its `\begin` and `\end` lines (from 0).
#[derive(Debug, Clone, PartialEq)]
pub struct Span {
    pub env: String,
    pub begin: usize,
    pub end: usize,
}

pub fn spans(text: &str) -> Vec<Span> {
    let mut open: Vec<(String, usize)> = Vec::new();
    let mut out = Vec::new();
    for (i, l) in text.lines().enumerate() {
        for (begin, env) in env_marks(l) {
            if !tracked(&env) {
                continue;
            }
            if begin {
                open.push((env, i));
            } else if let Some(pos) = open.iter().rposition(|(e, _)| *e == env) {
                let (env, b) = open.remove(pos);
                open.truncate(pos);
                out.push(Span {
                    env,
                    begin: b,
                    end: i,
                });
            }
        }
    }
    out.sort_by_key(|s| s.begin);
    out
}

/// The span a board is made from around line `at` (from 0): the outermost float holding
/// it, else the outermost other environment.
fn around(spans: &[Span], at: usize) -> Option<Span> {
    let holding: Vec<&Span> = spans
        .iter()
        .filter(|s| s.begin <= at && at <= s.end)
        .collect();
    let pick = |f: &dyn Fn(&Span) -> bool| {
        holding
            .iter()
            .filter(|s| f(s))
            .min_by_key(|s| s.begin)
            .map(|s| (*s).clone())
    };
    pick(&|s| is_float(&s.env)).or_else(|| pick(&|_| true))
}

/// The line (from 0) holding `\label{label}` outside comments.
fn label_line(text: &str, label: &str) -> Option<usize> {
    let needle = format!("\\label{{{label}}}");
    text.lines().position(|l| code(l).contains(&needle))
}

/// First `\label{...}` in lines `from..=to`.
fn first_label(lines: &[&str], from: usize, to: usize) -> Option<String> {
    for l in &lines[from..=to.min(lines.len().saturating_sub(1))] {
        let c = code(l);
        if let Some(i) = c.find("\\label{") {
            let rest = &c[i + 7..];
            if let Some(e) = rest.find('}') {
                return Some(rest[..e].to_string());
            }
        }
    }
    None
}

fn brace_depth(s: &str) -> i32 {
    let mut d = 0;
    let b = code(s).as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\\' => {
                i += 2;
                continue;
            }
            b'{' => d += 1,
            b'}' => d -= 1,
            _ => {}
        }
        i += 1;
    }
    d
}

/// A figure found in a file: what a board shows and what promoting replaces.
#[derive(Debug, Clone, PartialEq)]
pub struct Region {
    pub env: String,
    /// First and last line (from 0) of the environment or the line range.
    pub begin: usize,
    pub end: usize,
    /// For floats: the body lines (from 0) that promoting replaces, first and last.
    /// `None` when the float has no body yet. For others: `begin..=end`.
    pub body: Option<(usize, usize)>,
    /// Caption, label and `\centering` lines inside the body range: kept on promote.
    pub kept_inside: Vec<usize>,
    /// The float's body is one `\input{x}`: the file it loads.
    pub input: Option<String>,
    /// The body text, dedented (for an `\input`, filled in by the caller).
    pub text: String,
    /// The indentation the body had.
    pub indent: String,
    pub label: Option<String>,
}

fn leading_ws(l: &str) -> &str {
    &l[..l.len() - l.trim_start().len()]
}

/// Removes the common indentation of non-blank lines; returns it too.
pub fn dedent(lines: &[&str]) -> (String, String) {
    let indent = lines
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| leading_ws(l))
        .min_by_key(|w| w.len())
        .unwrap_or("")
        .to_string();
    let mut out = String::new();
    for l in lines {
        out.push_str(l.strip_prefix(indent.as_str()).unwrap_or(l.trim_start()));
        out.push('\n');
    }
    (out, indent)
}

/// The `\input{x}` a body consists of, if that is all it is (comments and blank lines aside).
fn single_input(body: &[&str]) -> Option<String> {
    let real: Vec<&str> = body
        .iter()
        .map(|l| code(l).trim())
        .filter(|l| !l.is_empty())
        .collect();
    if real.len() != 1 {
        return None;
    }
    let l = real[0];
    let rest = l.strip_prefix("\\input{")?;
    let end = rest.find('}')?;
    if !rest[end + 1..].trim().is_empty() {
        return None;
    }
    let mut p = rest[..end].trim().to_string();
    if !p.ends_with(".tex") && !p.rsplit('/').next().unwrap_or("").contains('.') {
        p.push_str(".tex");
    }
    texdojo_api::safe_rel_path(&p).map(|r| texdojo_api::wire_path(&r))
}

/// Builds the region of `span` in `text`.
fn region_of(text: &str, span: &Span) -> Region {
    let lines: Vec<&str> = text.lines().collect();
    let label = first_label(&lines, span.begin, span.end);
    if !is_float(&span.env) {
        let (t, indent) = dedent(&lines[span.begin..=span.end]);
        return Region {
            env: span.env.clone(),
            begin: span.begin,
            end: span.end,
            body: Some((span.begin, span.end)),
            kept_inside: vec![],
            input: None,
            text: t,
            indent,
            label,
        };
    }
    // Which inner lines are kept (caption, label, \centering), captions over several lines too.
    let mut kept = vec![false; lines.len()];
    let mut i = span.begin + 1;
    while i < span.end {
        let t = code(lines[i]).trim_start();
        if t.starts_with("\\caption") || t.starts_with("\\label") || t.starts_with("\\centering") {
            let mut depth = brace_depth(lines[i]);
            kept[i] = true;
            while depth > 0 && i + 1 < span.end {
                i += 1;
                kept[i] = true;
                depth += brace_depth(lines[i]);
            }
        }
        i += 1;
    }
    let body_lines: Vec<usize> = (span.begin + 1..span.end).filter(|i| !kept[*i]).collect();
    // leading and trailing blank lines are not part of the body
    let nonblank: Vec<usize> = body_lines
        .iter()
        .copied()
        .filter(|i| !lines[*i].trim().is_empty())
        .collect();
    let body = nonblank.first().zip(nonblank.last()).map(|(a, b)| (*a, *b));
    let (mut text_out, mut indent, mut kept_inside, mut input) =
        (String::new(), String::new(), vec![], None);
    if let Some((a, b)) = body {
        let inner: Vec<&str> = (a..=b).filter(|i| !kept[*i]).map(|i| lines[i]).collect();
        kept_inside = (a..=b).filter(|i| kept[*i]).collect();
        input = single_input(&inner);
        let (t, ind) = dedent(&inner);
        text_out = t;
        indent = ind;
    }
    Region {
        env: span.env.clone(),
        begin: span.begin,
        end: span.end,
        body,
        kept_inside,
        input,
        text: text_out,
        indent,
        label,
    }
}

fn lines_region(text: &str, begin: usize, end: usize) -> Option<Region> {
    let lines: Vec<&str> = text.lines().collect();
    if begin > end || end >= lines.len() {
        return None;
    }
    let (t, indent) = dedent(&lines[begin..=end]);
    Some(Region {
        env: "lines".into(),
        begin,
        end,
        body: Some((begin, end)),
        kept_inside: vec![],
        input: None,
        text: t,
        indent,
        label: None,
    })
}

/// What to make a new board from.
pub enum Seed<'a> {
    Label(&'a str),
    /// A line (from 1).
    Line(u32),
    /// Lines from..=to (from 1).
    Lines(u32, u32),
}

/// Finds what a new board is made from.
pub fn seed_region(text: &str, seed: Seed) -> Result<Region, String> {
    let sp = spans(text);
    match seed {
        Seed::Label(l) => {
            let at = label_line(text, l).ok_or_else(|| format!("no \\label{{{l}}} in the file"))?;
            around(&sp, at)
                .map(|s| region_of(text, &s))
                .ok_or_else(|| format!("\\label{{{l}}} is not inside a figure, table or equation"))
        }
        Seed::Line(n) => {
            let at = n.saturating_sub(1) as usize;
            around(&sp, at).map(|s| region_of(text, &s)).ok_or_else(|| {
                format!(
                    "line {n} is not inside a figure, table, equation or picture; \
                     give a line range to use plain lines"
                )
            })
        }
        Seed::Lines(a, b) => lines_region(text, a.max(1) as usize - 1, b.max(1) as usize - 1)
            .ok_or_else(|| format!("lines {a}-{b} are not in the file")),
    }
}

/// Finds a linked board's figure again: by label, else by its body's hash, else (for
/// environments) the nearest one of the same kind. The caller compares hashes to tell
/// whether it changed. `None` when nothing fits.
pub fn find_region(text: &str, link: &BoardLink) -> Option<Region> {
    let sp = spans(text);
    if link.env == "lines" {
        let len = link.end_line.unwrap_or(link.line).saturating_sub(link.line) as usize;
        let lines: Vec<&str> = text.lines().collect();
        // same length window with the same hash, nearest the recorded line first
        let mut starts: Vec<usize> = (0..lines.len().saturating_sub(len)).collect();
        let hint = link.line.saturating_sub(1) as usize;
        starts.sort_by_key(|s| s.abs_diff(hint));
        for s in starts {
            if let Some(r) = lines_region(text, s, s + len) {
                if body_hash(&r.text) == link.hash {
                    return Some(r);
                }
            }
        }
        return lines_region(text, hint, hint + len);
    }
    if let Some(l) = &link.label {
        if let Some(at) = label_line(text, l) {
            if let Some(s) = around(&sp, at) {
                return Some(region_of(text, &s));
            }
        }
    }
    let same: Vec<&Span> = sp.iter().filter(|s| s.env == link.env).collect();
    for s in &same {
        let r = region_of(text, s);
        if body_hash(&r.text) == link.hash {
            return Some(r);
        }
    }
    let hint = link.line.saturating_sub(1) as usize;
    same.iter()
        .min_by_key(|s| s.begin.abs_diff(hint))
        .map(|s| region_of(text, s))
}

/// A board's link for `region` in `file`; `body_text` is what the board's first variant
/// holds (the region's text, or the `\input` file's).
pub fn link_for(file: &str, region: &Region, body_text: &str) -> BoardLink {
    BoardLink {
        file: file.to_string(),
        label: region.label.clone(),
        env: region.env.clone(),
        line: region.begin as u32 + 1,
        end_line: (region.env == "lines").then_some(region.end as u32 + 1),
        hash: body_hash(body_text),
        promoted: None,
    }
}

/// A new board's text. `seed` = (link, first variant's body).
/// A board with no variants: it builds only the Current tile, the linked figure as the
/// document has it. The editor's Edit in place uses one to preview a figure in about a second.
pub fn live_board_text(link: &BoardLink) -> String {
    let what = link
        .label
        .clone()
        .unwrap_or_else(|| format!("the {} at line {} of {}", link.env, link.line, link.file));
    format!(
        "{}% Edit in place: this board has no variants. It builds {what} as the document has it,\n\
         % in about a second, while you edit the figure in the document itself.\n",
        link_lines(link)
    )
}

pub fn new_board_text(seed: Option<(&BoardLink, &str)>) -> String {
    match seed {
        Some((link, body)) => {
            let what = link
                .label
                .clone()
                .unwrap_or_else(|| format!("the {} at line {} of {}", link.env, link.line, link.file));
            let mut body = body.trim_end().to_string();
            body.push('\n');
            format!(
                "{}% Variants of {what}. Each \\snippet{{title}} line starts one; it ends at the next.\n\
                 % They build with the document's preamble, at the width the figure has there.\n\
                 % Lines before the first \\snippet are setup for every variant (\\usepackage works).\n\
                 \n\\snippet{{Original}}\n{body}",
                link_lines(link)
            )
        }
        None => "% Snippet board: each \\snippet{title} line starts a variant; it ends at the next.\n\
                 % Variants build with the document's preamble. Lines before the first \\snippet are\n\
                 % setup for every variant (\\usepackage works).\n\
                 \n\\snippet{First}\n\n"
            .to_string(),
    }
}

// ------------------------------------------------------------------ snippets in a board

/// A snippet of a board: title, its `\snippet` line (from 1) and its text (the lines
/// after the `\snippet` line, up to the next one, trailing blank lines dropped).
#[derive(Debug, Clone, PartialEq)]
pub struct Variant {
    pub title: String,
    pub line: u32,
    pub text: String,
}

pub fn variants(board: &str) -> Vec<Variant> {
    let found = crate::snippets::parse_source(board);
    let lines: Vec<&str> = board.lines().collect();
    found
        .iter()
        .enumerate()
        .map(|(i, (line, title))| {
            let from = *line as usize; // the line after \snippet, from 0
            let to = found
                .get(i + 1)
                .map(|n| n.0 as usize - 1)
                .unwrap_or(lines.len());
            let mut body: Vec<&str> = lines[from.min(lines.len())..to.min(lines.len())].to_vec();
            // a \snippet line can carry text after its title
            let first = lines[*line as usize - 1];
            if let Some(after) = after_title(first) {
                if !after.trim().is_empty() {
                    body.insert(0, after);
                }
            }
            while body.last().is_some_and(|l| l.trim().is_empty()) {
                body.pop();
            }
            let mut text = body.join("\n");
            if !text.is_empty() {
                text.push('\n');
            }
            Variant {
                title: title.clone(),
                line: *line,
                text,
            }
        })
        .collect()
}

/// What follows `\snippet[..]{title}` on its line.
fn after_title(line: &str) -> Option<&str> {
    let l = line.trim_start();
    let mut rest = l.strip_prefix("\\snippet")?.trim_start();
    if rest.starts_with('[') {
        rest = &rest[rest.find(']')? + 1..];
        rest = rest.trim_start();
    }
    let r = rest.strip_prefix('{')?;
    let mut depth = 1;
    for (j, c) in r.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&r[j + 1..]);
                }
            }
            _ => {}
        }
    }
    None
}

/// The variant `which` names: a title (exact, then case-insensitive) or a number from 1.
pub fn pick<'a>(vs: &'a [Variant], which: &str) -> Result<&'a Variant, String> {
    let w = which.trim();
    if let Some(v) = vs.iter().find(|v| v.title == w) {
        return Ok(v);
    }
    if let Some(v) = vs.iter().find(|v| v.title.eq_ignore_ascii_case(w)) {
        return Ok(v);
    }
    if let Ok(n) = w.parse::<usize>() {
        if n >= 1 && n <= vs.len() {
            return Ok(&vs[n - 1]);
        }
    }
    let titles: Vec<String> = vs
        .iter()
        .enumerate()
        .map(|(i, v)| {
            format!(
                "{}. {}",
                i + 1,
                if v.title.is_empty() {
                    "(untitled)"
                } else {
                    &v.title
                }
            )
        })
        .collect();
    Err(format!(
        "no snippet {w:?} in the board; it has: {}",
        titles.join(", ")
    ))
}

// ------------------------------------------------------------------ building

/// Package lines in a board's setup (before the first `\snippet`), which the build moves
/// into the preamble: `\usepackage`, `\RequirePackage`, `\usetikzlibrary`,
/// `\usepgfplotslibrary`, `\usetikzlibrary`.
pub fn lifted_lines(board: &str) -> String {
    let first = crate::snippets::parse_source(board)
        .first()
        .map(|f| f.0 as usize - 1)
        .unwrap_or(usize::MAX);
    let mut out = String::new();
    for l in board.lines().take(first) {
        let t = code(l).trim_start();
        if [
            "\\usepackage",
            "\\RequirePackage",
            "\\usetikzlibrary",
            "\\usepgfplotslibrary",
        ]
        .iter()
        .any(|p| t.starts_with(p))
        {
            out.push_str(code(l).trim());
            out.push('\n');
        }
    }
    out
}

/// Everything before `\begin{document}` in the main file.
pub fn preamble(main: &str) -> Option<&str> {
    let mut at = 0;
    for l in main.split_inclusive('\n') {
        if let Some(i) = code(l).find("\\begin{document}") {
            return Some(&main[..at + i]);
        }
        at += l.len();
    }
    None
}

/// Definitions in the document body above line `upto` (from 0): `\newcommand`,
/// `\pgfplotsset`, `\tikzset` and the like, each with its arguments over several lines
/// if need be. A board linked to a figure sees what the figure saw.
pub fn body_setup(main: &str, upto: usize) -> String {
    const DEFS: &[&str] = &[
        "\\newcommand",
        "\\renewcommand",
        "\\providecommand",
        "\\NewDocumentCommand",
        "\\RenewDocumentCommand",
        "\\DeclareDocumentCommand",
        "\\def\\",
        "\\gdef\\",
        "\\let\\",
        "\\newquantity",
        "\\DeclareSIUnit",
        "\\pgfplotsset",
        "\\tikzset",
        "\\tikzstyle",
        "\\definecolor",
        "\\colorlet",
        "\\newlength",
        "\\setlength",
        "\\sisetup",
    ];
    let lines: Vec<&str> = main.lines().collect();
    let Some(start) = lines
        .iter()
        .position(|l| code(l).contains("\\begin{document}"))
    else {
        return String::new();
    };
    let mut out = String::new();
    let mut i = start + 1;
    while i < upto.min(lines.len()) {
        let t = code(lines[i]).trim_start();
        if DEFS.iter().any(|d| t.starts_with(d)) {
            let mut depth = brace_depth(lines[i]);
            out.push_str(lines[i]);
            out.push('\n');
            while depth > 0 && i + 1 < upto.min(lines.len()) {
                i += 1;
                depth += brace_depth(lines[i]);
                out.push_str(lines[i]);
                out.push('\n');
            }
        }
        i += 1;
    }
    out
}

/// The width a board's snippets are set at, as TeX: the width the figure has in the document.
pub fn width_for(env: Option<&str>) -> &'static str {
    match env {
        Some("figure*" | "table*") => {
            "\\ifdefined\\fulltextwidth\\fulltextwidth\\else\\textwidth\\fi"
        }
        Some("marginfigure" | "margintable") => "\\marginparwidth",
        _ => "\\linewidth",
    }
}

// ------------------------------------------------------------------ promoting

/// The new text of the figure's file with `variant` in place of the region's body.
pub fn replace_body(text: &str, region: &Region, variant: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let indent = if region.text.is_empty() && region.body.is_none() {
        // an empty float: indent like the \begin line plus two spaces
        format!("{}  ", leading_ws(lines[region.begin]))
    } else {
        region.indent.clone()
    };
    let mut new_lines: Vec<String> = variant
        .trim_end_matches('\n')
        .lines()
        .map(|l| {
            if l.trim().is_empty() {
                String::new()
            } else {
                format!("{indent}{l}")
            }
        })
        .collect();
    let (from, to) = match region.body {
        Some((a, b)) => (a, b),
        None => (region.begin + 1, region.begin), // insert after \begin
    };
    for k in &region.kept_inside {
        new_lines.push(lines[*k].to_string());
    }
    let mut out: Vec<String> = Vec::new();
    out.extend(lines[..from].iter().map(|s| s.to_string()));
    out.extend(new_lines);
    out.extend(
        lines[(to + 1).min(lines.len())..]
            .iter()
            .map(|s| s.to_string()),
    );
    let mut s = out.join("\n");
    if text.ends_with('\n') {
        s.push('\n');
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOC: &str = r"\documentclass{lennylab}
\usepackage{pgfplots}
\begin{document}
\newcommand{\gain}{3}
\pgfplotsset{every axis/.append style={
  thick}}
Text.
\begin{figure}
  \centering
  \begin{tikzpicture}
    \draw (0,0) -- (\gain,0);
  \end{tikzpicture}
  \caption{A line,
    over two lines.}
  \label{fig:line}
\end{figure}
\begin{marginfigure}
  \input{plots/circuit}
  \caption{The circuit.}
  \label{fig:circuit}
\end{marginfigure}
\begin{equation}
  E = mc^2 \label{eq:e}
\end{equation}
% \begin{figure} not a real one
\end{document}
";

    #[test]
    fn finds_spans() {
        let s = spans(DOC);
        let envs: Vec<&str> = s.iter().map(|s| s.env.as_str()).collect();
        assert_eq!(
            envs,
            vec!["figure", "tikzpicture", "marginfigure", "equation"]
        );
        assert_eq!(s[0].begin, 7);
        assert_eq!(s[0].end, 15);
    }

    #[test]
    fn seeds_from_label_line_and_input() {
        let r = seed_region(DOC, Seed::Label("fig:line")).unwrap();
        assert_eq!(r.env, "figure");
        assert_eq!(r.body, Some((9, 11)));
        assert_eq!(r.indent, "  ");
        assert!(r.text.starts_with("\\begin{tikzpicture}\n  \\draw"));
        assert_eq!(r.label.as_deref(), Some("fig:line"));
        // a line inside the tikzpicture picks the figure around it
        let r2 = seed_region(DOC, Seed::Line(11)).unwrap();
        assert_eq!(r2, r);
        let m = seed_region(DOC, Seed::Label("fig:circuit")).unwrap();
        assert_eq!(m.input.as_deref(), Some("plots/circuit.tex"));
        let e = seed_region(DOC, Seed::Label("eq:e")).unwrap();
        assert_eq!(e.env, "equation");
        assert_eq!(e.body, Some((21, 23)));
        assert!(seed_region(DOC, Seed::Line(7)).is_err());
        let l = seed_region(DOC, Seed::Lines(4, 4)).unwrap();
        assert_eq!(l.text, "\\newcommand{\\gain}{3}\n");
    }

    #[test]
    fn link_round_trips() {
        let r = seed_region(DOC, Seed::Label("fig:line")).unwrap();
        let mut link = link_for("main.tex", &r, &r.text);
        link.promoted = Some("Log axis".into());
        let board = new_board_text(Some((&link, &r.text)));
        assert_eq!(parse_link(&board), Some(link.clone()));
        let vs = variants(&board);
        assert_eq!(vs.len(), 1);
        assert_eq!(vs[0].title, "Original");
        assert_eq!(vs[0].text, r.text);
        let mut l2 = link.clone();
        l2.label = Some("fig:with space".into());
        l2.promoted = None;
        let b2 = set_link(&board, &l2);
        assert_eq!(parse_link(&b2), Some(l2));
        let v2 = variants(&b2);
        assert_eq!(
            (v2[0].title.as_str(), v2[0].text.as_str()),
            ("Original", vs[0].text.as_str())
        );
        assert!(parse_link(&new_board_text(None)).is_none());
    }

    #[test]
    fn finds_again_after_edits() {
        let r = seed_region(DOC, Seed::Label("fig:line")).unwrap();
        let link = link_for("main.tex", &r, &r.text);
        let moved = DOC.replace("Text.\n", "Text.\nMore text.\nAnd more.\n");
        let found = find_region(&moved, &link).unwrap();
        assert_eq!(found.begin, r.begin + 2);
        assert_eq!(body_hash(&found.text), link.hash);
        // no label: found by its hash
        let mut nolabel = link.clone();
        nolabel.label = None;
        assert_eq!(find_region(&moved, &nolabel).unwrap().begin, r.begin + 2);
        // lines
        let l = seed_region(DOC, Seed::Lines(4, 6)).unwrap();
        let ll = link_for("main.tex", &l, &l.text);
        assert_eq!(ll.end_line, Some(6));
        let f = find_region(&moved, &ll).unwrap();
        assert_eq!(f.begin, 3);
    }

    #[test]
    fn promotes_keeping_caption_and_label() {
        let r = seed_region(DOC, Seed::Label("fig:line")).unwrap();
        let out = replace_body(DOC, &r, "\\includegraphics{x}\n\n\\vspace{2pt}\n");
        assert!(out.contains(
            "\\begin{figure}\n  \\centering\n  \\includegraphics{x}\n\n  \\vspace{2pt}\n  \\caption{A line,"
        ));
        assert!(!out.contains("tikzpicture"));
        assert!(out.contains("\\label{fig:line}\n\\end{figure}"));
        let e = seed_region(DOC, Seed::Label("eq:e")).unwrap();
        let out = replace_body(DOC, &e, "\\begin{equation*}\n  x\n\\end{equation*}\n");
        assert!(out
            .contains("\\end{marginfigure}\n\\begin{equation*}\n  x\n\\end{equation*}\n% \\begin"));
    }

    #[test]
    fn variants_and_pick() {
        let b = "% setup\n\\usepackage{xcolor}\n\\snippet{A}\nx\n\n\\snippet{Log axis} y\nz\n\n\n";
        let vs = variants(b);
        assert_eq!(vs.len(), 2);
        assert_eq!(vs[0].text, "x\n");
        assert_eq!(vs[1].text, " y\nz\n");
        assert_eq!(pick(&vs, "log AXIS").unwrap().title, "Log axis");
        assert_eq!(pick(&vs, "1").unwrap().title, "A");
        assert!(pick(&vs, "3").is_err());
        assert_eq!(lifted_lines(b), "\\usepackage{xcolor}\n");
    }

    #[test]
    fn preamble_and_body_setup() {
        assert_eq!(
            preamble(DOC).unwrap(),
            "\\documentclass{lennylab}\n\\usepackage{pgfplots}\n"
        );
        let s = body_setup(DOC, 7);
        assert_eq!(
            s,
            "\\newcommand{\\gain}{3}\n\\pgfplotsset{every axis/.append style={\n  thick}}\n"
        );
        assert_eq!(slugify("fig:Bode_plot 2"), "bode-plot-2");
        assert!(valid_name("sweep-2"));
        assert_eq!(name_of_path(".snippets/sweep.tex"), Some("sweep"));
        assert_eq!(name_of_path(".snippets/a/b.tex"), None);
    }
}
