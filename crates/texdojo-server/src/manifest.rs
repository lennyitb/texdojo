//! `texdojo.toml`: a document's extra packages and build settings.
//!
//! ```toml
//! [python]
//! packages = ["numpy", "matplotlib==3.9.2"]
//! [apt]
//! packages = ["gnuplot"]
//! [tex]
//! packages = []
//! [build]
//! shell_escape = true
//! [snippets]            # makes this a snippet document
//! class = "lennylab"    # the class snippets are set in (article when not installed)
//! options = "11pt"
//! [classes]             # classes from class documents, mounted at /classes/<name>
//! twocol = "main"       # a branch, tag or commit; locked in texdojo.lock
//! lennylab = { ref = "live" }   # follows the class document's main line, no lock
//! [class]               # makes this a class document
//! options = ["10pt", "draft"]   # option-set variants for its specimens
//! specimens = ["two-column-paper", "math"]   # which specimens it builds (all when empty)
//! requires = ["lennylab"]       # other class documents it loads
//! fonts = ["Minion Pro"]        # fonts it needs (informational; never shipped in a repo)
//! [spell]
//! words = ["lennylab"]        # words the spell checker takes as written
//! ```

use std::collections::BTreeMap;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const FILE: &str = "texdojo.toml";

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    #[serde(default)]
    python: Section,
    #[serde(default)]
    apt: Section,
    #[serde(default)]
    tex: Section,
    #[serde(default)]
    build: BuildSection,
    #[serde(default)]
    snippets: Option<SnippetsSection>,
    #[serde(default)]
    classes: BTreeMap<String, RawClassRef>,
    #[serde(default)]
    class: Option<ClassSection>,
    /// `[spell] words`: read by the spell checker (src/spell), not the build.
    #[serde(default)]
    #[allow(dead_code)]
    spell: Option<SpellSection>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct SpellSection {
    #[serde(default)]
    #[allow(dead_code)]
    words: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawClassRef {
    Ref(String),
    Table {
        #[serde(rename = "ref")]
        r#ref: String,
    },
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ClassSection {
    #[serde(default)]
    options: Vec<String>,
    #[serde(default)]
    specimens: Vec<String>,
    #[serde(default)]
    requires: Vec<String>,
    #[serde(default)]
    fonts: Vec<String>,
}

/// `[class]`: the document is a class document.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClassSettings {
    /// Option-set variants, each as written between `[` and `]`.
    pub options: Vec<String>,
    /// Specimens it builds; every built-in one when empty.
    pub specimens: Vec<String>,
    /// Other class documents it needs mounted.
    pub requires: Vec<String>,
    pub fonts: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct SnippetsSection {
    #[serde(default)]
    class: Option<String>,
    #[serde(default)]
    options: Option<String>,
}

/// `[snippets]`: the document is a snippet document.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Snippets {
    /// Document class; the server's default when not set.
    pub class: Option<String>,
    /// Class options, as written between `[` and `]`.
    pub options: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Section {
    #[serde(default)]
    packages: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct BuildSection {
    #[serde(default)]
    shell_escape: bool,
}

/// A parsed, validated manifest.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Manifest {
    pub python: Vec<String>,
    pub apt: Vec<String>,
    pub tex: Vec<String>,
    pub shell_escape: bool,
    pub snippets: Option<Snippets>,
    /// `[classes]`: class name to ref (`main`, `v1.2`, a commit, or `live`).
    pub classes: BTreeMap<String, String>,
    /// `[class]`: present in class documents.
    pub class: Option<ClassSettings>,
}

/// A class name: the class document's short name, so 1-40 of a-z, 0-9 and `-`.
pub fn valid_class_name(c: &str) -> bool {
    texdojo_api::valid_slug(c)
}

/// A git ref or commit as written in `[classes]`.
pub fn valid_ref(r: &str) -> bool {
    !r.is_empty()
        && r.len() <= 100
        && !r.starts_with(['-', '/', '.'])
        && !r.contains("..")
        && r.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./".contains(c))
}

/// Plain class options, like `11pt,draft`.
pub fn valid_options(o: &str) -> bool {
    o.len() <= 200 && !o.contains(|c: char| "[]{}\\%#\n".contains(c))
}

fn valid_apt(p: &str) -> bool {
    let name = p.split_once('=').map(|(n, _)| n).unwrap_or(p);
    let version_ok = p.split_once('=').is_none_or(|(_, v)| {
        !v.is_empty()
            && v.chars()
                .all(|c| c.is_ascii_alphanumeric() || ".+~:-".contains(c))
    });
    !name.is_empty()
        && name.len() <= 100
        && name.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "+.-".contains(c))
        && version_ok
}

fn valid_python(p: &str) -> bool {
    // A name, optional extras, optional version specifiers: `pkg`, `pkg[extra]>=1,<2`.
    let ok_chars = p
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "-_.[],<>=!~*".contains(c));
    !p.is_empty()
        && p.len() <= 200
        && ok_chars
        && p.starts_with(|c: char| c.is_ascii_alphanumeric())
}

fn valid_tex(p: &str) -> bool {
    !p.is_empty()
        && p.len() <= 100
        && p.starts_with(|c: char| c.is_ascii_alphanumeric())
        && p.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
}

/// A LaTeX class name: letters, digits, `-` and `_`.
pub fn valid_class(c: &str) -> bool {
    !c.is_empty()
        && c.len() <= 60
        && c.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_".contains(c))
}

impl Manifest {
    /// `snippets` or `document`.
    pub fn kind(&self) -> &'static str {
        if self.class.is_some() {
            texdojo_api::KIND_CLASS
        } else if self.snippets.is_some() {
            texdojo_api::KIND_SNIPPETS
        } else {
            texdojo_api::KIND_DOCUMENT
        }
    }

    pub fn parse(text: &str) -> Result<Manifest> {
        let raw: Raw = toml::from_str(text).context("texdojo.toml")?;
        let clean = |v: Vec<String>, ok: fn(&str) -> bool, kind: &str| -> Result<Vec<String>> {
            let mut out: Vec<String> = Vec::new();
            for p in v {
                let p = p.trim().to_string();
                if !ok(&p) {
                    bail!("texdojo.toml: {p:?} is not a valid {kind} package name");
                }
                if !out.contains(&p) {
                    out.push(p);
                }
            }
            out.sort();
            if out.len() > 100 {
                bail!("texdojo.toml: at most 100 {kind} packages");
            }
            Ok(out)
        };
        Ok(Manifest {
            python: clean(raw.python.packages, valid_python, "python")?,
            apt: clean(raw.apt.packages, valid_apt, "apt")?,
            tex: clean(raw.tex.packages, valid_tex, "tex")?,
            shell_escape: raw.build.shell_escape,
            snippets: match raw.snippets {
                None => None,
                Some(sn) => {
                    let class = sn
                        .class
                        .map(|c| c.trim().to_string())
                        .filter(|c| !c.is_empty());
                    if let Some(c) = &class {
                        if !valid_class(c) {
                            bail!("texdojo.toml: {c:?} is not a valid class name");
                        }
                    }
                    let options = sn.options.unwrap_or_default().trim().to_string();
                    if options.len() > 200 || options.contains(|c: char| "[]{}\\%#\n".contains(c)) {
                        bail!("texdojo.toml: [snippets] options must be plain class options, like \"11pt,draft\"");
                    }
                    Some(Snippets { class, options })
                }
            },
            classes: {
                let mut out = BTreeMap::new();
                for (name, r) in raw.classes {
                    let r = match r {
                        RawClassRef::Ref(r) => r,
                        RawClassRef::Table { r#ref } => r#ref,
                    };
                    let r = r.trim().to_string();
                    if !valid_class_name(&name) {
                        bail!(
                            "texdojo.toml: [classes] {name:?} is not a class name (a-z, 0-9 and -)"
                        );
                    }
                    if !valid_ref(&r) {
                        bail!(
                            "texdojo.toml: [classes] {name} = {r:?} is not a branch, tag or commit"
                        );
                    }
                    out.insert(name, r);
                }
                if out.len() > 20 {
                    bail!("texdojo.toml: at most 20 [classes]");
                }
                out
            },
            class: match raw.class {
                None => None,
                Some(c) => {
                    let mut options = Vec::new();
                    for o in c.options {
                        let o = o.trim().to_string();
                        if !valid_options(&o) {
                            bail!("texdojo.toml: [class] options {o:?} must be plain class options, like \"10pt,draft\"");
                        }
                        if !options.contains(&o) {
                            options.push(o);
                        }
                    }
                    let names = |v: Vec<String>, what: &str| -> Result<Vec<String>> {
                        let mut out = Vec::new();
                        for n in v {
                            let n = n.trim().to_string();
                            if !valid_class_name(&n) {
                                bail!("texdojo.toml: [class] {what} {n:?} is not a valid name");
                            }
                            if !out.contains(&n) {
                                out.push(n);
                            }
                        }
                        Ok(out)
                    };
                    Some(ClassSettings {
                        options,
                        specimens: names(c.specimens, "specimens")?,
                        requires: names(c.requires, "requires")?,
                        fonts: c
                            .fonts
                            .into_iter()
                            .map(|f| f.trim().to_string())
                            .filter(|f| !f.is_empty() && f.len() < 100)
                            .collect(),
                    })
                }
            },
        })
    }

    /// The manifest in a document's files, if it has one. A broken manifest is an error.
    pub fn from_file(data: Option<&[u8]>) -> Result<Manifest> {
        match data {
            None => Ok(Manifest::default()),
            Some(d) => {
                Manifest::parse(std::str::from_utf8(d).context("texdojo.toml is not UTF-8")?)
            }
        }
    }

    pub fn has_packages(&self) -> bool {
        !(self.python.is_empty() && self.apt.is_empty() && self.tex.is_empty())
    }

    /// `kind:name` for every extra package.
    pub fn packages(&self) -> Vec<String> {
        let mut v = Vec::new();
        v.extend(self.apt.iter().map(|p| format!("apt:{p}")));
        v.extend(self.python.iter().map(|p| format!("python:{p}")));
        v.extend(self.tex.iter().map(|p| format!("tex:{p}")));
        v
    }

    /// Identifies the package set; empty when there are no extra packages.
    /// Documents with the same packages share one image layer.
    pub fn hash(&self) -> String {
        if !self.has_packages() {
            return String::new();
        }
        let mut h = Sha256::new();
        for p in self.packages() {
            h.update(p.as_bytes());
            h.update(b"\n");
        }
        hex::encode(h.finalize())[..16].to_string()
    }

    /// The Dockerfile for this manifest's layer on top of `base`. Every `RUN` uses the
    /// exec form, so package names are never seen by a shell.
    pub fn dockerfile(&self, base: &str, ctan_repository: Option<&str>) -> String {
        let json = |v: &[String]| serde_json::to_string(v).unwrap_or_else(|_| "[]".into());
        let mut d = format!("FROM {base}\nUSER root\nENV DEBIAN_FRONTEND=noninteractive\n");
        let mut apt = self.apt.clone();
        if !self.python.is_empty() {
            for p in ["python3", "python3-venv"] {
                if !apt.iter().any(|a| a == p) {
                    apt.push(p.to_string());
                }
            }
        }
        if !apt.is_empty() {
            // Fail on any index that can't be fetched, instead of installing from
            // missing lists ("no installation candidate").
            d.push_str("RUN [\"apt-get\", \"update\", \"--error-on=any\"]\n");
            let mut cmd: Vec<String> = ["apt-get", "install", "-y", "--no-install-recommends"]
                .iter()
                .map(|s| s.to_string())
                .collect();
            cmd.extend(apt.iter().cloned());
            d.push_str(&format!("RUN {}\n", json(&cmd)));
            d.push_str("RUN [\"rm\", \"-rf\", \"/var/lib/apt/lists\"]\n");
        }
        if !self.python.is_empty() {
            d.push_str("RUN [\"python3\", \"-m\", \"venv\", \"--system-site-packages\", \"/opt/texdojo/venv\"]\n");
            let mut cmd: Vec<String> = ["/opt/texdojo/venv/bin/pip", "install", "--no-cache-dir"]
                .iter()
                .map(|s| s.to_string())
                .collect();
            cmd.extend(self.python.iter().cloned());
            d.push_str(&format!("RUN {}\n", json(&cmd)));
            d.push_str("ENV PATH=/opt/texdojo/venv/bin:$PATH VIRTUAL_ENV=/opt/texdojo/venv\n");
        }
        if !self.tex.is_empty() {
            let mut cmd: Vec<String> = vec!["tlmgr".into()];
            if let Some(repo) = ctan_repository {
                cmd.push("--repository".into());
                cmd.push(repo.into());
            }
            cmd.push("install".into());
            cmd.extend(self.tex.iter().cloned());
            d.push_str(&format!("RUN {}\n", json(&cmd)));
        }
        d.push_str(&format!(
            "LABEL org.texdojo.packages={}\n",
            serde_json::to_string(&self.packages().join(" ")).unwrap_or_default()
        ));
        d
    }
}

/// `texdojo.lock`: the commit each `[classes]` entry resolved to. The server writes it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lock {
    #[serde(default)]
    pub classes: BTreeMap<String, LockEntry>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockEntry {
    #[serde(rename = "ref")]
    pub r#ref: String,
    pub commit: String,
    /// The day it was locked, `YYYY-MM-DD`.
    pub locked: String,
}

impl Lock {
    /// The lock in a document's files; a missing or broken one is empty.
    pub fn from_file(data: Option<&[u8]>) -> Lock {
        data.and_then(|d| std::str::from_utf8(d).ok())
            .and_then(|s| toml::from_str(s).ok())
            .unwrap_or_default()
    }

    pub fn to_text(&self) -> String {
        let mut s = String::from(
            "# Written by TeX dojo: the class commits this document builds with.\n\
             # Change classes in texdojo.toml; move a lock with :ClassUpdate or `texdojo class update`.\n",
        );
        for (name, e) in &self.classes {
            s.push_str(&format!(
                "\n[classes.{name}]\nref = {}\ncommit = {}\nlocked = {}\n",
                toml_str(&e.r#ref),
                toml_str(&e.commit),
                toml_str(&e.locked)
            ));
        }
        s
    }
}

fn toml_str(s: &str) -> String {
    toml::Value::String(s.to_string()).to_string()
}

/// `texdojo.toml` text with `[classes] name = "ref"` set, keeping everything else as written.
pub fn set_class_entry(text: &str, name: &str, r#ref: &str) -> Result<String> {
    let mut doc: toml_edit::DocumentMut = text.parse().context("texdojo.toml")?;
    if !doc.contains_key("classes") {
        doc["classes"] = toml_edit::table();
    }
    doc["classes"][name] = toml_edit::value(r#ref);
    Ok(doc.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_hashes() {
        let m = Manifest::parse(
            "[python]\npackages = [\"numpy\", \"matplotlib==3.9.2\", \"numpy\"]\n[apt]\npackages=[\"gnuplot\"]\n[build]\nshell_escape = true\n",
        )
        .unwrap();
        assert_eq!(m.python, vec!["matplotlib==3.9.2", "numpy"]);
        assert!(m.shell_escape);
        assert_eq!(
            m.packages(),
            vec!["apt:gnuplot", "python:matplotlib==3.9.2", "python:numpy"]
        );
        assert_eq!(m.hash().len(), 16);
        assert_eq!(Manifest::default().hash(), "");
        let d = m.dockerfile("texdojo-tex:local", None);
        assert!(d.contains("\"python3-venv\""));
        assert!(d.contains("\"matplotlib==3.9.2\""));
    }

    #[test]
    fn rejects_injection() {
        assert!(Manifest::parse("[apt]\npackages=[\"a; rm -rf /\"]").is_err());
        assert!(Manifest::parse("[python]\npackages=[\"--index-url=http://evil\"]").is_err());
        assert!(Manifest::parse("[python]\npackages=[\"x @ https://evil/x.whl\"]").is_err());
        assert!(Manifest::parse("[tex]\npackages=[\"a b\"]").is_err());
        assert!(Manifest::parse("[unknown]\nx=1").is_err());
        assert!(Manifest::parse("").unwrap() == Manifest::default());
        assert!(Manifest::parse("[snippets]\nclass=\"x}\\\\input\"").is_err());
        assert!(Manifest::parse("[snippets]\noptions=\"a]{x}\"").is_err());
    }

    #[test]
    fn classes_sections() {
        let m = Manifest::parse(
            "[classes]\ntwocol = \"main\"\nlennylab = { ref = \"live\" }\n[class]\noptions = [\"10pt\", \"draft\"]\n",
        )
        .unwrap();
        assert_eq!(m.classes.get("twocol").map(String::as_str), Some("main"));
        assert_eq!(m.classes.get("lennylab").map(String::as_str), Some("live"));
        assert_eq!(m.kind(), texdojo_api::KIND_CLASS);
        assert_eq!(m.class.unwrap().options, vec!["10pt", "draft"]);
        assert!(Manifest::parse("[classes]\nTwo = \"main\"\n").is_err());
        assert!(Manifest::parse("[classes]\ntwo = \"--upload-pack=x\"\n").is_err());
        assert!(Manifest::parse("[class]\noptions = [\"a]{b\"]\n").is_err());
        let t = set_class_entry("[python]\npackages = []\n", "twocol", "v1.0").unwrap();
        assert_eq!(Manifest::parse(&t).unwrap().classes["twocol"], "v1.0");
        let mut l = Lock::default();
        l.classes.insert(
            "twocol".into(),
            LockEntry {
                r#ref: "main".into(),
                commit: "abc".into(),
                locked: "2026-12-14".into(),
            },
        );
        assert_eq!(Lock::from_file(Some(l.to_text().as_bytes())), l);
    }

    #[test]
    fn snippets_section() {
        let m = Manifest::parse("[snippets]\nclass = \"lennylab\"\noptions = \"11pt\"\n").unwrap();
        assert_eq!(m.kind(), "snippets");
        let s = m.snippets.unwrap();
        assert_eq!(s.class.as_deref(), Some("lennylab"));
        assert_eq!(s.options, "11pt");
        assert_eq!(Manifest::parse("[snippets]\n").unwrap().kind(), "snippets");
        assert_eq!(Manifest::default().kind(), "document");
    }
}
