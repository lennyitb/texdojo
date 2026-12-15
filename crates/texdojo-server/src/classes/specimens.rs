//! Specimens: sample texts a class is set against.
//!
//! The server ships a shelf of them (original text, CC0). A specimen build sets one
//! specimen in a class document at a commit, as one variant: the class as it is
//! (`base`), with an option set from `[class] options`, or with a patch from
//! `.variants/<name>.tex` loaded right after the class. Any document can be a specimen
//! too: its own files and main file, with its `\documentclass` swapped for the class.
//!
//! A class document can carry its own specimens in `.specimens/<name>.tex` (with any
//! files they use beside them), for documents the built-in shelf doesn't cover; one
//! named like a built-in replaces it for that class. Every specimen goes through
//! [`super::degrade`]: a part that fails is skipped and the rest still builds.
//!
//! Each build runs in its own container with the specimen's files at `/work`, the class
//! (and what it requires) at `/classes/<name>`, and its output in
//! `<class doc>/specimens/out/<variant>/<specimen>`. The PDF and a JSON summary of
//! errors, warnings and bad boxes are kept under `specimens/pdf/<variant>/`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use anyhow::{bail, Context, Result};
use git2::Oid;
use texdojo_api::{
    ClassVariant, SpecimenBuildRequest, SpecimenInfo, SpecimenProblem, SpecimenResult,
};
use texdojo_runner::{Mount, RunSpec, BUILDDIR, WORKDIR};
use tracing::warn;

use super::degrade;
use super::{Plan, Resolved, BASE_VARIANT, SPECIMENS_DIR};
use crate::db::{self, DocRow};
use crate::docs::{self, with_repo};
use crate::gitrepo;
use crate::manifest::{self, Manifest};
use crate::SharedState;

struct Shelf {
    name: &'static str,
    title: &'static str,
    description: &'static str,
    text: &'static str,
}

const SHELF: &[Shelf] = &[
    Shelf {
        name: "two-column-paper",
        title: "Two-column paper",
        description: "Title block over both columns, abstract, keywords, sections, figure* and table*, footnotes, last-page column balance",
        text: include_str!("../../specimens/two-column-paper.tex"),
    },
    Shelf {
        name: "lab-report",
        title: "Lab report",
        description: "Objective, procedure, data tables, plots, error analysis, appendix",
        text: include_str!("../../specimens/lab-report.tex"),
    },
    Shelf {
        name: "math",
        title: "Math-heavy",
        description: "Theorems and proofs, align, cases, matrices, long equations that won't fit a column, numbering",
        text: include_str!("../../specimens/math.tex"),
    },
    Shelf {
        name: "floats",
        title: "Floats and tables",
        description: "Many floats in a row, wide and narrow tables, side-by-side figures, captions, placement",
        text: include_str!("../../specimens/floats.tex"),
    },
    Shelf {
        name: "bibliography",
        title: "Bibliography",
        description: "BibTeX with 24 entries of every common type, many citation forms",
        text: include_str!("../../specimens/bibliography.tex"),
    },
    Shelf {
        name: "front-matter",
        title: "Front matter",
        description: "Long title, many authors and affiliations, thanks, date, abstract, keywords",
        text: include_str!("../../specimens/front-matter.tex"),
    },
    Shelf {
        name: "lists-code",
        title: "Lists, code, verbatim",
        description: "Nested lists, description lists, code listings, inline code, long URLs",
        text: include_str!("../../specimens/lists-code.tex"),
    },
    Shelf {
        name: "stress",
        title: "Stress",
        description: "Long words and URLs, unbreakable material, footnotes near breaks, widows and orphans",
        text: include_str!("../../specimens/stress.tex"),
    },
];

/// Files every built-in specimen can use.
const SHARED: &[(&str, &str)] = &[
    (
        "interface.tex",
        include_str!("../../specimens/interface.tex"),
    ),
    ("prose.tex", include_str!("../../specimens/prose.tex")),
    (
        "specimens.bib",
        include_str!("../../specimens/specimens.bib"),
    ),
];

/// The file a patch variant is copied to next to the driver.
const VARIANT_FILE: &str = "texdojo-variant.tex";
/// The driver file: class, interface, variant, specimen.
const DRIVER: &str = "specimen.tex";

/// Built-in specimen names, in shelf order.
pub fn default_list() -> Vec<String> {
    SHELF.iter().map(|s| s.name.to_string()).collect()
}

/// A class's own specimens at a commit: name and description, from
/// `.specimens/<name>.tex` (the description is its first `% Specimen:` comment).
pub fn own(repo: &git2::Repository, commit: Oid) -> Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    for path in gitrepo::list_files(repo, Some(commit))?.keys() {
        let Some(n) = path
            .strip_prefix(&format!("{SPECIMENS_DIR}/"))
            .and_then(|p| p.strip_suffix(".tex"))
        else {
            continue;
        };
        if n.contains('/') || !valid_part(n) || SHARED.iter().any(|(f, _)| *f == format!("{n}.tex"))
        {
            continue;
        }
        let text = gitrepo::read_file(repo, commit, path)?.unwrap_or_default();
        let text = String::from_utf8_lossy(&text);
        let desc = text
            .lines()
            .take_while(|l| l.trim_start().starts_with('%'))
            .map(|l| l.trim_start().trim_start_matches('%').trim())
            .collect::<Vec<_>>()
            .join(" ");
        let desc = desc
            .strip_prefix("Specimen:")
            .unwrap_or(&desc)
            .trim()
            .to_string();
        out.push((n.to_string(), desc));
    }
    Ok(out)
}

/// What a class builds by default: its `[class] specimens` list (every built-in one
/// when empty), then its own specimens that the list leaves out.
pub fn listed(repo: &git2::Repository, commit: Oid, list: Vec<String>) -> Result<Vec<String>> {
    let mut out = if list.is_empty() {
        default_list()
    } else {
        list
    };
    for (n, _) in own(repo, commit)? {
        if !out.contains(&n) {
            out.push(n);
        }
    }
    Ok(out)
}

/// The shelf (with a class's own specimens, when given), plus the documents a class
/// lists as specimens.
pub async fn shelf(
    state: &SharedState,
    class: Option<&DocRow>,
    extra: &[String],
) -> Result<Vec<SpecimenInfo>> {
    let mut out: Vec<SpecimenInfo> = SHELF
        .iter()
        .map(|s| SpecimenInfo {
            name: s.name.into(),
            title: s.title.into(),
            description: s.description.into(),
            source: "builtin".into(),
        })
        .collect();
    if let Some(c) = class.filter(|c| c.head.is_some()) {
        let id = c.id.clone();
        let mine = with_repo(state, &id, move |repo| match gitrepo::head(repo)? {
            Some(h) => own(repo, h),
            None => Ok(vec![]),
        })
        .await?;
        for (n, desc) in mine {
            out.retain(|s| s.name != n);
            out.push(SpecimenInfo {
                title: n.clone(),
                description: if desc.is_empty() {
                    "Written for this class".into()
                } else {
                    desc
                },
                name: n,
                source: "class".into(),
            });
        }
    }
    let known: Vec<String> = out.iter().map(|s| s.name.clone()).collect();
    for n in extra.iter().filter(|n| !known.contains(n)) {
        if let Some(d) = db::get_document(&state.db, n).await? {
            out.push(SpecimenInfo {
                name: d.slug.clone(),
                title: d.title.clone(),
                description: format!("The document {} set in this class", d.title),
                source: "document".into(),
            });
        }
    }
    Ok(out)
}

/// One build at a time per class document.
fn class_lock(id: &str) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> = OnceLock::new();
    LOCKS
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .entry(id.to_string())
        .or_default()
        .clone()
}

fn valid_part(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 200
        && !s.starts_with('.')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.,= ".contains(c))
}

/// A folder name for a variant: option sets can hold commas and spaces.
fn dir_name(variant: &str) -> String {
    variant
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn pdf_dir(state: &SharedState, class_id: &str, variant: &str) -> PathBuf {
    state
        .cfg
        .doc_dir(class_id)
        .join("specimens")
        .join("pdf")
        .join(dir_name(variant))
}

/// Where a built specimen's PDF is kept.
pub fn pdf_path(
    state: &SharedState,
    class_id: &str,
    variant: &str,
    specimen: &str,
) -> Option<PathBuf> {
    (valid_part(variant) && valid_part(specimen))
        .then(|| pdf_dir(state, class_id, variant).join(format!("{specimen}.pdf")))
}

/// Every specimen result kept for a class document.
pub fn results(state: &SharedState, class_id: &str) -> Vec<SpecimenResult> {
    let root = state.cfg.doc_dir(class_id).join("specimens").join("pdf");
    let mut out = Vec::new();
    for v in std::fs::read_dir(&root).into_iter().flatten().flatten() {
        for f in std::fs::read_dir(v.path()).into_iter().flatten().flatten() {
            let p = f.path();
            if p.extension().and_then(|e| e.to_str()) == Some("json") {
                if let Some(r) = std::fs::read(&p)
                    .ok()
                    .and_then(|d| serde_json::from_slice::<SpecimenResult>(&d).ok())
                {
                    out.push(r);
                }
            }
        }
    }
    out.sort_by(|a, b| (&a.variant, &a.specimen).cmp(&(&b.variant, &b.specimen)));
    out
}

/// The driver: the class with the variant's options, the interface fallbacks, the
/// variant's patch, then the specimen.
pub fn driver(class: &str, options: &str, patch: bool, specimen_file: &str) -> String {
    let mut d = format!("\\documentclass[{options}]{{{class}}}\n\\input{{interface.tex}}\n");
    if patch {
        d.push_str(&format!("\\input{{{VARIANT_FILE}}}\n"));
    }
    d.push_str("\\input{prose.tex}\n");
    d.push_str(&format!("\\input{{{specimen_file}}}\n"));
    d
}

/// A document's main file with its class swapped: options kept, a variant's options
/// added, the variant's patch loaded right after.
pub fn document_driver(main: &str, class: &str, options: &str, patch: bool) -> String {
    let mut out = String::new();
    let mut done = false;
    for line in main.split_inclusive('\n') {
        if !done && line.trim_start().starts_with("\\documentclass") {
            let old = line
                .trim_start()
                .strip_prefix("\\documentclass")
                .unwrap_or("");
            let own = old
                .trim_start()
                .strip_prefix('[')
                .and_then(|r| r.split_once(']'))
                .map(|(o, _)| o.trim().to_string())
                .unwrap_or_default();
            let opts = [own.as_str(), options]
                .iter()
                .filter(|o| !o.is_empty())
                .cloned()
                .collect::<Vec<_>>()
                .join(",");
            out.push_str(&format!("\\documentclass[{opts}]{{{class}}}\n"));
            if patch {
                out.push_str(&format!("\\input{{{VARIANT_FILE}}}\n"));
            }
            done = true;
            continue;
        }
        out.push_str(line);
    }
    if !done {
        let mut d = format!("\\documentclass[{options}]{{{class}}}\n");
        if patch {
            d.push_str(&format!("\\input{{{VARIANT_FILE}}}\n"));
        }
        return d + &out;
    }
    out
}

/// Errors, warnings and bad boxes in a log, with the page each happened on when the
/// log tells. `class` names the class file so its lines map back to the class document.
pub fn problems(
    log: &str,
) -> (
    Vec<SpecimenProblem>,
    Vec<SpecimenProblem>,
    Vec<SpecimenProblem>,
) {
    let (mut errors, mut warnings, mut boxes) = (Vec::new(), Vec::new(), Vec::new());
    let mut page: u32 = 1;
    let lines: Vec<&str> = log.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let l = lines[i];
        // Shipped pages show as `[3]` or `[3{...}]`; the next material is on the page after.
        let mut rest = l;
        while let Some(at) = rest.find('[') {
            let after = &rest[at + 1..];
            let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
            if !digits.is_empty()
                && after[digits.len()..].starts_with([']', '{', ' '])
                && (at == 0 || rest[..at].ends_with([' ', ']', ')']))
            {
                if let Ok(n) = digits.parse::<u32>() {
                    page = n + 1;
                }
            }
            rest = after;
        }
        if let Some((at, msg)) = file_line_error(l) {
            let mut m = msg.to_string();
            if let Some(next) = lines.get(i + 1) {
                if next.starts_with("l.") {
                    m.push_str(&format!(" ({})", next.trim()));
                }
            }
            if !m.contains("==> Fatal error occurred") {
                errors.push(SpecimenProblem {
                    page: Some(page),
                    at: Some(at),
                    message: m,
                });
            }
        } else if l.starts_with("Overfull \\hbox") || l.starts_with("Overfull \\vbox") {
            boxes.push(SpecimenProblem {
                page: Some(page),
                at: lines_at(l),
                message: l.trim().to_string(),
            });
        } else if l.starts_with("LaTeX Warning:")
            || (l.starts_with("Package ") && l.contains(" Warning:"))
            || (l.starts_with("Class ") && l.contains(" Warning:"))
        {
            let mut m = l.trim().to_string();
            let mut j = i + 1;
            while let Some(n) = lines.get(j) {
                if !n.starts_with('(') || n.trim().is_empty() || j > i + 4 {
                    break;
                }
                m.push(' ');
                m.push_str(
                    n.trim_start_matches('(')
                        .trim()
                        .trim_start_matches(|c: char| c.is_alphanumeric() || c == '-')
                        .trim(),
                );
                j += 1;
            }
            if !m.contains("Label(s) may have changed")
                && !m.contains("There were undefined references")
            {
                warnings.push(SpecimenProblem {
                    page: Some(page),
                    at: None,
                    message: m,
                });
            }
        }
        i += 1;
    }
    errors.dedup_by(|a, b| a.message == b.message && a.at == b.at);
    (errors, warnings, boxes)
}

/// `./twocol.cls:120: Undefined control sequence.` → (`twocol.cls:120`, message).
fn file_line_error(l: &str) -> Option<(String, &str)> {
    let (head, msg) = l.split_once(": ")?;
    let (file, line) = head.rsplit_once(':')?;
    if line.is_empty()
        || !line.chars().all(|c| c.is_ascii_digit())
        || file.contains(' ')
        || file.is_empty()
    {
        return None;
    }
    let file = file
        .trim_start_matches("./")
        .trim_start_matches(&format!("{WORKDIR}/"));
    // `/classes/twocol/twocol.cls` is `twocol.cls` in the class document.
    let file = match file.strip_prefix(&format!("{}/", texdojo_api::CLASSES_DIR)) {
        Some(rest) => rest.split_once('/').map(|(_, f)| f).unwrap_or(rest),
        None => file,
    };
    Some((format!("{file}:{line}"), msg))
}

/// `in paragraph at lines 10--12` → `lines 10--12`.
fn lines_at(l: &str) -> Option<String> {
    l.find("at lines ").map(|i| l[i + 3..].trim().to_string())
}

/// What to build for a request: variants and specimens, checked against the class.
fn pick(
    req: &SpecimenBuildRequest,
    variants: &[ClassVariant],
    listed: &[String],
) -> Result<(Vec<ClassVariant>, Vec<String>)> {
    let vs: Vec<ClassVariant> = if req.variants.is_empty() {
        variants
            .iter()
            .filter(|v| v.name == BASE_VARIANT)
            .cloned()
            .collect()
    } else if req.variants.iter().any(|v| v == "all") {
        variants.to_vec()
    } else {
        let mut out = Vec::new();
        for n in &req.variants {
            match variants.iter().find(|v| &v.name == n) {
                Some(v) => out.push(v.clone()),
                None => bail!(
                    "no variant {n:?}; the class has {}",
                    variants
                        .iter()
                        .map(|v| v.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            }
        }
        out
    };
    let ss: Vec<String> = if req.specimens.is_empty() || req.specimens.iter().any(|s| s == "all") {
        listed.to_vec()
    } else {
        req.specimens.clone()
    };
    for s in &ss {
        if !valid_part(s) {
            bail!("invalid specimen name {s:?}");
        }
    }
    if vs.len() * ss.len() > 64 {
        bail!("at most 64 specimen builds at once");
    }
    Ok((vs, ss))
}

/// Builds specimens of a class document. Results come back in the order built.
pub async fn build(
    state: &SharedState,
    class: &DocRow,
    req: &SpecimenBuildRequest,
) -> Result<Vec<SpecimenResult>> {
    if !class.is_class() {
        bail!("{} is not a class document", class.slug);
    }
    let lock = class_lock(&class.id);
    let _g = lock.lock().await;
    let want = req.commit.clone();
    let id = class.id.clone();
    let (commit, variants, manifest, listed) = with_repo(state, &id, move |repo| {
        let c = match want {
            Some(w) => gitrepo::resolve(repo, &w)?,
            None => gitrepo::head(repo)?.context("the class has no commits yet")?,
        };
        let manifest = Manifest::from_file(gitrepo::read_file(repo, c, manifest::FILE)?.as_deref())
            .unwrap_or_default();
        let list = manifest
            .class
            .as_ref()
            .map(|c| c.specimens.clone())
            .unwrap_or_default();
        Ok((
            c,
            super::variants(repo, c)?,
            manifest,
            listed(repo, c, list)?,
        ))
    })
    .await?;
    let (variants, specimens) = pick(req, &variants, &listed)?;

    // The class itself, and what it requires, mounted the way documents see them.
    let mut plan = super::plan_for(state, class, commit)
        .await
        .unwrap_or_default();
    plan.classes.insert(
        0,
        Resolved {
            name: class.slug.clone(),
            class_id: class.id.clone(),
            commit,
        },
    );
    let base = state.cfg.doc_dir(&class.id).join("specimens");
    let own = docs::owner_ids(state);
    crate::workspace::create_dir(&base, own)?;
    super::fill(
        state,
        &base.join("classes"),
        &base.join("classes.state"),
        &plan,
    )
    .await?;
    let image = crate::layers::image_for(state, &manifest, |_| {}).await?;

    let mut out = Vec::new();
    for v in &variants {
        for s in &specimens {
            let r = match build_one(state, class, commit, &plan, &image, v, s).await {
                Ok(r) => r,
                Err(e) => {
                    warn!(class = %class.slug, specimen = %s, variant = %v.name, "specimen build: {e:#}");
                    SpecimenResult {
                        specimen: s.clone(),
                        variant: v.name.clone(),
                        commit: commit.to_string(),
                        ok: false,
                        errors: vec![SpecimenProblem {
                            page: None,
                            at: None,
                            message: format!("{e:#}"),
                        }],
                        built_at: db::now(),
                        ..Default::default()
                    }
                }
            };
            let dir = pdf_dir(state, &class.id, &v.name);
            std::fs::create_dir_all(&dir)?;
            std::fs::write(
                dir.join(format!("{s}.json")),
                serde_json::to_vec_pretty(&r)?,
            )?;
            out.push(r);
        }
    }
    let _ = plan;
    Ok(out)
}

/// How many times a build is repeated with failing parts skipped.
const SKIP_ROUNDS: usize = 3;

/// Where a specimen's text comes from.
enum Source {
    /// The class's own `.specimens/<name>.tex`, with the other files there.
    Own(Vec<u8>),
    Builtin(&'static Shelf),
    /// A document, its class swapped.
    Document,
}

#[allow(clippy::too_many_arguments)]
async fn build_one(
    state: &SharedState,
    class: &DocRow,
    commit: Oid,
    _plan: &Plan,
    image: &str,
    variant: &ClassVariant,
    specimen: &str,
) -> Result<SpecimenResult> {
    let started = Instant::now();
    let own = docs::owner_ids(state);
    let base = state.cfg.doc_dir(&class.id).join("specimens");
    let input = base.join("in");
    let out_rel = format!("specimens/out/{}/{}", dir_name(&variant.name), specimen);
    let out = state.cfg.doc_dir(&class.id).join(&out_rel);
    let _ = std::fs::remove_dir_all(&input);
    crate::workspace::create_dir(&input, own)?;
    for p in [
        base.join("out"),
        base.join("out").join(dir_name(&variant.name)),
        out.clone(),
    ] {
        if !p.exists() {
            crate::workspace::create_dir(&p, own)?;
        }
    }

    // The variant's patch and the class's own specimen, from the class document at
    // the commit built.
    let (cid, vpath, own_path) = (
        class.id.clone(),
        variant.path.clone(),
        format!("{SPECIMENS_DIR}/{specimen}.tex"),
    );
    let (patch, own_text) = with_repo(state, &cid, move |repo| {
        let patch = match &vpath {
            Some(p) => {
                Some(gitrepo::read_file(repo, commit, p)?.context("the variant's file is gone")?)
            }
            None => None,
        };
        Ok((patch, gitrepo::read_file(repo, commit, &own_path)?))
    })
    .await?;
    let source = match (own_text, SHELF.iter().find(|s| s.name == specimen)) {
        (Some(t), _) => Source::Own(t),
        (None, Some(sh)) => Source::Builtin(sh),
        (None, None) => Source::Document,
    };
    let write = |name: &str, data: &[u8]| -> Result<()> {
        let p = input.join(name);
        std::fs::write(&p, data)?;
        own.apply(&p);
        Ok(())
    };

    // `file` is the one that is skipped part by part; `text` is what it holds.
    let (file, text) = match &source {
        Source::Builtin(_) | Source::Own(_) => {
            for (n, t) in SHARED {
                write(n, t.as_bytes())?;
            }
            if let Source::Own(_) = source {
                // Everything else in .specimens/, at the same paths under /work.
                let (cid, dir) = (class.id.clone(), input.clone());
                with_repo(state, &cid, move |repo| {
                    gitrepo::for_each_file(repo, commit, |path, data, _| {
                        let Some(rel) = path
                            .strip_prefix(&format!("{SPECIMENS_DIR}/"))
                            .and_then(texdojo_api::safe_rel_path)
                        else {
                            return Ok(());
                        };
                        let dest = dir.join(&rel);
                        if let Some(parent) = dest.parent() {
                            crate::workspace::create_dir(parent, own)?;
                        }
                        std::fs::write(&dest, data)?;
                        own.apply(&dest);
                        Ok(())
                    })
                })
                .await?;
            }
            let file = format!("{specimen}.tex");
            let text = match &source {
                Source::Own(t) => without_documentclass(&String::from_utf8_lossy(t)),
                Source::Builtin(sh) => sh.text.to_string(),
                Source::Document => unreachable!(),
            };
            write(
                DRIVER,
                driver(&class.slug, &variant.options, patch.is_some(), &file).as_bytes(),
            )?;
            (file, text)
        }
        Source::Document => {
            // A document as a specimen: its files at its head, its class swapped.
            let doc = db::get_document(&state.db, specimen)
                .await?
                .with_context(|| format!("no specimen or document named {specimen}"))?;
            let head = doc
                .head
                .as_deref()
                .and_then(|h| Oid::from_str(h).ok())
                .context("the document has no commits yet")?;
            let (did, dir, main) = (doc.id.clone(), input.clone(), doc.main.clone());
            let main_text = with_repo(state, &did, move |repo| {
                gitrepo::export(repo, head, &dir, own)?;
                gitrepo::read_file(repo, head, &main)
            })
            .await?
            .context("the document's main file is missing")?;
            let text = document_driver(
                &String::from_utf8_lossy(&main_text),
                &class.slug,
                &variant.options,
                patch.is_some(),
            );
            (DRIVER.to_string(), text)
        }
    };
    if let Some(p) = &patch {
        write(VARIANT_FILE, p)?;
    }

    let mounts = vec![
        Mount::ro(state.cfg.host_doc_dir(&class.id, "specimens/in"), WORKDIR),
        Mount::rw(state.cfg.host_doc_dir(&class.id, &out_rel), BUILDDIR),
        Mount::ro(
            state.cfg.host_doc_dir(&class.id, "specimens/classes"),
            texdojo_api::CLASSES_DIR,
        ),
    ];
    // No -halt-on-error: one run reports every failing part, not just the first.
    let cmd: Vec<String> = texdojo_runner::compile_command(class.engine(), DRIVER, false, false)
        .into_iter()
        .filter(|a| a != "-halt-on-error")
        .collect();
    let spec = RunSpec::tex(
        image,
        &state.cfg.run_user,
        state.cfg.limits.clone(),
        mounts,
        cmd,
    );

    let mut dg = degrade::Degrader::new(&file, &text);
    let mut round = 0;
    let (outcome, log) = loop {
        write(&file, dg.current().as_bytes())?;
        // A failed run's aux files can break the next one.
        if round > 0 {
            clear_dir(&out);
        }
        let outcome = {
            let _slot = crate::boards::build::SLOTS.acquire().await?;
            texdojo_runner::run(&state.docker, &spec, |_| {}).await?
        };
        let log = std::fs::read_to_string(out.join("specimen.log")).unwrap_or_default();
        if outcome.success() || outcome.timed_out || outcome.oom_killed || round >= SKIP_ROUNDS {
            break (outcome, log);
        }
        if !dg.learn(&problems(&log).0) {
            break (outcome, log);
        }
        round += 1;
    };

    let (mut errors, warnings, boxes) = problems(&log);
    if outcome.timed_out {
        errors.push(SpecimenProblem {
            page: None,
            at: None,
            message: "the build ran out of time".into(),
        });
    }
    if outcome.oom_killed {
        errors.push(SpecimenProblem {
            page: None,
            at: None,
            message: "the build ran out of memory".into(),
        });
    }
    let pdf = out.join("specimen.pdf");
    let keep = pdf_dir(state, &class.id, &variant.name);
    std::fs::create_dir_all(&keep)?;
    let kept = keep.join(format!("{specimen}.pdf"));
    let _ = std::fs::remove_file(&kept);
    // A PDF that TeX made in spite of errors is kept too: it still shows the class.
    let pages = if pdf.is_file() && !outcome.timed_out {
        std::fs::copy(&pdf, &kept)?;
        page_count(&kept).unwrap_or(0)
    } else {
        0
    };
    if !outcome.success() && errors.is_empty() {
        errors.push(SpecimenProblem {
            page: None,
            at: None,
            message: last_lines(&log, 6),
        });
    }
    Ok(SpecimenResult {
        specimen: specimen.to_string(),
        variant: variant.name.clone(),
        commit: commit.to_string(),
        ok: outcome.success() && pages > 0,
        pages,
        seconds: (started.elapsed().as_millis() as f64 / 100.0).round() / 10.0,
        errors,
        warnings,
        boxes,
        skipped: dg.skipped(),
        built_at: db::now(),
    })
}

/// A class's own specimen with any `\documentclass` line commented out (the driver
/// loads the class), keeping line numbers.
fn without_documentclass(text: &str) -> String {
    text.split_inclusive('\n')
        .map(|l| {
            if l.trim_start().starts_with("\\documentclass") {
                format!("% {l}")
            } else {
                l.to_string()
            }
        })
        .collect()
}

/// Empties a folder, keeping the folder.
fn clear_dir(dir: &Path) {
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            let _ = if p.is_dir() {
                std::fs::remove_dir_all(&p)
            } else {
                std::fs::remove_file(&p)
            };
        }
    }
}

fn page_count(pdf: &Path) -> Option<u32> {
    lopdf::Document::load(pdf)
        .ok()
        .map(|d| d.get_pages().len() as u32)
}

fn last_lines(log: &str, n: usize) -> String {
    let v: Vec<&str> = log.lines().filter(|l| !l.trim().is_empty()).collect();
    let tail = v[v.len().saturating_sub(n)..].join("\n");
    if tail.is_empty() {
        "the build failed before TeX wrote a log".into()
    } else {
        tail
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drivers() {
        let d = driver("twocol", "draft", true, "math.tex");
        assert!(d.starts_with("\\documentclass[draft]{twocol}\n\\input{interface.tex}\n\\input{texdojo-variant.tex}\n"));
        let m = "% r\n\\documentclass[11pt]{lennylab}\n\\begin{document}x\\end{document}\n";
        let d = document_driver(m, "twocol", "draft", true);
        assert_eq!(
            d,
            "% r\n\\documentclass[11pt,draft]{twocol}\n\\input{texdojo-variant.tex}\n\\begin{document}x\\end{document}\n"
        );
    }

    #[test]
    fn own_specimens_lose_their_documentclass() {
        assert_eq!(
            without_documentclass("\\documentclass[a]{x}\n\\begin{document}\n"),
            "% \\documentclass[a]{x}\n\\begin{document}\n"
        );
    }

    #[test]
    fn reads_problems() {
        let log = "(./specimen.tex (/classes/twocol/twocol.cls\n\
            /classes/twocol/twocol.cls:42: Undefined control sequence.\n\
            l.42 \\foo\n\
            [1{/usr/share/fonts}] [2]\n\
            Overfull \\hbox (3.1pt too wide) in paragraph at lines 10--12\n\
            LaTeX Warning: Reference `x' on page 3 undefined on input line 9.\n\
            ./math.tex:7: ==> Fatal error occurred, no output PDF file produced!\n";
        let (e, w, b) = problems(log);
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].at.as_deref(), Some("twocol.cls:42"));
        assert_eq!(e[0].page, Some(1));
        assert_eq!(b[0].page, Some(3));
        assert_eq!(b[0].at.as_deref(), Some("lines 10--12"));
        assert_eq!(w.len(), 1);
    }

    #[test]
    fn shelf_files_are_there() {
        assert_eq!(default_list().len(), 8);
        for s in SHELF {
            assert!(s.text.contains("\\begin{document}"), "{}", s.name);
        }
    }
}
