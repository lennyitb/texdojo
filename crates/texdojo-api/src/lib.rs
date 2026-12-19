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

/// A document: a permanent git repository on the server.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Document {
    pub id: String,
    /// Short name; also the SSH username that opens the document.
    pub slug: String,
    pub title: String,
    pub tags: Vec<String>,
    pub engine: Engine,
    /// Main file, relative to the document root.
    pub main: String,
    /// Commit at the tip of the main line.
    pub head: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub archived: bool,
    /// Who made the last commit on the main line.
    pub last_editor: Option<String>,
    pub last_build: Option<BuildSummary>,
    pub last_good_build: Option<BuildSummary>,
    /// Extra packages declared in `texdojo.toml`, as `kind:name`.
    pub packages: Vec<String>,
    pub shell_escape: ShellEscape,
    /// Ready-to-paste SSH line, when the SSH gateway is on.
    pub ssh: Option<String>,
    /// `document`, or `snippets` when the head's `texdojo.toml` has a `[snippets]` section.
    #[serde(default = "default_kind")]
    pub kind: String,
}

/// A normal LaTeX document.
pub const KIND_DOCUMENT: &str = "document";
/// A snippet document: a list of `\snippet{title}` blocks, each built as its own small page.
pub const KIND_SNIPPETS: &str = "snippets";
/// A class document: a LaTeX class (`.cls` and helper files) with its own specimens.
pub const KIND_CLASS: &str = "class";

fn default_kind() -> String {
    KIND_DOCUMENT.into()
}

/// What a snippet build made of each snippet: `GET /documents/{id}/snippets`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SnippetBuild {
    /// The commit built.
    pub commit: String,
    pub snippets: Vec<Snippet>,
    /// Errors outside any snippet (the preamble, the shared setup, texdojo.toml).
    pub errors: Vec<SnippetError>,
    /// Things worth telling the reader that are not TeX errors (a board's linked figure
    /// was not found, so it has no Current tile).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Snippet {
    /// Line of its `\snippet` command, from 1.
    pub line: u32,
    /// Last line that belongs to it.
    pub end_line: u32,
    /// From `\snippet{title}`; empty when untitled.
    pub title: String,
    /// Its page in the build's PDF, from 1; `None` when it made no page.
    pub page: Option<u32>,
    /// Ink bounding box on the uncropped page, in PDF points from the bottom left:
    /// `[x0, y0, x1, y1]`, with the crop margin already added. The kept PDF is cropped to it.
    pub bbox: Option<[f64; 4]>,
    /// Where the cropped page's top-left corner sits on the uncropped page, in points from
    /// its top-left: subtract it from SyncTeX positions (which are for the uncropped page).
    #[serde(default)]
    pub offset: Option<[f64; 2]>,
    pub errors: Vec<SnippetError>,
    /// A board's read-only "Current" tile: the linked figure as the document has it now
    /// (its `line` is 0). Never in a snippet document.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub current: bool,
}

/// Where boards live in a document: `.snippets/<name>.tex`.
pub const BOARDS_DIR: &str = ".snippets";

/// A snippet board: a file of `\snippet{title}` variants inside a document, built with
/// the document's own preamble: `GET /documents/{id}/boards`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Board {
    /// Its name: the file name without `.tex`.
    pub name: String,
    /// `.snippets/<name>.tex`.
    pub path: String,
    /// What it was made from, when it was made from a figure, equation or lines.
    pub link: Option<BoardLink>,
    /// Its snippets' titles, in order.
    pub snippets: Vec<String>,
}

/// The first line of a linked board: `% texdojo-board: file=main.tex label=fig:x env=figure line=70 hash=1a2b3c4d`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BoardLink {
    /// The file holding the figure.
    pub file: String,
    /// The figure's `\label`, when it has one: found again by it after edits move it.
    pub label: Option<String>,
    /// The environment (`figure`, `marginfigure`, `equation`, ...), or `lines` for a
    /// plain range of lines.
    pub env: String,
    /// Its first line when the board was made, from 1: a hint when the label is missing.
    pub line: u32,
    /// For `lines`: its last line when the board was made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_line: Option<u32>,
    /// Hash of the figure's body when the board was made (or last promoted into it):
    /// promoting refuses, unless forced, when the body changed since.
    pub hash: String,
    /// The snippet last promoted into the figure, by title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub promoted: Option<String>,
}

/// `POST /documents/{id}/boards`: a new board, empty or seeded from a figure.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NewBoard {
    /// File name without `.tex`: 1-40 of a-z, 0-9, `-`. Made from the figure's label or
    /// the first free `board-N` when left out.
    #[serde(default)]
    pub name: Option<String>,
    /// Seed from the figure or equation with this `\label`.
    #[serde(default)]
    pub label: Option<String>,
    /// Or from the environment around this line of `file` (from 1)...
    #[serde(default)]
    pub line: Option<u32>,
    /// ...or, with `end_line`, exactly these lines.
    #[serde(default)]
    pub end_line: Option<u32>,
    /// The file `line` is in (default: the main file).
    #[serde(default)]
    pub file: Option<String>,
    /// A board with no variants, only the link: it builds just the Current tile, the
    /// figure as the document has it (the editor's Edit in place). Named `<figure>-live`.
    #[serde(default)]
    pub empty: bool,
}

/// `POST /documents/{id}/boards`'s answer.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BoardCreated {
    pub board: Board,
    /// The commit that added it; `None` with `dry_run`.
    pub commit: Option<String>,
    /// The board file's text.
    pub text: String,
}

/// `POST /documents/{id}/boards/{name}/promote`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PromoteRequest {
    /// The snippet: its title, or its number from 1.
    pub snippet: String,
    /// Replace the figure even though it changed since the board was made.
    #[serde(default)]
    pub force: bool,
    /// Only work out the changes; commit nothing.
    #[serde(default)]
    pub dry_run: bool,
}

/// What promoting changes: whole new texts of the files it touches.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PromoteResult {
    /// `(path, new text)`: the figure's file (or the file its single `\input` loads),
    /// and the board, whose link now records the promotion.
    pub changes: Vec<FileText>,
    /// The commit made; `None` with `dry_run`.
    pub commit: Option<String>,
    /// A line for people: what went where.
    pub message: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FileText {
    pub path: String,
    pub text: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SnippetError {
    pub file: String,
    pub line: u32,
    pub message: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ShellEscape {
    /// `[build] shell_escape = true` in the head's `texdojo.toml`.
    pub requested: bool,
    /// The owner approved it; builds use it only when both are true.
    pub approved: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildSummary {
    pub id: String,
    pub commit: String,
    pub status: BuildStatus,
    pub started_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BuildStatus {
    Running,
    Ok,
    Failed,
    Timeout,
    Error,
}

impl BuildStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            BuildStatus::Running => "running",
            BuildStatus::Ok => "ok",
            BuildStatus::Failed => "failed",
            BuildStatus::Timeout => "timeout",
            BuildStatus::Error => "error",
        }
    }
    pub fn parse(s: &str) -> BuildStatus {
        match s {
            "running" => BuildStatus::Running,
            "ok" => BuildStatus::Ok,
            "failed" => BuildStatus::Failed,
            "timeout" => BuildStatus::Timeout,
            _ => BuildStatus::Error,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Build {
    pub id: String,
    pub document: String,
    pub commit: String,
    pub status: BuildStatus,
    pub started_at: String,
    pub duration_ms: Option<i64>,
    pub exit_code: Option<i64>,
    pub warnings: Option<i64>,
    /// Whether the PDF is still kept for this build's commit.
    pub has_pdf: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CreateDocument {
    /// The friendly name shown in lists and used for exported PDFs.
    pub title: String,
    /// Short path name; when left out the server asks Claude for one, or makes
    /// one from the title.
    #[serde(default)]
    pub slug: Option<String>,
    #[serde(default)]
    pub engine: Option<Engine>,
    #[serde(default)]
    pub main: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    /// `article` (default), `snippets`, `empty`, or the id or slug of a document to copy.
    #[serde(default)]
    pub template: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpdateDocument {
    /// The friendly name shown in lists and used for exported PDFs.
    #[serde(default)]
    pub title: Option<String>,
    /// A new short path name (slug). Scopes that named the old one keep working.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slug: Option<String>,
    #[serde(default)]
    pub tags: Option<Vec<String>>,
    #[serde(default)]
    pub engine: Option<Engine>,
    #[serde(default)]
    pub main: Option<String>,
    #[serde(default)]
    pub archived: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BuildRequest {
    /// Commit, tag or branch to compile; the head by default.
    #[serde(default)]
    pub rev: Option<String>,
    /// Overrides (and saves) the document's main file.
    #[serde(default)]
    pub main: Option<String>,
    /// Overrides (and saves) the document's engine.
    #[serde(default)]
    pub engine: Option<Engine>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExecRequest {
    /// Program and arguments, e.g. `["kpsewhich", "lennylab.cls"]`.
    pub cmd: Vec<String>,
}

/// Files at a commit and their git blob ids, keyed by relative path with `/` separators.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FileList {
    /// The commit listed; `None` for a document with no commits.
    pub commit: Option<String>,
    pub files: BTreeMap<String, String>,
    /// With `?since=<commit>`: files renamed since then, `[from, to]`, found by
    /// similarity like `git diff -M`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub renamed: Vec<[String; 2]>,
    /// With `?since=<commit>`: files deleted since then.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deleted: Vec<String>,
}

/// One step of `POST /documents/{id}/files/ops`. A path ending in `/` is a folder.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum FileOp {
    /// Rename or move a file or folder. Onto an existing folder (or a path ending in
    /// `/`), it goes inside, as in Finder.
    Move {
        from: String,
        to: String,
    },
    Delete {
        path: String,
    },
    /// A new text file; refused if the path is taken.
    Create {
        path: String,
        #[serde(default)]
        text: String,
    },
    /// Brings back a file or folder as it was at `rev` (an undone delete); refused if
    /// the path is taken now.
    Restore {
        path: String,
        rev: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileOpsRequest {
    pub ops: Vec<FileOp>,
    /// Rewrite `\input`, `\includegraphics`, `\addbibresource` and the like that name
    /// a renamed file by its exact path.
    #[serde(default = "yes")]
    pub update_refs: bool,
    /// The document's main file afterwards; needed when the ops delete it.
    #[serde(default)]
    pub main: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RefUpdate {
    pub file: String,
    pub count: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FileOpsResult {
    /// Head afterwards.
    pub commit: String,
    pub committed: bool,
    /// Files moved, `[from, to]`, a folder's files one by one.
    pub renamed: Vec<[String; 2]>,
    pub deleted: Vec<String>,
    pub created: Vec<String>,
    /// The document's main file afterwards.
    pub main: String,
    /// References rewritten, per file.
    pub refs: Vec<RefUpdate>,
}

/// First entry (`.texdojo/sync.json`) of a sync upload.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SyncHeader {
    /// The commit the local copy started from. A sync whose base is not the head is
    /// refused with 409, unless `merge` asks the server to merge it.
    pub base: Option<String>,
    #[serde(default)]
    pub delete: Vec<String>,
    #[serde(default)]
    pub message: Option<String>,
    /// An editor's automatic save: it may replace the head when the head is this
    /// owner's own autosave commit that nobody else has seen yet.
    #[serde(default)]
    pub autosave: bool,
    /// When `base` is not the head, three-way merge the upload with the head instead
    /// of refusing; only a clash on the same lines is refused with 409. The client
    /// must then pull, since the head holds changes its copy lacks.
    #[serde(default)]
    pub merge: bool,
}

/// Path of the sync header inside an upload.
pub const SYNC_HEADER: &str = ".texdojo/sync.json";

/// The editors' comment threads, kept in the document beside its source. The only file under
/// `.texdojo` that an upload may change.
pub const COMMENTS: &str = ".texdojo/comments.json";

/// `safe_rel_path` for a document's own files, which include its comment threads.
pub fn upload_path(path: &str) -> Option<PathBuf> {
    if path == COMMENTS {
        return Some(COMMENTS.into());
    }
    safe_rel_path(path)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncResult {
    pub written: usize,
    pub deleted: usize,
    /// Head after the sync.
    pub commit: Option<String>,
    /// Whether the sync made a new commit.
    pub committed: bool,
    /// The upload started from an older version and was merged with the head.
    #[serde(default)]
    pub merged: bool,
    /// The commit replaced the head's unseen autosave commit instead of stacking a new one.
    #[serde(default)]
    pub rolled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Version {
    pub commit: String,
    pub parents: Vec<String>,
    pub author: String,
    /// Set on commits an agent made.
    pub agent: Option<String>,
    pub session: Option<String>,
    pub message: String,
    pub time: String,
    pub tags: Vec<String>,
    pub build: Option<BuildStatus>,
    pub has_pdf: bool,
    /// Every file the commit changed is a snippet board (`.snippets/`): the editor's
    /// history folds runs of these into one row.
    #[serde(default)]
    pub boards_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TagRequest {
    pub name: String,
    #[serde(default)]
    pub rev: Option<String>,
}

/// POST /documents/{id}/unwrap: join hard-wrapped prose lines in a file's text.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnwrapRequest {
    /// The file's path in the document; only `.tex` files are joined.
    pub path: String,
    /// The text to join (the editor's buffer, saved or not).
    pub text: String,
    /// First and last line to join, 1-based and inclusive; the whole file when left out.
    #[serde(default)]
    pub from: Option<usize>,
    #[serde(default)]
    pub to: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnwrapResult {
    /// The joined text, or the text as sent when nothing was joined.
    pub text: String,
    /// How many line breaks were removed.
    pub joined: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RestoreRequest {
    pub rev: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IdentityKind {
    Owner,
    Agent,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Identity {
    pub id: String,
    pub name: String,
    pub kind: IdentityKind,
    /// Document ids or slugs this identity may open; `["*"]` for all.
    pub documents: Vec<String>,
    pub created_at: String,
    pub keys: Vec<SshKey>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateIdentity {
    pub name: String,
    #[serde(default)]
    pub documents: Vec<String>,
    /// An OpenSSH public key line to register with it.
    #[serde(default)]
    pub ssh_key: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IdentityCreated {
    pub identity: Identity,
    /// Shown once; the server keeps only its hash.
    pub token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateIdentity {
    #[serde(default)]
    pub documents: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SshKey {
    pub fingerprint: String,
    pub identity: String,
    pub algorithm: String,
    pub comment: String,
    pub added_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AddKey {
    pub public_key: String,
    /// Identity id or name; the caller's own identity by default.
    #[serde(default)]
    pub identity: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionStatus {
    /// Running; the agent can work in it.
    Active,
    /// Ended and fast-forwarded into the main line.
    Merged,
    /// Ended, but the main line moved meanwhile: the branch waits for review.
    Review,
    /// Ended with nothing to merge, or discarded after review.
    Closed,
}

impl SessionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            SessionStatus::Active => "active",
            SessionStatus::Merged => "merged",
            SessionStatus::Review => "review",
            SessionStatus::Closed => "closed",
        }
    }
    pub fn parse(s: &str) -> SessionStatus {
        match s {
            "active" => SessionStatus::Active,
            "merged" => SessionStatus::Merged,
            "review" => SessionStatus::Review,
            _ => SessionStatus::Closed,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub id: String,
    pub document: String,
    pub slug: String,
    pub identity: String,
    pub branch: String,
    /// Main-line commit the branch started from.
    pub base: String,
    pub last_commit: Option<String>,
    pub status: SessionStatus,
    pub started_at: String,
    pub last_active_at: String,
    pub ended_at: Option<String>,
    pub note: Option<String>,
    /// Opened by a Claude run (a chat), not over SSH or the CLI.
    #[serde(default)]
    pub agent: bool,
    /// The session's latest Claude run.
    #[serde(default)]
    pub last_run: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SaveRequest {
    #[serde(default)]
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SaveResult {
    pub commit: Option<String>,
    pub committed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EndResult {
    pub session: Session,
    /// What happened to the branch, in words.
    pub outcome: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DepsStatus {
    pub manifest_hash: String,
    pub packages: Vec<String>,
    /// Image builds and sessions run on.
    pub image: String,
    pub present: bool,
    pub size_bytes: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackageUsage {
    pub package: String,
    pub documents: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BackupStatus {
    pub snapshots_enabled: bool,
    /// The restic repository with any credentials removed.
    pub repository: Option<String>,
    pub last_snapshot_at: Option<String>,
    pub last_run: Option<BackupRun>,
    pub last_drill: Option<BackupRun>,
    pub next_run_at: Option<String>,
    pub mirror_enabled: bool,
    pub mirror: Vec<MirrorState>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupRun {
    pub kind: String,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub ok: bool,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MirrorState {
    pub document: String,
    pub remote: String,
    pub pushed: Option<String>,
    pub head: Option<String>,
    pub last_error: Option<String>,
    pub last_attempt_at: Option<String>,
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
pub struct WhoAmI {
    pub identity: String,
    pub name: String,
    pub kind: IdentityKind,
    pub ssh: Option<String>,
}

/// Which kind of Claude credential the gateway holds for someone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialKind {
    /// A claude.ai subscription token from `claude setup-token`.
    Oauth,
    /// A Claude Console API key.
    ApiKey,
}

impl CredentialKind {
    pub fn as_str(self) -> &'static str {
        match self {
            CredentialKind::Oauth => "oauth",
            CredentialKind::ApiKey => "api_key",
        }
    }

    pub fn parse(s: &str) -> Option<CredentialKind> {
        match s {
            "oauth" => Some(CredentialKind::Oauth),
            "api_key" => Some(CredentialKind::ApiKey),
            _ => None,
        }
    }

    /// Guesses the kind from the secret's prefix.
    pub fn detect(secret: &str) -> Option<CredentialKind> {
        if secret.starts_with("sk-ant-oat") {
            Some(CredentialKind::Oauth)
        } else if secret.starts_with("sk-ant-api") || secret.starts_with("sk-ant-admin") {
            Some(CredentialKind::ApiKey)
        } else {
            None
        }
    }
}

/// The caller's stored Claude credential, without the secret.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentCredential {
    pub configured: bool,
    pub kind: Option<CredentialKind>,
    /// The first and last few characters, e.g. `sk-ant-oat01-…Xy9z`.
    pub hint: Option<String>,
    pub created_at: Option<String>,
    pub last_used_at: Option<String>,
}

/// `PUT /agent/credentials`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetCredential {
    pub secret: String,
    /// Detected from the secret's prefix when left out.
    #[serde(default)]
    pub kind: Option<CredentialKind>,
    /// Check the credential with a tiny request before storing it (default true).
    #[serde(default)]
    pub verify: Option<bool>,
}

/// Result of checking a credential against the Claude API.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CredentialCheck {
    pub ok: bool,
    pub kind: CredentialKind,
    /// HTTP status from the Claude API, when it answered.
    pub status: Option<u16>,
    pub message: String,
}

/// Per-run limits; each is capped by the server's own setting.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RunLimits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turns: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minutes: Option<u64>,
    /// Uncached input + cache writes + output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
    /// Estimated dollars; binds API keys only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usd: Option<f64>,
}

/// `POST /documents/{id}/agent/runs`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StartRun {
    pub prompt: String,
    #[serde(default)]
    pub model: Option<String>,
    /// Continue in this session (yours, on this document) instead of the current
    /// one, or `"new"` for a fresh session (a new chat).
    #[serde(default)]
    pub session: Option<String>,
    #[serde(default)]
    pub limits: Option<RunLimits>,
    /// `low`, `medium`, `high`, `xhigh` or `max`; the model's default when unset.
    #[serde(default)]
    pub effort: Option<String>,
    /// Whether each turn merges into main on its own (default `auto`).
    #[serde(default)]
    pub accept: Option<AcceptMode>,
}

/// How a run's turns reach the main line.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcceptMode {
    /// Each turn merges into main when it ends (a conflict waits for review).
    #[default]
    Auto,
    /// Turns stay on the session branch until the owner merges it.
    Manual,
}

impl AcceptMode {
    pub fn as_str(self) -> &'static str {
        match self {
            AcceptMode::Auto => "auto",
            AcceptMode::Manual => "manual",
        }
    }
    pub fn parse(s: &str) -> AcceptMode {
        if s == "auto" {
            AcceptMode::Auto
        } else {
            AcceptMode::Manual
        }
    }
}

/// `POST /agent/runs/{rid}/title`: renames the run's chat (every run in its session).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunTitle {
    pub title: String,
}

/// `POST /agent/runs/{rid}/accept`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunAccept {
    pub mode: AcceptMode,
}

/// A turn of a run: its commit, and where it went.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunTurn {
    pub turn: u32,
    pub commit: String,
    /// `branch` (kept on the session branch), `merged`, `conflict` or `reverted`.
    pub status: String,
    /// The main-line commit that took it in (or reverted it).
    pub main_commit: Option<String>,
    pub at: String,
    /// `turn`, or `resolve`: a turn TeX dojo started so Claude would resolve a clash
    /// between its work and the owner's edits.
    #[serde(default = "turn_kind")]
    pub kind: String,
    /// A resolve turn: the owner's main line it merged with, and the chat's tip before it.
    #[serde(default)]
    pub resolves_main: Option<String>,
    #[serde(default)]
    pub resolves_tip: Option<String>,
    /// A resolve turn: the files that clashed.
    #[serde(default)]
    pub paths: Vec<String>,
    /// False for a resolve turn the owner hasn't looked at yet.
    #[serde(default = "yes")]
    pub reviewed: bool,
}

fn turn_kind() -> String {
    "turn".into()
}

fn yes() -> bool {
    true
}

/// A read-only folder attached to a document (`/volumes/<name>` in its containers).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Volume {
    pub name: String,
    /// Whether the editor serving it is connected now.
    pub connected: bool,
    /// Seconds since its editor went away (0 while connected).
    pub idle_secs: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    /// Waiting for a free run slot.
    Queued,
    Starting,
    Running,
    /// Claude finished and nothing was left to do.
    Done,
    /// Someone stopped it.
    Stopped,
    /// It reached a limit.
    Limit,
    Failed,
    /// The server restarted while it ran.
    Interrupted,
}

impl RunStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            RunStatus::Queued => "queued",
            RunStatus::Starting => "starting",
            RunStatus::Running => "running",
            RunStatus::Done => "done",
            RunStatus::Stopped => "stopped",
            RunStatus::Limit => "limit",
            RunStatus::Failed => "failed",
            RunStatus::Interrupted => "interrupted",
        }
    }

    pub fn parse(s: &str) -> RunStatus {
        match s {
            "queued" => RunStatus::Queued,
            "starting" => RunStatus::Starting,
            "running" => RunStatus::Running,
            "done" => RunStatus::Done,
            "stopped" => RunStatus::Stopped,
            "limit" => RunStatus::Limit,
            "interrupted" => RunStatus::Interrupted,
            _ => RunStatus::Failed,
        }
    }

    pub fn is_live(self) -> bool {
        matches!(
            self,
            RunStatus::Queued | RunStatus::Starting | RunStatus::Running
        )
    }
}

/// Tokens and estimated cost so far.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RunUsage {
    pub calls: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub web_searches: u64,
    /// At standard API prices, whatever the credential.
    pub cost_usd: f64,
}

/// Usage of one requester, document or model in a usage report.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageGroup {
    /// Requester id, document id or model name.
    pub id: String,
    /// Requester name or document slug (the model name for models).
    pub name: String,
    pub runs: u64,
    #[serde(flatten)]
    pub usage: RunUsage,
}

/// Claude usage since a point in time (`GET /agent/usage`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageReport {
    pub since: String,
    pub runs: u64,
    pub total: RunUsage,
    pub by_requester: Vec<UsageGroup>,
    pub by_document: Vec<UsageGroup>,
    pub by_model: Vec<UsageGroup>,
}

/// One agent run: a conversation with Claude inside a session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentRun {
    pub id: String,
    pub document: String,
    pub slug: String,
    pub session: String,
    /// The person the run works for.
    pub requested_by: String,
    /// The agent identity its commits are authored by.
    pub agent: String,
    pub model: String,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub accept: AcceptMode,
    pub status: RunStatus,
    pub prompt: String,
    /// The chat's title: Claude's suggestion after the first reply, or the one the person
    /// gave it. None until then (show the prompt's first line).
    #[serde(default)]
    pub title: Option<String>,
    pub turns: u32,
    pub limits: RunLimits,
    pub usage: RunUsage,
    pub error: Option<String>,
    pub started_at: String,
    pub ended_at: Option<String>,
    /// Sequence number of the last event so far.
    pub last_seq: u64,
}

/// `POST /agent/runs/{rid}/messages`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunMessage {
    pub text: String,
}

/// `POST /agent/runs/{rid}/model`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunModel {
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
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
    /// A build started: its id and the commit it compiles.
    Started { build_id: String, commit: String },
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

/// Who started a build or looked at a page, on the change feed.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BuildBy {
    /// An identity name: the owner, an MCP connection ("claude-code"), a chat's agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Claude started it (an editor chat, an MCP connection, an agent's SSH session).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub agent: bool,
    /// TeX dojo started it when an agent's work ended (the end-of-turn build).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto: bool,
    /// The agent session (an editor chat's session) it came from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// The agent run it came from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<String>,
}

/// One line of a document's change feed, `GET /documents/{id}/events` (ndjson).
///
/// The feed opens with a `head` line for the current main line, so a client that
/// reconnects learns what it missed. After that: a `head` line whenever main moves
/// (a save, an MCP edit, an accepted agent turn, a restore...), a `build` line when
/// any build of the document starts (`running`) and ends, a `view` line when Claude looks
/// at a page, and a `keepalive` line every 20 s of quiet.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum DocEvent {
    Head {
        /// The new tip of main; `None` for a document without commits.
        commit: Option<String>,
        /// Who moved it (an identity name), when the server knows.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        editor: Option<String>,
    },
    Build {
        build_id: String,
        /// The commit built; not always main (agent turns build their session branch).
        commit: String,
        /// `running` when the build starts, then how it ended.
        status: BuildStatus,
        /// Who started it, when the server knows (servers before 2026-12 send nothing).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<BuildBy>,
        /// Whether `commit` was main's tip (or behind it) when the build started; false for
        /// a chat turn still on its own branch.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on_main: Option<bool>,
        /// The first TeX error, for a build that did not pass.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// Claude looked at a page of a build, or at a snippet of a board (`view_pdf`,
    /// `texdojo view`).
    View {
        by: BuildBy,
        /// The commit of the build looked at.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        commit: Option<String>,
        /// The page of the document's PDF, from 1.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        page: Option<u32>,
        /// A board's name, when Claude looked at a snippet instead.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        board: Option<String>,
        /// The snippet's title ("Current" for the Current tile).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        snippet: Option<String>,
    },
    /// A snippet board of the document was built (by anyone: the editor, MCP, an agent).
    Board {
        /// The board's name (`.snippets/<name>.tex`).
        name: String,
        commit: String,
        /// Whether a PDF came out (single snippets may still have errors).
        ok: bool,
    },
    Keepalive,
}

/// Git's blob id (SHA-1 of `blob <len>\0<data>`) of a file's contents, in hex.
pub fn git_blob_id_reader(mut r: impl Read, len: u64) -> std::io::Result<String> {
    use sha1::Digest as _;
    let mut h = sha1::Sha1::new();
    h.update(format!("blob {len}\0").as_bytes());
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

pub fn git_blob_id_file(path: &Path) -> std::io::Result<String> {
    let f = std::fs::File::open(path)?;
    let len = f.metadata()?.len();
    git_blob_id_reader(f, len)
}

pub fn git_blob_id(data: &[u8]) -> String {
    git_blob_id_reader(data, data.len() as u64).unwrap_or_default()
}

/// Whether `slug` is a valid document slug: 1-40 of `a-z 0-9 -`, starting with a letter or digit.
pub fn valid_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug.len() <= 40
        && slug
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !slug.starts_with('-')
        && !slug.ends_with('-')
}

/// A slug made from a title: `My Lab Report (v2)` gives `my-lab-report-v2`.
pub fn slugify(title: &str) -> String {
    let mut out = String::new();
    for c in title.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
        if out.len() >= 40 {
            break;
        }
    }
    let s = out.trim_end_matches('-').to_string();
    if s.is_empty() {
        "doc".into()
    } else {
        s
    }
}

/// The file name an exported PDF gets: the document's friendly name with the
/// characters file systems refuse taken out, or the slug if nothing is left.
/// `Lab 8: RC circuits` gives `Lab 8 - RC circuits.pdf`.
pub fn pdf_file_name(title: &str, slug: &str) -> String {
    let mut out = String::new();
    for c in title.trim().chars() {
        match c {
            ':' => out.push_str(" -"),
            '/' | '\\' | '|' => out.push('-'),
            '*' | '?' | '"' | '<' | '>' => {}
            c if c.is_control() => out.push(' '),
            c => out.push(c),
        }
    }
    let mut name = out.split_whitespace().collect::<Vec<_>>().join(" ");
    name = name
        .trim_matches(|c: char| c == '.' || c == ' ')
        .to_string();
    if name.chars().count() > 120 {
        name = name
            .chars()
            .take(120)
            .collect::<String>()
            .trim_end()
            .to_string();
    }
    if name.is_empty() {
        name = slug.to_string();
    }
    format!("{name}.pdf")
}

/// Files and folders never committed, whatever the ignore files say.
pub fn always_ignored(rel: &str) -> bool {
    rel.split('/').any(|c| {
        c.starts_with('.') || c == "__pycache__" || c.starts_with("_minted") || c.ends_with(".pyc")
    })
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
        assert!(upload_path(".texdojo/env.json").is_none());
        assert!(safe_rel_path(COMMENTS).is_none());
        assert_eq!(upload_path(COMMENTS), Some(PathBuf::from(COMMENTS)));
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
    fn blob_ids_match_git() {
        // `printf hello | git hash-object --stdin`
        assert_eq!(
            git_blob_id(b"hello"),
            "b6fc4c620b67d95f953a5c1c1230aaab5db5a1b0"
        );
        assert_eq!(git_blob_id(b""), "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391");
    }

    #[test]
    fn pdf_names() {
        assert_eq!(
            pdf_file_name("Lab 8: RC circuits", "lab08"),
            "Lab 8 - RC circuits.pdf"
        );
        assert_eq!(pdf_file_name("a/b \\ c?", "x"), "a-b - c.pdf");
        assert_eq!(pdf_file_name("  ...  ", "lab08"), "lab08.pdf");
        assert_eq!(pdf_file_name("Résumé", "cv"), "Résumé.pdf");
    }

    #[test]
    fn slugs() {
        assert_eq!(slugify("My Lab Report (v2)"), "my-lab-report-v2");
        assert_eq!(slugify("!!!"), "doc");
        assert!(valid_slug("rc-lab"));
        assert!(!valid_slug("-x"));
        assert!(!valid_slug("Rc"));
        assert!(always_ignored(".git/config"));
        assert!(always_ignored("figs/__pycache__/a.pyc"));
        assert!(!always_ignored("figs/a.pdf"));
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

// ---------------------------------------------------------------------------- classes

/// Where a document's classes are mounted in its containers: `/classes/<name>`.
pub const CLASSES_DIR: &str = "/classes";
/// The lock file next to `texdojo.toml`: the commit each class resolved to.
pub const LOCK_FILE: &str = "texdojo.lock";
/// A ref that follows the class document's main line without a lock (a dev link).
pub const LIVE_REF: &str = "live";

/// A class document as the Document classes explorer shows it: `GET /classes`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ClassInfo {
    /// The class name: the class document's short name (`twocol` for twocol.cls).
    pub name: String,
    pub document_id: String,
    pub title: String,
    /// Main-line commit.
    pub head: Option<String>,
    pub updated_at: String,
    /// Release tags (`v1.2`), newest first.
    pub releases: Vec<String>,
    /// The GitHub link, when there is one.
    pub github: Option<GithubLink>,
    /// Documents that list this class in `[classes]`.
    pub used_by: Vec<ClassUse>,
    /// Specimens this class builds, in order.
    pub specimens: Vec<String>,
    /// Option-set variants from `[class] options`, and patch variants from `.variants/`.
    pub variants: Vec<ClassVariant>,
    /// Release requests from agents, waiting for the owner.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub release_requests: Vec<ReleaseRequest>,
}

/// A document that uses a class.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ClassUse {
    pub document_id: String,
    pub slug: String,
    pub title: String,
    /// The ref in its `[classes]` entry.
    pub r#ref: String,
    /// The commit its lock pins; `None` for `live` or before it is locked.
    pub commit: Option<String>,
}

/// One variant of a class: an option set (`draft,10pt`) or a patch file loaded after
/// the class (`.variants/<name>.tex`). The base variant is named `base`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ClassVariant {
    pub name: String,
    /// `base`, `options` or `patch`.
    pub kind: String,
    /// Class options, for `options` variants.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub options: String,
    /// `.variants/<name>.tex`, for `patch` variants.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// A class document's GitHub remote and how far apart they are.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GithubLink {
    /// `owner/name`.
    pub repo: String,
    pub url: String,
    /// `in_sync`, `ahead`, `behind`, `diverged`, `conflict`, `error` or `syncing`.
    pub state: String,
    /// Whether the server can push (it has a GitHub token).
    pub can_push: bool,
    pub last_sync: Option<String>,
    /// The last error, or what a conflict touched.
    pub detail: Option<String>,
}

/// An agent asking the owner to tag a release.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReleaseRequest {
    pub id: String,
    pub version: String,
    pub commit: String,
    pub requested_by: String,
    pub note: String,
    pub created_at: String,
}

/// `POST /classes`: a new class document.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CreateClass {
    /// Class name: 1-40 of a-z, 0-9 and `-`; also the document's short name.
    pub name: String,
    #[serde(default)]
    pub title: Option<String>,
    /// `article` (default), `blank`, or another class document's name to copy.
    #[serde(default)]
    pub from: Option<String>,
    /// Also create a private GitHub repo and link it.
    #[serde(default)]
    pub github: bool,
}

/// `POST /classes/link`: import an existing class repo (GitHub or any git URL) and link it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LinkClass {
    pub url: String,
    /// Class name; the repo's name when left out.
    #[serde(default)]
    pub name: Option<String>,
}

/// `POST /classes/{name}/github`: create a repo for the class or link an existing one.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GithubRequest {
    /// `owner/name` or a URL of an existing repo; left out, a new private repo is made.
    #[serde(default)]
    pub repo: Option<String>,
}

/// `POST /classes/{name}/github/resolve`: settle a conflict with GitHub.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GithubResolve {
    /// `ours` (keep TeX dojo's files), `theirs` (take GitHub's), or `markers` (merge
    /// with conflict markers to fix in the editor).
    pub take: String,
}

/// `POST /classes/{name}/release`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReleaseClass {
    /// `1.2` or `v1.2`; the tag is always `v` + the version.
    pub version: String,
    /// Commit to tag; the head when left out.
    #[serde(default)]
    pub commit: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
}

/// A document's class entries with what they resolve to: `GET /documents/{id}/classes`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DocClass {
    pub name: String,
    pub r#ref: String,
    /// The locked commit; `None` for `live`.
    pub commit: Option<String>,
    /// The newest commit of the ref now.
    pub latest: Option<String>,
    /// The class document exists.
    pub found: bool,
}

/// `POST /documents/{id}/classes`: use a class (writes `texdojo.toml` and `texdojo.lock`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SetClass {
    pub name: String,
    /// `main` when left out.
    #[serde(default)]
    pub r#ref: Option<String>,
    /// Also point `\documentclass` in the main file at it.
    #[serde(default)]
    pub documentclass: bool,
}

/// `POST /documents/{id}/classes/update`: move locks to the newest commit of their refs.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpdateClasses {
    /// Only this class; all when left out.
    #[serde(default)]
    pub name: Option<String>,
}

/// A specimen on the shelf: `GET /specimens`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SpecimenInfo {
    pub name: String,
    pub title: String,
    pub description: String,
    /// `builtin`, or `document` for a document used as a specimen.
    pub source: String,
}

/// `POST /classes/{name}/specimens/build`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SpecimenBuildRequest {
    /// Specimens to build; the class's own list when empty.
    #[serde(default)]
    pub specimens: Vec<String>,
    /// Variants to build; `base` only when empty. `all` builds every variant.
    #[serde(default)]
    pub variants: Vec<String>,
    /// Commit of the class document; its head when left out.
    #[serde(default)]
    pub commit: Option<String>,
}

/// The result of one specimen build.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SpecimenResult {
    pub specimen: String,
    pub variant: String,
    pub commit: String,
    pub ok: bool,
    pub pages: u32,
    pub seconds: f64,
    pub errors: Vec<SpecimenProblem>,
    pub warnings: Vec<SpecimenProblem>,
    /// Overfull and underfull boxes.
    pub boxes: Vec<SpecimenProblem>,
    /// Parts of the specimen left out because they failed in this class: `at` is the
    /// line that failed, `message` names the part and the error.
    #[serde(default)]
    pub skipped: Vec<SpecimenProblem>,
    pub built_at: String,
}

/// An error, warning or bad box from a specimen's log.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SpecimenProblem {
    /// The page it was on, when the log tells.
    pub page: Option<u32>,
    /// `file:line` in the class document (`twocol.cls:120`) or the specimen.
    pub at: Option<String>,
    pub message: String,
}
