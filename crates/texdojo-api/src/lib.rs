//! Wire types and helpers shared by the TeX dojo server and the `texdojo` CLI.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Media type of a streamed compile/exec/build response: one JSON [`Event`] per line.
pub const NDJSON: &str = "application/x-ndjson";

/// TeX engine passed to latexmk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Engine {
    #[default]
    Lualatex,
    Xelatex,
    Pdflatex,
}

impl Engine {
    pub fn as_str(self) -> &'static str {
        match self {
            Engine::Lualatex => "lualatex",
            Engine::Xelatex => "xelatex",
            Engine::Pdflatex => "pdflatex",
        }
    }

    pub fn parse(s: &str) -> Option<Engine> {
        match s {
            "lualatex" => Some(Engine::Lualatex),
            "xelatex" => Some(Engine::Xelatex),
            "pdflatex" => Some(Engine::Pdflatex),
            _ => None,
        }
    }

    /// The latexmk flag that selects this engine.
    pub fn latexmk_flag(self) -> &'static str {
        match self {
            Engine::Lualatex => "-lualatex",
            Engine::Xelatex => "-xelatex",
            Engine::Pdflatex => "-pdf",
        }
    }
}

/// One document's stored workspace.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Env {
    pub id: String,
    pub name: String,
    pub engine: Engine,
    /// Main file, relative to the workspace root.
    pub main: String,
    /// RFC 3339.
    pub created_at: String,
    pub last_compiled_at: Option<String>,
    /// Exit code of the last compile; `None` if never compiled or killed at the time limit.
    pub last_exit_code: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CreateEnv {
    pub name: String,
    #[serde(default)]
    pub engine: Option<Engine>,
    #[serde(default)]
    pub main: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CompileRequest {
    /// Overrides (and updates) the environment's main file.
    #[serde(default)]
    pub main: Option<String>,
    /// Overrides (and updates) the environment's engine.
    #[serde(default)]
    pub engine: Option<Engine>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExecRequest {
    /// Program and arguments, e.g. `["kpsewhich", "lennylab.cls"]`.
    pub cmd: Vec<String>,
}

/// Files in a workspace and their SHA-256, keyed by relative path with `/` separators.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Manifest {
    pub files: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DeleteFiles {
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncResult {
    pub written: usize,
    pub deleted: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageInfo {
    /// Tag compiles run in.
    pub image: String,
    /// Whether the image exists on the Docker host.
    pub present: bool,
    pub id: Option<String>,
    pub created: Option<String>,
    /// True while a build is running.
    pub building: bool,
    pub class_repos: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Health {
    pub ok: bool,
    pub version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiError {
    pub error: String,
}

/// Which output stream a log chunk came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Stream {
    Stdout,
    Stderr,
}

/// One line of a streamed compile, exec or image-build response.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Event {
    /// A chunk of output, not necessarily a whole line.
    Log { stream: Stream, text: String },
    /// The run ended. `exit_code` is `None` when it was killed at the time limit.
    Done {
        exit_code: Option<i64>,
        timed_out: bool,
        elapsed_ms: u64,
    },
    /// The run could not start or broke off.
    Error { message: String },
}

/// Checks a client-supplied relative path and returns it as a `PathBuf`.
/// Rejects absolute paths, `..`, empty paths and anything under a `.texdojo` folder.
pub fn safe_rel_path(path: &str) -> Option<PathBuf> {
    if path.is_empty() || path.contains('\0') || path.contains('\\') {
        return None;
    }
    let p = Path::new(path);
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::Normal(s) => out.push(s),
            Component::CurDir => {}
            _ => return None,
        }
    }
    if out.as_os_str().is_empty() || out.starts_with(".texdojo") {
        return None;
    }
    Some(out)
}

/// Turns a relative path into the `/`-separated form used on the wire.
pub fn wire_path(rel: &Path) -> String {
    rel.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// Extensions latexmk and the engines write for any file stem.
const ARTIFACT_EXTS: &[&str] = &[
    "aux",
    "fls",
    "fdb_latexmk",
    "synctex.gz",
    "synctex",
    "synctex(busy)",
    "xdv",
    "bcf",
    "run.xml",
];
/// Extensions that are build output when they share the main file's stem.
const MAIN_ARTIFACT_EXTS: &[&str] = &[
    "pdf", "log", "out", "toc", "lof", "lot", "bbl", "blg", "nav", "snm", "vrb", "idx", "ind",
    "ilg", "glo", "gls", "glg", "ist", "loa", "lol", "thm", "dvi",
];

/// Whether `rel` (relative to the workspace root) is build output rather than source,
/// for a document whose main file has stem `main_stem`. Build output is never uploaded
/// and never deleted from the server by a sync.
pub fn is_build_artifact(rel: &str, main_stem: &str) -> bool {
    let name = rel.rsplit('/').next().unwrap_or(rel);
    if ARTIFACT_EXTS
        .iter()
        .any(|e| name.ends_with(&format!(".{e}")))
    {
        return true;
    }
    if name.contains("-figure") && name.ends_with(".md5") {
        return true;
    }
    if rel.contains('/') {
        return false;
    }
    MAIN_ARTIFACT_EXTS
        .iter()
        .any(|e| name == format!("{main_stem}.{e}"))
}

/// The stem of a main file path: `chapters/thesis.tex` gives `thesis`.
pub fn main_stem(main: &str) -> &str {
    let name = main.rsplit('/').next().unwrap_or(main);
    name.strip_suffix(".tex").unwrap_or(name)
}

/// Hex SHA-256 of everything `r` yields.
pub fn sha256_reader(mut r: impl Read) -> std::io::Result<String> {
    let mut h = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = r.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex::encode(h.finalize()))
}

pub fn sha256_file(path: &Path) -> std::io::Result<String> {
    sha256_reader(std::fs::File::open(path)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rel_paths() {
        assert_eq!(safe_rel_path("a/b.tex"), Some(PathBuf::from("a/b.tex")));
        assert_eq!(safe_rel_path("./a.tex"), Some(PathBuf::from("a.tex")));
        assert!(safe_rel_path("../x").is_none());
        assert!(safe_rel_path("a/../../x").is_none());
        assert!(safe_rel_path("/etc/passwd").is_none());
        assert!(safe_rel_path("").is_none());
        assert!(safe_rel_path(".").is_none());
        assert!(safe_rel_path(".texdojo/env.json").is_none());
        assert!(safe_rel_path("a\\b").is_none());
    }

    #[test]
    fn artifacts() {
        assert!(is_build_artifact("main.pdf", "main"));
        assert!(is_build_artifact("main.log", "main"));
        assert!(is_build_artifact("chap1.aux", "main"));
        assert!(is_build_artifact("main.synctex.gz", "main"));
        assert!(!is_build_artifact("figure.pdf", "main"));
        assert!(!is_build_artifact("figs/main.pdf", "main"));
        assert!(!is_build_artifact("main.tex", "main"));
        assert!(!is_build_artifact("refs.bib", "main"));
        assert_eq!(main_stem("dir/thesis.tex"), "thesis");
    }

    #[test]
    fn events_round_trip() {
        let e = Event::Done {
            exit_code: Some(0),
            timed_out: false,
            elapsed_ms: 5,
        };
        let s = serde_json::to_string(&e).unwrap();
        assert!(s.contains("\"type\":\"done\""));
        let back: Event = serde_json::from_str(&s).unwrap();
        assert!(matches!(
            back,
            Event::Done {
                exit_code: Some(0),
                ..
            }
        ));
    }
}
