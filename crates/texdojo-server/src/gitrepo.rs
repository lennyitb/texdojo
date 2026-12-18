//! Document repositories: one bare git repo per document, written only by the server.
//!
//! Everything here is blocking; call it from `spawn_blocking`.

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::Path;

use anyhow::{bail, Context, Result};
use git2::{
    build::TreeUpdateBuilder, DiffFormat, DiffOptions, ErrorCode, FileMode, ObjectType, Oid,
    Repository, RepositoryInitOptions, Signature, Sort, Tree,
};

/// The document's main line.
pub const MAIN: &str = "refs/heads/main";
/// Agent sessions work on `refs/heads/session/<id>`.
pub const SESSION_PREFIX: &str = "refs/heads/session/";

/// Who a commit is by. The committer is always the server.
#[derive(Debug, Clone)]
pub struct Author {
    pub name: String,
    pub email: String,
    /// `Key: value` lines appended to the message.
    pub trailers: Vec<(String, String)>,
}

impl Author {
    fn signature(&self) -> Result<Signature<'static>> {
        Ok(Signature::now(&self.name, &self.email)?)
    }
}

fn committer() -> Result<Signature<'static>> {
    Ok(Signature::now("TeX dojo", "server@texdojo")?)
}

pub fn init(path: &Path) -> Result<Repository> {
    let mut opts = RepositoryInitOptions::new();
    opts.bare(true).initial_head("main").mkpath(true);
    Ok(Repository::init_opts(path, &opts)?)
}

pub fn open(path: &Path) -> Result<Repository> {
    Repository::open_bare(path).with_context(|| format!("opening {}", path.display()))
}

/// Tip of a branch (`refs/heads/...`), or `None` when it has no commits yet.
pub fn ref_tip(repo: &Repository, refname: &str) -> Result<Option<Oid>> {
    match repo.refname_to_id(refname) {
        Ok(oid) => Ok(Some(oid)),
        Err(e) if e.code() == ErrorCode::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub fn head(repo: &Repository) -> Result<Option<Oid>> {
    ref_tip(repo, MAIN)
}

/// Resolves a client-supplied revision (commit id, tag, branch, `main~2`) to a commit.
pub fn resolve(repo: &Repository, rev: &str) -> Result<Oid> {
    if rev.is_empty()
        || rev.len() > 200
        || rev.starts_with('-')
        || rev.chars().any(|c| c.is_control() || c == ' ' || c == ':')
    {
        bail!("invalid revision {rev:?}");
    }
    let obj = repo
        .revparse_single(rev)
        .with_context(|| format!("no such version {rev:?}"))?;
    Ok(obj.peel_to_commit()?.id())
}

fn empty_tree(repo: &Repository) -> Result<Tree<'_>> {
    let oid = repo.treebuilder(None)?.write()?;
    Ok(repo.find_tree(oid)?)
}

fn file_mode(executable: bool) -> FileMode {
    if executable {
        FileMode::BlobExecutable
    } else {
        FileMode::Blob
    }
}

/// A file to write into a tree.
#[derive(Clone)]
pub struct NewFile {
    pub path: String,
    pub data: Vec<u8>,
    pub executable: bool,
}

/// The tree of `base` (or the empty tree) with `writes` added and `deletes` removed.
pub fn apply_changes(
    repo: &Repository,
    base: Option<Oid>,
    writes: &[NewFile],
    deletes: &[String],
) -> Result<Oid> {
    let base_tree = match base {
        Some(c) => repo.find_commit(c)?.tree()?,
        None => empty_tree(repo)?,
    };
    let mut b = TreeUpdateBuilder::new();
    for d in deletes {
        b.remove(d.as_str());
    }
    for f in writes {
        let blob = repo.blob(&f.data)?;
        b.upsert(f.path.as_str(), blob, file_mode(f.executable));
    }
    Ok(b.create_updated(repo, &base_tree)?)
}

/// A tree holding exactly `files`.
pub fn tree_from_files(repo: &Repository, files: &[NewFile]) -> Result<Oid> {
    apply_changes(repo, None, files, &[])
}

/// Commits `tree` on top of `parents` and moves `refname` to it, but only if `refname`
/// still points at `expect` (compare-and-swap). Returns the new commit.
pub fn commit(
    repo: &Repository,
    refname: &str,
    expect: Option<Oid>,
    parents: &[Oid],
    tree: Oid,
    author: &Author,
    message: &str,
) -> Result<Oid> {
    let tree = repo.find_tree(tree)?;
    let parents: Vec<git2::Commit> = parents
        .iter()
        .map(|p| repo.find_commit(*p))
        .collect::<std::result::Result<_, _>>()?;
    let parent_refs: Vec<&git2::Commit> = parents.iter().collect();
    let mut msg = message.trim().to_string();
    if msg.is_empty() {
        msg = "Update".into();
    }
    if !author.trailers.is_empty() {
        msg.push_str("\n\n");
        for (k, v) in &author.trailers {
            msg.push_str(&format!("{k}: {v}\n"));
        }
    }
    let oid = repo.commit(
        None,
        &author.signature()?,
        &committer()?,
        &msg,
        &tree,
        &parent_refs,
    )?;
    set_ref(repo, refname, expect, oid, message)?;
    Ok(oid)
}

/// Moves `refname` from `expect` to `to`, refusing if it moved meanwhile.
pub fn set_ref(
    repo: &Repository,
    refname: &str,
    expect: Option<Oid>,
    to: Oid,
    log: &str,
) -> Result<()> {
    let log = log.lines().next().unwrap_or("update");
    match expect {
        Some(old) => {
            repo.reference_matching(refname, to, true, old, log)
                .with_context(|| format!("{refname} moved while updating it"))?;
        }
        None => {
            if ref_tip(repo, refname)?.is_some() {
                bail!("{refname} moved while updating it");
            }
            repo.reference(refname, to, false, log)?;
        }
    }
    Ok(())
}

pub fn delete_ref(repo: &Repository, refname: &str) -> Result<()> {
    match repo.find_reference(refname) {
        Ok(mut r) => Ok(r.delete()?),
        Err(e) if e.code() == ErrorCode::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

pub fn tree_of(repo: &Repository, commit: Oid) -> Result<Oid> {
    Ok(repo.find_commit(commit)?.tree_id())
}

/// Every file at `commit` with its blob id.
pub fn list_files(repo: &Repository, commit: Option<Oid>) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    let Some(commit) = commit else {
        return Ok(out);
    };
    let tree = repo.find_commit(commit)?.tree()?;
    tree.walk(git2::TreeWalkMode::PreOrder, |dir, entry| {
        if entry.kind() == Some(ObjectType::Blob) {
            if let Ok(name) = entry.name() {
                out.insert(format!("{dir}{name}"), entry.id().to_string());
            }
        }
        git2::TreeWalkResult::Ok
    })?;
    Ok(out)
}

/// One file's contents at `commit`.
pub fn read_file(repo: &Repository, commit: Oid, path: &str) -> Result<Option<Vec<u8>>> {
    let tree = repo.find_commit(commit)?.tree()?;
    let entry = match tree.get_path(Path::new(path)) {
        Ok(e) => e,
        Err(e) if e.code() == ErrorCode::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if entry.kind() != Some(ObjectType::Blob) {
        return Ok(None);
    }
    Ok(Some(repo.find_blob(entry.id())?.content().to_vec()))
}

/// Walks the files of `commit`: `(path, data, executable)`.
pub fn for_each_file(
    repo: &Repository,
    commit: Oid,
    mut f: impl FnMut(&str, &[u8], bool) -> Result<()>,
) -> Result<()> {
    let tree = repo.find_commit(commit)?.tree()?;
    let mut entries = Vec::new();
    tree.walk(git2::TreeWalkMode::PreOrder, |dir, entry| {
        if entry.kind() == Some(ObjectType::Blob) {
            if let Ok(name) = entry.name() {
                entries.push((
                    format!("{dir}{name}"),
                    entry.id(),
                    entry.filemode() == i32::from(FileMode::BlobExecutable),
                ));
            }
        }
        git2::TreeWalkResult::Ok
    })?;
    for (path, id, exec) in entries {
        let blob = repo.find_blob(id)?;
        f(&path, blob.content(), exec)?;
    }
    Ok(())
}

/// Brings a working folder that holds the files of `from` up to `to`, in place:
/// files `to` dropped are removed, changed and new ones written. Other files in
/// the folder (build output, untracked files) are left alone, and the folder
/// itself is kept, so a container that mounts it sees the change.
pub fn sync_dir(
    repo: &Repository,
    from: Oid,
    to: Oid,
    dir: &Path,
    owner: crate::workspace::Owner,
) -> Result<usize> {
    let old = list_files(repo, Some(from))?;
    let new = list_files(repo, Some(to))?;
    let mut n = 0;
    for path in old.keys().filter(|p| !new.contains_key(*p)) {
        let Some(rel) = texdojo_api::safe_rel_path(path) else {
            continue;
        };
        match std::fs::remove_file(dir.join(&rel)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => n += 1,
        }
    }
    for_each_file(repo, to, |path, data, exec| {
        if old.get(path) == new.get(path) {
            return Ok(());
        }
        let Some(rel) = texdojo_api::safe_rel_path(path) else {
            return Ok(());
        };
        let dest = dir.join(&rel);
        if let Some(parent) = dest.parent() {
            let mut cur = dir.to_path_buf();
            for c in parent.strip_prefix(dir)?.components() {
                cur.push(c);
                if !cur.exists() {
                    crate::workspace::create_dir(&cur, owner)?;
                }
            }
        }
        let _ = std::fs::remove_file(&dest);
        std::fs::write(&dest, data)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if exec { 0o755 } else { 0o644 };
            std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(mode))?;
        }
        owner.apply(&dest);
        n += 1;
        Ok(())
    })?;
    Ok(n)
}

/// The tree of `onto` with `commit`'s change undone: `Ok(Ok(tree))`, or the
/// conflicted paths when later changes touch the same lines.
pub fn revert_tree(
    repo: &Repository,
    commit: Oid,
    onto: Oid,
    mainline: u32,
) -> Result<std::result::Result<Oid, Vec<String>>> {
    let c = repo.find_commit(commit)?;
    let o = repo.find_commit(onto)?;
    let mut index = repo.revert_commit(&c, &o, mainline, None)?;
    if index.has_conflicts() {
        let mut paths = Vec::new();
        for c in index.conflicts()? {
            let c = c?;
            if let Some(e) = c.our.or(c.their).or(c.ancestor) {
                paths.push(String::from_utf8_lossy(&e.path).into_owned());
            }
        }
        return Ok(Err(paths));
    }
    Ok(Ok(index.write_tree_to(repo)?))
}

/// Replaces `dir` with the files of `commit`. `dir` must be a folder only the server writes.
pub fn export(
    repo: &Repository,
    commit: Oid,
    dir: &Path,
    owner: crate::workspace::Owner,
) -> Result<()> {
    match std::fs::remove_dir_all(dir) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    crate::workspace::create_dir(dir, owner)?;
    for_each_file(repo, commit, |path, data, exec| {
        let Some(rel) = texdojo_api::safe_rel_path(path) else {
            return Ok(());
        };
        let dest = dir.join(&rel);
        if let Some(parent) = dest.parent() {
            let mut cur = dir.to_path_buf();
            for c in parent.strip_prefix(dir)?.components() {
                cur.push(c);
                if !cur.exists() {
                    crate::workspace::create_dir(&cur, owner)?;
                }
            }
        }
        std::fs::write(&dest, data)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if exec { 0o755 } else { 0o644 };
            std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(mode))?;
        }
        owner.apply(&dest);
        Ok(())
    })
}

/// A gzipped tarball of the files at `commit`.
pub fn archive(repo: &Repository, commit: Oid) -> Result<Vec<u8>> {
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let mut b = tar::Builder::new(gz);
    let time = repo.find_commit(commit)?.time().seconds().max(0) as u64;
    for_each_file(repo, commit, |path, data, exec| {
        let mut h = tar::Header::new_gnu();
        h.set_size(data.len() as u64);
        h.set_mode(if exec { 0o755 } else { 0o644 });
        h.set_mtime(time);
        h.set_entry_type(tar::EntryType::Regular);
        b.append_data(&mut h, path, data)?;
        Ok(())
    })?;
    Ok(b.into_inner()?.finish()?)
}

/// One commit, as history shows it.
#[derive(Debug, Clone)]
pub struct CommitInfo {
    pub id: String,
    pub parents: Vec<String>,
    pub author: String,
    pub message: String,
    pub time: i64,
    pub trailers: HashMap<String, String>,
}

/// `Key: value` trailers from the last paragraph of a commit message.
pub fn trailers(message: &str) -> HashMap<String, String> {
    let last = message.trim_end().rsplit("\n\n").next().unwrap_or("");
    let mut out = HashMap::new();
    for line in last.lines() {
        if let Some((k, v)) = line.split_once(": ") {
            if !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
                out.insert(k.to_string(), v.trim().to_string());
            }
        }
    }
    out
}

/// History from `from` back, newest first.
pub fn log(repo: &Repository, from: Oid, limit: usize) -> Result<Vec<CommitInfo>> {
    let mut walk = repo.revwalk()?;
    walk.push(from)?;
    walk.set_sorting(Sort::TIME | Sort::TOPOLOGICAL)?;
    let mut out = Vec::new();
    for oid in walk {
        if out.len() >= limit {
            break;
        }
        let c = repo.find_commit(oid?)?;
        let message = c.message().unwrap_or("").to_string();
        out.push(CommitInfo {
            id: c.id().to_string(),
            parents: c.parent_ids().map(|p| p.to_string()).collect(),
            author: c.author().name().unwrap_or("").to_string(),
            trailers: trailers(&message),
            message,
            time: c.time().seconds(),
        });
    }
    Ok(out)
}

/// Whether every path `commit` changed (against its first parent) is under `prefix`.
/// False for a root commit or one that changed nothing.
pub fn only_under(repo: &Repository, commit: Oid, prefix: &str) -> Result<bool> {
    let c = repo.find_commit(commit)?;
    let Ok(parent) = c.parent(0) else {
        return Ok(false);
    };
    let diff = repo.diff_tree_to_tree(Some(&parent.tree()?), Some(&c.tree()?), None)?;
    let mut any = false;
    for d in diff.deltas() {
        for f in [d.old_file().path(), d.new_file().path()]
            .into_iter()
            .flatten()
        {
            if !f.to_string_lossy().starts_with(prefix) {
                return Ok(false);
            }
            any = true;
        }
    }
    Ok(any)
}

/// Tag names by the commit they point at.
pub fn tags(repo: &Repository) -> Result<HashMap<Oid, Vec<String>>> {
    let mut out: HashMap<Oid, Vec<String>> = HashMap::new();
    let names = repo.tag_names(None)?;
    for name in names.iter().flatten().flatten() {
        if let Ok(obj) = repo.revparse_single(&format!("refs/tags/{name}")) {
            if let Ok(c) = obj.peel_to_commit() {
                out.entry(c.id()).or_default().push(name.to_string());
            }
        }
    }
    Ok(out)
}

pub fn valid_tag(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 100
        && !name.starts_with(['-', '.'])
        && !name.ends_with(['.', '/'])
        && !name.contains("..")
        && !name.contains("//")
        && !name.ends_with(".lock")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./+".contains(c))
}

/// Creates a lightweight tag; refuses to move an existing one.
pub fn tag(repo: &Repository, name: &str, commit: Oid) -> Result<()> {
    if !valid_tag(name) {
        bail!("invalid tag name {name:?}");
    }
    let obj = repo.find_object(commit, None)?;
    repo.tag_lightweight(name, &obj, false)
        .with_context(|| format!("tag {name:?} already exists"))?;
    Ok(())
}

/// A unified diff between two commits (`from` = `None` diffs against nothing).
pub fn diff(repo: &Repository, from: Option<Oid>, to: Oid) -> Result<String> {
    let old = match from {
        Some(c) => Some(repo.find_commit(c)?.tree()?),
        None => None,
    };
    let new = repo.find_commit(to)?.tree()?;
    let mut opts = DiffOptions::new();
    opts.context_lines(3);
    let diff = repo.diff_tree_to_tree(old.as_ref(), Some(&new), Some(&mut opts))?;
    let mut out = Vec::new();
    diff.print(DiffFormat::Patch, |_, _, line| {
        match line.origin() {
            '+' | '-' | ' ' => out.push(line.origin() as u8),
            _ => {}
        }
        let _ = out.write_all(line.content());
        true
    })?;
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// Whether `ancestor` is `descendant` or one of its ancestors.
pub fn is_ancestor(repo: &Repository, ancestor: Oid, descendant: Oid) -> Result<bool> {
    Ok(ancestor == descendant || repo.graph_descendant_of(descendant, ancestor)?)
}

/// A three-way merge of `theirs` into `ours` (with merge base `base`).
/// `Ok(Ok(tree))` when clean, `Ok(Err(paths))` with the conflicted paths otherwise.
pub fn merge_trees(
    repo: &Repository,
    ours: Oid,
    theirs: Oid,
) -> Result<std::result::Result<Oid, Vec<String>>> {
    let base = repo.merge_base(ours, theirs)?;
    merge_tree_ids(
        repo,
        tree_of(repo, base)?,
        tree_of(repo, ours)?,
        tree_of(repo, theirs)?,
    )
}

/// The merged tree and the files whose edits were dropped, or the paths that clash.
pub type KeptDeletes = std::result::Result<(Oid, Vec<String>), Vec<String>>;

/// [`merge_trees`] where a file deleted on `ours` (the main line) stays deleted even if
/// `theirs` (a chat's branch) edited it: the owner's delete wins. Returns the tree and the
/// files whose edits were dropped, or the paths that still clash.
pub fn merge_trees_keep_deletes(
    repo: &Repository,
    ours: Oid,
    theirs: Oid,
) -> Result<KeptDeletes> {
    let base = repo.merge_base(ours, theirs)?;
    let base_tree = repo.find_tree(tree_of(repo, base)?)?;
    let ours_tree = repo.find_tree(tree_of(repo, ours)?)?;
    let theirs_tree = repo.find_tree(tree_of(repo, theirs)?)?;
    let mut index = repo.merge_trees(&base_tree, &ours_tree, &theirs_tree, None)?;
    if !index.has_conflicts() {
        return Ok(Ok((index.write_tree_to(repo)?, vec![])));
    }
    let mut dropped = Vec::new();
    let mut clash = Vec::new();
    for c in index.conflicts()? {
        let c = c?;
        let path = |e: &git2::IndexEntry| String::from_utf8_lossy(&e.path).into_owned();
        match (&c.ancestor, &c.our, &c.their) {
            (Some(a), None, Some(_)) => dropped.push(path(a)),
            (_, o, t) => {
                if let Some(e) = o.as_ref().or(t.as_ref()).or(c.ancestor.as_ref()) {
                    clash.push(path(e));
                }
            }
        }
    }
    if !clash.is_empty() {
        return Ok(Err(clash));
    }
    for p in &dropped {
        index.conflict_remove(Path::new(p))?;
    }
    Ok(Ok((index.write_tree_to(repo)?, dropped)))
}

/// Three-way merges trees: the merged tree, or the paths changed on both sides in
/// the same places.
pub fn merge_tree_ids(
    repo: &Repository,
    base: Oid,
    ours: Oid,
    theirs: Oid,
) -> Result<std::result::Result<Oid, Vec<String>>> {
    let base_tree = repo.find_tree(base)?;
    let ours_tree = repo.find_tree(ours)?;
    let theirs_tree = repo.find_tree(theirs)?;
    let mut index = repo.merge_trees(&base_tree, &ours_tree, &theirs_tree, None)?;
    if index.has_conflicts() {
        let mut paths = Vec::new();
        for c in index.conflicts()? {
            let c = c?;
            let entry = c.our.or(c.their).or(c.ancestor);
            if let Some(e) = entry {
                paths.push(String::from_utf8_lossy(&e.path).into_owned());
            }
        }
        return Ok(Err(paths));
    }
    Ok(Ok(index.write_tree_to(repo)?))
}

/// The marker labels of [`conflict_tree`].
pub const OURS_LABEL: &str = "this chat";
pub const THEIRS_LABEL: &str = "your edits (main)";
pub const BASE_LABEL: &str = "before both";

/// Merges `theirs` into `ours` like `git merge` would leave a working tree: files that
/// clash hold both versions between diff3-style conflict markers. Returns that tree and
/// the clashing paths (empty when the merge is clean). A file deleted on one side and
/// changed on the other keeps the changed side.
pub fn conflict_tree(repo: &Repository, ours: Oid, theirs: Oid) -> Result<(Oid, Vec<String>)> {
    let o = repo.find_commit(ours)?;
    let t = repo.find_commit(theirs)?;
    let mut index = repo.merge_commits(&o, &t, None)?;
    if !index.has_conflicts() {
        return Ok((index.write_tree_to(repo)?, Vec::new()));
    }
    let conflicts: Vec<git2::IndexConflict> =
        index.conflicts()?.collect::<std::result::Result<_, _>>()?;
    let mut paths = Vec::new();
    for c in conflicts {
        let Some(entry) = c.our.as_ref().or(c.their.as_ref()).or(c.ancestor.as_ref()) else {
            continue;
        };
        let path = String::from_utf8_lossy(&entry.path).into_owned();
        let data: Vec<u8> = match (&c.our, &c.their) {
            (Some(our), Some(their)) => {
                let mut opts = git2::MergeFileOptions::new();
                opts.ancestor_label(BASE_LABEL)
                    .our_label(OURS_LABEL)
                    .their_label(THEIRS_LABEL)
                    .style_diff3(true);
                let r = repo.merge_file_from_index(
                    c.ancestor.as_ref().unwrap_or(our),
                    our,
                    their,
                    Some(&mut opts),
                )?;
                r.content().to_vec()
            }
            (Some(one), None) | (None, Some(one)) => repo.find_blob(one.id)?.content().to_vec(),
            (None, None) => continue,
        };
        let e = git2::IndexEntry {
            ctime: git2::IndexTime::new(0, 0),
            mtime: git2::IndexTime::new(0, 0),
            dev: 0,
            ino: 0,
            mode: entry.mode,
            uid: 0,
            gid: 0,
            file_size: data.len() as u32,
            id: repo.blob(&data)?,
            flags: path.len().min(0xfff) as u16,
            flags_extended: 0,
            path: entry.path.clone(),
        };
        index.conflict_remove(Path::new(&path))?;
        index.add(&e)?;
        paths.push(path);
    }
    paths.sort();
    paths.dedup();
    Ok((index.write_tree_to(repo)?, paths))
}

/// Commits `tree` on no branch (a scratch commit, e.g. to move a working copy to it).
pub fn scratch_commit(repo: &Repository, tree: Oid, parents: &[Oid], message: &str) -> Result<Oid> {
    let tree = repo.find_tree(tree)?;
    let parents: Vec<git2::Commit> = parents
        .iter()
        .map(|p| repo.find_commit(*p))
        .collect::<std::result::Result<_, _>>()?;
    let refs: Vec<&git2::Commit> = parents.iter().collect();
    Ok(repo.commit(None, &committer()?, &committer()?, message, &tree, &refs)?)
}

/// Whether text holds a line starting a conflict marker.
pub fn has_conflict_markers(text: &[u8]) -> bool {
    text.split(|&b| b == b'\n')
        .any(|l| l.starts_with(b"<<<<<<< ") || l.starts_with(b">>>>>>> ") || l == b"=======")
}

/// Paths that differ between two trees (`None` = the empty tree), sorted.
pub fn changed_paths(repo: &Repository, from: Option<Oid>, to: Oid) -> Result<Vec<String>> {
    let from = match from {
        Some(t) => Some(repo.find_tree(t)?),
        None => None,
    };
    let to = repo.find_tree(to)?;
    let diff = repo.diff_tree_to_tree(from.as_ref(), Some(&to), None)?;
    let mut out: Vec<String> = diff
        .deltas()
        .filter_map(|d| {
            d.new_file()
                .path()
                .or_else(|| d.old_file().path())
                .map(|p| p.to_string_lossy().into_owned())
        })
        .collect();
    out.sort();
    out.dedup();
    Ok(out)
}

/// Whether anything besides the main line holds `commit`: a tag on it, or a session
/// branch that contains it. Such a commit must never be rewritten.
pub fn is_shared(repo: &Repository, commit: Oid) -> Result<bool> {
    if tags(repo)?.contains_key(&commit) {
        return Ok(true);
    }
    for r in repo.references_glob(&format!("{SESSION_PREFIX}*"))? {
        let Some(tip) = r?.target() else { continue };
        if tip == commit || is_ancestor(repo, commit, tip)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Reads every object in the repository, which checks it decompresses and hashes
/// correctly. Used by the restore drill.
pub fn verify(path: &Path) -> Result<usize> {
    let repo = open(path)?;
    let odb = repo.odb()?;
    let mut ids = Vec::new();
    odb.foreach(|id| {
        ids.push(*id);
        true
    })?;
    for id in &ids {
        let obj = odb.read(*id)?;
        let again = Oid::hash_object(obj.kind(), obj.data())?;
        if again != *id {
            bail!("object {id} is corrupt");
        }
    }
    if let Some(h) = head(&repo)? {
        repo.find_commit(h)?.tree()?;
    }
    Ok(ids.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn me() -> Author {
        Author {
            name: "Lenny".into(),
            email: "lenny@texdojo".into(),
            trailers: vec![],
        }
    }

    fn file(path: &str, data: &str) -> NewFile {
        NewFile {
            path: path.into(),
            data: data.as_bytes().to_vec(),
            executable: false,
        }
    }

    #[test]
    fn only_under_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let repo = init(&dir.path().join("repo.git")).unwrap();
        let t1 = apply_changes(&repo, None, &[file("main.tex", "a\n")], &[]).unwrap();
        let c1 = commit(&repo, MAIN, None, &[], t1, &me(), "first").unwrap();
        assert!(!only_under(&repo, c1, ".snippets/").unwrap());
        let t2 = apply_changes(&repo, Some(c1), &[file(".snippets/a.tex", "x\n")], &[]).unwrap();
        let c2 = commit(&repo, MAIN, Some(c1), &[c1], t2, &me(), "board").unwrap();
        assert!(only_under(&repo, c2, ".snippets/").unwrap());
        let t3 = apply_changes(
            &repo,
            Some(c2),
            &[file(".snippets/a.tex", "y\n"), file("main.tex", "b\n")],
            &[],
        )
        .unwrap();
        let c3 = commit(&repo, MAIN, Some(c2), &[c2], t3, &me(), "both").unwrap();
        assert!(!only_under(&repo, c3, ".snippets/").unwrap());
    }

    #[test]
    fn commit_list_diff_and_cas() {
        let dir = tempfile::tempdir().unwrap();
        let repo = init(&dir.path().join("repo.git")).unwrap();
        assert!(head(&repo).unwrap().is_none());

        let t1 = apply_changes(
            &repo,
            None,
            &[file("main.tex", "a\n"), file("ch/one.tex", "1\n")],
            &[],
        )
        .unwrap();
        let c1 = commit(&repo, MAIN, None, &[], t1, &me(), "first").unwrap();
        let files = list_files(&repo, Some(c1)).unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files["main.tex"], texdojo_api::git_blob_id(b"a\n"));

        let t2 = apply_changes(
            &repo,
            Some(c1),
            &[file("main.tex", "b\n")],
            &["ch/one.tex".into()],
        )
        .unwrap();
        let c2 = commit(&repo, MAIN, Some(c1), &[c1], t2, &me(), "second").unwrap();
        assert_eq!(list_files(&repo, Some(c2)).unwrap().len(), 1);
        // A stale expectation is refused.
        assert!(commit(&repo, MAIN, Some(c1), &[c1], t2, &me(), "stale").is_err());

        let d = diff(&repo, Some(c1), c2).unwrap();
        assert!(d.contains("-a\n+b\n"), "{d}");
        assert_eq!(read_file(&repo, c1, "ch/one.tex").unwrap().unwrap(), b"1\n");
        assert_eq!(log(&repo, c2, 10).unwrap().len(), 2);
        tag(&repo, "submitted", c1).unwrap();
        assert!(tag(&repo, "submitted", c2).is_err());
        assert_eq!(tags(&repo).unwrap()[&c1], vec!["submitted".to_string()]);
        assert_eq!(resolve(&repo, "submitted").unwrap(), c1);
        assert_eq!(resolve(&repo, "main~1").unwrap(), c1);
        assert!(resolve(&repo, "--upload-pack").is_err());

        let out = dir.path().join("out");
        export(&repo, c1, &out, crate::workspace::Owner(None)).unwrap();
        assert_eq!(std::fs::read(out.join("ch/one.tex")).unwrap(), b"1\n");
        assert!(!archive(&repo, c2).unwrap().is_empty());
        assert!(verify(&dir.path().join("repo.git")).unwrap() > 3);
    }

    #[test]
    fn trailers_and_merges() {
        let dir = tempfile::tempdir().unwrap();
        let repo = init(&dir.path().join("r.git")).unwrap();
        let t = apply_changes(
            &repo,
            None,
            &[file("a", "1\n2\n3\n"), file("b", "x\n")],
            &[],
        )
        .unwrap();
        let base = commit(&repo, MAIN, None, &[], t, &me(), "base").unwrap();
        let mut agent = me();
        agent.trailers = vec![
            ("Agent".into(), "claude".into()),
            ("Session".into(), "s1".into()),
        ];
        let br = "refs/heads/session/s1";
        set_ref(&repo, br, None, base, "fork").unwrap();
        let t = apply_changes(&repo, Some(base), &[file("a", "1\n2\n3\nagent\n")], &[]).unwrap();
        let theirs = commit(&repo, br, Some(base), &[base], t, &agent, "agent edit").unwrap();
        let info = &log(&repo, theirs, 1).unwrap()[0];
        assert_eq!(info.trailers["Agent"], "claude");
        assert_eq!(info.trailers["Session"], "s1");

        let t = apply_changes(&repo, Some(base), &[file("b", "y\n")], &[]).unwrap();
        let ours = commit(&repo, MAIN, Some(base), &[base], t, &me(), "mine").unwrap();
        assert!(!is_ancestor(&repo, ours, theirs).unwrap());
        assert!(merge_trees(&repo, ours, theirs).unwrap().is_ok());

        let t = apply_changes(&repo, Some(ours), &[file("a", "changed\n")], &[]).unwrap();
        let ours2 = commit(&repo, MAIN, Some(ours), &[ours], t, &me(), "conflict").unwrap();
        let conflicts = merge_trees(&repo, ours2, theirs).unwrap().unwrap_err();
        assert_eq!(conflicts, vec!["a".to_string()]);
    }

    #[test]
    fn sync_in_place_and_revert() {
        let dir = tempfile::tempdir().unwrap();
        let repo = init(&dir.path().join("r.git")).unwrap();
        let t = apply_changes(
            &repo,
            None,
            &[file("a", "1\n2\n3\n"), file("gone", "x\n")],
            &[],
        )
        .unwrap();
        let c1 = commit(&repo, MAIN, None, &[], t, &me(), "one").unwrap();
        let work = dir.path().join("work");
        export(&repo, c1, &work, crate::workspace::Owner(None)).unwrap();
        std::fs::write(work.join("main.aux"), "aux").unwrap();
        let t = apply_changes(
            &repo,
            Some(c1),
            &[file("a", "1\n2\n3\nturn\n"), file("d/new", "n\n")],
            &["gone".into()],
        )
        .unwrap();
        let c2 = commit(&repo, MAIN, Some(c1), &[c1], t, &me(), "turn").unwrap();
        let n = sync_dir(&repo, c1, c2, &work, crate::workspace::Owner(None)).unwrap();
        assert_eq!(n, 3);
        assert_eq!(std::fs::read(work.join("a")).unwrap(), b"1\n2\n3\nturn\n");
        assert_eq!(std::fs::read(work.join("d/new")).unwrap(), b"n\n");
        assert!(!work.join("gone").exists());
        assert!(work.join("main.aux").exists(), "untracked files stay");

        // A later, unrelated change on top; reverting the turn keeps it.
        let t = apply_changes(&repo, Some(c2), &[file("b", "later\n")], &[]).unwrap();
        let c3 = commit(&repo, MAIN, Some(c2), &[c2], t, &me(), "later").unwrap();
        let tree = revert_tree(&repo, c2, c3, 0).unwrap().unwrap();
        let c4 = commit(&repo, MAIN, Some(c3), &[c3], tree, &me(), "revert").unwrap();
        let files = list_files(&repo, Some(c4)).unwrap();
        assert!(
            files.contains_key("b") && files.contains_key("gone") && !files.contains_key("d/new")
        );
        assert_eq!(read_file(&repo, c4, "a").unwrap().unwrap(), b"1\n2\n3\n");
    }

    #[test]
    fn conflict_tree_marks_clashes_and_merges_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let repo = init(&dir.path().join("repo.git")).unwrap();
        let base = "one\ntwo\nthree\nfour\nfive\nsix\n";
        let t0 = apply_changes(
            &repo,
            None,
            &[file("a.tex", base), file("b.tex", "b\n")],
            &[],
        )
        .unwrap();
        let c0 = commit(&repo, MAIN, None, &[], t0, &me(), "base").unwrap();
        // the chat: changes line 2 of a.tex, and b.tex
        let t1 = apply_changes(
            &repo,
            Some(c0),
            &[
                file("a.tex", "one\nTWO (chat)\nthree\nfour\nfive\nsix\n"),
                file("b.tex", "b chat\n"),
            ],
            &[],
        )
        .unwrap();
        let chat = commit(
            &repo,
            "refs/heads/session/x",
            None,
            &[c0],
            t1,
            &me(),
            "chat",
        )
        .unwrap();
        // main: changes line 2 too, and line 6
        let t2 = apply_changes(
            &repo,
            Some(c0),
            &[file("a.tex", "one\nTWO (me)\nthree\nfour\nfive\nSIX\n")],
            &[],
        )
        .unwrap();
        let main = commit(&repo, MAIN, Some(c0), &[c0], t2, &me(), "me").unwrap();

        let (tree, paths) = conflict_tree(&repo, chat, main).unwrap();
        assert_eq!(paths, vec!["a.tex".to_string()]);
        let s = scratch_commit(&repo, tree, &[chat, main], "scratch").unwrap();
        let a = String::from_utf8(read_file(&repo, s, "a.tex").unwrap().unwrap()).unwrap();
        assert!(a.contains("<<<<<<< this chat\nTWO (chat)\n||||||| before both\ntwo\n=======\nTWO (me)\n>>>>>>> your edits (main)\n"), "{a}");
        assert!(a.ends_with("SIX\n"));
        assert!(has_conflict_markers(a.as_bytes()));
        let b = read_file(&repo, s, "b.tex").unwrap().unwrap();
        assert_eq!(b, b"b chat\n");
        assert!(!has_conflict_markers(&b));
        // no ref moved
        assert_eq!(head(&repo).unwrap(), Some(main));
        assert_eq!(ref_tip(&repo, "refs/heads/session/x").unwrap(), Some(chat));
        // a session branch holding main makes it shared
        assert!(is_shared(&repo, c0).unwrap());
        assert!(!is_shared(&repo, main).unwrap());
    }
}
