//! Starting files for a new class document.

use crate::gitrepo::NewFile;

fn file(path: &str, text: String) -> NewFile {
    NewFile {
        path: path.to_string(),
        data: text.into_bytes(),
        executable: false,
    }
}

/// A class built on article, with key-value options, a title block that spans both
/// columns in two-column mode, and the specimen interface commands.
const ARTICLE_CLS: &str = r"%% NAME.cls: a TeX dojo class document.
%% Build the specimens after each change (:Specimens, or compile_specimens over MCP).
\NeedsTeXFormat{LaTeX2e}[2024/11/01]
\ProvidesClass{NAME}[DATE v0.1 NAME]

% ---------------------------------------------------------------- options
\newif\ifPFX@two \PFX@twotrue
\def\PFX@size{10pt}
\DeclareKeys[PFX]{
  onecolumn.code = \PFX@twofalse,
  twocolumn.code = \PFX@twotrue,
  draft.if = PFX@draft,
  10pt.code = \def\PFX@size{10pt},
  11pt.code = \def\PFX@size{11pt},
  12pt.code = \def\PFX@size{12pt},
}
\ProcessKeyOptions[PFX]

\edef\PFX@load{\noexpand\LoadClass[\PFX@size,%
  \ifPFX@two twocolumn\else onecolumn\fi\ifPFX@draft,draft\fi]{article}}
\PFX@load

% ---------------------------------------------------------------- page
\RequirePackage[letterpaper, margin=0.75in, columnsep=0.25in]{geometry}
\RequirePackage{microtype}
\RequirePackage{amsmath}
\RequirePackage{graphicx}
\RequirePackage{booktabs}

% ---------------------------------------------------------------- fonts
% Fonts come from the server; never add font files to a class repo.
\RequirePackage{fontspec}

% ---------------------------------------------------------------- title block
\providecommand\affiliation[1]{\gdef\@affiliation{#1}}
\providecommand\email[1]{\gdef\@email{#1}}
\providecommand\keywords[1]{\gdef\@keywords{#1}}
\def\@affiliation{}\def\@email{}\def\@keywords{}

\newcommand\PFX@titleblock{%
  \centering
  {\LARGE\bfseries\@title\par}\vskip 0.75em
  {\large\begin{tabular}[t]{c}\@author\end{tabular}\par}
  \ifx\@affiliation\@empty\else\vskip 0.25em{\small\itshape\@affiliation\par}\fi
  \ifx\@email\@empty\else{\small\ttfamily\@email\par}\fi
  \vskip 0.5em{\small\@date\par}
  \vskip 1.5em}
% In two-column mode the title block spans both columns.
\renewcommand\maketitle{%
  \ifPFX@two\twocolumn[{\PFX@titleblock}]\else{\PFX@titleblock}\fi
  \thispagestyle{plain}%
}

\renewenvironment{abstract}{%
  \small\noindent\textbf{\abstractname.}\enspace\ignorespaces
}{%
  \ifx\@keywords\@empty\else\par\noindent\textbf{Keywords.}\enspace\@keywords\fi
  \par\vskip 1em
}

% ---------------------------------------------------------------- headings
\renewcommand\section{\@startsection{section}{1}{\z@}%
  {-2ex \@plus -0.5ex \@minus -0.2ex}{1ex \@plus 0.2ex}%
  {\normalfont\large\bfseries}}
\renewcommand\subsection{\@startsection{subsection}{2}{\z@}%
  {-1.5ex \@plus -0.5ex \@minus -0.2ex}{0.5ex \@plus 0.2ex}%
  {\normalfont\normalsize\bfseries}}

\endinput
";

const BLANK_CLS: &str = r"%% NAME.cls: a TeX dojo class document.
\NeedsTeXFormat{LaTeX2e}[2024/11/01]
\ProvidesClass{NAME}[DATE v0.1 NAME]
\LoadClass{article}
\endinput
";

const TEST_TEX: &str = r"\documentclass{NAME}

\title{A short test of NAME}
\author{Ada Example}
\affiliation{TeX dojo}
\date{\today}

\begin{document}
\maketitle

\begin{abstract}
This file is the class document's own test page. The specimens (two-column paper,
lab report, math, floats, bibliography and more) are where the class is really tried.
\end{abstract}

\section{Introduction}
Write a quick check here when a specimen would be too much.

\end{document}
";

const TOML: &str = r#"# This document is a LaTeX class. Documents use it with
#   [classes]
#   NAME = "main"     # or a release tag like "v1.0"
[class]
# Option-set variants built next to the plain class, e.g. ["onecolumn", "11pt,draft"].
options = []
# Specimens to build; all of the built-in ones when empty.
specimens = []
# Other class documents this class loads, e.g. ["lennylab"].
requires = []
# Fonts the class needs; they come from the server, never from this repo.
fonts = []
"#;

/// The agent brief that ships in every new class document.
pub const CLASS_MD: &str = r#"# Writing the NAME class

This document is a LaTeX class in TeX dojo. Other documents use it by listing it in
their `texdojo.toml` (`[classes] NAME = "main"`); each one pins a commit in
`texdojo.lock`, so a change here only reaches a document when its lock moves.

## How to work on it

1. LuaLaTeX only. Load fonts with fontspec by name and list them in `[class] fonts`;
   never add font files to this repo.
2. Use the kernel's tools: `\DeclareKeys` and `\ProcessKeyOptions` for options,
   `\AddToHook` instead of patching internals, `\NeedsTeXFormat{LaTeX2e}[2024/11/01]`.
3. Keep the specimen interface working: `\title`, `\author` (with `\and`), `\date`,
   `abstract`, and `\affiliation`, `\keywords`, `\email` either defined here or left
   to the specimens' `\providecommand` fallbacks. A part of a specimen that fails in
   this class is skipped and reported, so the rest still builds; read the skips, since
   the fault can be the class's.
4. Measure, don't eyeball: after each change build every specimen
   (`compile_specimens`, or `:Specimens` in the editor). A change that adds errors or
   overfull boxes on any specimen is not done.
5. Try ideas as variants first: a patch in `.variants/<name>.tex` is loaded right
   after the class, so it can `\renewcommand` or `\setlength` anything. One idea per
   variant, named for what differs ("columnsep 18pt", "small-caps heads"). Only fold a
   variant into the class when the owner picks it.
6. Don't edit the built-in specimens. When they don't cover what this class is for (a
   recipe card, a poster, a letter, anything), write sample text of your own in
   `.specimens/<name>.tex`: a first line `% Specimen: what it shows`, then a preamble
   (no `\documentclass`) and `\begin{document}`...`\end{document}`. Load packages with
   `\SpecimenUse{pkg,pkg}` (skips what the class already loaded or would clash with),
   use `\SpecimenPara{1}`...`{12}` for filler prose, `\specimenfigure{w}{h}{label}` for
   a placeholder figure, `\cite` with `\SpecimenBibliography` for references, and
   `\SpecimenTheorems` for specimentheorem/lemma/definition. Split it with `\section`
   or `% specimen-part: name` lines: those are the parts skipped on failure. Other
   files it needs go next to it in `.specimens/`. It builds like the others, by name;
   one named like a built-in replaces it for this class.
7. Snapshots only carry class files (`.cls`, `.sty`, `.def`, `.cfg`, `.fd`, `.bst`,
   `.bbx`, `.cbx`, `.lua`, images); put helper code in a `.sty` or `.def`, not `.tex`.
"#;

fn fill(t: &str, name: &str) -> String {
    let date: String = crate::db::now()
        .chars()
        .take(10)
        .collect::<String>()
        .replace('-', "/");
    // Macro names can only hold letters (and @ in a class), so `two-col` becomes `twocol`.
    let pfx: String = name.chars().filter(|c| c.is_ascii_alphabetic()).collect();
    let pfx = if pfx.is_empty() {
        "cls".to_string()
    } else {
        pfx
    };
    t.replace("PFX", &pfx)
        .replace("NAME", name)
        .replace("DATE", &date)
}

/// Files for a new class document named `name`, from `article` or `blank`.
pub fn files(name: &str, from: &str) -> Vec<NewFile> {
    let cls = if from == "blank" {
        BLANK_CLS
    } else {
        ARTICLE_CLS
    };
    vec![
        file(&format!("{name}.cls"), fill(cls, name)),
        file("test.tex", fill(TEST_TEX, name)),
        file(crate::manifest::FILE, fill(TOML, name)),
        file("CLASS.md", fill(CLASS_MD, name)),
    ]
}

/// Files of another class document, renamed: `from.cls` becomes `name.cls` and its
/// `\ProvidesClass` follows.
pub fn renamed(files: Vec<NewFile>, from: &str, name: &str) -> Vec<NewFile> {
    files
        .into_iter()
        .map(|mut f| {
            if f.path == format!("{from}.cls") {
                f.path = format!("{name}.cls");
                let t = String::from_utf8_lossy(&f.data).replace(
                    &format!("\\ProvidesClass{{{from}}}"),
                    &format!("\\ProvidesClass{{{name}}}"),
                );
                f.data = t.into_bytes();
            } else if f.path.ends_with(".tex") {
                let t = String::from_utf8_lossy(&f.data).into_owned();
                if let Some(n) = super::replace_documentclass(&t, name) {
                    if super::documentclass_of(&t).as_deref() == Some(from) {
                        f.data = n.into_bytes();
                    }
                }
            }
            f
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn fills_names() {
        let f = super::files("twocol", "article");
        let cls = String::from_utf8(f[0].data.clone()).unwrap();
        assert_eq!(f[0].path, "twocol.cls");
        assert!(cls.contains("\\ProvidesClass{twocol}"));
        assert!(!cls.contains("NAME"));
        assert!(String::from_utf8(f[2].data.clone())
            .unwrap()
            .contains("[class]"));
    }
}
