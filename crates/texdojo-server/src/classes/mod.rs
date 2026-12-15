//! Document classes kept as class documents.
//!
//! A class document is an ordinary document whose files are a LaTeX class: `name.cls`
//! plus any `.sty`, `.bst`, `.lua` and other helpers. Other documents name the classes
//! they use in `texdojo.toml`:
//!
//! ```toml
//! [classes]
//! twocol = "main"   # a branch, tag (v1.2) or commit; `live` follows main without a lock
//! ```
//!
//! The server resolves each ref to a commit and writes it to `texdojo.lock`, committed
//! with the document, so a document keeps building with the same class until its lock
//! moves (`:ClassUpdate`). Builds, sessions and boards see each class at
//! `/classes/<name>`: a read-only folder in the document's data directory that holds a
//! copy of the class's files at the locked commit. `TEXINPUTS` searches the document
//! first, then `/classes`, then TeX Live, so a document's own files always win.
//!
//! Class snapshots (`<data>/classes/<class doc id>/<commit>`) are made the first time a
//! document needs a commit and are removed when nothing has used them for 30 days.

pub mod degrade;
pub mod github;
pub mod routes;
pub mod specimens;
pub mod templates;

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use git2::Oid;
use texdojo_api::{ClassInfo, ClassUse, ClassVariant, DocClass, LIVE_REF, LOCK_FILE};
use tracing::{info, warn};

use crate::db::{self, DocRow};
use crate::docs::{self, with_repo};
use crate::gitrepo::{self, Author, NewFile, MAIN};
use crate::manifest::{self, Lock, LockEntry, Manifest};
use crate::SharedState;
use texdojo_runner::Mount;

/// Where a class document's patch variants live: `.variants/<name>.tex`.
pub const VARIANTS_DIR: &str = ".variants";
/// Where a class document's own specimens live: `.specimens/<name>.tex`, plus any
/// files they use.
pub const SPECIMENS_DIR: &str = ".specimens";
/// The variant every class has: the class as it is, with no options.
pub const BASE_VARIANT: &str = "base";

/// File types a class snapshot keeps. `.tex` files are left out so a class repo's
/// test documents never shadow a document's own `\input` files.
const KEPT: &[&str] = &[
    "cls", "sty", "clo", "def", "cfg", "fd", "ldf", "bst", "bbx", "cbx", "lbx", "dbx", "lua",
    "ist", "pdf", "png", "jpg", "jpeg", "eps", "svg",
];

/// Whether a class document's file goes into its snapshots.
pub fn kept(path: &str) -> bool {
    if path.split('/').any(|c| c.starts_with('.')) {
        return false;
    }
    let first = path.split('/').next().unwrap_or("");
    if path.contains('/') && matches!(first, "specimens" | "test" | "tests" | "examples" | "doc") {
        return false;
    }
    path.rsplit_once('.')
        .is_some_and(|(_, ext)| KEPT.contains(&ext.to_ascii_lowercase().as_str()))
}

/// A class document by name (its short name).
pub async fn class_doc(state: &SharedState, name: &str) -> Result<Option<DocRow>> {
    Ok(db::get_document(&state.db, name)
        .await?
        .filter(|d| d.is_class() && d.slug == name && !d.archived))
}

/// A class entry resolved to a commit.
#[derive(Debug, Clone)]
pub struct Resolved {
    pub name: String,
    pub class_id: String,
    pub commit: Oid,
}

/// What a document's classes resolve to for a build, with notes for the build log.
#[derive(Debug, Default)]
pub struct Plan {
    pub classes: Vec<Resolved>,
    pub notes: Vec<String>,
}

impl Plan {
    /// Identifies the set, for warm spares: a class change must not reuse one.
    pub fn key(&self) -> String {
        self.classes
            .iter()
            .map(|r| format!("{}={}", r.name, r.commit))
            .collect::<Vec<_>>()
            .join(",")
    }
}

async fn resolve_ref(state: &SharedState, class: &DocRow, r: &str) -> Result<Oid> {
    let r = if r == LIVE_REF {
        "main".to_string()
    } else {
        r.to_string()
    };
    with_repo(state, &class.id, move |repo| {
        if r == "main" {
            return gitrepo::head(repo)?.context("the class has no commits yet");
        }
        gitrepo::resolve(repo, &r)
    })
    .await
}

async fn has_commit(state: &SharedState, class: &DocRow, c: Oid) -> bool {
    with_repo(state, &class.id, move |repo| {
        Ok(repo.find_commit(c).is_ok())
    })
    .await
    .unwrap_or(false)
}

/// The class named by `\documentclass` in a main file's text.
pub fn documentclass_of(text: &str) -> Option<String> {
    let at = text
        .lines()
        .find(|l| l.trim_start().starts_with("\\documentclass"))?;
    let rest = at
        .trim_start()
        .strip_prefix("\\documentclass")?
        .trim_start();
    let rest = if rest.starts_with('[') {
        &rest[rest.find(']')? + 1..]
    } else {
        rest
    };
    let rest = rest.trim_start().strip_prefix('{')?;
    let name = rest[..rest.find('}')?].trim();
    Some(name.to_string())
}

/// Resolves the classes a document builds with at `commit`: its `[classes]` entries
/// through its lock, the class its main file or `[snippets]` names when that is a class
/// document, and what those classes require.
pub async fn plan_for(state: &SharedState, doc: &DocRow, commit: Oid) -> Result<Plan> {
    let main = doc.main.clone();
    let (m, l, main_text) = with_repo(state, &doc.id, move |repo| {
        Ok((
            gitrepo::read_file(repo, commit, manifest::FILE)?,
            gitrepo::read_file(repo, commit, LOCK_FILE)?,
            gitrepo::read_file(repo, commit, &main)?,
        ))
    })
    .await?;
    let manifest = Manifest::from_file(m.as_deref()).unwrap_or_default();
    let lock = Lock::from_file(l.as_deref());
    let mut plan = Plan::default();
    let mut seen: HashSet<String> = HashSet::new();
    // A class document builds with its own working files ("."), so it never mounts itself.
    if doc.is_class() {
        seen.insert(doc.slug.clone());
    }

    let mut wanted: Vec<(String, String, bool)> = manifest
        .classes
        .iter()
        .map(|(n, r)| (n.clone(), r.clone(), true))
        .collect();
    let implicit = manifest
        .snippets
        .as_ref()
        .and_then(|s| s.class.clone())
        .or_else(|| {
            main_text
                .as_deref()
                .and_then(|t| documentclass_of(&String::from_utf8_lossy(t)))
        });
    if let Some(n) = implicit {
        if !manifest.classes.contains_key(&n) && manifest::valid_class_name(&n) {
            wanted.push((n, "main".into(), false));
        }
    }
    if let Some(c) = &manifest.class {
        for n in &c.requires {
            wanted.push((n.clone(), "main".into(), false));
        }
    }

    let mut i = 0;
    while i < wanted.len() {
        let (name, r, listed) = wanted[i].clone();
        i += 1;
        if !seen.insert(name.clone()) {
            continue;
        }
        let Some(class) = class_doc(state, &name).await? else {
            if listed {
                plan.notes.push(format!(
                    "texdojo: class {name} is not a class document here; `:Classes` lists them\n"
                ));
            }
            continue;
        };
        let locked = lock
            .classes
            .get(&name)
            .filter(|e| e.r#ref == r && r != LIVE_REF)
            .and_then(|e| Oid::from_str(&e.commit).ok());
        let commit = match locked {
            Some(c) if has_commit(state, &class, c).await => c,
            other => {
                let c = match resolve_ref(state, &class, &r).await {
                    Ok(c) => c,
                    Err(e) => {
                        plan.notes
                            .push(format!("texdojo: class {name} {r}: {e:#}\n"));
                        continue;
                    }
                };
                if other.is_some() {
                    plan.notes.push(format!(
                        "texdojo: the locked commit of class {name} is gone; using {r} ({})\n",
                        docs::short(&c.to_string())
                    ));
                } else if listed && r != LIVE_REF {
                    plan.notes.push(format!(
                        "texdojo: class {name} {r} is {} (not locked yet)\n",
                        docs::short(&c.to_string())
                    ));
                } else if !listed && !doc.is_class() {
                    plan.notes.push(format!(
                        "texdojo: using class {name} at its main line ({}); `:Class {name}` pins it\n",
                        docs::short(&c.to_string())
                    ));
                }
                c
            }
        };
        // What the class itself requires, at the commit used.
        let cid = class.id.clone();
        let req = with_repo(state, &cid, move |repo| {
            gitrepo::read_file(repo, commit, manifest::FILE)
        })
        .await
        .ok()
        .flatten();
        if let Ok(cm) = Manifest::from_file(req.as_deref()) {
            if let Some(cs) = cm.class {
                for n in cs.requires {
                    let r = lock
                        .classes
                        .get(&n)
                        .map(|e| e.r#ref.clone())
                        .unwrap_or_else(|| "main".into());
                    wanted.push((n, r, false));
                }
            }
        }
        plan.classes.push(Resolved {
            name,
            class_id: class.id.clone(),
            commit,
        });
    }
    Ok(plan)
}

/// The snapshot folder of a class at a commit, made on first use.
pub async fn snapshot(state: &SharedState, class_id: &str, commit: Oid) -> Result<PathBuf> {
    let dir = state
        .cfg
        .data_dir
        .join("classes")
        .join(class_id)
        .join(commit.to_string());
    if dir.is_dir() {
        let _ = touch(&dir);
        return Ok(dir);
    }
    let tmp = dir.with_extension(format!("tmp-{}", db::new_id()));
    let t = tmp.clone();
    with_repo(state, class_id, move |repo| {
        std::fs::create_dir_all(&t)?;
        gitrepo::for_each_file(repo, commit, |path, data, _| {
            if !kept(path) {
                return Ok(());
            }
            let Some(rel) = texdojo_api::safe_rel_path(path) else {
                return Ok(());
            };
            let dest = t.join(rel);
            if let Some(p) = dest.parent() {
                std::fs::create_dir_all(p)?;
            }
            std::fs::write(&dest, data)?;
            Ok(())
        })
    })
    .await?;
    open_up(&tmp)?;
    match std::fs::rename(&tmp, &dir) {
        Ok(()) => {}
        Err(_) if dir.is_dir() => {
            let _ = std::fs::remove_dir_all(&tmp);
        }
        Err(e) => return Err(e.into()),
    }
    Ok(dir)
}

fn touch(dir: &Path) -> std::io::Result<()> {
    std::fs::write(dir.join(".used"), b"")
}

/// Makes a folder world-readable: containers run as another user.
fn open_up(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for e in walk(dir)? {
            let mode = if e.is_dir() { 0o755 } else { 0o644 };
            std::fs::set_permissions(&e, std::fs::Permissions::from_mode(mode))?;
        }
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

fn walk(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d)? {
            let p = e?.path();
            if p.is_dir() {
                stack.push(p.clone());
            }
            out.push(p);
        }
    }
    Ok(out)
}

fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let name = e.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        let p = e.path();
        if p.is_dir() {
            copy_tree(&p, &to.join(&name))?;
        } else {
            std::fs::copy(&p, to.join(&name))?;
        }
    }
    Ok(())
}

/// Fills the document's `/classes` folder with the planned classes and returns its mount.
/// The folder itself is what is mounted, so running sessions see the change too.
pub async fn mount(state: &SharedState, doc_id: &str, plan: &Plan) -> Result<Mount> {
    fill(
        state,
        &state.cfg.doc_dir(doc_id).join("classes"),
        &state.cfg.doc_dir(doc_id).join("classes.state"),
        plan,
    )
    .await?;
    Ok(Mount::ro(
        state.cfg.host_doc_dir(doc_id, "classes"),
        texdojo_api::CLASSES_DIR,
    ))
}

/// Makes `root` hold exactly the planned classes, one folder each.
pub async fn fill(state: &SharedState, root: &Path, state_file: &Path, plan: &Plan) -> Result<()> {
    std::fs::create_dir_all(root)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o755))?;
    }
    let have: BTreeMap<String, String> = std::fs::read_to_string(state_file)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let mut now: BTreeMap<String, String> = BTreeMap::new();
    for r in &plan.classes {
        let commit = r.commit.to_string();
        let dest = root.join(&r.name);
        if have.get(&r.name) != Some(&commit) || !dest.is_dir() {
            let snap = snapshot(state, &r.class_id, r.commit).await?;
            let tmp = root.join(format!(".new-{}", r.name));
            let _ = std::fs::remove_dir_all(&tmp);
            copy_tree(&snap, &tmp)?;
            open_up(&tmp)?;
            let old = root.join(format!(".old-{}", r.name));
            let _ = std::fs::remove_dir_all(&old);
            if dest.exists() {
                std::fs::rename(&dest, &old)?;
            }
            std::fs::rename(&tmp, &dest)?;
            let _ = std::fs::remove_dir_all(&old);
        } else {
            let _ = touch(
                &state
                    .cfg
                    .data_dir
                    .join("classes")
                    .join(&r.class_id)
                    .join(&commit),
            );
        }
        now.insert(r.name.clone(), commit);
    }
    for name in have.keys().filter(|n| !now.contains_key(*n)) {
        let _ = std::fs::remove_dir_all(root.join(name));
    }
    std::fs::write(state_file, serde_json::to_string(&now)?)?;
    Ok(())
}

/// Plans and mounts a document's classes for a container, writing notes to the log.
pub async fn mount_for(
    state: &SharedState,
    doc: &DocRow,
    commit: Option<Oid>,
    mut note: impl FnMut(String),
) -> Result<(Mount, Plan)> {
    let plan = match commit {
        Some(c) => plan_for(state, doc, c).await.unwrap_or_else(|e| {
            warn!(doc = %doc.id, "class plan: {e:#}");
            Plan::default()
        }),
        None => Plan::default(),
    };
    for n in &plan.notes {
        note(n.clone());
    }
    let m = mount(state, &doc.id, &plan).await?;
    Ok((m, plan))
}

/// [`mount_for`] without the notes.
pub async fn mount_quiet(state: &SharedState, doc: &DocRow, commit: Option<Oid>) -> Result<Mount> {
    Ok(mount_for(state, doc, commit, |_| {}).await?.0)
}

/// Removes snapshots that nothing has used for 30 days.
pub async fn sweeper(state: SharedState) {
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(6 * 3600)).await;
        let root = state.cfg.data_dir.join("classes");
        let cutoff = std::time::SystemTime::now() - std::time::Duration::from_secs(30 * 86400);
        let Ok(classes) = std::fs::read_dir(&root) else {
            continue;
        };
        for c in classes.flatten() {
            let Ok(snaps) = std::fs::read_dir(c.path()) else {
                continue;
            };
            for s in snaps.flatten() {
                let used = std::fs::metadata(s.path().join(".used"))
                    .and_then(|m| m.modified())
                    .or_else(|_| s.metadata().and_then(|m| m.modified()));
                if used.is_ok_and(|t| t < cutoff) {
                    info!(path = %s.path().display(), "removing unused class snapshot");
                    let _ = std::fs::remove_dir_all(s.path());
                }
            }
        }
    }
}

// ------------------------------------------------------------------------ commits

/// The author the server commits as for the owner's own actions.
pub fn owner_author(state: &SharedState) -> Author {
    Author {
        name: state.cfg.owner_name.clone(),
        email: state.cfg.owner_email.clone(),
        trailers: vec![],
    }
}

/// Commits `writes` and `deletes` on top of the main line, under the document's lock.
/// `edit` sees the head's files and returns the changes, or `None` for nothing to do.
pub async fn commit_on_main<F>(
    state: &SharedState,
    doc_id: &str,
    author: Author,
    editor: &str,
    edit: F,
) -> Result<Option<Oid>>
where
    F: FnOnce(
            &git2::Repository,
            Option<Oid>,
        ) -> Result<Option<(Vec<NewFile>, Vec<String>, String)>>
        + Send
        + 'static,
{
    let lock = state.doc_lock(doc_id);
    let _g = lock.lock().await;
    let c = with_repo(state, doc_id, move |repo| {
        let head = gitrepo::head(repo)?;
        let Some((writes, deletes, msg)) = edit(repo, head)? else {
            return Ok(None);
        };
        let tree = gitrepo::apply_changes(repo, head, &writes, &deletes)?;
        if head.is_some_and(|h| gitrepo::tree_of(repo, h).ok() == Some(tree)) {
            return Ok(None);
        }
        let parents: Vec<Oid> = head.into_iter().collect();
        Ok(Some(gitrepo::commit(
            repo, MAIN, head, &parents, tree, &author, &msg,
        )?))
    })
    .await?;
    if let Some(c) = c {
        docs::after_commit(state, doc_id, c, editor).await?;
    }
    Ok(c)
}

fn today() -> String {
    db::now().chars().take(10).collect()
}

/// Runs [`relock`] in the background. A plain function, so the future of
/// `after_commit` (which `relock` itself reaches) never contains its own type.
pub fn spawn_relock(state: &SharedState, doc_id: &str) {
    let (st, id) = (state.clone(), doc_id.to_string());
    let fut: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> =
        Box::pin(async move {
            if let Err(e) = relock(&st, &id).await {
                warn!(doc = %id, "locking classes: {e:#}");
            }
        });
    tokio::spawn(fut);
}

/// After a main-line commit: lock `[classes]` entries that have no lock yet or whose ref
/// changed, and drop locks of removed entries. Runs as its own commit by the server.
pub async fn relock(state: &SharedState, doc_id: &str) -> Result<()> {
    let Some(doc) = db::get_document(&state.db, doc_id).await? else {
        return Ok(());
    };
    let Some(head) = doc.head.as_deref().and_then(|h| Oid::from_str(h).ok()) else {
        return Ok(());
    };
    let id = doc.id.clone();
    let (m, l) = with_repo(state, &id, move |repo| {
        Ok((
            gitrepo::read_file(repo, head, manifest::FILE)?,
            gitrepo::read_file(repo, head, LOCK_FILE)?,
        ))
    })
    .await?;
    let Ok(manifest) = Manifest::from_file(m.as_deref()) else {
        return Ok(());
    };
    let old = Lock::from_file(l.as_deref());
    let mut new = Lock::default();
    for (name, r) in &manifest.classes {
        if r == LIVE_REF {
            continue;
        }
        if let Some(e) = old.classes.get(name).filter(|e| &e.r#ref == r) {
            new.classes.insert(name.clone(), e.clone());
            continue;
        }
        let Some(class) = class_doc(state, name).await? else {
            continue;
        };
        if let Ok(c) = resolve_ref(state, &class, r).await {
            new.classes.insert(
                name.clone(),
                LockEntry {
                    r#ref: r.clone(),
                    commit: c.to_string(),
                    locked: today(),
                },
            );
        }
    }
    if new == old || (new.classes.is_empty() && l.is_none()) {
        return Ok(());
    }
    let text = new.to_text();
    let empty = new.classes.is_empty();
    let msg = describe_lock_change(&old, &new);
    commit_on_main(
        state,
        doc_id,
        owner_author(state),
        "texdojo",
        move |repo, h| {
            if h != Some(head) {
                return Ok(None); // a later commit runs its own relock
            }
            let cur = h
                .map(|h| gitrepo::read_file(repo, h, LOCK_FILE))
                .transpose()?
                .flatten();
            if cur.as_deref() == Some(text.as_bytes()) {
                return Ok(None);
            }
            if empty {
                return Ok(Some((vec![], vec![LOCK_FILE.to_string()], msg)));
            }
            Ok(Some((
                vec![NewFile {
                    path: LOCK_FILE.into(),
                    data: text.into_bytes(),
                    executable: false,
                }],
                vec![],
                msg,
            )))
        },
    )
    .await?;
    Ok(())
}

fn describe_lock_change(old: &Lock, new: &Lock) -> String {
    let mut parts = Vec::new();
    for (n, e) in &new.classes {
        match old.classes.get(n) {
            None => parts.push(format!("{n} {} ({})", docs::short(&e.commit), e.r#ref)),
            Some(o) if o.commit != e.commit => parts.push(format!(
                "{n} {} \u{2192} {}",
                docs::short(&o.commit),
                docs::short(&e.commit)
            )),
            Some(o) if o.r#ref != e.r#ref => {
                parts.push(format!("{n} {} \u{2192} {}", o.r#ref, e.r#ref))
            }
            _ => {}
        }
    }
    for n in old.classes.keys().filter(|n| !new.classes.contains_key(*n)) {
        parts.push(format!("{n} unlocked"));
    }
    if parts.is_empty() {
        "Classes: lock".into()
    } else {
        format!("Classes: {}", parts.join(", "))
    }
}

/// Sets a document's `[classes]` entry, locks it, and optionally points its
/// `\documentclass` at the class. One commit.
pub async fn set_class(
    state: &SharedState,
    doc: &DocRow,
    author: Author,
    editor: &str,
    name: &str,
    r: &str,
    documentclass: bool,
) -> Result<Option<Oid>> {
    if !manifest::valid_class_name(name) || !manifest::valid_ref(r) {
        bail!("invalid class name or ref");
    }
    let class = class_doc(state, name)
        .await?
        .with_context(|| format!("no class document named {name}"))?;
    if class.id == doc.id {
        bail!("a class document uses its own class already");
    }
    let commit = if r == LIVE_REF {
        None
    } else {
        Some(resolve_ref(state, &class, r).await?)
    };
    let (name, r, main) = (name.to_string(), r.to_string(), doc.main.clone());
    commit_on_main(state, &doc.id, author, editor, move |repo, head| {
        let read = |p: &str| -> Result<Option<Vec<u8>>> {
            Ok(match head {
                Some(h) => gitrepo::read_file(repo, h, p)?,
                None => None,
            })
        };
        let toml_text = read(manifest::FILE)?
            .map(|d| String::from_utf8_lossy(&d).into_owned())
            .unwrap_or_default();
        let toml_new = manifest::set_class_entry(&toml_text, &name, &r)?;
        Manifest::parse(&toml_new)?;
        let mut lock = Lock::from_file(read(LOCK_FILE)?.as_deref());
        match commit {
            Some(c) => {
                lock.classes.insert(
                    name.clone(),
                    LockEntry {
                        r#ref: r.clone(),
                        commit: c.to_string(),
                        locked: today(),
                    },
                );
            }
            None => {
                lock.classes.remove(&name);
            }
        }
        let mut writes = vec![NewFile {
            path: manifest::FILE.into(),
            data: toml_new.into_bytes(),
            executable: false,
        }];
        let mut deletes = vec![];
        if lock.classes.is_empty() {
            if read(LOCK_FILE)?.is_some() {
                deletes.push(LOCK_FILE.to_string());
            }
        } else {
            writes.push(NewFile {
                path: LOCK_FILE.into(),
                data: lock.to_text().into_bytes(),
                executable: false,
            });
        }
        if documentclass {
            if let Some(t) = read(&main)? {
                let t = String::from_utf8_lossy(&t).into_owned();
                if let Some(n) = replace_documentclass(&t, &name) {
                    writes.push(NewFile {
                        path: main.clone(),
                        data: n.into_bytes(),
                        executable: false,
                    });
                }
            }
        }
        let at = commit
            .map(|c| format!(", {}", docs::short(&c.to_string())))
            .unwrap_or_default();
        Ok(Some((
            writes,
            deletes,
            format!("Use class {name} ({r}{at})"),
        )))
    })
    .await
}

/// The main file with `\documentclass[...]{old}` pointed at `name`, options kept.
pub fn replace_documentclass(text: &str, name: &str) -> Option<String> {
    let mut out = String::with_capacity(text.len());
    let mut done = false;
    for line in text.split_inclusive('\n') {
        if !done && line.trim_start().starts_with("\\documentclass") {
            if let (Some(open), Some(close)) = (line.rfind('{'), line.rfind('}')) {
                if open < close {
                    out.push_str(&line[..open + 1]);
                    out.push_str(name);
                    out.push_str(&line[close..]);
                    done = true;
                    continue;
                }
            }
        }
        out.push_str(line);
    }
    (done && out != text).then_some(out)
}

/// Moves a document's locks to the newest commit of their refs.
pub async fn update_locks(
    state: &SharedState,
    doc: &DocRow,
    author: Author,
    editor: &str,
    only: Option<&str>,
) -> Result<Option<Oid>> {
    let Some(head) = doc.head.as_deref().and_then(|h| Oid::from_str(h).ok()) else {
        return Ok(None);
    };
    let id = doc.id.clone();
    let (m, l) = with_repo(state, &id, move |repo| {
        Ok((
            gitrepo::read_file(repo, head, manifest::FILE)?,
            gitrepo::read_file(repo, head, LOCK_FILE)?,
        ))
    })
    .await?;
    let manifest = Manifest::from_file(m.as_deref())?;
    let old = Lock::from_file(l.as_deref());
    let mut new = old.clone();
    for (name, r) in &manifest.classes {
        if r == LIVE_REF || only.is_some_and(|o| o != name) {
            continue;
        }
        let Some(class) = class_doc(state, name).await? else {
            continue;
        };
        let c = resolve_ref(state, &class, r).await?;
        new.classes.insert(
            name.clone(),
            LockEntry {
                r#ref: r.clone(),
                commit: c.to_string(),
                locked: today(),
            },
        );
    }
    if new == old {
        return Ok(None);
    }
    let msg = describe_lock_change(&old, &new);
    let text = new.to_text();
    commit_on_main(state, &doc.id, author, editor, move |_, _| {
        Ok(Some((
            vec![NewFile {
                path: LOCK_FILE.into(),
                data: text.into_bytes(),
                executable: false,
            }],
            vec![],
            msg,
        )))
    })
    .await
}

/// A document's class entries and what they resolve to now.
pub async fn doc_classes(state: &SharedState, doc: &DocRow) -> Result<Vec<DocClass>> {
    let Some(head) = doc.head.as_deref().and_then(|h| Oid::from_str(h).ok()) else {
        return Ok(vec![]);
    };
    let id = doc.id.clone();
    let (m, l) = with_repo(state, &id, move |repo| {
        Ok((
            gitrepo::read_file(repo, head, manifest::FILE)?,
            gitrepo::read_file(repo, head, LOCK_FILE)?,
        ))
    })
    .await?;
    let manifest = Manifest::from_file(m.as_deref()).unwrap_or_default();
    let lock = Lock::from_file(l.as_deref());
    let mut out = Vec::new();
    for (name, r) in &manifest.classes {
        let class = class_doc(state, name).await?;
        let latest = match &class {
            Some(c) => resolve_ref(state, c, r).await.ok().map(|o| o.to_string()),
            None => None,
        };
        out.push(DocClass {
            name: name.clone(),
            r#ref: r.clone(),
            commit: lock
                .classes
                .get(name)
                .filter(|e| &e.r#ref == r)
                .map(|e| e.commit.clone()),
            latest,
            found: class.is_some(),
        });
    }
    Ok(out)
}

// ------------------------------------------------------------------------ listing

/// Release tags (`v*`), newest first by version.
pub fn releases(repo: &git2::Repository) -> Result<Vec<String>> {
    let names = repo.tag_names(Some("v*"))?;
    let mut v: Vec<String> = names
        .iter()
        .flatten()
        .flatten()
        .map(|s| s.to_string())
        .collect();
    v.sort_by_key(|b| std::cmp::Reverse(version_key(b)));
    Ok(v)
}

fn version_key(tag: &str) -> Vec<u64> {
    tag.trim_start_matches('v')
        .split(['.', '-'])
        .map(|p| p.parse().unwrap_or(0))
        .collect()
}

/// A class document's variants at a commit: `base`, its option sets, its patches.
pub fn variants(repo: &git2::Repository, commit: Oid) -> Result<Vec<ClassVariant>> {
    let m = Manifest::from_file(gitrepo::read_file(repo, commit, manifest::FILE)?.as_deref())
        .unwrap_or_default();
    let mut out = vec![ClassVariant {
        name: BASE_VARIANT.into(),
        kind: "base".into(),
        ..Default::default()
    }];
    if let Some(c) = &m.class {
        for o in &c.options {
            if o.is_empty() {
                continue;
            }
            out.push(ClassVariant {
                name: o.clone(),
                kind: "options".into(),
                options: o.clone(),
                path: None,
            });
        }
    }
    for path in gitrepo::list_files(repo, Some(commit))?.keys() {
        if let Some(n) = path
            .strip_prefix(&format!("{VARIANTS_DIR}/"))
            .and_then(|p| p.strip_suffix(".tex"))
        {
            if !n.contains('/') && !n.is_empty() {
                out.push(ClassVariant {
                    name: n.to_string(),
                    kind: "patch".into(),
                    options: String::new(),
                    path: Some(path.clone()),
                });
            }
        }
    }
    Ok(out)
}

/// Everything the explorer shows about one class document.
pub async fn info(state: &SharedState, class: &DocRow, all: &[DocRow]) -> Result<ClassInfo> {
    let head = class.head.as_deref().and_then(|h| Oid::from_str(h).ok());
    let id = class.id.clone();
    let (releases, variants, specimens) = with_repo(state, &id, move |repo| {
        let rel = releases(repo)?;
        let (vars, spec) = match head {
            Some(h) => {
                let m =
                    Manifest::from_file(gitrepo::read_file(repo, h, manifest::FILE)?.as_deref())
                        .unwrap_or_default();
                let listed = m.class.map(|c| c.specimens).unwrap_or_default();
                (variants(repo, h)?, specimens::listed(repo, h, listed)?)
            }
            None => (vec![], specimens::default_list()),
        };
        Ok((rel, vars, spec))
    })
    .await?;
    let mut used_by = Vec::new();
    for d in all {
        if d.id == class.id || d.archived {
            continue;
        }
        let Some(h) = d.head.as_deref().and_then(|h| Oid::from_str(h).ok()) else {
            continue;
        };
        let did = d.id.clone();
        let Ok((m, l)) = with_repo(state, &did, move |repo| {
            Ok((
                gitrepo::read_file(repo, h, manifest::FILE)?,
                gitrepo::read_file(repo, h, LOCK_FILE)?,
            ))
        })
        .await
        else {
            continue;
        };
        let m = Manifest::from_file(m.as_deref()).unwrap_or_default();
        if let Some(r) = m.classes.get(&class.slug) {
            let lock = Lock::from_file(l.as_deref());
            used_by.push(ClassUse {
                document_id: d.id.clone(),
                slug: d.slug.clone(),
                title: d.title.clone(),
                r#ref: r.clone(),
                commit: lock.classes.get(&class.slug).map(|e| e.commit.clone()),
            });
        }
    }
    let github = github::link_info(state, &class.id).await?;
    let release_requests = db::release_requests(&state.db, &class.id)
        .await?
        .into_iter()
        .map(|r| texdojo_api::ReleaseRequest {
            id: r.id,
            version: r.version,
            commit: r.commit_sha,
            requested_by: r.requested_by,
            note: r.note,
            created_at: r.created_at,
        })
        .collect();
    Ok(ClassInfo {
        name: class.slug.clone(),
        document_id: class.id.clone(),
        title: class.title.clone(),
        head: class.head.clone(),
        updated_at: class.updated_at.clone(),
        releases,
        github,
        used_by,
        specimens,
        variants,
        release_requests,
    })
}

/// Every class document.
pub async fn list(state: &SharedState) -> Result<Vec<ClassInfo>> {
    let all = db::list_documents(&state.db, false).await?;
    let mut out = Vec::new();
    for d in all.iter().filter(|d| d.is_class()) {
        out.push(info(state, d, &all).await?);
    }
    Ok(out)
}

/// Tags a release of a class document (`v` + version) and lets GitHub know.
pub async fn release(
    state: &SharedState,
    class: &DocRow,
    version: &str,
    commit: Option<&str>,
) -> Result<String> {
    let v = version.trim().trim_start_matches('v');
    if v.is_empty()
        || !v.starts_with(|c: char| c.is_ascii_digit())
        || !gitrepo::valid_tag(&format!("v{v}"))
    {
        bail!("a version looks like 1.2 or 1.2.0");
    }
    let tag = format!("v{v}");
    let (t, c) = (tag.clone(), commit.map(str::to_string));
    with_repo(state, &class.id, move |repo| {
        let at = match c {
            Some(c) => gitrepo::resolve(repo, &c)?,
            None => gitrepo::head(repo)?.context("the class has no commits yet")?,
        };
        gitrepo::tag(repo, &t, at)
    })
    .await?;
    let _ = state.mirror_tx.send(class.id.clone());
    github::kick(state, &class.id);
    crate::events::head_moved(
        state,
        &class.id,
        class.head.as_deref().unwrap_or_default(),
        "texdojo",
    );
    Ok(tag)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_class_files_only() {
        assert!(kept("twocol.cls"));
        assert!(kept("sty/phelan-fonts.sty"));
        assert!(kept("logo.PDF"));
        assert!(!kept("test.tex"));
        assert!(!kept(".variants/wide.sty"));
        assert!(!kept("specimens/x.sty"));
        assert!(!kept("texdojo.toml"));
        assert!(!kept("README.md"));
    }

    #[test]
    fn finds_and_replaces_documentclass() {
        let t = "% x\n\\documentclass[11pt, twocolumn]{article}\n\\begin{document}\n";
        assert_eq!(documentclass_of(t).as_deref(), Some("article"));
        assert_eq!(
            replace_documentclass(t, "twocol").unwrap(),
            "% x\n\\documentclass[11pt, twocolumn]{twocol}\n\\begin{document}\n"
        );
        assert_eq!(
            documentclass_of("\\documentclass{lennylab}").as_deref(),
            Some("lennylab")
        );
        assert!(replace_documentclass("no class", "x").is_none());
    }

    #[test]
    fn versions_sort() {
        let mut v = vec!["v1.2", "v1.10", "v1.9.1"];
        v.sort_by_key(|b| std::cmp::Reverse(version_key(b)));
        assert_eq!(v, vec!["v1.10", "v1.9.1", "v1.2"]);
    }
}
