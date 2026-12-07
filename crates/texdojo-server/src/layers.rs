//! Per-document package layers: `texdojo.toml` extras installed into an image built
//! on top of the compile image, one per package set, through allowlisted proxies only.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use tracing::{info, warn};

use crate::manifest::Manifest;
use crate::{db, SharedState};

/// Short id of the compile image, so layers built on an older one are told apart.
async fn base_id(state: &SharedState) -> Result<String> {
    let (id, _) = texdojo_runner::image_info(&state.docker, &state.cfg.tex_image)
        .await
        .context("the compile image is missing")?;
    let id = id.trim_start_matches("sha256:");
    Ok(id[..id.len().min(12)].to_string())
}

/// Image tag for a package set on the current compile image.
pub async fn tag_for_hash(state: &SharedState, hash: &str) -> Result<String> {
    Ok(format!("texdojo-doc:{hash}-{}", base_id(state).await?))
}

/// The image builds and sessions of a document with `manifest` run on, building the
/// package layer first if it is missing. Progress lines go to `on_line`.
pub async fn image_for(
    state: &SharedState,
    manifest: &Manifest,
    mut on_line: impl FnMut(&str) + Send,
) -> Result<String> {
    if !manifest.has_packages() {
        return Ok(state.cfg.tex_image.clone());
    }
    let hash = manifest.hash();
    let tag = tag_for_hash(state, &hash).await?;
    let lock = state.layer_lock(&tag);
    let _guard = lock.lock().await;
    if texdojo_runner::image_info(&state.docker, &tag)
        .await
        .is_some()
    {
        let _ = db::touch_image(&state.db, &tag).await;
        return Ok(tag);
    }
    let Some(proxy) = state.cfg.package_proxy.clone() else {
        bail!(
            "this document's texdojo.toml asks for extra packages, but package installs are off \
             on this server (set TEXDOJO_PACKAGE_PROXY and TEXDOJO_PACKAGE_NETWORK)"
        );
    };
    on_line(&format!(
        "texdojo: building the package layer for {}\n",
        manifest.packages().join(", ")
    ));
    let dockerfile =
        manifest.dockerfile(&state.cfg.tex_image, state.cfg.ctan_repository.as_deref());
    let mut b = tar::Builder::new(Vec::new());
    let mut h = tar::Header::new_gnu();
    h.set_size(dockerfile.len() as u64);
    h.set_mode(0o644);
    h.set_cksum();
    b.append_data(&mut h, "Dockerfile", dockerfile.as_bytes())?;
    let context = bytes::Bytes::from(b.into_inner()?);
    let args: HashMap<String, String> = ["http_proxy", "https_proxy", "HTTP_PROXY", "HTTPS_PROXY"]
        .iter()
        .map(|k| (k.to_string(), proxy.clone()))
        .collect();

    let build = texdojo_runner::build_image_on(
        &state.docker,
        &tag,
        context,
        &args,
        state.cfg.package_network.as_deref(),
        true,
        |l| on_line(l),
    );
    match tokio::time::timeout(state.cfg.layer_timeout, build).await {
        Ok(r) => r?,
        Err(_) => {
            let _ = texdojo_runner::remove_image(&state.docker, &tag).await;
            bail!(
                "the package layer took longer than {} s to build",
                state.cfg.layer_timeout.as_secs()
            );
        }
    }
    let size = layer_size(state, &tag).await;
    if let Some(s) = size {
        if s > state.cfg.layer_max_bytes {
            let _ = texdojo_runner::remove_image(&state.docker, &tag).await;
            bail!(
                "the package layer is {} MB, over the {} MB limit (TEXDOJO_LAYER_MAX_MB)",
                s / 1_048_576,
                state.cfg.layer_max_bytes / 1_048_576
            );
        }
    }
    db::upsert_image(&state.db, &tag, &hash, size).await?;
    on_line(&format!("texdojo: package layer {tag} ready\n"));
    Ok(tag)
}

/// Removes package layers no document or session uses. Runs daily.
/// What a layer image adds on top of the compile image, in bytes; `None` if
/// either image is missing.
pub async fn layer_size(state: &SharedState, image: &str) -> Option<i64> {
    let size = texdojo_runner::image_size(&state.docker, image).await?;
    if image == state.cfg.tex_image {
        return Some(0);
    }
    let base = texdojo_runner::image_size(&state.docker, &state.cfg.tex_image).await?;
    Some((size - base).max(0))
}

pub async fn sweep(state: &SharedState) -> Result<usize> {
    let mut keep: HashSet<String> = HashSet::new();
    for d in db::list_documents(&state.db, false).await? {
        if !d.manifest_hash.is_empty() {
            if let Ok(t) = tag_for_hash(state, &d.manifest_hash).await {
                keep.insert(t);
            }
        }
    }
    for s in db::list_sessions(&state.db, None, &[texdojo_api::SessionStatus::Active]).await? {
        if let Some(i) = s.image {
            keep.insert(i);
        }
    }
    let mut removed = 0;
    for img in db::list_images(&state.db).await? {
        if keep.contains(&img.image) {
            continue;
        }
        match texdojo_runner::remove_image(&state.docker, &img.image).await {
            Ok(()) => {
                db::delete_image(&state.db, &img.image).await?;
                removed += 1;
            }
            Err(e) => warn!("could not remove unused layer {}: {e:#}", img.image),
        }
    }
    Ok(removed)
}

pub async fn sweeper(state: SharedState) {
    tokio::time::sleep(Duration::from_secs(600)).await;
    loop {
        match sweep(&state).await {
            Ok(0) => {}
            Ok(n) => info!("removed {n} unused package layer(s)"),
            Err(e) => warn!("package layer sweep failed: {e:#}"),
        }
        tokio::time::sleep(Duration::from_secs(24 * 3600)).await;
    }
}

/// Which extras documents use, most used first: candidates for the base image.
pub async fn usage(state: &SharedState) -> Result<Vec<texdojo_api::PackageUsage>> {
    let mut by: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for d in db::list_documents(&state.db, false).await? {
        for p in d.packages() {
            by.entry(p).or_default().push(d.slug.clone());
        }
    }
    let mut out: Vec<texdojo_api::PackageUsage> = by
        .into_iter()
        .map(|(package, documents)| texdojo_api::PackageUsage { package, documents })
        .collect();
    out.sort_by_key(|u| std::cmp::Reverse(u.documents.len()));
    Ok(out)
}
