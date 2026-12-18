//! Figures and tables: found in the source (environment, label, caption), numbered from
//! the build's .aux files.

use std::collections::HashMap;

/// A float environment in a source file.
#[derive(Debug, Clone, PartialEq)]
pub struct SrcFloat {
    pub file: String,
    /// `\begin` and `\end` lines, from 1.
    pub begin: u32,
    pub end: u32,
    pub env: String,
    /// "figure" or "table".
    pub kind: &'static str,
    pub label: Option<String>,
    /// The caption as plain text.
    pub caption: Option<String>,
}

/// Is this environment a figure or table (figure*, marginfigure, wraptable, longtable…)?
/// Sub-floats belong to the float around them.
fn float_kind(env: &str) -> Option<&'static str> {
    let e = env.trim_end_matches('*').to_ascii_lowercase();
    if e.starts_with("sub") {
        return None;
    }
    if e.ends_with("figure") {
        Some("figure")
    } else if e.ends_with("table") {
        Some("table")
    } else {
        None
    }
}

/// A line without its comment (`%` not after a backslash).
pub fn strip_comment(l: &str) -> &str {
    let b = l.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            b'%' => return &l[..i],
            _ => i += 1,
        }
    }
    l
}

/// The `{…}` group starting at or after `from` in `s`, without its braces, and the
/// index after it. Skips one optional `[…]` and spaces first.
fn group_after(s: &str, from: usize) -> Option<(String, usize)> {
    let b = s.as_bytes();
    let mut i = from;
    while i < b.len() && (b[i] == b' ' || b[i] == b'\n' || b[i] == b'*') {
        i += 1;
    }
    if i < b.len() && b[i] == b'[' {
        let mut depth = 0;
        while i < b.len() {
            match b[i] {
                b'[' => depth += 1,
                b']' => {
                    depth -= 1;
                    if depth == 0 {
                        i += 1;
                        break;
                    }
                }
                b'\\' => i += 1,
                _ => {}
            }
            i += 1;
        }
        while i < b.len() && (b[i] == b' ' || b[i] == b'\n') {
            i += 1;
        }
    }
    if i >= b.len() || b[i] != b'{' {
        return None;
    }
    let start = i + 1;
    let mut depth = 0;
    while i < b.len() {
        match b[i] {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some((s[start..i].to_string(), i + 1));
                }
            }
            b'\\' => i += 1,
            _ => {}
        }
        i += 1;
    }
    None
}

/// TeX to plain text, roughly: control words dropped, braces and math markers removed.
pub fn plain(s: &str) -> String {
    let mut out = String::new();
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '\\' => {
                let mut word = String::new();
                while let Some(&n) = it.peek() {
                    if n.is_ascii_alphabetic() {
                        word.push(n);
                        it.next();
                    } else {
                        break;
                    }
                }
                if word.is_empty() {
                    // \% \& \_ and friends stand for themselves
                    if let Some(n) = it.next() {
                        if n.is_whitespace() || ",;:!>".contains(n) {
                            out.push(' ');
                        } else {
                            out.push(n);
                        }
                    }
                } else if word == "protect" || word == "ignorespaces" {
                } else {
                    out.push(' ');
                }
            }
            '{' | '}' | '$' => {}
            '~' | '\n' => out.push(' '),
            _ => out.push(c),
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A caption's matching key: lowercase letters and digits of its first 40 of them.
pub fn caption_key(s: &str) -> String {
    plain(s)
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .take(40)
        .collect()
}

/// The float environments of one file, outermost only.
pub fn scan(file: &str, text: &str) -> Vec<SrcFloat> {
    let lines: Vec<&str> = text.lines().map(strip_comment).collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let Some((env, at)) = begin_env(lines[i]) else {
            i += 1;
            continue;
        };
        let Some(kind) = float_kind(&env) else {
            i += 1;
            continue;
        };
        // find the matching \end, counting nested environments of the same name
        let open = format!("\\begin{{{env}}}");
        let close = format!("\\end{{{env}}}");
        let mut depth = 0i32;
        let mut end = lines.len() - 1;
        'outer: for (j, l) in lines.iter().enumerate().skip(i) {
            let from = if j == i { at } else { 0 };
            let mut k = from;
            loop {
                let o = l[k..].find(&open).map(|x| x + k);
                let c = l[k..].find(&close).map(|x| x + k);
                match (o, c) {
                    (Some(o), Some(c)) if o < c => {
                        depth += 1;
                        k = o + open.len();
                    }
                    (Some(o), None) => {
                        depth += 1;
                        k = o + open.len();
                    }
                    (_, Some(c)) => {
                        depth -= 1;
                        k = c + close.len();
                        if depth == 0 {
                            end = j;
                            break 'outer;
                        }
                    }
                    (None, None) => break,
                }
            }
        }
        let body = without_subfloats(&lines[i..=end].join("\n"));
        let label = body
            .find("\\label")
            .and_then(|p| group_after(&body, p + "\\label".len()))
            .map(|(g, _)| g.trim().to_string());
        let caption = ["\\caption", "\\captionof"]
            .iter()
            .filter_map(|c| {
                let p = find_command(&body, c)?;
                let mut from = p + c.len();
                if *c == "\\captionof" {
                    from = group_after(&body, from)?.1; // {figure}
                }
                group_after(&body, from).map(|(g, _)| plain(&g))
            })
            .next();
        out.push(SrcFloat {
            file: file.to_string(),
            begin: i as u32 + 1,
            end: end as u32 + 1,
            env: env.clone(),
            kind,
            label,
            caption,
        });
        i = end + 1;
    }
    out
}

/// The text with `\begin{sub…}…\end{sub…}` cut out, so a subfigure's caption and
/// label aren't taken for the float's own.
fn without_subfloats(s: &str) -> String {
    let mut out = s.to_string();
    while let Some(p) = out.find("\\begin{sub") {
        let Some((env, _)) = group_after(&out, p + "\\begin".len()) else {
            break;
        };
        let close = format!("\\end{{{env}}}");
        let Some(e) = out[p..].find(&close).map(|x| x + p + close.len()) else {
            break;
        };
        out.replace_range(p..e, " ");
    }
    out
}

/// `cmd` as a whole control word (not a prefix of a longer one).
fn find_command(s: &str, cmd: &str) -> Option<usize> {
    let mut from = 0;
    while let Some(p) = s[from..].find(cmd).map(|x| x + from) {
        let next = s[p + cmd.len()..].chars().next();
        if !next.map(|c| c.is_ascii_alphabetic()).unwrap_or(false) {
            return Some(p);
        }
        from = p + cmd.len();
    }
    None
}

fn begin_env(l: &str) -> Option<(String, usize)> {
    let mut from = 0;
    while let Some(p) = l[from..].find("\\begin").map(|x| x + from) {
        if let Some((g, _)) = group_after(l, p + "\\begin".len()) {
            if float_kind(&g).is_some() {
                return Some((g, p));
            }
        }
        from = p + 6;
    }
    None
}

/// What the build's .aux files say about labels and captions.
#[derive(Debug, Default)]
pub struct Aux {
    /// label -> (number, page as printed)
    pub labels: HashMap<String, (String, String)>,
    /// Captions in order: kind, number, plain text, page as printed.
    pub captions: Vec<AuxCaption>,
}

#[derive(Debug, Clone)]
pub struct AuxCaption {
    pub kind: &'static str,
    pub number: String,
    pub text: String,
    pub page: String,
}

impl Aux {
    pub fn parse(text: &str) -> Aux {
        let mut aux = Aux::default();
        for l in text.lines() {
            if let Some(rest) = l.strip_prefix("\\newlabel") {
                let Some((name, at)) = group_after(rest, 0) else {
                    continue;
                };
                if name.contains('@') {
                    continue; // cleveref's shadow labels
                }
                let Some((val, _)) = group_after(rest, at) else {
                    continue;
                };
                let Some((num, at2)) = group_after(&val, 0) else {
                    continue;
                };
                let page = group_after(&val, at2).map(|(p, _)| p).unwrap_or_default();
                aux.labels
                    .entry(name)
                    .or_insert((plain(&num), plain(&page)));
            } else if let Some(rest) = l.strip_prefix("\\@writefile") {
                let Some((ext, at)) = group_after(rest, 0) else {
                    continue;
                };
                let kind = match ext.as_str() {
                    "lof" => "figure",
                    "lot" => "table",
                    _ => continue,
                };
                let Some((entry, _)) = group_after(rest, at) else {
                    continue;
                };
                // \contentsline {figure}{\numberline {3}{\ignorespaces Text}}{7}{anchor}
                let Some(p) = entry.find("\\contentsline") else {
                    continue;
                };
                let Some((what, a1)) = group_after(&entry, p + "\\contentsline".len()) else {
                    continue;
                };
                if what.starts_with("sub") {
                    continue;
                }
                let Some((body, a2)) = group_after(&entry, a1) else {
                    continue;
                };
                let page = group_after(&entry, a2)
                    .map(|(p, _)| plain(&p))
                    .unwrap_or_default();
                let (number, text) = match body.find("\\numberline") {
                    Some(n) => match group_after(&body, n + "\\numberline".len()) {
                        Some((num, after)) => (plain(&num), plain(&body[after..])),
                        None => (String::new(), plain(&body)),
                    },
                    None => (String::new(), plain(&body)),
                };
                aux.captions.push(AuxCaption {
                    kind,
                    number,
                    text,
                    page,
                });
            }
        }
        aux
    }

    /// A float's number: from its label, else from a caption with the same text.
    pub fn number(&self, f: &SrcFloat, used: &mut Vec<bool>) -> Option<String> {
        if used.len() != self.captions.len() {
            *used = vec![false; self.captions.len()];
        }
        if let Some((n, _)) = f.label.as_ref().and_then(|l| self.labels.get(l)) {
            if let Some(i) = self
                .captions
                .iter()
                .position(|c| c.kind == f.kind && &c.number == n)
            {
                used[i] = true;
            }
            return Some(n.clone());
        }
        let key = caption_key(f.caption.as_deref()?);
        if key.is_empty() {
            return None;
        }
        let i = self
            .captions
            .iter()
            .enumerate()
            .position(|(i, c)| !used[i] && c.kind == f.kind && caption_key(&c.text) == key)?;
        used[i] = true;
        Some(self.captions[i].number.clone()).filter(|n| !n.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SRC: &str = r"\documentclass{article}
\begin{document}
Text. % \begin{figure} in a comment
\begin{figure}[t]
  \centering
  \includegraphics{a.pdf}
  \caption[Short]{Measured gain of the \emph{amplifier}, 50~Hz to 5\,kHz.}
  \label{fig:gain}
\end{figure}
\begin{table*}
  \begin{subtable}{.5\linewidth}\caption{inner}\end{subtable}
  \caption{Component
    values}
\end{table*}
\begin{marginfigure}\includegraphics{b}\end{marginfigure}
\end{document}
";

    #[test]
    fn scans_floats() {
        let fs = scan("main.tex", SRC);
        assert_eq!(fs.len(), 3);
        assert_eq!((fs[0].begin, fs[0].end, fs[0].kind), (4, 9, "figure"));
        assert_eq!(fs[0].label.as_deref(), Some("fig:gain"));
        assert_eq!(
            fs[0].caption.as_deref(),
            Some("Measured gain of the amplifier, 50 Hz to 5 kHz.")
        );
        assert_eq!((fs[1].begin, fs[1].end, fs[1].kind), (10, 14, "table"));
        assert_eq!(fs[1].caption.as_deref(), Some("Component values"));
        assert_eq!(
            (fs[2].begin, fs[2].end, fs[2].env.as_str()),
            (15, 15, "marginfigure")
        );
        assert_eq!(fs[2].caption, None);
    }

    const AUX: &str = r"\relax
\newlabel{fig:gain}{{3}{7}{Measured gain}{figure.caption.5}{}}
\newlabel{fig:gain@cref}{{[figure][3][]3}{[1][7][]7}}
\@writefile{lof}{\contentsline {figure}{\numberline {3}{\ignorespaces Measured gain of the \emph {amplifier}, 50\nobreakspace {}Hz to 5\,kHz.}}{7}{figure.caption.5}\protected@file@percent }
\@writefile{lot}{\contentsline {subtable}{\numberline {a}{\ignorespaces inner}}{8}{}}
\@writefile{lot}{\contentsline {table}{\numberline {2}{\ignorespaces Component values}}{8}{table.caption.6}\protected@file@percent }
\newlabel{sec:intro}{{1}{1}}
";

    #[test]
    fn reads_aux() {
        let a = Aux::parse(AUX);
        assert_eq!(a.labels["fig:gain"], ("3".to_string(), "7".to_string()));
        assert_eq!(a.labels["sec:intro"], ("1".to_string(), "1".to_string()));
        assert!(!a.labels.contains_key("fig:gain@cref"));
        assert_eq!(a.captions.len(), 2);
        assert_eq!(a.captions[1].number, "2");
        assert_eq!(a.captions[1].text, "Component values");
        let fs = scan("main.tex", SRC);
        let mut used = Vec::new();
        assert_eq!(a.number(&fs[0], &mut used).as_deref(), Some("3"));
        let t = SrcFloat {
            caption: Some("Component values".into()),
            ..fs[1].clone()
        };
        assert_eq!(a.number(&t, &mut used).as_deref(), Some("2"));
        assert_eq!(a.number(&fs[2], &mut used), None);
    }
}
