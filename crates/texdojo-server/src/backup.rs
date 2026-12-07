//! Snapshots: nightly restic backups of the whole data folder, run in a throwaway
//! container from the official restic image. Restic is configured only through its own
//! environment variables (`RESTIC_REPOSITORY`, `RESTIC_PASSWORD`, `AWS_*`, ...), so any
//! backend restic supports works; nothing here is provider-specific.

use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use bollard::container::LogOutput;
use texdojo_api::{BackupStatus, MirrorState};
use texdojo_runner::{Limits, Mount, RunSpec, LABEL_BACKUP};
use tracing::{info, warn};

use crate::{db, gitrepo, SharedState};

/// Paths (inside the backup container) never snapshotted: the live database (a fresh
/// copy is made instead), build scratch, and the backup machinery's own folders.
const EXCLUDES: &[&str] = &[
    "/data/texdojo.db",
    "/data/texdojo.db-wal",
    "/data/texdojo.db-shm",
    "/data/documents/*/build",
    "/data/documents/*/snap",
    "/data/.drill",
    "/data/.cache",
];

/// Keeps 7 daily, 4 weekly and 12 monthly snapshots.
const FORGET: &[&str] = &[
    "forget",
    "--prune",
    "--host",
    "texdojo",
    "--keep-daily",
    "7",
    "--keep-weekly",
    "4",
    "--keep-monthly",
    "12",
];

/// Clears the running flag when dropped.
struct Running<'a>(&'a SharedState);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.backup_running.store(false, Ordering::SeqCst);
    }
}

fn claim(state: &SharedState) -> Result<Running<'_>> {
    state
        .backup_running
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .map_err(|_| anyhow::anyhow!("a backup is already running"))?;
    Ok(Running(state))
}

/// The repository string with any `user:password@` removed.
pub fn redact(repo: &str) -> String {
    match (repo.find("://"), repo.find('@')) {
        (Some(s), Some(at)) if at > s => format!("{}{}", &repo[..s + 3], &repo[at + 1..]),
        _ => repo.to_string(),
    }
}

fn repository(state: &SharedState) -> Option<String> {
    state
        .cfg
        .restic_env
        .iter()
        .find_map(|e| e.strip_prefix("RESTIC_REPOSITORY=").map(redact))
}

/// Runs restic with `args` in a fresh container; returns (exit code, output).
async fn restic(
    state: &SharedState,
    args: &[&str],
    extra: Vec<Mount>,
    on_line: &mut (dyn FnMut(&str) + Send),
) -> Result<(i64, String)> {
    let cache = state.cfg.data_dir.join(".cache").join("restic");
    crate::workspace::create_dir(
        &state.cfg.data_dir.join(".cache"),
        crate::docs::owner_ids(state),
    )?;
    crate::workspace::create_dir(&cache, crate::docs::owner_ids(state))?;
    let mut mounts = vec![
        Mount::ro(state.cfg.host_data_dir.clone(), "/data"),
        Mount::rw(state.cfg.host_path(".cache/restic"), "/cache"),
    ];
    mounts.extend(extra);
    let mut env = state.cfg.restic_env.clone();
    env.push("RESTIC_CACHE_DIR=/cache".into());
    let spec = RunSpec {
        mounts,
        workdir: "/".into(),
        cmd: args.iter().map(|s| s.to_string()).collect(),
        image: state.cfg.restic_image.clone(),
        user: state.cfg.run_user.clone(),
        limits: Limits {
            memory_bytes: 2 * 1024 * 1024 * 1024,
            cpus: 2.0,
            pids: 256,
            timeout: Duration::from_secs(6 * 3600),
            tmp_bytes: 256 * 1024 * 1024,
        },
        network: true,
        network_name: None,
        env,
        tex_prelude: false,
        label: LABEL_BACKUP.into(),
        labels: vec![],
    };
    let mut out = String::new();
    let outcome = texdojo_runner::run(&state.docker, &spec, |o| {
        let bytes = match o {
            LogOutput::StdOut { message }
            | LogOutput::StdErr { message }
            | LogOutput::Console { message } => message,
            LogOutput::StdIn { .. } => return,
        };
        let text = String::from_utf8_lossy(&bytes).into_owned();
        on_line(&text);
        out.push_str(&text);
        if out.len() > 64 * 1024 {
            out.drain(..out.len() - 32 * 1024);
        }
    })
    .await?;
    if outcome.timed_out {
        bail!("restic {} timed out", args.first().unwrap_or(&""));
    }
    Ok((outcome.exit_code.unwrap_or(-1), out))
}

fn tail(s: &str) -> String {
    let lines: Vec<&str> = s.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(6)..].join("\n")
}

/// Copies the database with `VACUUM INTO`, so the snapshot never holds a half-written one.
async fn copy_database(state: &SharedState) -> Result<()> {
    let dir = state.cfg.data_dir.join(".backup");
    std::fs::create_dir_all(&dir)?;
    let dest = dir.join("texdojo.sqlite");
    let _ = std::fs::remove_file(&dest);
    sqlx::query("VACUUM INTO ?")
        .bind(dest.to_string_lossy().into_owned())
        .execute(&state.db)
        .await
        .context("copying the database")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o640))?;
    }
    crate::docs::owner_ids(state).apply(&dest);
    Ok(())
}

/// Takes a snapshot now, then applies retention.
pub async fn snapshot(
    state: &SharedState,
    on_line: &mut (dyn FnMut(&str) + Send),
) -> Result<String> {
    if !state.cfg.snapshots_enabled() {
        bail!("snapshots are off: set RESTIC_REPOSITORY and RESTIC_PASSWORD on the server");
    }
    let _running = claim(state)?;
    let run = db::backup_start(&state.db, "snapshot").await?;
    let result: Result<String> = async {
        copy_database(state).await?;
        texdojo_runner::ensure_image(&state.docker, &state.cfg.restic_image, |l| {
            on_line(&format!("{l}\n"))
        })
        .await?;
        let (code, out) = restic(state, &["cat", "config"], vec![], &mut |_| {}).await?;
        if code == 10 || out.contains("does not exist") || out.contains("Is there a repository") {
            on_line("texdojo: initializing the restic repository\n");
            let (code, out) = restic(state, &["init"], vec![], on_line).await?;
            if code != 0 {
                bail!("restic init failed: {}", tail(&out));
            }
        } else if code != 0 {
            bail!("cannot open the restic repository: {}", tail(&out));
        }
        let mut args: Vec<&str> = vec!["backup", "/data", "--host", "texdojo", "--tag", "texdojo"];
        for e in EXCLUDES {
            args.push("--exclude");
            args.push(e);
        }
        let (code, out) = restic(state, &args, vec![], on_line).await?;
        // Exit code 3 means some files could not be read; the snapshot still exists.
        if code != 0 && code != 3 {
            bail!("restic backup failed: {}", tail(&out));
        }
        let summary = tail(&out);
        let (code, fout) = restic(state, FORGET, vec![], on_line).await?;
        if code != 0 {
            warn!("restic forget failed: {}", tail(&fout));
        }
        Ok(if code == 0 {
            summary
        } else {
            format!("{summary}\n(retention failed: {})", tail(&fout))
        })
    }
    .await;
    match &result {
        Ok(msg) => db::backup_finish(&state.db, run, true, msg).await?,
        Err(e) => db::backup_finish(&state.db, run, false, &format!("{e:#}")).await?,
    }
    result
}

/// Restores the latest snapshot into a scratch folder and checks every repository and
/// the database copy in it.
pub async fn drill(state: &SharedState, on_line: &mut (dyn FnMut(&str) + Send)) -> Result<String> {
    if !state.cfg.snapshots_enabled() {
        bail!("snapshots are off: set RESTIC_REPOSITORY and RESTIC_PASSWORD on the server");
    }
    let _running = claim(state)?;
    let run = db::backup_start(&state.db, "drill").await?;
    let scratch = state.cfg.data_dir.join(".drill");
    let result: Result<String> = async {
        let _ = std::fs::remove_dir_all(&scratch);
        crate::workspace::create_dir(&scratch, crate::docs::owner_ids(state))?;
        texdojo_runner::ensure_image(&state.docker, &state.cfg.restic_image, |l| on_line(&format!("{l}\n")))
            .await?;
        let (code, out) = restic(
            state,
            &["restore", "latest", "--host", "texdojo", "--target", "/scratch"],
            vec![Mount::rw(state.cfg.host_path(".drill"), "/scratch")],
            on_line,
        )
        .await?;
        if code != 0 {
            bail!("restic restore failed: {}", tail(&out));
        }
        let root = scratch.join("data");
        let root2 = root.clone();
        let (repos, objects) = tokio::task::spawn_blocking(move || -> Result<(usize, usize)> {
            let mut repos = 0;
            let mut objects = 0;
            let docs = root2.join("documents");
            if docs.is_dir() {
                for entry in std::fs::read_dir(&docs)? {
                    let repo = entry?.path().join("repo.git");
                    if repo.is_dir() {
                        objects += gitrepo::verify(&repo).with_context(|| format!("checking {}", repo.display()))?;
                        repos += 1;
                    }
                }
            }
            Ok((repos, objects))
        })
        .await??;
        let dbfile = root.join(".backup").join("texdojo.sqlite");
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(&dbfile)
                    .read_only(true),
            )
            .await
            .context("opening the restored database")?;
        let check: String = sqlx::query_scalar("PRAGMA integrity_check").fetch_one(&pool).await?;
        let docs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM documents").fetch_one(&pool).await?;
        pool.close().await;
        if check != "ok" {
            bail!("the restored database failed its integrity check: {check}");
        }
        Ok(format!(
            "restored the latest snapshot: {repos} repositories ({objects} objects) verified, database ok with {docs} documents"
        ))
    }
    .await;
    let _ = std::fs::remove_dir_all(&scratch);
    match &result {
        Ok(msg) => db::backup_finish(&state.db, run, true, msg).await?,
        Err(e) => db::backup_finish(&state.db, run, false, &format!("{e:#}")).await?,
    }
    result
}

fn next_run(state: &SharedState) -> time::OffsetDateTime {
    let now = time::OffsetDateTime::now_utc();
    let at = state.cfg.backup_at_min;
    let today = now.replace_time(
        time::Time::from_hms((at / 60) as u8, (at % 60) as u8, 0).unwrap_or(time::Time::MIDNIGHT),
    );
    if today > now {
        today
    } else {
        today + time::Duration::days(1)
    }
}

/// Runs the nightly snapshot, and the restore drill once a month.
pub async fn scheduler(state: SharedState) {
    if !state.cfg.snapshots_enabled() {
        info!("snapshots are off (no RESTIC_REPOSITORY)");
        return;
    }
    info!(
        repository = %repository(&state).unwrap_or_default(),
        "snapshots on; next at {}",
        db::rfc3339(next_run(&state).unix_timestamp())
    );
    loop {
        let wait = (next_run(&state) - time::OffsetDateTime::now_utc())
            .whole_seconds()
            .max(1);
        tokio::time::sleep(Duration::from_secs(wait as u64)).await;
        match snapshot(&state, &mut |_| {}).await {
            Ok(_) => info!("snapshot done"),
            Err(e) => warn!("snapshot failed: {e:#}"),
        }
        let due = match db::last_backup(&state.db, "drill", true).await {
            Ok(Some(r)) => db::parse_time(&r.started_at)
                .is_none_or(|t| time::OffsetDateTime::now_utc() - t > time::Duration::days(30)),
            _ => true,
        };
        if due {
            match drill(&state, &mut |_| {}).await {
                Ok(m) => info!("restore drill: {m}"),
                Err(e) => warn!("restore drill failed: {e:#}"),
            }
        }
    }
}

pub async fn status(state: &SharedState) -> Result<BackupStatus> {
    let mut s = BackupStatus {
        snapshots_enabled: state.cfg.snapshots_enabled(),
        repository: repository(state),
        mirror_enabled: state.cfg.mirror_url.is_some(),
        ..Default::default()
    };
    let last_ok = db::last_backup(&state.db, "snapshot", true).await?;
    s.last_snapshot_at = last_ok.as_ref().and_then(|r| r.finished_at.clone());
    s.last_run = db::last_backup(&state.db, "snapshot", false)
        .await?
        .map(|r| r.to_api());
    s.last_drill = db::last_backup(&state.db, "drill", false)
        .await?
        .map(|r| r.to_api());
    if s.snapshots_enabled {
        s.next_run_at = Some(db::rfc3339(next_run(state).unix_timestamp()));
        let stale = match s.last_snapshot_at.as_deref().and_then(db::parse_time) {
            Some(t) => time::OffsetDateTime::now_utc() - t > time::Duration::hours(36),
            None => true,
        };
        if stale {
            s.warnings
                .push("no successful snapshot in the last 36 hours".into());
        }
        if let Some(r) = &s.last_run {
            if !r.ok && r.finished_at.is_some() {
                s.warnings
                    .push(format!("the last snapshot failed: {}", r.message));
            }
        }
        if let Some(d) = &s.last_drill {
            if !d.ok && d.finished_at.is_some() {
                s.warnings
                    .push(format!("the last restore drill failed: {}", d.message));
            }
        }
    } else {
        s.warnings
            .push("snapshots are off: set RESTIC_REPOSITORY and RESTIC_PASSWORD".into());
    }
    if s.mirror_enabled {
        let docs = db::all_documents(&state.db).await?;
        let rows = db::list_mirror(&state.db).await?;
        for d in docs {
            let row = rows.iter().find(|r| r.document_id == d.id);
            let m = MirrorState {
                document: d.slug.clone(),
                remote: row.map(|r| r.remote.clone()).unwrap_or_default(),
                pushed: row.and_then(|r| r.pushed_sha.clone()),
                head: d.head.clone(),
                last_error: row.and_then(|r| r.last_error.clone()),
                last_attempt_at: row.and_then(|r| r.last_attempt_at.clone()),
            };
            if m.pushed != m.head {
                let behind = match (&m.pushed, &m.head) {
                    (Some(p), Some(h)) => {
                        let (p, h, id) = (p.clone(), h.clone(), d.id.clone());
                        crate::docs::with_repo(state, &id, move |repo| {
                            let (a, _) = repo.graph_ahead_behind(
                                git2::Oid::from_str(&h)?,
                                git2::Oid::from_str(&p)?,
                            )?;
                            Ok(a)
                        })
                        .await
                        .unwrap_or(usize::MAX)
                    }
                    _ => usize::MAX,
                };
                if behind > 1 {
                    s.warnings.push(format!(
                        "the mirror of {} is behind{}",
                        d.slug,
                        match &m.last_error {
                            Some(e) => format!(": {e}"),
                            None => String::new(),
                        }
                    ));
                }
            }
            s.mirror.push(m);
        }
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    #[test]
    fn redacts_credentials() {
        assert_eq!(
            super::redact("s3:https://key:secret@s3.example.com/bucket"),
            "s3:https://s3.example.com/bucket"
        );
        assert_eq!(
            super::redact("s3:s3.amazonaws.com/bucket"),
            "s3:s3.amazonaws.com/bucket"
        );
        assert_eq!(
            super::redact("sftp:user@host:/srv/restic"),
            "sftp:user@host:/srv/restic"
        );
    }
}
