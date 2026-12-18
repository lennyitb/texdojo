//! Builds: every compile names the commit it compiled. PDFs are kept for tagged
//! versions and the last N builds.

use std::collections::HashSet;

use anyhow::Result;
use axum::http::StatusCode;
use axum::response::Response;
use git2::Oid;
use texdojo_api::{BuildRequest, BuildStatus, Event, Stream};
use texdojo_runner::{compile_command, Mount, RunSpec, BUILDDIR, WORKDIR};
use tokio::sync::mpsc;
use tracing::warn;

use crate::api::{event_stream, log_event, require_image, ApiResult, AppError};
use crate::auth::Caller;
use crate::db::{self, DocRow};
use crate::docs::{self, with_repo};
use crate::gitrepo;
use crate::manifest::{self, Manifest};
use crate::{layers, SharedState};

/// Resolves `rev` (head by default) and reads the manifest at that commit.
pub async fn resolve_with_manifest(
    state: &SharedState,
    doc: &DocRow,
    rev: Option<String>,
) -> ApiResult<(Oid, Manifest)> {
    let (commit, raw) = with_repo(state, &doc.id, move |repo| {
        let c = match rev {
            Some(r) => gitrepo::resolve(repo, &r)?,
            None => gitrepo::head(repo)?
                .ok_or_else(|| anyhow::anyhow!("the document has no commits"))?,
        };
        Ok((c, gitrepo::read_file(repo, c, manifest::FILE)?))
    })
    .await
    .map_err(|e| AppError::new(StatusCode::BAD_REQUEST, format!("{e:#}")))?;
    let m = Manifest::from_file(raw.as_deref())
        .map_err(|e| AppError::new(StatusCode::BAD_REQUEST, format!("{e:#}")))?;
    Ok((commit, m))
}

fn send_log(tx: &mpsc::UnboundedSender<Event>, stream: Stream, text: impl Into<String>) {
    let _ = tx.send(Event::Log {
        stream,
        text: text.into(),
    });
}

/// Starts a compile of `req.rev` (the head by default) and streams its log.
pub async fn start(
    state: SharedState,
    caller: &Caller,
    mut doc: DocRow,
    req: BuildRequest,
) -> ApiResult<Response> {
    if let Some(main) = req.main.clone() {
        docs::check_main(&main)?;
        doc.main = main;
    }
    if let Some(engine) = req.engine {
        doc.engine = engine.as_str().into();
    }
    if req.main.is_some() || req.engine.is_some() {
        db::update_meta(&state.db, &doc).await?;
    }
    let (commit, manifest) = resolve_with_manifest(&state, &doc, req.rev.clone()).await?;
    require_image(&state).await?;
    let by = crate::activity::By::caller(caller);
    let flight = crate::activity::Activity::in_flight(
        &state,
        &doc.id,
        &commit.to_string(),
        by.public.name.as_deref(),
    );
    let (tx, rx) = mpsc::unbounded_channel();
    let out = crate::activity::tap(&state, &doc.id, rx);
    tokio::spawn(async move {
        let _flight = flight;
        let Some(_busy) = wait_busy(&state, &doc.id, &tx).await else {
            let _ = tx.send(Event::Error {
                message: AppError::busy().message().to_string(),
            });
            return;
        };
        if let Err(e) = run_build(&state, &doc, commit, &manifest, &tx, &by).await {
            warn!(doc = %doc.id, "build failed: {e:#}");
            let _ = tx.send(Event::Error {
                message: format!("{e:#}"),
            });
        }
    });
    Ok(event_stream(out))
}

/// Waits (up to 10 minutes) for the document's other build or tool run to finish,
/// saying once in the log whose it is.
async fn wait_busy(
    state: &SharedState,
    doc_id: &str,
    tx: &mpsc::UnboundedSender<Event>,
) -> Option<crate::BusyGuard> {
    let started = std::time::Instant::now();
    let mut said = false;
    loop {
        if let Some(g) = state.try_busy(doc_id) {
            return Some(g);
        }
        if started.elapsed() > std::time::Duration::from_secs(600) {
            return None;
        }
        if !said {
            said = true;
            let who = state
                .activity
                .builder(doc_id)
                .map(|w| format!(" ({w})"))
                .unwrap_or_default();
            send_log(
                tx,
                Stream::Stderr,
                format!("texdojo: waiting for the build already running{who}\n"),
            );
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
}

/// Builds `commit` (say, an agent's turn on its session branch) in the background and
/// returns its events. Waits behind a build already running; reuses the last build's PDF
/// when it compiled the same files.
pub async fn spawn_commit(
    state: SharedState,
    doc: DocRow,
    commit: Oid,
    by: crate::activity::By,
) -> ApiResult<mpsc::UnboundedReceiver<Event>> {
    let (commit, manifest) = resolve_with_manifest(&state, &doc, Some(commit.to_string())).await?;
    require_image(&state).await?;
    let flight = crate::activity::Activity::in_flight(
        &state,
        &doc.id,
        &commit.to_string(),
        by.public.name.as_deref(),
    );
    let (tx, rx) = mpsc::unbounded_channel();
    let out = crate::activity::tap(&state, &doc.id, rx);
    tokio::spawn(async move {
        let _flight = flight;
        let Some(_busy) = wait_busy(&state, &doc.id, &tx).await else {
            let _ = tx.send(Event::Error {
                message: AppError::busy().message().to_string(),
            });
            return;
        };
        if manifest.snippets.is_none() {
            match reuse(&state, &doc, commit, &tx, &by).await {
                Ok(true) => return,
                Ok(false) => {}
                Err(e) => warn!(doc = %doc.id, "reusing the last build: {e:#}"),
            }
        }
        if let Err(e) = run_build(&state, &doc, commit, &manifest, &tx, &by).await {
            warn!(doc = %doc.id, "build failed: {e:#}");
            let _ = tx.send(Event::Error {
                message: format!("{e:#}"),
            });
        }
    });
    Ok(out)
}

/// When the document's last build passed and compiled the same files as `commit` (a
/// turn's build after Claude's own `texdojo build`, a merge that changed nothing), records
/// it again for `commit` instead of compiling. Its log and SyncTeX are still in build/.
async fn reuse(
    state: &SharedState,
    doc: &DocRow,
    commit: Oid,
    tx: &mpsc::UnboundedSender<Event>,
    by: &crate::activity::By,
) -> Result<bool> {
    let Some(last) = db::list_builds(&state.db, &doc.id, 1)
        .await?
        .into_iter()
        .next()
    else {
        return Ok(false);
    };
    if last.status() != BuildStatus::Ok || last.pdf_path.is_none() {
        return Ok(false);
    }
    let Ok(last_commit) = Oid::from_str(&last.commit_sha) else {
        return Ok(false);
    };
    let same = with_repo(state, &doc.id, move |repo| {
        let a = repo.find_commit(last_commit)?.tree_id();
        let b = repo.find_commit(commit)?.tree_id();
        Ok(a == b)
    })
    .await?;
    if !same {
        return Ok(false);
    }
    let dir = state.cfg.doc_dir(&doc.id);
    let from = dir.join(last.pdf_path.as_deref().unwrap_or_default());
    let commit_s = commit.to_string();
    let rel = format!("pdfs/{commit_s}.pdf");
    if !from.exists() {
        return Ok(false);
    }
    if from != dir.join(&rel) {
        let tmp = dir.join(format!("pdfs/{commit_s}.pdf.tmp"));
        std::fs::copy(&from, &tmp)?;
        std::fs::rename(&tmp, dir.join(&rel))?;
    }
    crate::locate::copy_kept(&dir, &last.commit_sha, &commit_s);
    let build_id = db::new_id();
    db::insert_build(&state.db, &build_id, &doc.id, &commit_s).await?;
    let on_main = crate::activity::on_main(state, &doc.id, commit).await;
    let _ = tx.send(Event::Started {
        build_id: build_id.clone(),
        commit: commit_s.clone(),
    });
    crate::events::build_event(
        state,
        &doc.id,
        &build_id,
        &commit_s,
        BuildStatus::Running,
        Some(&by.public),
        Some(on_main),
        None,
    );
    send_log(
        tx,
        Stream::Stdout,
        format!(
            "texdojo: {} compiled the same files; using its PDF\n",
            docs::short(&last.commit_sha)
        ),
    );
    db::finish_build(
        &state.db,
        &build_id,
        BuildStatus::Ok,
        0,
        Some(0),
        last.warnings,
        Some(&rel),
    )
    .await?;
    crate::events::build_event(
        state,
        &doc.id,
        &build_id,
        &commit_s,
        BuildStatus::Ok,
        Some(&by.public),
        Some(on_main),
        None,
    );
    let _ = tx.send(Event::Done {
        exit_code: Some(0),
        timed_out: false,
        elapsed_ms: 0,
    });
    Ok(true)
}

async fn run_build(
    state: &SharedState,
    doc: &DocRow,
    commit: Oid,
    manifest: &Manifest,
    tx: &mpsc::UnboundedSender<Event>,
    by: &crate::activity::By,
) -> Result<()> {
    let image = {
        let tx = tx.clone();
        layers::image_for(state, manifest, move |l| send_log(&tx, Stream::Stdout, l)).await?
    };
    let permit = match state.slots.try_acquire() {
        Ok(p) => p,
        Err(_) => {
            send_log(
                tx,
                Stream::Stderr,
                "texdojo: waiting for a free compile slot\n",
            );
            state.slots.acquire().await?
        }
    };

    let build_id = db::new_id();
    let commit_s = commit.to_string();
    db::insert_build(&state.db, &build_id, &doc.id, &commit_s).await?;
    let _ = tx.send(Event::Started {
        build_id: build_id.clone(),
        commit: commit_s.clone(),
    });
    let on_main = crate::activity::on_main(state, &doc.id, commit).await;
    crate::events::build_event(
        state,
        &doc.id,
        &build_id,
        &commit_s,
        BuildStatus::Running,
        Some(&by.public),
        Some(on_main),
        None,
    );

    // Export the commit's files; the compile sees them read-only.
    let dir = state.cfg.doc_dir(&doc.id);
    let snap = dir.join("snap");
    let own = docs::owner_ids(state);
    with_repo(state, &doc.id, move |repo| {
        gitrepo::export(repo, commit, &snap, own)?;
        Ok(())
    })
    .await?;
    crate::workspace::create_dir(&dir.join("build"), own)?;

    let fresh = db::get_document(&state.db, &doc.id)
        .await?
        .unwrap_or(doc.clone());
    let shell_escape = manifest.shell_escape && fresh.shell_escape_approved;
    if manifest.shell_escape && !shell_escape {
        send_log(
            tx,
            Stream::Stderr,
            format!(
                "texdojo: texdojo.toml asks for shell escape, but it is not approved; \
                 the owner can run `texdojo approve {}`\n",
                doc.slug
            ),
        );
    }
    // After a failed or killed compile, make latexmk run again even if no source changed.
    let force = db::list_builds(&state.db, &doc.id, 2)
        .await?
        .get(1)
        .is_none_or(|b| b.status() != BuildStatus::Ok);
    let snippet_mode = manifest.snippets.is_some();
    let log_cb = |tx: &mpsc::UnboundedSender<Event>| {
        let log_tx = tx.clone();
        move |out| {
            if let Some(ev) = log_event(out) {
                let _ = log_tx.send(ev);
            }
        }
    };
    let (classes_mount, _) = crate::classes::mount_for(state, &fresh, Some(commit), |n| {
        send_log(tx, Stream::Stderr, n)
    })
    .await?;
    let mounts = || -> Result<Vec<Mount>> {
        Ok(vec![
            Mount::ro(state.cfg.host_doc_dir(&doc.id, "snap"), WORKDIR),
            Mount::rw(state.cfg.host_doc_dir(&doc.id, "build"), BUILDDIR),
            crate::volumes::mount(state, &doc.id)?,
            classes_mount.clone(),
        ])
    };
    let result = if snippet_mode {
        let warm =
            crate::snippets::run_warm(state, &fresh, commit, &image, shell_escape, log_cb(tx))
                .await
                .unwrap_or_else(|e| {
                    warn!(doc = %doc.id, "warm snippet build: {e:#}");
                    None
                });
        match warm {
            Some(o) => Ok(o),
            None => {
                let cmd = crate::snippets::prepare_cold(
                    state,
                    &dir.join("build"),
                    manifest,
                    fresh.engine(),
                    &fresh.main,
                    shell_escape,
                )?;
                let spec = RunSpec::tex(
                    &image,
                    &state.cfg.run_user,
                    state.cfg.limits.clone(),
                    mounts()?,
                    cmd,
                );
                texdojo_runner::run(&state.docker, &spec, log_cb(tx)).await
            }
        }
    } else {
        let cmd = compile_command(doc.engine(), &doc.main, force, shell_escape);
        let spec = RunSpec::tex(
            &image,
            &state.cfg.run_user,
            state.cfg.limits.clone(),
            mounts()?,
            cmd,
        );
        texdojo_runner::run(&state.docker, &spec, log_cb(tx)).await
    };
    drop(permit);

    let outcome = match result {
        Ok(o) => o,
        Err(e) => {
            db::finish_build(
                &state.db,
                &build_id,
                BuildStatus::Error,
                0,
                None,
                None,
                None,
            )
            .await?;
            crate::events::build_event(
                state,
                &doc.id,
                &build_id,
                &commit_s,
                BuildStatus::Error,
                Some(&by.public),
                Some(on_main),
                Some(format!("{e:#}")),
            );
            crate::activity::build_failed(state, doc, by, &commit_s, BuildStatus::Error, &[]).await;
            return Err(e);
        }
    };
    if outcome.oom_killed {
        send_log(
            tx,
            Stream::Stderr,
            format!(
                "texdojo: the compile ran out of memory ({} MB limit); raise TEXDOJO_MEMORY_MB on the server\n",
                state.cfg.limits.memory_bytes / (1024 * 1024)
            ),
        );
    }
    let status = if outcome.timed_out {
        BuildStatus::Timeout
    } else if outcome.success() {
        BuildStatus::Ok
    } else {
        BuildStatus::Failed
    };
    let stem = texdojo_api::main_stem(&doc.main).to_string();
    let build_dir = dir.join("build");
    let warnings = crate::workspace::read_file(&build_dir, &format!("{stem}.log"))
        .ok()
        .flatten()
        .map(|log| count_warnings(&String::from_utf8_lossy(&log)));
    if status == BuildStatus::Failed {
        if let Ok(Some(log)) = crate::workspace::read_file(&build_dir, &format!("{stem}.log")) {
            let gone =
                crate::volumes::missing_in_log(state, &doc.id, &String::from_utf8_lossy(&log));
            if !gone.is_empty() {
                send_log(
                    tx,
                    Stream::Stderr,
                    format!(
                        "texdojo: this document reads {}, which is not attached (ejected?); \
                         attach the folder again in the editor and rebuild\n",
                        gone.iter()
                            .map(|n| format!("{}/{n}", crate::volumes::TARGET))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                );
            }
        }
    }
    let mut pdf_path = None;
    if status == BuildStatus::Ok {
        if let Ok(Some(pdf)) = crate::workspace::read_file(&build_dir, &format!("{stem}.pdf")) {
            let dest = dir.join("pdfs").join(format!("{commit_s}.pdf"));
            std::fs::create_dir_all(dir.join("pdfs"))?;
            let tmp = dest.with_extension("pdf.tmp");
            std::fs::write(&tmp, &pdf)?;
            std::fs::rename(&tmp, &dest)?;
            pdf_path = Some(format!("pdfs/{commit_s}.pdf"));
            crate::locate::keep(&dir, &build_dir, &stem, &commit_s);
        }
    }
    if snippet_mode && pdf_path.is_some() {
        match crate::snippets::record(state, &doc.id, commit, &fresh.main, &build_dir).await {
            Ok(b) => {
                let broken = b.snippets.iter().filter(|s| !s.errors.is_empty()).count()
                    + usize::from(!b.errors.is_empty());
                if broken > 0 {
                    send_log(
                        tx,
                        Stream::Stderr,
                        format!("texdojo: {broken} snippet(s) have errors; the others built\n"),
                    );
                }
            }
            Err(e) => warn!(doc = %doc.id, "recording snippets: {e:#}"),
        }
        crate::snippets::spawn_spare(state.clone(), fresh.clone());
    }
    db::finish_build(
        &state.db,
        &build_id,
        status,
        outcome.elapsed.as_millis() as i64,
        outcome.exit_code,
        warnings,
        pdf_path.as_deref(),
    )
    .await?;
    let errors = if status == BuildStatus::Ok {
        vec![]
    } else {
        crate::workspace::read_file(&build_dir, &format!("{stem}.log"))
            .ok()
            .flatten()
            .map(|l| crate::activity::first_errors(&String::from_utf8_lossy(&l), 3))
            .unwrap_or_default()
    };
    crate::events::build_event(
        state,
        &doc.id,
        &build_id,
        &commit_s,
        status,
        Some(&by.public),
        Some(on_main),
        errors.first().cloned(),
    );
    if status != BuildStatus::Ok {
        crate::activity::build_failed(state, doc, by, &commit_s, status, &errors).await;
    }
    if let Err(e) = prune_pdfs(state, &doc.id).await {
        warn!(doc = %doc.id, "pruning PDFs: {e:#}");
    }
    let _ = tx.send(Event::Done {
        exit_code: outcome.exit_code,
        timed_out: outcome.timed_out,
        elapsed_ms: outcome.elapsed.as_millis() as u64,
    });
    Ok(())
}

/// LaTeX, package and class warnings in a log.
pub fn count_warnings(log: &str) -> i64 {
    log.lines()
        .filter(|l| {
            l.starts_with("LaTeX Warning")
                || l.starts_with("Package ") && l.contains(" Warning")
                || l.starts_with("Class ") && l.contains(" Warning")
                || l.starts_with("LaTeX Font Warning")
                || l.starts_with("Overfull ")
                || l.starts_with("Underfull ")
        })
        .count() as i64
}

/// Keeps PDFs of tagged commits and of the last `pdf_keep` successful builds.
pub async fn prune_pdfs(state: &SharedState, doc_id: &str) -> Result<()> {
    let tagged: HashSet<String> = with_repo(state, doc_id, |repo| {
        Ok(gitrepo::tags(repo)?.keys().map(|o| o.to_string()).collect())
    })
    .await?;
    let mut keep: HashSet<String> = tagged;
    let mut recent = 0;
    let mut drop = Vec::new();
    for b in db::builds_with_pdf(&state.db, doc_id).await? {
        if keep.contains(&b.commit_sha) {
            continue;
        }
        if recent < state.cfg.pdf_keep {
            recent += 1;
            keep.insert(b.commit_sha.clone());
        } else {
            drop.push(b.commit_sha.clone());
        }
    }
    let pdfs = state.cfg.doc_dir(doc_id).join("pdfs");
    for c in drop {
        if keep.contains(&c) {
            continue;
        }
        let _ = std::fs::remove_file(pdfs.join(format!("{c}.pdf")));
        let _ = std::fs::remove_file(pdfs.join(format!("{c}.snippets.json")));
        crate::locate::drop_kept(&state.cfg.doc_dir(doc_id), &c);
        db::clear_pdf(&state.db, doc_id, &c).await?;
    }
    Ok(())
}

/// Runs an allowed tool against the head's files, in a throwaway container.
pub async fn exec(state: SharedState, doc: DocRow, cmd: Vec<String>) -> ApiResult<Response> {
    let (commit, manifest) = resolve_with_manifest(&state, &doc, None).await?;
    require_image(&state).await?;
    let busy = state.try_busy(&doc.id).ok_or_else(AppError::busy)?;
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let _busy = busy;
        let r: Result<()> = async {
            let image = {
                let tx = tx.clone();
                layers::image_for(&state, &manifest, move |l| send_log(&tx, Stream::Stdout, l))
                    .await?
            };
            let dir = state.cfg.doc_dir(&doc.id);
            let snap = dir.join("snap");
            let own = docs::owner_ids(&state);
            with_repo(&state, &doc.id, move |repo| {
                gitrepo::export(repo, commit, &snap, own)
            })
            .await?;
            let classes_mount = crate::classes::mount_quiet(&state, &doc, Some(commit)).await?;
            let _permit = state.slots.acquire().await?;
            let spec = RunSpec::tex(
                &image,
                &state.cfg.run_user,
                state.cfg.limits.clone(),
                vec![
                    Mount::ro(state.cfg.host_doc_dir(&doc.id, "snap"), WORKDIR),
                    Mount::rw(state.cfg.host_doc_dir(&doc.id, "build"), BUILDDIR),
                    crate::volumes::mount(&state, &doc.id)?,
                    classes_mount,
                ],
                cmd,
            );
            let log_tx = tx.clone();
            let o = texdojo_runner::run(&state.docker, &spec, move |out| {
                if let Some(ev) = log_event(out) {
                    let _ = log_tx.send(ev);
                }
            })
            .await?;
            let _ = tx.send(Event::Done {
                exit_code: o.exit_code,
                timed_out: o.timed_out,
                elapsed_ms: o.elapsed.as_millis() as u64,
            });
            Ok(())
        }
        .await;
        if let Err(e) = r {
            let _ = tx.send(Event::Error {
                message: format!("{e:#}"),
            });
        }
    });
    Ok(event_stream(rx))
}

#[cfg(test)]
mod tests {
    #[test]
    fn warnings() {
        let log = "LaTeX Warning: Reference `x' undefined\nPackage hyperref Warning: Token not allowed\nOverfull \\hbox (1pt too wide)\nnothing\n";
        assert_eq!(super::count_warnings(log), 3);
    }
}
