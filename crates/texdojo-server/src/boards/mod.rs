//! Snippet boards: `.snippets/<name>.tex` files inside a document, each a list of
//! `\snippet{title}` variants built as small cropped pages with the document's own
//! preamble, optionally linked to a figure that one variant can be promoted into.
//!
//! The planning (what a new board holds, what promoting changes) is shared by the REST
//! API (which commits on main for the owner), MCP and the session's `texdojo board`
//! command (which write into a working copy that is then saved and merged).

pub mod build;
pub mod routes;
pub mod text;

use texdojo_api::{Board, FileText, NewBoard};

use text::{Seed, Variant};

/// A board as the API lists it.
pub fn board_of(name: &str, board: &str) -> Board {
    Board {
        name: name.to_string(),
        path: text::board_path(name),
        link: text::parse_link(board),
        snippets: text::variants(board).into_iter().map(|v| v.title).collect(),
    }
}

/// A new board: its name and text. `existing` are the names already taken; `read` reads
/// a file of the document.
pub fn plan_new(
    main: &str,
    req: &NewBoard,
    existing: &[String],
    read: impl Fn(&str) -> Option<String>,
) -> Result<(String, String), String> {
    if let Some(n) = &req.name {
        if !text::valid_name(n) {
            return Err(format!(
                "{n:?} is not a board name: use 1-40 of a-z, 0-9 and -"
            ));
        }
        if existing.iter().any(|e| e == n) {
            return Err(format!("there is already a board {n}"));
        }
    }
    let seed = match (&req.label, req.line, req.end_line) {
        (Some(l), _, _) => Some(Seed::Label(l.as_str())),
        (None, Some(a), Some(b)) => Some(Seed::Lines(a, b)),
        (None, Some(a), None) => Some(Seed::Line(a)),
        (None, None, _) => None,
    };
    let (text_out, suggested) = match seed {
        None if req.empty => {
            return Err("an empty (Edit in place) board needs a figure: give label or line".into())
        }
        None => (text::new_board_text(None), "board".to_string()),
        Some(seed) => {
            let file = req.file.clone().unwrap_or_else(|| main.to_string());
            let ft = read(&file).ok_or_else(|| format!("there is no file {file}"))?;
            let r = text::seed_region(&ft, seed)?;
            let body = match &r.input {
                Some(inp) => read(inp).ok_or_else(|| {
                    format!("the figure loads {inp}, which is not in the document")
                })?,
                None => r.text.clone(),
            };
            let link = text::link_for(&file, &r, &body);
            let suggested = r
                .label
                .as_deref()
                .map(text::slugify)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    r.input
                        .as_deref()
                        .and_then(|i| i.rsplit('/').next())
                        .map(|f| text::slugify(f.trim_end_matches(".tex")))
                })
                .unwrap_or_else(|| text::slugify(&r.env));
            if req.empty {
                let base: String = suggested.chars().take(35).collect();
                (
                    text::live_board_text(&link),
                    format!("{}-live", base.trim_end_matches('-')),
                )
            } else {
                (text::new_board_text(Some((&link, &body))), suggested)
            }
        }
    };
    let name = match &req.name {
        Some(n) => n.clone(),
        None => {
            let base = if suggested.is_empty() {
                "board".to_string()
            } else {
                suggested
            };
            let mut n = base.clone();
            let mut k = 2;
            while existing.contains(&n) {
                n = format!("{}-{k}", base.chars().take(36).collect::<String>());
                k += 1;
            }
            n
        }
    };
    Ok((name, text_out))
}

/// Why a promote did not happen.
#[derive(Debug)]
pub enum PromoteError {
    /// Nothing to do with the figure: bad snippet, no link, missing files.
    Bad(String),
    /// The figure changed since the board was made: the message shows it.
    Drift(String),
}

/// What promoting snippet `which` of board `name` changes, as whole new file texts:
/// the figure's file (or the file its `\input` loads) and the board itself.
pub fn plan_promote(
    name: &str,
    board: &str,
    which: &str,
    force: bool,
    read: impl Fn(&str) -> Option<String>,
) -> Result<(Vec<FileText>, String), PromoteError> {
    use PromoteError::*;
    let vs = text::variants(board);
    let v: &Variant = text::pick(&vs, which).map_err(Bad)?;
    let mut link = text::parse_link(board).ok_or_else(|| {
        Bad(format!(
            "board {name} is not linked to a figure; copy the snippet's LaTeX instead"
        ))
    })?;
    let ft =
        read(&link.file).ok_or_else(|| Bad(format!("the linked file {} is gone", link.file)))?;
    let r = text::find_region(&ft, &link).ok_or_else(|| {
        Bad(format!(
            "the linked {} is no longer in {}",
            link.label.clone().unwrap_or_else(|| link.env.clone()),
            link.file
        ))
    })?;
    let (target, now) = match &r.input {
        Some(inp) => (
            inp.clone(),
            read(inp).ok_or_else(|| Bad(format!("{inp} is missing")))?,
        ),
        None => (link.file.clone(), r.text.clone()),
    };
    if !force && text::body_hash(&now) != link.hash {
        return Err(Drift(format!(
            "the figure in {target} changed since board {name} was made (or last promoted into), \
             so promoting would overwrite those changes. Promote again with force to replace it \
             anyway. It is now:\n{now}"
        )));
    }
    let title = if v.title.is_empty() {
        format!("snippet at line {}", v.line)
    } else {
        v.title.clone()
    };
    let new_target = match &r.input {
        Some(_) => {
            let mut t = v.text.clone();
            if !t.ends_with('\n') {
                t.push('\n');
            }
            t
        }
        None => text::replace_body(&ft, &r, &v.text),
    };
    // the board now remembers the promotion and the figure's new body
    link.hash = text::body_hash(&v.text);
    link.promoted = Some(title.clone());
    link.line = r.begin as u32 + 1;
    let new_board = text::set_link(board, &link);
    let where_ = match &link.label {
        Some(l) => format!("{l} in {target}"),
        None => format!("the {} at line {} of {target}", link.env, link.line),
    };
    Ok((
        vec![
            FileText {
                path: target,
                text: new_target,
            },
            FileText {
                path: text::board_path(name),
                text: new_board,
            },
        ],
        format!("Promote \"{title}\" from board {name} into {where_}"),
    ))
}

/// A board build in a few lines for a model or a terminal.
pub fn summary(name: &str, b: &texdojo_api::SnippetBuild) -> String {
    let mut out = String::new();
    let mut n = 0;
    for s in &b.snippets {
        let label = if s.current {
            "Current (the figure as the document has it)".to_string()
        } else {
            n += 1;
            format!(
                "{n}. {}",
                if s.title.is_empty() {
                    "(untitled)"
                } else {
                    &s.title
                }
            )
        };
        let size = s
            .bbox
            .map(|b| format!(", {:.0} x {:.0} pt", b[2] - b[0], b[3] - b[1]))
            .unwrap_or_default();
        let state = match (s.page, s.errors.is_empty()) {
            (Some(p), true) => format!("page {p}{size}"),
            (Some(p), false) => format!("page {p}{size}, with errors"),
            (None, _) => "no page".to_string(),
        };
        out.push_str(&format!("{label}: {state}\n"));
        for e in s.errors.iter().take(4) {
            out.push_str(&format!("    {}:{}: {}\n", e.file, e.line, e.message));
        }
    }
    if !b.errors.is_empty() {
        out.push_str("errors outside the snippets (preamble or setup):\n");
        for e in b.errors.iter().take(6) {
            out.push_str(&format!("    {}:{}: {}\n", e.file, e.line, e.message));
        }
    }
    for note in &b.notes {
        out.push_str(&format!("note: {note}\n"));
    }
    if b.snippets.is_empty() {
        out.push_str(&format!("board {name} has no \\snippet lines\n"));
    }
    out
}

/// Waits for a board build's events to end: (ok, build output when it failed).
pub async fn wait(
    mut rx: tokio::sync::mpsc::UnboundedReceiver<texdojo_api::Event>,
) -> (bool, String) {
    let mut output = String::new();
    let mut ok = false;
    while let Some(ev) = rx.recv().await {
        match ev {
            texdojo_api::Event::Log { text, .. } => output.push_str(&text),
            texdojo_api::Event::Done { exit_code, .. } => ok = exit_code == Some(0),
            texdojo_api::Event::Error { message } => {
                output.push_str(&format!("error: {message}\n"));
                ok = false;
            }
            texdojo_api::Event::Started { .. } => {}
        }
    }
    (ok, output)
}

/// Starts a board build, waiting (up to 10 minutes) while another board of the document builds.
pub async fn build_waiting(
    state: &crate::SharedState,
    doc: &crate::db::DocRow,
    name: &str,
    commit: git2::Oid,
) -> Result<(bool, String), String> {
    let started = std::time::Instant::now();
    let rx = loop {
        match build::start(state.clone(), doc.clone(), name.to_string(), commit).await {
            Ok(rx) => break rx,
            Err(e)
                if e.status() == axum::http::StatusCode::CONFLICT
                    && started.elapsed() < std::time::Duration::from_secs(600) =>
            {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
            Err(e) => return Err(e.message().to_string()),
        }
    };
    Ok(wait(rx).await)
}

/// The tail of a failed build's output.
pub fn tail(output: &str, n: usize) -> String {
    let lines: Vec<&str> = output.lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn files() -> HashMap<String, String> {
        let mut m = HashMap::new();
        m.insert(
            "main.tex".into(),
            "\\documentclass{article}\n\\begin{document}\n\\begin{figure}\n  \\input{plots/a}\n  \\caption{A.}\n  \\label{fig:a}\n\\end{figure}\n\\begin{figure}\n  \\centering\n  \\rule{1cm}{1cm}\n  \\caption{B.}\n\\end{figure}\n\\end{document}\n".into(),
        );
        m.insert(
            "plots/a.tex".into(),
            "\\begin{tikzpicture}\\draw (0,0)--(1,1);\\end{tikzpicture}\n".into(),
        );
        m
    }

    #[test]
    fn new_from_input_and_promote() {
        let f = files();
        let read = |p: &str| f.get(p).cloned();
        let req = NewBoard {
            label: Some("fig:a".into()),
            ..Default::default()
        };
        let (name, board) = plan_new("main.tex", &req, &["a".into()], read).unwrap();
        assert_eq!(name, "a-2");
        assert!(board.contains("\\snippet{Original}\n\\begin{tikzpicture}"));
        let board = format!("{board}\n\\snippet{{Bigger}}\n\\begin{{tikzpicture}}\\draw (0,0)--(2,2);\\end{{tikzpicture}}\n");
        let (changes, msg) = plan_promote(&name, &board, "bigger", false, read).unwrap();
        assert_eq!(changes[0].path, "plots/a.tex");
        assert!(changes[0].text.contains("(2,2)"));
        assert!(msg.contains("\"Bigger\""));
        let l = text::parse_link(&changes[1].text).unwrap();
        assert_eq!(l.promoted.as_deref(), Some("Bigger"));
        // promoting again over the promoted body is not drift
        let mut f2 = f.clone();
        f2.insert("plots/a.tex".into(), changes[0].text.clone());
        let read2 = |p: &str| f2.get(p).cloned();
        assert!(plan_promote(&name, &changes[1].text, "1", false, read2).is_ok());
        // a hand edit since is drift, unless forced
        let mut f3 = f.clone();
        f3.insert("plots/a.tex".into(), "changed\n".into());
        let read3 = |p: &str| f3.get(p).cloned();
        assert!(matches!(
            plan_promote(&name, &changes[1].text, "1", false, read3),
            Err(PromoteError::Drift(_))
        ));
        assert!(plan_promote(&name, &changes[1].text, "1", true, read3).is_ok());
    }

    #[test]
    fn empty_live_board() {
        let f = files();
        let read = |p: &str| f.get(p).cloned();
        let req = NewBoard {
            label: Some("fig:a".into()),
            empty: true,
            ..Default::default()
        };
        let (name, board) = plan_new("main.tex", &req, &[], read).unwrap();
        assert_eq!(name, "a-live");
        assert!(text::variants(&board).is_empty());
        let l = text::parse_link(&board).unwrap();
        assert_eq!(l.label.as_deref(), Some("fig:a"));
        let req = NewBoard {
            empty: true,
            ..Default::default()
        };
        assert!(plan_new("main.tex", &req, &[], read).is_err());
    }

    #[test]
    fn new_from_line_without_label() {
        let f = files();
        let read = |p: &str| f.get(p).cloned();
        let req = NewBoard {
            line: Some(10),
            ..Default::default()
        };
        let (name, board) = plan_new("main.tex", &req, &[], read).unwrap();
        assert_eq!(name, "figure");
        let (changes, _) = plan_promote(
            &name,
            &board.replace("\\rule{1cm}{1cm}", "\\rule{2cm}{1cm}"),
            "Original",
            false,
            read,
        )
        .unwrap();
        assert!(changes[0]
            .text
            .contains("  \\centering\n  \\rule{2cm}{1cm}\n  \\caption{B.}"));
        let empty = plan_new("main.tex", &NewBoard::default(), &["board".into()], read).unwrap();
        assert_eq!(empty.0, "board-2");
        assert!(plan_promote("board-2", &empty.1, "1", false, read).is_err());
    }
}
