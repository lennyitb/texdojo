//! Builds the local compile image: TeX Live + fonts + font cache + class repos.

use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result};
use bytes::Bytes;

use crate::config::Config;

/// The built-in Dockerfile for the compile image.
pub const DOCKERFILE: &str = include_str!("../tex-image/Dockerfile");

const FONT_EXTS: &[&str] = &["otf", "ttf", "ttc", "pfb", "afm", "tfm", "vf", "enc", "map"];

/// Font files in `dir` (top level and subfolders), as paths relative to it.
pub fn font_files(dir: &Path) -> Result<Vec<String>> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in walkdir::WalkDir::new(dir).follow_links(true).min_depth(1) {
        let entry = entry?;
        if !entry.file_type().is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy();
        let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
        if FONT_EXTS.contains(&ext.as_str()) {
            out.push(texdojo_api::wire_path(entry.path().strip_prefix(dir)?));
        }
    }
    out.sort();
    Ok(out)
}

/// A LuaLaTeX document that loads every OpenType/TrueType font once, so the
/// image ships with luaotfload's parsed-font cache already filled.
pub fn warmup_tex(fonts: &[String]) -> String {
    let mut s = String::from(
        "\\documentclass{article}\n\\usepackage{fontspec}\n\\usepackage{unicode-math}\n\
         \\setmathfont{STIX Two Math}\n\\begin{document}\nWarm up \\(x^2 + \\alpha\\).\n",
    );
    for f in fonts {
        let name = f.rsplit('/').next().unwrap_or(f);
        let lower = name.to_ascii_lowercase();
        let usable = [".otf", ".ttf"].iter().any(|e| lower.ends_with(e))
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_. ".contains(c));
        if usable {
            // fontspec only recognizes lowercase extensions on its own.
            let (stem, ext) = name.rsplit_once('.').unwrap_or((name, ""));
            s.push_str(&format!(
                "{{\\fontspec{{{stem}}}[Extension=.{ext}] Warm up 123.}}\\par\n"
            ));
        }
    }
    s.push_str("\\end{document}\n");
    s
}

/// The build context: Dockerfile, warmup.tex and fonts/.
pub fn build_context(cfg: &Config) -> Result<(Bytes, usize)> {
    let dockerfile = match &cfg.dockerfile {
        Some(p) => {
            std::fs::read_to_string(p).with_context(|| format!("reading {}", p.display()))?
        }
        None => DOCKERFILE.to_string(),
    };
    let fonts = font_files(&cfg.fonts_dir)?;
    let mut b = tar::Builder::new(Vec::new());
    let add = |path: &str, data: &[u8], b: &mut tar::Builder<Vec<u8>>| -> Result<()> {
        let mut h = tar::Header::new_gnu();
        h.set_size(data.len() as u64);
        h.set_mode(0o644);
        h.set_mtime(0);
        b.append_data(&mut h, path, data)?;
        Ok(())
    };
    add("Dockerfile", dockerfile.as_bytes(), &mut b)?;
    add("warmup.tex", warmup_tex(&fonts).as_bytes(), &mut b)?;
    let mut h = tar::Header::new_gnu();
    h.set_entry_type(tar::EntryType::Directory);
    h.set_mode(0o755);
    h.set_size(0);
    h.set_mtime(0);
    b.append_data(&mut h, "fonts/", std::io::empty())?;
    for f in &fonts {
        let data = std::fs::read(cfg.fonts_dir.join(f))?;
        add(&format!("fonts/{f}"), &data, &mut b)?;
    }
    Ok((Bytes::from(b.into_inner()?), fonts.len()))
}

pub fn build_args(cfg: &Config) -> HashMap<String, String> {
    let rev = time::OffsetDateTime::now_utc().unix_timestamp().to_string();
    HashMap::from([
        ("BASE_IMAGE".to_string(), cfg.base_image.clone()),
        ("CLASS_REPOS".to_string(), cfg.class_repos.join(" ")),
        ("CLASSES_REV".to_string(), rev),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warmup_loads_fonts() {
        let tex = warmup_tex(&[
            "MinionPro-Regular.otf".into(),
            "sub/MYRIADPRO-BOLD.OTF".into(),
            "weird{.otf".into(),
        ]);
        assert!(tex.contains("\\fontspec{MinionPro-Regular}[Extension=.otf]"));
        assert!(tex.contains("\\fontspec{MYRIADPRO-BOLD}[Extension=.OTF]"));
        assert!(!tex.contains("weird"));
    }
}
