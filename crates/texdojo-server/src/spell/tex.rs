//! The words a reader sees in a line of LaTeX: what spell checking looks at.
//!
//! Commands are skipped, and so are the arguments that are keys rather than text
//! (`\ref{fig:sweep}`, `\usepackage{amsmath}`), inline math, `\verb` and option lists.
//! Arguments that print (`\section{…}`, `\emph{…}`, `\footnote{…}`) are read as text.
//! The editor has the same rules in src/renderer/spell.ts.

/// Commands whose braced and bracketed arguments are all keys, never text.
const KEY_ARG_CMDS: &[&str] = &[
    "ref",
    "eqref",
    "cref",
    "Cref",
    "autoref",
    "pageref",
    "nameref",
    "vref",
    "label",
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
    "nocite",
    "usepackage",
    "RequirePackage",
    "documentclass",
    "includegraphics",
    "input",
    "include",
    "includeonly",
    "bibliography",
    "bibliographystyle",
    "addbibresource",
    "begin",
    "end",
    "url",
    "path",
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
    "color",
    "pagecolor",
    "hspace",
    "vspace",
    "setlength",
    "addtolength",
    "setcounter",
    "addtocounter",
    "newcommand",
    "renewcommand",
    "providecommand",
    "newenvironment",
    "renewenvironment",
    "DeclareMathOperator",
    "def",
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
    "hypersetup",
    "geometry",
    "graphicspath",
    "inputminted",
    "lstinputlisting",
    "pgfplotsset",
    "tikzset",
    "usetikzlibrary",
    "sisetup",
];

/// Commands whose first braced argument is a key and the rest text (`\href{url}{text}`).
const FIRST_KEY_CMDS: &[&str] = &["href", "textcolor", "colorbox", "hyperref"];

/// Commands that take the rest of the line verbatim up to a delimiter.
const VERB_CMDS: &[&str] = &["verb", "Verb", "lstinline", "mintinline"];

/// The words of one line of code (no comment), each with its char offset.
pub fn line_words(code: &str) -> Vec<(usize, String)> {
    let chars: Vec<char> = code.chars().collect();
    let mut out = Vec::new();
    let mut word = String::new();
    let mut start = 0;
    let mut math = false; // inside $…$ or \(…\)
    let mut i = 0;
    let flush = |word: &mut String, start: usize, out: &mut Vec<(usize, String)>| {
        let w = word.trim_matches(|c| c == '\'' || c == '’').to_string();
        if keep(&w) {
            out.push((start, w));
        }
        word.clear();
    };
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' {
            let n = chars.get(i + 1).copied();
            // \- inside a word: a hyphenation point, the word goes on
            if n == Some('-') && !word.is_empty() {
                i += 2;
                continue;
            }
            flush(&mut word, start, &mut out);
            if n == Some('(') {
                math = true;
                i += 2;
                continue;
            }
            if n == Some(')') {
                math = false;
                i += 2;
                continue;
            }
            let mut j = i + 1;
            while j < chars.len() && chars[j].is_ascii_alphabetic() {
                j += 1;
            }
            if j == i + 1 {
                i += 2; // \%, \&, \\ …
                continue;
            }
            let name: String = chars[i + 1..j].iter().collect();
            i = j;
            if math {
                continue;
            }
            if VERB_CMDS.contains(&name.as_str()) {
                i = skip_verb(&chars, i);
            } else if KEY_ARG_CMDS.contains(&name.as_str()) {
                i = skip_args(&chars, i, usize::MAX);
            } else if FIRST_KEY_CMDS.contains(&name.as_str()) {
                i = skip_args(&chars, i, 1);
            } else if name == "item" || name == "section" || name == "caption" {
                // a short-title or label option is text too: read on
            } else {
                // other commands: an option list right after the name is keys
                i = skip_options(&chars, i);
            }
            continue;
        }
        if c == '$' {
            flush(&mut word, start, &mut out);
            math = !math;
            i += 1;
            continue;
        }
        if math {
            i += 1;
            continue;
        }
        if c.is_alphabetic() || ((c == '\'' || c == '’') && !word.is_empty()) {
            if word.is_empty() {
                start = i;
            }
            word.push(c);
        } else {
            flush(&mut word, start, &mut out);
        }
        i += 1;
    }
    flush(&mut word, start, &mut out);
    out
}

/// A word worth checking: two letters or more, no capital past the first letter
/// (acronyms, LuaLaTeX), so names and abbreviations are left alone.
fn keep(w: &str) -> bool {
    let n = w.chars().filter(|c| c.is_alphabetic()).count();
    n >= 2 && !w.chars().skip(1).any(char::is_uppercase)
}

/// Past spaces, then any number of `[…]` and `{…}` groups (at most `max` braced ones).
fn skip_args(c: &[char], mut i: usize, max: usize) -> usize {
    let mut braced = 0;
    loop {
        let mut j = i;
        while j < c.len() && c[j] == ' ' {
            j += 1;
        }
        match c.get(j) {
            Some('*') if j == i => i = j + 1,
            Some('[') => i = close(c, j, '[', ']'),
            Some('{') if braced < max => {
                i = close(c, j, '{', '}');
                braced += 1;
            }
            _ => return i,
        }
    }
}

/// Past a `*` and `[…]` groups right after a command name.
fn skip_options(c: &[char], mut i: usize) -> usize {
    if c.get(i) == Some(&'*') {
        i += 1;
    }
    while c.get(i) == Some(&'[') {
        i = close(c, i, '[', ']');
    }
    i
}

/// The index after the group that opens at `i`, nesting counted.
fn close(c: &[char], i: usize, open: char, shut: char) -> usize {
    let mut depth = 0;
    let mut j = i;
    while j < c.len() {
        if c[j] == '\\' {
            j += 2;
            continue;
        }
        if c[j] == open {
            depth += 1;
        } else if c[j] == shut {
            depth -= 1;
            if depth == 0 {
                return j + 1;
            }
        }
        j += 1;
    }
    c.len()
}

/// Past `\verb|…|` or `\lstinline{…}`.
fn skip_verb(c: &[char], mut i: usize) -> usize {
    i = skip_options(c, i);
    match c.get(i) {
        Some('{') => close(c, i, '{', '}'),
        Some(&d) => {
            let mut j = i + 1;
            while j < c.len() && c[j] != d {
                j += 1;
            }
            (j + 1).min(c.len())
        }
        None => i,
    }
}

/// The checked words of a whole `.tex` text: (line index, word) for prose lines.
pub fn text_words(text: &str) -> Vec<(usize, String)> {
    let lines: Vec<&str> = text.split('\n').collect();
    let prose = crate::unwrap::prose_lines(&lines);
    let mut out = Vec::new();
    for (n, line) in lines.iter().enumerate() {
        if !prose[n] {
            continue;
        }
        for (_, w) in line_words(crate::unwrap::code_part(line)) {
            out.push((n, w));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::line_words;

    fn words(s: &str) -> Vec<String> {
        line_words(s).into_iter().map(|(_, w)| w).collect()
    }

    #[test]
    fn skips_code() {
        assert_eq!(
            words(r"See \ref{fig:impedence} and \cite{knuth} for teh $\omega_0$ resonnance."),
            ["See", "and", "for", "teh", "resonnance"]
        );
        assert_eq!(
            words(r"\section{Resonnance} \emph{sinusiodal} \SI{4.7}{\micro\farad}"),
            ["Resonnance", "sinusiodal"]
        );
        assert_eq!(
            words(r"\href{https://exampel.com}{a linnk} \verb|seperate| \(x+yy\)"),
            ["linnk"]
        );
        assert_eq!(
            words(r"\includegraphics[width=3in]{plots/sweeep}"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn keeps_word_shapes() {
        assert_eq!(
            words("don't LuaLaTeX NASA R2 x super\\-cali"),
            ["don't", "supercali"]
        );
        assert_eq!(words("well-known co--op"), ["well", "known", "co", "op"]);
    }
}
