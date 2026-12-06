//! The local side: project root, saved state, file scanning and output rewriting.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use texdojo_api::{git_blob_id_file, is_build_artifact, safe_rel_path, wire_path};

/// Folder (under the project root) where the CLI keeps its state.
pub const STATE_DIR: &str = ".texdojo";
/// Where the workspace is mounted in compile containers.
pub const CONTAINER_ROOT: &str = "/work/";
/// Files over this size are not uploaded.
const MAX_FILE: u64 = 100 * 1024 * 1024;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct State {
    /// Server the document lives on.
    pub server: String,
    /// Document id (`env_id` in folders linked before documents existed).
    #[serde(alias = "env_id")]
    pub doc_id: String,
    #[serde(default)]
    pub slug: String,
    /// The commit this folder's files started from; syncs are refused if the server moved on.
    #[serde(default)]
    pub base: Option<String>,
}

pub fn load_state(root: &Path) -> Option<State> {
    let text = std::fs::read_to_string(root.join(STATE_DIR).join("env.json")).ok()?;
    serde_json::from_str(&text).ok()
}

pub fn save_state(root: &Path, state: &State) -> Result<()> {
    let dir = root.join(STATE_DIR);
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join(".gitignore"), "*\n")?;
    write_atomic(
        &dir.join("env.json"),
        serde_json::to_string_pretty(state)?.as_bytes(),
    )
}

/// Source files under `root` with their git blob ids: skips dotfiles, anything
/// .gitignore'd or .texdojoignore'd, build output, pull conflict copies and
/// very large files.
pub fn scan(root: &Path, main_stem: &str) -> Result<BTreeMap<String, String>> {
    let mut files = BTreeMap::new();
    let walker = ignore::WalkBuilder::new(root)
        .hidden(true)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(true)
        .require_git(false)
        .add_custom_ignore_filename(".texdojoignore")
        .follow_links(false)
        .build();
    for entry in walker {
        let entry = entry?;
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let rel = wire_path(entry.path().strip_prefix(root)?);
        if is_build_artifact(&rel, main_stem) {
            continue;
        }
        if rel.ends_with(".theirs") {
            eprintln!("texdojo: not uploading {rel} (a `texdojo pull` conflict copy; delete it once resolved)");
            continue;
        }
        let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
        if size > MAX_FILE {
            eprintln!(
                "texdojo: skipping {rel} ({} MB is over the 100 MB limit)",
                size / 1_048_576
            );
            continue;
        }
        files.insert(rel, git_blob_id_file(entry.path())?);
    }
    Ok(files)
}

/// A gzipped tarball of `paths` (relative to `root`).
pub fn tarball(root: &Path, paths: &[String], header: &texdojo_api::SyncHeader) -> Result<Vec<u8>> {
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let mut b = tar::Builder::new(gz);
    b.follow_symlinks(false);
    let json = serde_json::to_vec(header)?;
    let mut h = tar::Header::new_gnu();
    h.set_size(json.len() as u64);
    h.set_mode(0o644);
    h.set_entry_type(tar::EntryType::Regular);
    b.append_data(&mut h, texdojo_api::SYNC_HEADER, &json[..])?;
    for p in paths {
        let mut f = std::fs::File::open(root.join(p)).with_context(|| format!("reading {p}"))?;
        b.append_file(p, &mut f)
            .with_context(|| format!("packing {p}"))?;
    }
    Ok(b.into_inner()?.finish()?)
}

/// Writes the files of a gzipped tarball under `root` (all of them, or only `only`).
/// Returns the paths written.
pub fn extract(
    root: &Path,
    tgz: &[u8],
    only: Option<&std::collections::HashSet<String>>,
) -> Result<Vec<String>> {
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(tgz));
    let mut written = Vec::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry.path()?.to_string_lossy().into_owned();
        let Some(rel) = safe_rel_path(&path) else {
            continue;
        };
        let rel_s = wire_path(&rel);
        if only.is_some_and(|o| !o.contains(&rel_s)) {
            continue;
        }
        let mut data = Vec::new();
        entry.read_to_end(&mut data)?;
        write_file(root, &rel_s, &data)?;
        written.push(rel_s);
    }
    Ok(written)
}

/// Writes `rel` under `root`, creating folders.
pub fn write_file(root: &Path, rel: &str, data: &[u8]) -> Result<()> {
    let Some(rel) = safe_rel_path(rel) else {
        anyhow::bail!("invalid path {rel:?}");
    };
    let dest = root.join(rel);
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    write_atomic(&dest, data)
}

/// Writes via a temp file and rename, so a PDF viewer never sees half a file.
pub fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    let tmp = path.with_extension(format!(
        "{}.texdojo-tmp",
        path.extension().and_then(|e| e.to_str()).unwrap_or("")
    ));
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(data)?;
    }
    std::fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

fn local_prefix(root: &Path) -> String {
    let mut s = root.to_string_lossy().into_owned();
    if !s.ends_with('/') {
        s.push('/');
    }
    s
}

/// Rewrites container paths in a gzipped SyncTeX file to local ones, so the
/// editor can jump between source and PDF.
pub fn rewrite_synctex(gz: &[u8], root: &Path) -> Result<Vec<u8>> {
    let mut text = Vec::new();
    flate2::read::GzDecoder::new(gz)
        .read_to_end(&mut text)
        .context("reading SyncTeX data")?;
    let prefix = local_prefix(root);
    let mut out = Vec::with_capacity(text.len() + 1024);
    for line in text.split_inclusive(|&b| b == b'\n') {
        // Input lines look like `Input:3:/work/./chapters/one.tex`.
        if line.starts_with(b"Input:") {
            if let Some(pos) = find(line, CONTAINER_ROOT.as_bytes()) {
                out.extend_from_slice(&line[..pos]);
                out.extend_from_slice(prefix.as_bytes());
                let rest = &line[pos + CONTAINER_ROOT.len()..];
                out.extend_from_slice(rest.strip_prefix(b"./").unwrap_or(rest));
                continue;
            }
        }
        out.extend_from_slice(line);
    }
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(&out)?;
    Ok(gz.finish()?)
}

/// Rewrites container paths in a TeX log to local ones.
pub fn rewrite_log(log: &[u8], root: &Path) -> Vec<u8> {
    let prefix = local_prefix(root);
    let text = String::from_utf8_lossy(log);
    text.replace(CONTAINER_ROOT, &prefix).into_bytes()
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// Splits a document path into the project root and the main file relative to it.
pub fn split_main(file: &Path, root: Option<&Path>) -> Result<(PathBuf, String)> {
    let file = file
        .canonicalize()
        .with_context(|| format!("{} not found", file.display()))?;
    let root = match root {
        Some(r) => r
            .canonicalize()
            .with_context(|| format!("{} not found", r.display()))?,
        None => file.parent().context("file has no folder")?.to_path_buf(),
    };
    let rel = file
        .strip_prefix(&root)
        .with_context(|| format!("{} is not inside {}", file.display(), root.display()))?;
    Ok((root, wire_path(rel)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synctex_paths_are_rewritten() {
        let src = b"SyncTeX Version:1\nInput:1:/work/./main.tex\nInput:2:/work/chap/one.tex\nInput:3:/usr/local/texlive/x.cls\n";
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(src).unwrap();
        let out = rewrite_synctex(&gz.finish().unwrap(), Path::new("/home/me/doc")).unwrap();
        let mut text = String::new();
        flate2::read::GzDecoder::new(&out[..])
            .read_to_string(&mut text)
            .unwrap();
        assert!(text.contains("Input:1:/home/me/doc/main.tex\n"));
        assert!(text.contains("Input:2:/home/me/doc/chap/one.tex\n"));
        assert!(text.contains("Input:3:/usr/local/texlive/x.cls\n"));
    }

    #[test]
    fn scan_skips_outputs_and_dotfiles() {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        for f in [
            "main.tex",
            "main.pdf",
            "main.aux",
            "fig.pdf",
            ".latexmkrc",
            "refs.bib",
        ] {
            std::fs::write(r.join(f), f).unwrap();
        }
        std::fs::create_dir(r.join(".texdojo")).unwrap();
        std::fs::write(r.join(".texdojo/env.json"), "{}").unwrap();
        std::fs::write(r.join(".gitignore"), "secret.txt\n").unwrap();
        std::fs::write(r.join("secret.txt"), "x").unwrap();
        let files = scan(r, "main").unwrap();
        let names: Vec<_> = files.keys().map(String::as_str).collect();
        assert_eq!(names, ["fig.pdf", "main.tex", "refs.bib"]);
    }
}
