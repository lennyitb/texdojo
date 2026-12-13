//! Optional git mirror (off by default): after every main-line commit, push the
//! document's main branch and tags to a private remote with a deploy key. Failed pushes
//! are retried every few minutes.

use std::collections::HashSet;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::db::{self, DocRow};
use crate::SharedState;

/// The remote URL for a document, from `TEXDOJO_MIRROR_URL` (`{slug}`, `{id}`).
pub fn remote_for(template: &str, doc: &DocRow) -> String {
    template
        .replace("{slug}", &doc.slug)
        .replace("{id}", &doc.id)
}

async fn push(state: &SharedState, doc: &DocRow) -> Result<()> {
    let template = state.cfg.mirror_url.clone().context("mirror off")?;
    let remote = remote_for(&template, doc);
    let Some(head) = doc.head.clone() else {
        return Ok(());
    };
    let repo = state.cfg.doc_dir(&doc.id).join("repo.git");
    let known_hosts = state
        .cfg
        .data_dir
        .join(".texdojo")
        .join("mirror_known_hosts");
    std::fs::create_dir_all(known_hosts.parent().unwrap())?;
    let mut ssh = format!(
        "ssh -o BatchMode=yes -o StrictHostKeyChecking=accept-new -o UserKnownHostsFile={}",
        known_hosts.display()
    );
    if let Some(key) = &state.cfg.mirror_key {
        ssh.push_str(&format!(" -o IdentitiesOnly=yes -i {}", key.display()));
    }
    let out = tokio::process::Command::new("git")
        .arg("--git-dir")
        .arg(&repo)
        .args([
            "push",
            "--porcelain",
            "--",
            &remote,
            "+refs/heads/main:refs/heads/main",
            "refs/tags/*:refs/tags/*",
        ])
        .env("GIT_SSH_COMMAND", ssh)
        .env("GIT_TERMINAL_PROMPT", "0")
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(Duration::from_secs(300), out)
        .await
        .context("git push timed out")?
        .context("running git (is it installed?)")?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let last = err
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("git push failed");
        db::mirror_result(&state.db, &doc.id, &remote, None, Some(last)).await?;
        bail!("{last}");
    }
    db::mirror_result(&state.db, &doc.id, &remote, Some(&head), None).await?;
    Ok(())
}

/// Pushes documents as they change, and retries the ones behind every five minutes.
pub async fn worker(state: SharedState, mut rx: mpsc::UnboundedReceiver<String>) {
    if state.cfg.mirror_url.is_none() {
        // Drain wakeups so senders never block; the mirror is off.
        while rx.recv().await.is_some() {}
        return;
    }
    info!("git mirror on");
    let mut pending: HashSet<String> = HashSet::new();
    if let Ok(docs) = db::all_documents(&state.db).await {
        pending.extend(docs.into_iter().map(|d| d.id));
    }
    loop {
        for id in std::mem::take(&mut pending) {
            let Ok(Some(doc)) = db::get_document(&state.db, &id).await else {
                continue;
            };
            if let Err(e) = push(&state, &doc).await {
                warn!(doc = %doc.slug, "mirror push failed: {e:#}");
            }
        }
        // Collect wakeups for a moment, so a burst of commits makes one push.
        match tokio::time::timeout(Duration::from_secs(300), rx.recv()).await {
            Ok(Some(id)) => {
                pending.insert(id);
                tokio::time::sleep(Duration::from_secs(2)).await;
                while let Ok(id) = rx.try_recv() {
                    pending.insert(id);
                }
            }
            Ok(None) => return,
            Err(_) => {
                // Retry anything behind.
                if let (Ok(docs), Ok(rows)) = (
                    db::all_documents(&state.db).await,
                    db::list_mirror(&state.db).await,
                ) {
                    for d in docs {
                        let pushed = rows
                            .iter()
                            .find(|r| r.document_id == d.id)
                            .and_then(|r| r.pushed_sha.clone());
                        if pushed != d.head {
                            pending.insert(d.id);
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn templates() {
        let d = crate::db::DocRow {
            id: "abc".into(),
            slug: "rc-lab".into(),
            title: String::new(),
            tags: "[]".into(),
            engine: "lualatex".into(),
            main: "main.tex".into(),
            head: None,
            manifest_hash: String::new(),
            packages: "[]".into(),
            shell_escape_requested: false,
            shell_escape_approved: false,
            last_editor: None,
            created_at: String::new(),
            updated_at: String::new(),
            archived: false,
            kind: texdojo_api::KIND_DOCUMENT.into(),
        };
        assert_eq!(
            super::remote_for("git@github.com:me/texdojo-{slug}.git", &d),
            "git@github.com:me/texdojo-rc-lab.git"
        );
    }
}
