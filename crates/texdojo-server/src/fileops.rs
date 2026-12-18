//! Renaming, deleting and creating a document's files (`POST /documents/{id}/files/ops`).
//!
//! The ops apply to the tree at main's head, not to a client's copy: a rename moves the
//! blob the server already holds, so it can never carry stale text. Everything lands as
//! one commit, together with what the change implies: the main file follows a rename,
//! comment threads follow their file, and (when asked) `\input`-style references to a
//! renamed file are rewritten.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use axum::http::StatusCode;
use git2::{build::TreeUpdateBuilder, FileMode, ObjectType, Oid, Repository};
use texdojo_api::{
    safe_rel_path, FileOp, FileOpsRequest, FileOpsResult, RefUpdate, SessionStatus, COMMENTS,
};

use crate::api::{ApiResult, AppError};
use crate::auth::Caller;
use crate::db::{self, DocRow};
use crate::docs::{self, with_repo};
use crate::gitrepo::{self, MAIN};
use crate::SharedState;

/// Files the ops never move or delete: the server and the boards API own them.
fn guarded(path: &str) -> bool {
    path == crate::manifest::FILE
        || path == "texdojo.lock"
        || path == ".snippets"
        || path.starts_with(".snippets/")
}

/// Commands whose argument names a file, and the extensions TeX tries when it has none.
const REF_COMMANDS: &[(&str, &[&str])] = &[
    ("input", &["tex"]),
    ("include", &["tex"]),
    ("subfile", &["tex"]),
    ("includeonly", &["tex"]),
    (
        "includegraphics",
        &["pdf", "png", "jpg", "jpeg", "eps", "svg"],
    ),
    ("includesvg", &["svg"]),
    ("includepdf", &["pdf"]),
    ("includestandalone", &["tex"]),
    ("addbibresource", &[]),
    ("bibliography", &["bib"]),
    ("lstinputlisting", &[]),
    ("inputminted", &[]),
    ("verbatiminput", &[]),
];

/// Files whose text is searched for references.
fn holds_refs(path: &str) -> bool {
    [".tex", ".sty", ".cls", ".ltx", ".dtx"]
        .iter()
        .any(|e| path.ends_with(e))
}

#[derive(Debug)]
struct Plan {
    /// path -> (blob, mode), after the ops.
    files: BTreeMap<String, (Oid, i32)>,
    renamed: Vec<[String; 2]>,
    deleted: Vec<String>,
    created: Vec<String>,
}

fn refuse(msg: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(Refused(msg.into()))
}

/// A request that can't be done as asked (409), as opposed to a server failure.
#[derive(Debug)]
struct Refused(String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// A path as given, checked: `(path without a trailing /, names a folder)`.
fn check_path(p: &str) -> Result<(String, bool)> {
    let folder = p.ends_with('/');
    let bare = p.trim_end_matches('/');
    match safe_rel_path(bare) {
        Some(rel) => Ok((texdojo_api::wire_path(&rel), folder)),
        None => Err(refuse(format!("{p}: invalid path"))),
    }
}

fn is_folder(files: &BTreeMap<String, (Oid, i32)>, path: &str) -> bool {
    let prefix = format!("{path}/");
    files
        .range(prefix.clone()..)
        .next()
        .is_some_and(|(k, _)| k.starts_with(&prefix))
}

fn under(files: &BTreeMap<String, (Oid, i32)>, path: &str) -> Vec<String> {
    let prefix = format!("{path}/");
    files
        .range(prefix.clone()..)
        .take_while(|(k, _)| k.starts_with(&prefix))
        .map(|(k, _)| k.clone())
        .collect()
}

fn base_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Applies the ops, in order, to the files of the head.
fn plan(repo: &Repository, files: BTreeMap<String, (Oid, i32)>, ops: &[FileOp]) -> Result<Plan> {
    let mut p = Plan {
        files,
        renamed: vec![],
        deleted: vec![],
        created: vec![],
    };
    for op in ops {
        match op {
            FileOp::Move { from, to } => {
                let (from, _) = check_path(from)?;
                let (to_bare, to_folder) = check_path(to)?;
                let moves: Vec<(String, String)> = if p.files.contains_key(&from) {
                    // A file: onto a folder, it goes inside.
                    let to = if to_folder || is_folder(&p.files, &to_bare) {
                        format!("{to_bare}/{}", base_name(&from))
                    } else {
                        to_bare.clone()
                    };
                    vec![(from.clone(), to)]
                } else if is_folder(&p.files, &from) {
                    let to = if to_folder || is_folder(&p.files, &to_bare) {
                        format!("{to_bare}/{}", base_name(&from))
                    } else {
                        to_bare.clone()
                    };
                    if to == from || to.starts_with(&format!("{from}/")) {
                        return Err(refuse(format!("can't move {from}/ into itself")));
                    }
                    under(&p.files, &from)
                        .into_iter()
                        .map(|f| {
                            let rest = &f[from.len()..];
                            (f.clone(), format!("{to}{rest}"))
                        })
                        .collect()
                } else {
                    return Err(refuse(format!("{from} doesn't exist")));
                };
                for (f, t) in &moves {
                    if guarded(f) || guarded(t) {
                        return Err(refuse(format!("{f} can't be renamed")));
                    }
                    if f == t {
                        continue;
                    }
                    if p.files.contains_key(t) || is_folder(&p.files, t) {
                        return Err(refuse(format!("{t} already exists")));
                    }
                    // a folder can't share its name with a file on the way down
                    let mut dir = t.as_str();
                    while let Some((parent, _)) = dir.rsplit_once('/') {
                        if p.files.contains_key(parent) {
                            return Err(refuse(format!("{parent} is a file, not a folder")));
                        }
                        dir = parent;
                    }
                }
                for (f, t) in moves {
                    if f == t {
                        continue;
                    }
                    let entry = p.files.remove(&f).expect("checked above");
                    p.files.insert(t.clone(), entry);
                    // a file moved twice in one call keeps one entry, from its first path
                    if let Some(r) = p.renamed.iter_mut().find(|r| r[1] == f) {
                        r[1] = t;
                    } else if let Some(c) = p.created.iter_mut().find(|c| **c == f) {
                        *c = t;
                    } else {
                        p.renamed.push([f, t]);
                    }
                }
                p.renamed.retain(|r| r[0] != r[1]);
            }
            FileOp::Delete { path } => {
                let (path, _) = check_path(path)?;
                let gone: Vec<String> = if p.files.contains_key(&path) {
                    vec![path.clone()]
                } else if is_folder(&p.files, &path) {
                    under(&p.files, &path)
                } else {
                    return Err(refuse(format!("{path} doesn't exist")));
                };
                for f in &gone {
                    if guarded(f) {
                        return Err(refuse(format!("{f} can't be deleted")));
                    }
                }
                for f in gone {
                    p.files.remove(&f);
                    if let Some(i) = p.created.iter().position(|c| *c == f) {
                        p.created.remove(i);
                    } else if let Some(i) = p.renamed.iter().position(|r| r[1] == f) {
                        let r = p.renamed.remove(i);
                        p.deleted.push(r[0].clone());
                    } else {
                        p.deleted.push(f);
                    }
                }
            }
            FileOp::Restore { path, rev } => {
                let (path, _) = check_path(path)?;
                let at = gitrepo::resolve(repo, rev).map_err(|e| refuse(format!("{e:#}")))?;
                let then = entries(repo, at)?;
                let back: Vec<(String, (Oid, i32))> = match then.get(&path) {
                    Some(e) => vec![(path.clone(), *e)],
                    None => under(&then, &path)
                        .into_iter()
                        .map(|f| {
                            let e = then[&f];
                            (f, e)
                        })
                        .collect(),
                };
                if back.is_empty() {
                    return Err(refuse(format!("{path} wasn't there in {rev}")));
                }
                for (f, _) in &back {
                    if guarded(f) {
                        return Err(refuse(format!("{f} can't be restored here")));
                    }
                    if p.files.contains_key(f) || is_folder(&p.files, f) {
                        return Err(refuse(format!("{f} already exists")));
                    }
                }
                for (f, e) in back {
                    p.files.insert(f.clone(), e);
                    p.created.push(f);
                }
            }
            FileOp::Create { path, text } => {
                let (path, folder) = check_path(path)?;
                if folder {
                    return Err(refuse(format!(
                        "{path}/: a folder is made by putting a file in it"
                    )));
                }
                if guarded(&path) {
                    return Err(refuse(format!("{path} can't be created here")));
                }
                if p.files.contains_key(&path) || is_folder(&p.files, &path) {
                    return Err(refuse(format!("{path} already exists")));
                }
                let mut dir = path.as_str();
                while let Some((parent, _)) = dir.rsplit_once('/') {
                    if p.files.contains_key(parent) {
                        return Err(refuse(format!("{parent} is a file, not a folder")));
                    }
                    dir = parent;
                }
                let blob = repo.blob(text.as_bytes())?;
                p.files.insert(path.clone(), (blob, FileMode::Blob.into()));
                p.created.push(path);
            }
        }
    }
    Ok(p)
}

/// Every file at `commit` with its blob and mode.
fn entries(repo: &Repository, commit: Oid) -> Result<BTreeMap<String, (Oid, i32)>> {
    let mut out = BTreeMap::new();
    let tree = repo.find_commit(commit)?.tree()?;
    tree.walk(git2::TreeWalkMode::PreOrder, |dir, e| {
        if e.kind() == Some(ObjectType::Blob) {
            if let Ok(name) = e.name() {
                out.insert(format!("{dir}{name}"), (e.id(), e.filemode()));
            }
        }
        git2::TreeWalkResult::Ok
    })?;
    Ok(out)
}

/// Rewrites references to renamed files in one file's text: `(new text, count)`.
pub fn rewrite_refs(text: &str, renamed: &[[String; 2]]) -> (String, usize) {
    let mut out = String::with_capacity(text.len());
    let mut count = 0;
    let mut rest = text;
    while let Some(i) = rest.find('\\') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let name_len = rest[1..]
            .find(|c: char| !c.is_ascii_alphabetic())
            .unwrap_or(rest.len() - 1);
        let name = &rest[1..1 + name_len];
        let Some((_, exts)) = REF_COMMANDS.iter().find(|(n, _)| *n == name) else {
            // `\\` and `\{` escape the next character: step over it as a whole
            let take = if name_len > 0 {
                1 + name_len
            } else {
                1 + rest[1..].chars().next().map_or(0, char::len_utf8)
            };
            out.push_str(&rest[..take]);
            rest = &rest[take..];
            continue;
        };
        // \cmd*  [opts]  {arg}: spaces, a star and one optional argument may come first
        let mut j = 1 + name_len;
        let b = rest.as_bytes();
        let skip_ws = |j: &mut usize| {
            while *j < b.len() && (b[*j] == b' ' || b[*j] == b'\t') {
                *j += 1;
            }
        };
        if j < b.len() && b[j] == b'*' {
            j += 1;
        }
        skip_ws(&mut j);
        if j < b.len() && b[j] == b'[' {
            match rest[j..].find(']') {
                Some(k) => j += k + 1,
                None => {
                    out.push_str(&rest[..j]);
                    rest = &rest[j..];
                    continue;
                }
            }
            skip_ws(&mut j);
        }
        if j >= b.len() || b[j] != b'{' {
            out.push_str(&rest[..j]);
            rest = &rest[j..];
            continue;
        }
        let Some(close) = rest[j..].find('}') else {
            out.push_str(&rest[..j]);
            rest = &rest[j..];
            continue;
        };
        let arg = &rest[j + 1..j + close];
        out.push_str(&rest[..j + 1]);
        // \bibliography{a,b} and \includeonly{a,b} take lists
        let parts: Vec<String> = arg
            .split(',')
            .map(|part| {
                let lead = &part[..part.len() - part.trim_start().len()];
                let trail = &part[part.trim_end().len()..];
                let p = part.trim();
                let (dot, bare) = match p.strip_prefix("./") {
                    Some(b) => ("./", b),
                    None => ("", p),
                };
                for [from, to] in renamed {
                    if bare == from {
                        count += 1;
                        return format!("{lead}{dot}{to}{trail}");
                    }
                    for e in exts.iter() {
                        let (Some(fb), Some(tb)) = (
                            from.strip_suffix(&format!(".{e}")),
                            to.strip_suffix(&format!(".{e}")),
                        ) else {
                            continue;
                        };
                        if bare == fb {
                            count += 1;
                            return format!("{lead}{dot}{tb}{trail}");
                        }
                    }
                    if exts.iter().any(|e| from.ends_with(&format!(".{e}")))
                        && !exts.iter().any(|e| to.ends_with(&format!(".{e}")))
                        && Some(bare) == from.rsplit_once('.').map(|(b, _)| b)
                    {
                        // the extension changed to one TeX wouldn't add: spell it out
                        count += 1;
                        return format!("{lead}{dot}{to}{trail}");
                    }
                }
                part.to_string()
            })
            .collect();
        out.push_str(&parts.join(","));
        out.push('}');
        rest = &rest[j + close + 1..];
    }
    out.push_str(rest);
    (out, count)
}

/// Moves comment threads to their file's new path; threads on a deleted file are kept
/// and marked `orphaned`. `None` when nothing changed.
fn move_comments(json: &[u8], renamed: &[[String; 2]], deleted: &[String]) -> Option<String> {
    let mut v: serde_json::Value = serde_json::from_slice(json).ok()?;
    let threads = v.get_mut("threads")?.as_array_mut()?;
    let mut changed = false;
    for t in threads.iter_mut() {
        let Some(file) = t.get("file").and_then(|f| f.as_str()).map(str::to_string) else {
            continue;
        };
        if let Some([_, to]) = renamed.iter().find(|r| r[0] == file) {
            t["file"] = serde_json::Value::String(to.clone());
            changed = true;
        } else if deleted.contains(&file) {
            t["orphaned"] = serde_json::Value::Bool(true);
            changed = true;
        }
    }
    if !changed {
        return None;
    }
    Some(serde_json::to_string_pretty(&v).ok()? + "\n")
}

/// "Rename a.tex to b.tex", "Delete x.tex; new file y.tex" and so on.
fn describe(p: &Plan) -> String {
    let mut parts: Vec<String> = Vec::new();
    for [f, t] in &p.renamed {
        if base_name(f) == base_name(t) {
            parts.push(format!("move {f} to {t}"));
        } else {
            parts.push(format!("rename {f} to {t}"));
        }
    }
    for d in &p.deleted {
        parts.push(format!("delete {d}"));
    }
    for c in &p.created {
        parts.push(format!("new file {c}"));
    }
    let n = parts.len();
    if n > 3 {
        parts.truncate(2);
        parts.push(format!("{} more", n - 2));
    }
    let mut s = parts.join("; ");
    if let Some(first) = s.get(..1) {
        s = first.to_uppercase() + &s[1..];
    }
    s
}

struct Outcome {
    result: FileOpsResult,
    head: Oid,
}

pub async fn apply(
    state: &SharedState,
    caller: &Caller,
    doc: &DocRow,
    req: FileOpsRequest,
) -> ApiResult<FileOpsResult> {
    caller.require_owner()?;
    if req.ops.is_empty() {
        return Err(AppError::new(StatusCode::BAD_REQUEST, "no ops"));
    }
    if req.ops.len() > 1000 {
        return Err(AppError::new(StatusCode::BAD_REQUEST, "at most 1000 ops"));
    }
    if let Some(m) = &req.main {
        docs::check_main(m)?;
    }
    let lock = state.doc_lock(&doc.id);
    let _guard = lock.lock().await;
    // Any open rolling autosave ends here, so the operation is its own step in history.
    db::seal_autosave(&state.db, &doc.id).await?;
    let author = caller.author(state, None);
    let old_main = doc.main.clone();
    let out = with_repo(state, &doc.id, move |repo| -> Result<Outcome> {
        let head = gitrepo::head(repo)?.ok_or_else(|| refuse("the document has no commits"))?;
        let before = entries(repo, head)?;
        let mut p = plan(repo, before.clone(), &req.ops)?;

        // The main file follows a rename; deleting it needs a new one.
        let mut main = old_main.clone();
        if let Some([_, to]) = p.renamed.iter().find(|r| r[0] == old_main) {
            main = to.clone();
        }
        if let Some(m) = &req.main {
            main = m.clone();
        }
        if before.contains_key(&old_main) && !p.files.contains_key(&main) {
            return Err(refuse(if p.deleted.contains(&old_main) {
                format!("{old_main} is the main file: choose another main file to delete it")
            } else {
                format!("{main} doesn't exist")
            }));
        }

        let mut refs = Vec::new();
        if req.update_refs && !p.renamed.is_empty() {
            let paths: Vec<String> = p.files.keys().filter(|k| holds_refs(k)).cloned().collect();
            for path in paths {
                let (blob, mode) = p.files[&path];
                let data = repo.find_blob(blob)?.content().to_vec();
                let Ok(text) = String::from_utf8(data) else {
                    continue;
                };
                let (new, count) = rewrite_refs(&text, &p.renamed);
                if count > 0 {
                    p.files
                        .insert(path.clone(), (repo.blob(new.as_bytes())?, mode));
                    refs.push(RefUpdate { file: path, count });
                }
            }
        }

        if let Some((blob, mode)) = p.files.get(COMMENTS).copied() {
            let data = repo.find_blob(blob)?.content().to_vec();
            if let Some(json) = move_comments(&data, &p.renamed, &p.deleted) {
                p.files
                    .insert(COMMENTS.to_string(), (repo.blob(json.as_bytes())?, mode));
            }
        }

        let head_tree = repo.find_commit(head)?.tree()?;
        let mut b = TreeUpdateBuilder::new();
        let mut any = false;
        for k in before.keys() {
            if !p.files.contains_key(k) {
                b.remove(k.as_str());
                any = true;
            }
        }
        for (k, (oid, mode)) in &p.files {
            if before.get(k) != Some(&(*oid, *mode)) {
                let mode = if *mode == i32::from(FileMode::BlobExecutable) {
                    FileMode::BlobExecutable
                } else {
                    FileMode::Blob
                };
                b.upsert(k.as_str(), *oid, mode);
                any = true;
            }
        }
        let result = |commit: Oid, committed: bool, p: Plan, main: String, refs| FileOpsResult {
            commit: commit.to_string(),
            committed,
            renamed: p.renamed,
            deleted: p.deleted,
            created: p.created,
            main,
            refs,
        };
        if !any {
            return Ok(Outcome {
                result: result(head, false, p, main, refs),
                head,
            });
        }
        let tree = b.create_updated(repo, &head_tree)?;
        let msg = req
            .message
            .clone()
            .filter(|m| !m.trim().is_empty())
            .unwrap_or_else(|| describe(&p));
        let c = gitrepo::commit(repo, MAIN, Some(head), &[head], tree, &author, &msg)?;
        Ok(Outcome {
            result: result(c, true, p, main, refs),
            head: c,
        })
    })
    .await
    .map_err(|e| match e.downcast_ref::<Refused>() {
        Some(r) => AppError::new(StatusCode::CONFLICT, r.0.clone()),
        None => AppError::from(e),
    })?;
    let r = out.result;
    if r.main != doc.main {
        let mut d = doc.clone();
        d.main = r.main.clone();
        db::update_meta(&state.db, &d).await?;
    }
    if r.committed {
        docs::after_commit(state, &doc.id, out.head, &caller.name).await?;
        notify_agents(state, doc, &r).await;
    }
    Ok(r)
}

/// Tells each MCP connection working on the document, at its next tool call, what moved,
/// so it doesn't write a file back under its old name.
async fn notify_agents(state: &SharedState, doc: &DocRow, r: &FileOpsResult) {
    let mut lines = Vec::new();
    for [f, t] in &r.renamed {
        lines.push(format!("{f} is now {t}"));
    }
    for d in &r.deleted {
        lines.push(format!("{d} was deleted"));
    }
    if lines.is_empty() {
        return;
    }
    if lines.len() > 8 {
        let n = lines.len() - 6;
        lines.truncate(6);
        lines.push(format!("and {n} more"));
    }
    let text = format!(
        "The owner changed files in {}: {}. Use the new paths; don't recreate the old ones.",
        doc.slug,
        lines.join(", ")
    );
    let Ok(sessions) = db::list_sessions(&state.db, Some(&doc.id), &[SessionStatus::Active]).await
    else {
        return;
    };
    let idents: BTreeSet<String> = sessions
        .into_iter()
        .filter(|s| s.mcp)
        .map(|s| s.identity_id)
        .collect();
    for id in idents {
        state.activity.notice(&id, text.clone());
    }
}

/// Files renamed and deleted from `since` to `to`, with git's rename detection.
pub fn changes_since(
    repo: &Repository,
    since: Oid,
    to: Oid,
) -> Result<(Vec<[String; 2]>, Vec<String>)> {
    let a = repo.find_commit(since)?.tree()?;
    let b = repo.find_commit(to)?.tree()?;
    let mut diff = repo.diff_tree_to_tree(Some(&a), Some(&b), None)?;
    let mut opts = git2::DiffFindOptions::new();
    opts.renames(true);
    diff.find_similar(Some(&mut opts))?;
    let (mut renamed, mut deleted) = (Vec::new(), Vec::new());
    for d in diff.deltas() {
        let path = |f: git2::DiffFile| f.path().map(|p| p.to_string_lossy().into_owned());
        match d.status() {
            git2::Delta::Renamed => {
                if let (Some(f), Some(t)) = (path(d.old_file()), path(d.new_file())) {
                    renamed.push([f, t]);
                }
            }
            git2::Delta::Deleted => {
                if let Some(f) = path(d.old_file()) {
                    deleted.push(f);
                }
            }
            _ => {}
        }
    }
    Ok((renamed, deleted))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(f: &str, t: &str) -> [String; 2] {
        [f.into(), t.into()]
    }

    #[test]
    fn rewrites_exact_references_only() {
        let renamed = [
            r("sections/intro.tex", "sections/introduction.tex"),
            r("figs/plot.pdf", "figures/plot.pdf"),
            r("refs.bib", "bib/refs.bib"),
        ];
        let text = "\\input{sections/intro}\n\\include{ sections/intro.tex }\n\
            \\includegraphics[width=\\linewidth]{figs/plot}\n\\includegraphics{./figs/plot.pdf}\n\
            \\bibliography{refs,other}\n\\addbibresource{refs.bib}\n\
            \\input{sections/intro2}\n\\textbf{figs/plot}\n\\inputx{sections/intro}\n";
        let (out, n) = rewrite_refs(text, &renamed);
        assert_eq!(n, 6);
        assert_eq!(
            out,
            "\\input{sections/introduction}\n\\include{ sections/introduction.tex }\n\
            \\includegraphics[width=\\linewidth]{figures/plot}\n\\includegraphics{./figures/plot.pdf}\n\
            \\bibliography{bib/refs,other}\n\\addbibresource{bib/refs.bib}\n\
            \\input{sections/intro2}\n\\textbf{figs/plot}\n\\inputx{sections/intro}\n"
        );
    }

    #[test]
    fn a_changed_extension_is_spelled_out() {
        let (out, n) = rewrite_refs("\\input{notes}", &[r("notes.tex", "notes.txt")]);
        assert_eq!((out.as_str(), n), ("\\input{notes.txt}", 1));
        let (out, n) = rewrite_refs("a \\\\ b é \\", &[r("x.tex", "y.tex")]);
        assert_eq!((out.as_str(), n), ("a \\\\ b é \\", 0));
    }

    #[test]
    fn comments_follow_their_file() {
        let json = br#"{"version":1,"threads":[{"file":"a.tex","from":1},{"file":"b.tex"},{"file":"c.tex"}]}"#;
        let out = move_comments(json, &[r("a.tex", "z.tex")], &["b.tex".into()]).unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["threads"][0]["file"], "z.tex");
        assert_eq!(v["threads"][1]["orphaned"], true);
        assert!(v["threads"][2].get("orphaned").is_none());
        assert!(move_comments(json, &[], &[]).is_none());
    }

    fn repo_with(files: &[&str]) -> (tempfile::TempDir, Repository, BTreeMap<String, (Oid, i32)>) {
        let dir = tempfile::tempdir().unwrap();
        let repo = gitrepo::init(dir.path()).unwrap();
        let mut m = BTreeMap::new();
        for f in files {
            m.insert(
                f.to_string(),
                (repo.blob(f.as_bytes()).unwrap(), FileMode::Blob.into()),
            );
        }
        (dir, repo, m)
    }

    fn mv(f: &str, t: &str) -> FileOp {
        FileOp::Move {
            from: f.into(),
            to: t.into(),
        }
    }

    #[test]
    fn plans_moves_deletes_and_creates() {
        let (_d, repo, files) = repo_with(&[
            "main.tex",
            "figs/a.pdf",
            "figs/b.pdf",
            "notes.tex",
            "texdojo.toml",
        ]);
        let p = plan(
            &repo,
            files.clone(),
            &[
                mv("figs/", "figures"),
                mv("notes.tex", "figures/"),
                FileOp::Delete {
                    path: "figures/b.pdf".into(),
                },
                FileOp::Create {
                    path: "sec/intro.tex".into(),
                    text: String::new(),
                },
                mv("sec/intro.tex", "sec/one.tex"),
            ],
        )
        .unwrap();
        assert_eq!(
            p.renamed,
            vec![
                r("figs/a.pdf", "figures/a.pdf"),
                r("notes.tex", "figures/notes.tex")
            ]
        );
        assert_eq!(p.deleted, vec!["figs/b.pdf".to_string()]);
        assert_eq!(p.created, vec!["sec/one.tex".to_string()]);
        assert!(p.files.contains_key("sec/one.tex") && p.files.contains_key("figures/a.pdf"));

        // refusals
        for ops in [
            vec![mv("main.tex", "notes.tex")],
            vec![mv("nope.tex", "x.tex")],
            vec![mv("figs/", "figs/inner")],
            vec![mv("texdojo.toml", "x.toml")],
            vec![FileOp::Delete {
                path: ".snippets/fig.tex".into(),
            }],
            vec![FileOp::Create {
                path: "main.tex".into(),
                text: String::new(),
            }],
            vec![FileOp::Create {
                path: "main.tex/x.tex".into(),
                text: String::new(),
            }],
            vec![mv("../x", "y")],
            vec![FileOp::Delete {
                path: ".texdojo/comments.json".into(),
            }],
        ] {
            let e = plan(&repo, files.clone(), &ops).unwrap_err();
            assert!(e.downcast_ref::<Refused>().is_some(), "{ops:?}: {e:#}");
        }
    }

    // ---------------------------------------------------------------- end to end

    use texdojo_api::{CreateDocument, SyncHeader, SyncResult};

    async fn save(
        state: &SharedState,
        owner: &Caller,
        doc: &str,
        base: &str,
        files: &[(&str, &str)],
    ) -> SyncResult {
        let d = db::get_document(&state.db, doc).await.unwrap().unwrap();
        let h = SyncHeader {
            base: Some(base.into()),
            merge: true,
            ..Default::default()
        };
        let body = crate::docs::autosave_tests::upload(&h, files);
        docs::sync(state, owner, &d, body)
            .await
            .unwrap_or_else(|e| panic!("{e:?}"))
    }

    async fn ops(
        state: &SharedState,
        owner: &Caller,
        doc: &str,
        ops: Vec<FileOp>,
        main: Option<&str>,
    ) -> ApiResult<FileOpsResult> {
        let d = db::get_document(&state.db, doc).await.unwrap().unwrap();
        let req = FileOpsRequest {
            ops,
            update_refs: true,
            main: main.map(str::to_string),
            message: None,
        };
        apply(state, owner, &d, req).await
    }

    async fn read(state: &SharedState, doc: &str, path: &'static str) -> Option<String> {
        with_repo(state, doc, move |r| {
            let h = gitrepo::head(r)?.unwrap();
            gitrepo::read_file(r, h, path)
        })
        .await
        .unwrap()
        .map(|b| String::from_utf8(b).unwrap())
    }

    #[tokio::test]
    async fn renames_follow_main_refs_comments_and_stale_saves() {
        let (state, _dir) = crate::test_state(|_| {}).await;
        let owner = crate::auth::owner(&state).await;
        let d = docs::create(
            &state,
            &owner,
            CreateDocument {
                title: "Ops".into(),
                slug: Some("ops".into()),
                engine: None,
                main: None,
                tags: vec![],
                template: Some("empty".into()),
            },
        )
        .await
        .unwrap_or_else(|_| panic!("create"));
        let id = d.id.clone();
        let lines = "a\nb\nc\nd\ne\nf\ng\nh\n";
        let r = save(
            &state,
            &owner,
            &id,
            d.head.as_deref().unwrap(),
            &[
                ("main.tex", "\\input{sec/a}\n\\includegraphics{fig.png}\n"),
                ("sec/a.tex", lines),
                ("fig.png", "png"),
                (
                    COMMENTS,
                    "{\"version\":1,\"threads\":[{\"file\":\"sec/a.tex\"}]}\n",
                ),
            ],
        )
        .await;
        let before = r.commit.unwrap();

        // rename a section: main.tex's \input and the comment thread follow
        let r = ops(
            &state,
            &owner,
            &id,
            vec![FileOp::Move {
                from: "sec/a.tex".into(),
                to: "sec/intro.tex".into(),
            }],
            None,
        )
        .await
        .unwrap_or_else(|e| panic!("{e:?}"));
        assert!(r.committed);
        assert_eq!(
            r.renamed,
            vec![[String::from("sec/a.tex"), "sec/intro.tex".into()]]
        );
        assert_eq!(r.refs.len(), 1);
        assert_eq!(
            read(&state, &id, "main.tex").await.unwrap(),
            "\\input{sec/intro}\n\\includegraphics{fig.png}\n"
        );
        assert!(read(&state, &id, COMMENTS)
            .await
            .unwrap()
            .contains("sec/intro.tex"));
        assert!(read(&state, &id, "sec/a.tex").await.is_none());

        // a stale save that still edits the old path lands in the renamed file
        let r = save(
            &state,
            &owner,
            &id,
            &before,
            &[("sec/a.tex", "a\nb\nc\nd\ne\nf\ng\nH\n")],
        )
        .await;
        assert!(r.merged);
        assert_eq!(
            read(&state, &id, "sec/intro.tex").await.unwrap(),
            "a\nb\nc\nd\ne\nf\ng\nH\n"
        );
        assert!(read(&state, &id, "sec/a.tex").await.is_none());

        // what an editor that had sec/a.tex open learns
        let since = with_repo(&state, &id, move |r| {
            let h = gitrepo::head(r)?.unwrap();
            changes_since(r, Oid::from_str(&before)?, h)
        })
        .await
        .unwrap();
        assert_eq!(
            since.0,
            vec![[String::from("sec/a.tex"), "sec/intro.tex".into()]]
        );

        // renaming the main file moves the document's main
        let r = ops(
            &state,
            &owner,
            &id,
            vec![FileOp::Move {
                from: "main.tex".into(),
                to: "report.tex".into(),
            }],
            None,
        )
        .await
        .unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(r.main, "report.tex");
        assert_eq!(
            db::get_document(&state.db, &id)
                .await
                .unwrap()
                .unwrap()
                .main,
            "report.tex"
        );

        // deleting it needs another main file
        let del = || {
            vec![FileOp::Delete {
                path: "report.tex".into(),
            }]
        };
        let e = ops(&state, &owner, &id, del(), None).await.unwrap_err();
        assert_eq!(e.status(), StatusCode::CONFLICT);
        let r = ops(&state, &owner, &id, del(), Some("sec/intro.tex"))
            .await
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!((r.main.as_str(), r.deleted.len()), ("sec/intro.tex", 1));

        // an undone delete brings the file back from the commit before it
        let gone = r.commit.clone();
        let r = ops(
            &state,
            &owner,
            &id,
            vec![FileOp::Restore {
                path: "report.tex".into(),
                rev: format!("{gone}~1"),
            }],
            None,
        )
        .await
        .unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(r.created, vec!["report.tex".to_string()]);
        assert!(read(&state, &id, "report.tex")
            .await
            .unwrap()
            .contains("\\input{sec/intro}"));

        // new files refuse to overwrite
        let new = || {
            vec![FileOp::Create {
                path: "sec/two.tex".into(),
                text: "x\n".into(),
            }]
        };
        assert!(
            ops(&state, &owner, &id, new(), None)
                .await
                .unwrap()
                .committed
        );
        assert_eq!(
            ops(&state, &owner, &id, new(), None)
                .await
                .unwrap_err()
                .status(),
            StatusCode::CONFLICT
        );
        assert_eq!(read(&state, &id, "sec/two.tex").await.unwrap(), "x\n");
    }

    fn commit_files(repo: &Repository, parent: Option<Oid>, files: &[(&str, &str)]) -> Oid {
        let files: Vec<gitrepo::NewFile> = files
            .iter()
            .map(|(p, d)| gitrepo::NewFile {
                path: p.to_string(),
                data: d.as_bytes().to_vec(),
                executable: false,
            })
            .collect();
        let tree = gitrepo::tree_from_files(repo, &files).unwrap();
        let parents: Vec<Oid> = parent.into_iter().collect();
        gitrepo::scratch_commit(repo, tree, &parents, "t").unwrap()
    }

    #[test]
    fn turn_merges_follow_renames_and_keep_deletes() {
        let (_d, repo, _) = repo_with(&[]);
        let lines = "a\nb\nc\nd\ne\nf\ng\nh\n";
        let base = commit_files(&repo, None, &[("a.tex", lines), ("x.tex", "x\n")]);
        // main renamed a.tex and deleted x.tex; the chat edited both
        let main = commit_files(&repo, Some(base), &[("b.tex", lines)]);
        let chat = commit_files(
            &repo,
            Some(base),
            &[("a.tex", "a\nb\nc\nd\ne\nf\ng\nH\n"), ("x.tex", "y\n")],
        );
        let (tree, dropped) = gitrepo::merge_trees_keep_deletes(&repo, main, chat)
            .unwrap()
            .unwrap();
        assert_eq!(dropped, vec!["x.tex".to_string()]);
        let t = repo.find_tree(tree).unwrap();
        assert!(t.get_name("a.tex").is_none() && t.get_name("x.tex").is_none());
        let b = repo.find_blob(t.get_name("b.tex").unwrap().id()).unwrap();
        assert_eq!(b.content(), b"a\nb\nc\nd\ne\nf\ng\nH\n");
        // the chat deleting a file main edited still clashes
        let main2 = commit_files(&repo, Some(base), &[("a.tex", lines), ("x.tex", "z\n")]);
        let chat2 = commit_files(&repo, Some(base), &[("a.tex", lines)]);
        assert!(gitrepo::merge_trees_keep_deletes(&repo, main2, chat2)
            .unwrap()
            .is_err());
    }
}
