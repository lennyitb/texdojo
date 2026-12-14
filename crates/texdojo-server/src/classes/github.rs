//! GitHub links for class documents.
//!
//! A linked class document pushes its main line and tags to its GitHub repo after every
//! commit, and fetches from it every two minutes. A fast-forward from GitHub lands at
//! once; diverged histories merge like agent branches (clean merges go through,
//! conflicts wait for `resolve`). The token (`TEXDOJO_GITHUB_TOKEN`) never leaves the
//! server process: git gets it through its environment, never on a command line, and it
//! never reaches a container.

use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use base64::Engine as _;
use git2::Oid;
use serde::Deserialize;
use texdojo_api::GithubLink;
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::db::{self, DocRow};
use crate::docs::{self, with_repo};
use crate::gitrepo::{self, MAIN};
use crate::SharedState;

const API: &str = "https://api.github.com";
/// Where GitHub's branch is fetched to in the class document's repo.
const REMOTE_REF: &str = "refs/remotes/github/main";
const POLL: Duration = Duration::from_secs(120);

static KICK: OnceLock<mpsc::UnboundedSender<String>> = OnceLock::new();

/// Asks the sync worker to sync one class document soon.
pub fn kick(_state: &SharedState, doc_id: &str) {
    if let Some(tx) = KICK.get() {
        let _ = tx.send(doc_id.to_string());
    }
}

/// `owner/name` from `owner/name`, `https://github.com/owner/name(.git)` or
/// `git@github.com:owner/name.git`.
pub fn parse_repo(s: &str) -> Option<(String, String)> {
    let s = s.trim().trim_end_matches('/').trim_end_matches(".git");
    let rest = s
        .strip_prefix("https://github.com/")
        .or_else(|| s.strip_prefix("http://github.com/"))
        .or_else(|| s.strip_prefix("git@github.com:"))
        .or_else(|| s.strip_prefix("github.com/"))
        .unwrap_or(s);
    let (o, n) = rest.split_once('/')?;
    let ok = |p: &str| {
        !p.is_empty()
            && p.len() <= 100
            && !p.starts_with(['.', '-'])
            && p.chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
    };
    (ok(o) && ok(n) && !n.contains('/')).then(|| (o.to_string(), n.to_string()))
}

/// A clone URL the server may fetch: GitHub repos, or any other `https://` git URL.
pub fn clone_url(s: &str) -> Option<(String, String)> {
    if let Some((o, n)) = parse_repo(s) {
        return Some((
            format!("{o}/{n}"),
            format!("https://github.com/{o}/{n}.git"),
        ));
    }
    let s = s.trim();
    let ok = s.starts_with("https://")
        && s.len() < 300
        && !s.contains(['@', ' ', '\'', '"', '\\'])
        && !s.contains("..");
    ok.then(|| (s.to_string(), s.to_string()))
}

/// Environment that hands git the token for github.com, without a command line.
fn git_env(state: &SharedState, url: &str) -> Vec<(String, String)> {
    let mut env = vec![("GIT_TERMINAL_PROMPT".to_string(), "0".to_string())];
    if let (Some(t), true) = (
        &state.cfg.github_token,
        url.starts_with("https://github.com/"),
    ) {
        let basic = base64::engine::general_purpose::STANDARD.encode(format!("x-access-token:{t}"));
        env.push(("GIT_CONFIG_COUNT".into(), "1".into()));
        env.push((
            "GIT_CONFIG_KEY_0".into(),
            "http.https://github.com/.extraheader".into(),
        ));
        env.push((
            "GIT_CONFIG_VALUE_0".into(),
            format!("AUTHORIZATION: basic {basic}"),
        ));
    }
    env
}

/// Runs git on a bare repository; the token never shows in errors.
async fn git(
    state: &SharedState,
    repo: &std::path::Path,
    url: &str,
    args: &[&str],
) -> Result<String> {
    let mut cmd = tokio::process::Command::new("git");
    cmd.arg("--git-dir").arg(repo).args(args);
    for (k, v) in git_env(state, url) {
        cmd.env(k, v);
    }
    cmd.kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(300), cmd.output())
        .await
        .context("git timed out")?
        .context("running git (is it installed?)")?;
    let text = |b: &[u8]| {
        let s = String::from_utf8_lossy(b).into_owned();
        match &state.cfg.github_token {
            Some(t) if !t.is_empty() => s.replace(t.as_str(), "***"),
            _ => s,
        }
    };
    if !out.status.success() {
        let err = text(&out.stderr);
        let last = err
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("git failed")
            .to_string();
        bail!("{last}");
    }
    Ok(text(&out.stdout))
}

fn http(
    state: &SharedState,
    method: reqwest::Method,
    path: &str,
) -> Result<reqwest::RequestBuilder> {
    let token =
        state.cfg.github_token.as_deref().context(
            "no GitHub token: set TEXDOJO_GITHUB_TOKEN on the server (see docs/classes.md)",
        )?;
    Ok(state
        .agent_http
        .request(method, format!("{API}{path}"))
        .bearer_auth(token)
        .header("User-Agent", "texdojo")
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28"))
}

async fn check(resp: reqwest::Response) -> Result<serde_json::Value> {
    let status = resp.status();
    let body: serde_json::Value = resp.json().await.unwrap_or_default();
    if !status.is_success() {
        let msg = body
            .get("message")
            .and_then(|m| m.as_str())
            .unwrap_or("request failed");
        let detail = body
            .get("errors")
            .and_then(|e| e.as_array())
            .and_then(|e| e.first())
            .and_then(|e| e.get("message"))
            .and_then(|m| m.as_str())
            .map(|m| format!(": {m}"))
            .unwrap_or_default();
        bail!("GitHub said {status}: {msg}{detail}");
    }
    Ok(body)
}

#[derive(Deserialize)]
struct User {
    login: String,
}

/// Creates a private GitHub repo named after the class, tagged `texdojo-class`.
pub async fn create_repo(
    state: &SharedState,
    name: &str,
    description: &str,
) -> Result<(String, String)> {
    let me: User = serde_json::from_value(
        check(http(state, reqwest::Method::GET, "/user")?.send().await?).await?,
    )?;
    let owner = state.cfg.github_owner.clone().unwrap_or(me.login.clone());
    let path = if owner.eq_ignore_ascii_case(&me.login) {
        "/user/repos".to_string()
    } else {
        format!("/orgs/{owner}/repos")
    };
    let body = serde_json::json!({
        "name": name,
        "private": true,
        "description": description,
        "auto_init": false,
        "has_wiki": false,
    });
    let created = check(
        http(state, reqwest::Method::POST, &path)?
            .json(&body)
            .send()
            .await?,
    )
    .await?;
    let full = created
        .get("full_name")
        .and_then(|v| v.as_str())
        .unwrap_or(&format!("{owner}/{name}"))
        .to_string();
    let _ = check(
        http(
            state,
            reqwest::Method::PUT,
            &format!("/repos/{full}/topics"),
        )?
        .json(&serde_json::json!({ "names": ["texdojo-class", "latex"] }))
        .send()
        .await?,
    )
    .await;
    Ok((full.clone(), format!("https://github.com/{full}.git")))
}

/// The link as the API shows it.
pub async fn link_info(state: &SharedState, doc_id: &str) -> Result<Option<GithubLink>> {
    Ok(db::get_class_remote(&state.db, doc_id)
        .await?
        .map(|r| GithubLink {
            url: if r.url.starts_with("https://github.com/") {
                r.url.trim_end_matches(".git").to_string()
            } else {
                r.url.clone()
            },
            repo: r.repo,
            state: r.state,
            can_push: state.cfg.github_token.is_some() || !r.url.starts_with("https://github.com/"),
            last_sync: r.last_sync,
            detail: r.detail,
        }))
}

/// Links a class document to a GitHub repo, making one when `repo` is `None`.
pub async fn link(state: &SharedState, class: &DocRow, repo: Option<&str>) -> Result<GithubLink> {
    let (full, url) = match repo {
        Some(r) => clone_url(r).context("give a GitHub repo as owner/name or its URL")?,
        None => {
            create_repo(
                state,
                &class.slug,
                &format!("LaTeX class {}, kept in TeX dojo", class.slug),
            )
            .await?
        }
    };
    db::put_class_remote(&state.db, &class.id, &full, &url, "main").await?;
    sync_one(state, &class.id).await.ok();
    link_info(state, &class.id)
        .await?
        .context("the link vanished")
}

/// The default branch of a remote: `main` when it can't tell.
async fn default_branch(state: &SharedState, repo: &std::path::Path, url: &str) -> String {
    match git(
        state,
        repo,
        url,
        &["ls-remote", "--symref", "--", url, "HEAD"],
    )
    .await
    {
        Ok(out) => out
            .lines()
            .find_map(|l| l.strip_prefix("ref: refs/heads/"))
            .and_then(|l| l.split_whitespace().next())
            .unwrap_or("main")
            .to_string(),
        Err(_) => "main".into(),
    }
}

fn valid_branch(b: &str) -> bool {
    gitrepo::valid_tag(b)
}

/// Fetches GitHub's branch into the class document's repo; `None` when it has no commits.
async fn fetch(state: &SharedState, doc_id: &str, url: &str, branch: &str) -> Result<Option<Oid>> {
    if !valid_branch(branch) {
        bail!("invalid branch {branch:?}");
    }
    let repo = docs::repo_path(state, doc_id);
    let refspec = format!("+refs/heads/{branch}:{REMOTE_REF}");
    match git(
        state,
        &repo,
        url,
        &["fetch", "--no-tags", "--quiet", "--", url, &refspec],
    )
    .await
    {
        Ok(_) => {}
        Err(e) if e.to_string().contains("couldn't find remote ref") => {
            let id = doc_id.to_string();
            with_repo(state, &id, |repo| gitrepo::delete_ref(repo, REMOTE_REF)).await?;
            return Ok(None);
        }
        Err(e) => return Err(e),
    }
    // Tags GitHub has that the document doesn't; existing tags are never moved.
    let _ = git(
        state,
        &repo,
        url,
        &["fetch", "--quiet", "--", url, "refs/tags/*:refs/tags/*"],
    )
    .await;
    let id = doc_id.to_string();
    with_repo(state, &id, |repo| gitrepo::ref_tip(repo, REMOTE_REF)).await
}

async fn push(state: &SharedState, doc_id: &str, url: &str, branch: &str) -> Result<()> {
    if state.cfg.github_token.is_none() && url.starts_with("https://github.com/") {
        bail!("can't push: no GitHub token on the server (TEXDOJO_GITHUB_TOKEN)");
    }
    let repo = docs::repo_path(state, doc_id);
    git(
        state,
        &repo,
        url,
        &[
            "push",
            "--porcelain",
            "--",
            url,
            &format!("refs/heads/main:refs/heads/{branch}"),
            "refs/tags/*:refs/tags/*",
        ],
    )
    .await?;
    let id = doc_id.to_string();
    with_repo(state, &id, move |repo| {
        if let Some(h) = gitrepo::head(repo)? {
            repo.reference(REMOTE_REF, h, true, "pushed")?;
        }
        Ok(())
    })
    .await?;
    Ok(())
}

/// Brings a linked class document and GitHub together.
pub async fn sync_one(state: &SharedState, doc_id: &str) -> Result<String> {
    let Some(r) = db::get_class_remote(&state.db, doc_id).await? else {
        return Ok("unlinked".into());
    };
    let result = sync_inner(state, doc_id, &r.url, &r.branch).await;
    let (st, detail, remote) = match &result {
        Ok((s, d, remote)) => (s.clone(), d.clone(), remote.map(|o| o.to_string())),
        Err(e) => ("error".to_string(), Some(format!("{e:#}")), None),
    };
    db::set_class_remote_state(&state.db, doc_id, &st, detail.as_deref(), remote.as_deref())
        .await?;
    crate::events::head_moved(
        state,
        doc_id,
        &db::get_document(&state.db, doc_id)
            .await?
            .and_then(|d| d.head)
            .unwrap_or_default(),
        "github",
    );
    result.map(|(s, _, _)| s)
}

async fn sync_inner(
    state: &SharedState,
    doc_id: &str,
    url: &str,
    branch: &str,
) -> Result<(String, Option<String>, Option<Oid>)> {
    let remote = fetch(state, doc_id, url, branch).await?;
    let id = doc_id.to_string();
    let local = with_repo(state, &id, gitrepo::head).await?;
    let can_push = state.cfg.github_token.is_some() || !url.starts_with("https://github.com/");
    let rel = match (local, remote) {
        (None, None) => return Ok(("in_sync".into(), None, None)),
        (Some(_), None) => "ahead",
        (None, Some(_)) => "behind",
        (Some(l), Some(r)) if l == r => "same",
        (Some(l), Some(r)) => {
            let (a, b) = with_repo(state, &id, move |repo| {
                Ok((
                    gitrepo::is_ancestor(repo, r, l)?,
                    gitrepo::is_ancestor(repo, l, r)?,
                ))
            })
            .await?;
            if a {
                "ahead"
            } else if b {
                "behind"
            } else {
                "diverged"
            }
        }
    };
    match rel {
        "same" => {
            if can_push {
                // Tags made here (releases) still need to reach GitHub.
                let _ = push(state, doc_id, url, branch).await;
            }
            Ok(("in_sync".into(), None, remote))
        }
        "ahead" => {
            if !can_push {
                return Ok((
                    "ahead".into(),
                    Some("can't push: no GitHub token on the server".into()),
                    remote,
                ));
            }
            push(state, doc_id, url, branch).await?;
            Ok(("in_sync".into(), None, local))
        }
        "behind" => {
            let r = remote.unwrap();
            fast_forward(state, doc_id, local, r).await?;
            Ok(("in_sync".into(), None, Some(r)))
        }
        _ => {
            let (l, r) = (local.unwrap(), remote.unwrap());
            match merge(state, doc_id, l, r, None).await? {
                Ok(_) => {
                    if can_push {
                        push(state, doc_id, url, branch).await?;
                        Ok(("in_sync".into(), None, Some(r)))
                    } else {
                        Ok((
                            "ahead".into(),
                            Some(
                                "merged GitHub's changes; can't push them back without a token"
                                    .into(),
                            ),
                            Some(r),
                        ))
                    }
                }
                Err(paths) => Ok((
                    "conflict".into(),
                    Some(format!(
                        "TeX dojo and GitHub both changed {}; resolve with ours, theirs or markers",
                        paths.join(", ")
                    )),
                    Some(r),
                )),
            }
        }
    }
}

async fn fast_forward(state: &SharedState, doc_id: &str, from: Option<Oid>, to: Oid) -> Result<()> {
    let lock = state.doc_lock(doc_id);
    let _g = lock.lock().await;
    let id = doc_id.to_string();
    with_repo(state, &id, move |repo| {
        gitrepo::set_ref(repo, MAIN, from, to, "fast-forward from GitHub")
    })
    .await?;
    drop(_g);
    docs::after_commit(state, doc_id, to, "github").await?;
    info!(doc = doc_id, "class pulled from GitHub");
    Ok(())
}

/// Merges GitHub's `r` into main `l`. `take` settles conflicts: `ours`, `theirs` or
/// `markers`; without it a conflict is returned as the paths.
async fn merge(
    state: &SharedState,
    doc_id: &str,
    l: Oid,
    r: Oid,
    take: Option<&str>,
) -> Result<std::result::Result<Oid, Vec<String>>> {
    let lock = state.doc_lock(doc_id);
    let _g = lock.lock().await;
    let id = doc_id.to_string();
    let author = super::owner_author(state);
    let take = take.map(str::to_string);
    let c = with_repo(state, &id, move |repo| {
        if gitrepo::head(repo)? != Some(l) {
            bail!("the class changed while merging; try again");
        }
        let tree = match gitrepo::merge_trees(repo, l, r)? {
            Ok(t) => t,
            Err(paths) => match take.as_deref() {
                None => return Ok(Err(paths)),
                Some("ours") => gitrepo::tree_of(repo, l)?,
                Some("theirs") => gitrepo::tree_of(repo, r)?,
                Some("markers") => gitrepo::conflict_tree(repo, l, r)?.0,
                Some(o) => bail!("take must be ours, theirs or markers, not {o:?}"),
            },
        };
        Ok(Ok(gitrepo::commit(
            repo,
            MAIN,
            Some(l),
            &[l, r],
            tree,
            &author,
            "Merge changes from GitHub",
        )?))
    })
    .await?;
    drop(_g);
    if let Ok(c) = c {
        docs::after_commit(state, doc_id, c, "github").await?;
    }
    Ok(c)
}

/// Settles a conflict with GitHub, then pushes the merge.
pub async fn resolve(state: &SharedState, class: &DocRow, take: &str) -> Result<String> {
    let r = db::get_class_remote(&state.db, &class.id)
        .await?
        .context("the class is not linked to GitHub")?;
    let remote = fetch(state, &class.id, &r.url, &r.branch)
        .await?
        .context("GitHub's branch is empty")?;
    let id = class.id.clone();
    let local = with_repo(state, &id, gitrepo::head)
        .await?
        .context("the class has no commits")?;
    match merge(state, &class.id, local, remote, Some(take)).await? {
        Ok(_) => sync_one(state, &class.id).await,
        Err(p) => bail!("still conflicting: {}", p.join(", ")),
    }
}

/// Imports a class repo into a new class document and links it.
pub async fn import(
    state: &SharedState,
    url_in: &str,
    name: Option<&str>,
    editor: &str,
) -> Result<DocRow> {
    let (full, url) =
        clone_url(url_in).context("give a GitHub repo (owner/name or URL) or an https git URL")?;
    let name = match name {
        Some(n) => n.to_string(),
        None => full
            .rsplit('/')
            .next()
            .unwrap_or(&full)
            .trim_end_matches(".git")
            .to_lowercase(),
    };
    if !crate::manifest::valid_class_name(&name) {
        bail!("{name:?} can't be a class name: use 1-40 of a-z, 0-9 and -");
    }
    if db::slug_taken(&state.db, &name).await? {
        bail!("a document named {name} already exists");
    }
    let id = db::new_id();
    let dir = state.cfg.doc_dir(&id);
    let own = docs::owner_ids(state);
    {
        let dir = dir.clone();
        tokio::task::spawn_blocking(move || -> Result<()> {
            crate::workspace::create_dir(&dir, own)?;
            for sub in ["build", "pdfs", "sessions"] {
                crate::workspace::create_dir(&dir.join(sub), own)?;
            }
            gitrepo::init(&dir.join("repo.git"))?;
            Ok(())
        })
        .await??;
    }
    let repo_dir = dir.join("repo.git");
    let branch = default_branch(state, &repo_dir, &url).await;
    let fetched = async {
        if !valid_branch(&branch) {
            bail!("invalid branch {branch:?}");
        }
        git(
            state,
            &repo_dir,
            &url,
            &[
                "fetch",
                "--quiet",
                "--",
                &url,
                &format!("+refs/heads/{branch}:refs/heads/main"),
                "refs/tags/*:refs/tags/*",
            ],
        )
        .await
    }
    .await;
    if let Err(e) = fetched {
        let _ = std::fs::remove_dir_all(&dir);
        bail!("fetching {url}: {e:#}");
    }
    let (head, main) = with_repo_path(&repo_dir, |repo| {
        let head = gitrepo::head(repo)?.context("the repo has no commits")?;
        let files = gitrepo::list_files(repo, Some(head))?;
        let main = ["test.tex", "example.tex", "sample.tex", "demo.tex"]
            .iter()
            .map(|s| s.to_string())
            .find(|p| files.contains_key(p))
            .or_else(|| {
                files
                    .keys()
                    .find(|p| p.ends_with(".tex") && !p.contains('/'))
                    .cloned()
            })
            .unwrap_or_else(|| "test.tex".into());
        Ok((head, main))
    })
    .await?;
    let now = db::now();
    let row = DocRow {
        id: id.clone(),
        slug: name.clone(),
        title: name.clone(),
        tags: db::tags_json(&["class".to_string()]),
        engine: texdojo_api::Engine::Lualatex.as_str().into(),
        main,
        head: None,
        manifest_hash: String::new(),
        packages: "[]".into(),
        shell_escape_requested: false,
        shell_escape_approved: false,
        last_editor: None,
        created_at: now.clone(),
        updated_at: now,
        archived: false,
        kind: texdojo_api::KIND_CLASS.into(),
    };
    db::insert_document(&state.db, &row).await?;
    db::set_kind(&state.db, &id, texdojo_api::KIND_CLASS).await?;
    db::put_class_remote(&state.db, &id, &full, &url, &branch).await?;
    with_repo(state, &id, move |repo| {
        repo.reference(REMOTE_REF, head, true, "imported")?;
        Ok(())
    })
    .await?;
    docs::after_commit(state, &id, head, editor).await?;
    db::set_class_remote_state(&state.db, &id, "in_sync", None, Some(&head.to_string())).await?;
    Ok(db::get_document(&state.db, &id).await?.unwrap_or(row))
}

async fn with_repo_path<T: Send + 'static>(
    path: &std::path::Path,
    f: impl FnOnce(&git2::Repository) -> Result<T> + Send + 'static,
) -> Result<T> {
    let p = path.to_path_buf();
    tokio::task::spawn_blocking(move || f(&gitrepo::open(&p)?)).await?
}

/// Syncs linked classes when kicked and every two minutes.
pub async fn worker(state: SharedState) {
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let _ = KICK.set(tx);
    loop {
        let mut due: Vec<String> = Vec::new();
        match tokio::time::timeout(POLL, rx.recv()).await {
            Ok(Some(id)) => {
                due.push(id);
                tokio::time::sleep(Duration::from_secs(2)).await;
                while let Ok(id) = rx.try_recv() {
                    if !due.contains(&id) {
                        due.push(id);
                    }
                }
            }
            Ok(None) => return,
            Err(_) => {
                if let Ok(all) = db::list_class_remotes(&state.db).await {
                    due.extend(
                        all.into_iter()
                            .filter(|r| r.state != "conflict")
                            .map(|r| r.document_id),
                    );
                }
            }
        }
        for id in due {
            if let Err(e) = sync_one(&state, &id).await {
                warn!(doc = %id, "class GitHub sync: {e:#}");
            }
        }
    }
}

/// One-off on start: every class repo baked into the image (`TEXDOJO_CLASS_REPOS`)
/// becomes a linked class document, and documents whose main file loads it get a
/// `[classes]` entry locked to that commit.
pub async fn migrate_baked(state: SharedState) {
    const TASK: &str = "classes-from-image";
    if state.cfg.class_repos.is_empty() || db::task_done(&state.db, TASK).await.unwrap_or(true) {
        return;
    }
    let mut all_ok = true;
    for url in state.cfg.class_repos.clone() {
        let Some(name) = crate::config::repo_class_name(&url) else {
            continue;
        };
        let class = match super::class_doc(&state, &name).await {
            Ok(Some(c)) => c,
            Ok(None) => match import(&state, &url, Some(&name), "texdojo").await {
                Ok(c) => {
                    info!(class = %name, "class moved from the image into a class document");
                    c
                }
                Err(e) => {
                    warn!(class = %name, "moving the class out of the image: {e:#}");
                    all_ok = false;
                    continue;
                }
            },
            Err(_) => {
                all_ok = false;
                continue;
            }
        };
        let Ok(docs) = db::list_documents(&state.db, false).await else {
            continue;
        };
        for d in docs.into_iter().filter(|d| !d.is_class()) {
            let Some(h) = d.head.as_deref().and_then(|h| Oid::from_str(h).ok()) else {
                continue;
            };
            let (did, main) = (d.id.clone(), d.main.clone());
            let Ok((m, t)) = with_repo(&state, &did, move |repo| {
                Ok((
                    gitrepo::read_file(repo, h, crate::manifest::FILE)?,
                    gitrepo::read_file(repo, h, &main)?,
                ))
            })
            .await
            else {
                continue;
            };
            let manifest = crate::manifest::Manifest::from_file(m.as_deref()).unwrap_or_default();
            let uses = t
                .as_deref()
                .and_then(|t| super::documentclass_of(&String::from_utf8_lossy(t)))
                .as_deref()
                == Some(name.as_str())
                || manifest.snippets.as_ref().and_then(|s| s.class.as_deref())
                    == Some(name.as_str());
            if !uses || manifest.classes.contains_key(&name) {
                continue;
            }
            if let Err(e) = super::set_class(
                &state,
                &d,
                super::owner_author(&state),
                "texdojo",
                &name,
                "main",
                false,
            )
            .await
            {
                warn!(doc = %d.slug, "pinning {name}: {e:#}");
            }
        }
        let _ = class;
    }
    if all_ok {
        let _ = db::mark_task_done(&state.db, TASK).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_names() {
        assert_eq!(
            parse_repo("lennyitb/twocol"),
            Some(("lennyitb".into(), "twocol".into()))
        );
        assert_eq!(
            parse_repo("https://github.com/lennyitb/lennylab.git"),
            Some(("lennyitb".into(), "lennylab".into()))
        );
        assert_eq!(
            parse_repo("git@github.com:a/b.git"),
            Some(("a".into(), "b".into()))
        );
        assert!(parse_repo("a/b/c").is_none());
        assert!(parse_repo("-x/y").is_none());
        assert!(clone_url("https://example.com/x.git").is_some());
        assert!(clone_url("https://user@example.com/x.git").is_none());
        assert!(clone_url("file:///etc").is_none());
    }
}
