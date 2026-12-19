//! Server configuration, read from `TEXDOJO_*` environment variables.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use texdojo_runner::Limits;

#[derive(Debug, Clone)]
pub struct Config {
    /// Address to listen on.
    pub listen: String,
    /// Path prefix the server is mounted under, e.g. `/texdojo`; empty for none.
    pub base_path: String,
    /// Bearer token clients must send. `None` only with `TEXDOJO_NO_AUTH=1`.
    pub token: Option<String>,
    /// Where the server keeps its database and workspaces.
    pub data_dir: PathBuf,
    /// The same folder as the Docker host sees it (for bind mounts).
    pub host_data_dir: String,
    /// Font files baked into the compile image.
    pub fonts_dir: PathBuf,
    /// Optional Dockerfile to use instead of the built-in one.
    pub dockerfile: Option<PathBuf>,
    /// Tag of the locally built compile image.
    pub tex_image: String,
    /// TeX Live image the compile image builds on.
    pub base_image: String,
    /// Git URLs of class repos baked into the image.
    pub class_repos: Vec<String>,
    /// Class new snippet documents use (TEXDOJO_SNIPPETS_CLASS); by default the first class
    /// repo's name (`lennylab` for `.../lennylab.git`), else `article`.
    pub snippets_class: String,
    /// Keep a snippet document's next build loaded and waiting (TEXDOJO_SNIPPETS_WARM, on).
    pub snippets_warm: bool,
    /// Build the compile image at startup when it is missing.
    pub auto_build: bool,
    /// `uid:gid` compiles run as.
    pub run_user: String,
    pub limits: Limits,
    pub max_concurrent: usize,
    pub max_upload_bytes: usize,
    /// Programs `POST /documents/{id}/exec` may run.
    pub exec_allow: Vec<String>,
    /// Name and email on the owner's commits.
    pub owner_name: String,
    pub owner_email: String,
    /// PDFs kept besides tagged versions.
    pub pdf_keep: usize,

    /// SSH gateway listen address; `None` turns the gateway off.
    pub ssh_listen: Option<String>,
    /// Host and port people connect to, for the paste-ready `ssh` line.
    pub ssh_public_host: Option<String>,
    pub ssh_public_port: u16,

    /// Agent session limits.
    pub session_limits: Limits,
    pub session_idle: Duration,
    pub session_save_every: Duration,
    pub max_sessions: usize,
    /// Memory for blocks read from attached folders, in MB (TEXDOJO_VOLUME_CACHE_MB).
    pub volume_cache_mb: u64,

    /// Docker network package builds run on, and the allowlisting proxy on it.
    pub package_network: Option<String>,
    pub package_proxy: Option<String>,
    pub ctan_repository: Option<String>,
    pub layer_max_bytes: i64,
    pub layer_timeout: Duration,

    /// Daily backup time, minutes after midnight UTC.
    pub backup_at_min: u32,
    pub restic_image: String,
    /// `KEY=value` restic settings passed through from the server's environment.
    pub restic_env: Vec<String>,

    /// Git mirror URL template (`{slug}`, `{id}`), off when `None`.
    pub mirror_url: Option<String>,
    /// GitHub token for class repos (`TEXDOJO_GITHUB_TOKEN`): a fine-grained token with
    /// Administration (to create repos) and Contents (read and write).
    pub github_token: Option<String>,
    /// Account or organization new class repos are made in (`TEXDOJO_GITHUB_OWNER`);
    /// the token's own account when unset.
    pub github_owner: Option<String>,
    /// SSH private key for mirror pushes.
    pub mirror_key: Option<PathBuf>,
    /// The Claude agent harness and its model gateway.
    pub agent: AgentConfig,
    /// The MCP endpoint and its OAuth server (TEXDOJO_MCP, on by default).
    pub mcp: bool,
    /// The server's public URL including the base path, e.g. `https://lenny.zone/texdojo`
    /// (TEXDOJO_PUBLIC_URL). When unset it comes from the request's Host and
    /// X-Forwarded-Proto headers.
    pub public_url: Option<String>,
}

/// The Claude agent harness and its model gateway.
#[derive(Clone)]
pub struct AgentConfig {
    /// Key that encrypts stored Claude credentials (SHA-256 of TEXDOJO_SECRET_KEY).
    pub secret_key: Option<[u8; 32]>,
    /// Where the model gateway listens; `None` turns it off.
    pub gateway_listen: Option<String>,
    /// The base URL agent containers use for the gateway.
    pub gateway_url: String,
    /// Internal Docker network agent containers join (their only route out).
    pub network: Option<String>,
    /// The Claude API the gateway forwards to.
    pub upstream: String,
    /// Extra CA certificates (PEM) to trust for the upstream, e.g. behind a TLS proxy.
    pub upstream_ca: Option<PathBuf>,
    /// Where the server image keeps the agent toolchain (Node, SDK, agentd).
    pub toolchain: PathBuf,
    pub default_model: String,
    pub max_turns: u32,
    pub max_minutes: u64,
    /// Default effort for runs (TEXDOJO_AGENT_EFFORT); the model's default when unset.
    pub default_effort: Option<String>,
    /// Extra memory a chat session's container gets for Claude itself, on top of the
    /// session limit (Claude and LuaLaTeX share the container).
    pub memory_mb: i64,
    /// Days to keep transcripts of ended runs; 0 keeps them forever.
    pub transcript_days: u64,
    /// Uncached input + cache writes + output tokens per run.
    pub max_tokens: u64,
    /// Estimated dollars per run; enforced for API keys only.
    pub max_usd: f64,
    pub max_runs: usize,
    pub web_search: bool,
    /// Ask Claude for a short path name when a document is created without one
    /// (TEXDOJO_AI_SLUGS, on by default; needs a stored credential).
    pub ai_slugs: bool,
    /// Ask Claude for a short title after a chat's first reply (TEXDOJO_AI_TITLES, on by
    /// default; needs a stored credential).
    pub ai_titles: bool,
}

impl std::fmt::Debug for AgentConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentConfig")
            .field("secret_key", &self.secret_key.map(|_| "<set>"))
            .field("gateway_listen", &self.gateway_listen)
            .field("gateway_url", &self.gateway_url)
            .field("network", &self.network)
            .field("upstream", &self.upstream)
            .field("default_model", &self.default_model)
            .field("max_turns", &self.max_turns)
            .field("max_minutes", &self.max_minutes)
            .field("default_effort", &self.default_effort)
            .field("memory_mb", &self.memory_mb)
            .field("transcript_days", &self.transcript_days)
            .field("max_tokens", &self.max_tokens)
            .field("max_usd", &self.max_usd)
            .field("max_runs", &self.max_runs)
            .field("web_search", &self.web_search)
            .field("ai_slugs", &self.ai_slugs)
            .field("ai_titles", &self.ai_titles)
            .finish()
    }
}

impl AgentConfig {
    fn from_env() -> Result<AgentConfig> {
        let secret_key = match var("TEXDOJO_SECRET_KEY") {
            Some(k) if k.trim().len() < 32 => {
                bail!("TEXDOJO_SECRET_KEY must be at least 32 characters (try `openssl rand -hex 32`)")
            }
            Some(k) => {
                use sha2::Digest;
                Some(sha2::Sha256::digest(k.trim().as_bytes()).into())
            }
            None => None,
        };
        let gateway_listen = match var("TEXDOJO_AGENT_GATEWAY_LISTEN") {
            Some(v) if v == "off" || v == "0" => None,
            Some(v) => Some(v),
            None => Some("0.0.0.0:8790".into()),
        };
        let on = |name: &str, default: bool| {
            var(name).map_or(default, |v| {
                !matches!(v.as_str(), "0" | "false" | "off" | "no")
            })
        };
        Ok(AgentConfig {
            secret_key,
            gateway_listen,
            gateway_url: var("TEXDOJO_AGENT_GATEWAY_URL")
                .unwrap_or_else(|| "http://texdojo:8790".into())
                .trim_end_matches('/')
                .to_string(),
            network: var("TEXDOJO_AGENT_NETWORK"),
            upstream: var("TEXDOJO_AGENT_UPSTREAM")
                .unwrap_or_else(|| "https://api.anthropic.com".into())
                .trim_end_matches('/')
                .to_string(),
            upstream_ca: var("TEXDOJO_AGENT_UPSTREAM_CA").map(PathBuf::from),
            toolchain: PathBuf::from(
                var("TEXDOJO_AGENT_TOOLCHAIN").unwrap_or_else(|| "/usr/share/texdojo/agent".into()),
            ),
            default_model: var("TEXDOJO_AGENT_MODEL").unwrap_or_else(|| "claude-opus-5-5".into()),
            max_turns: num("TEXDOJO_AGENT_MAX_TURNS", 100)?,
            max_minutes: num("TEXDOJO_AGENT_MAX_MINUTES", 60)?,
            default_effort: var("TEXDOJO_AGENT_EFFORT").filter(|e| !e.is_empty()),
            memory_mb: num("TEXDOJO_AGENT_MEMORY_MB", 1536)?,
            transcript_days: num("TEXDOJO_AGENT_TRANSCRIPT_DAYS", 90)?,
            max_tokens: num("TEXDOJO_AGENT_MAX_TOKENS", 2_000_000)?,
            max_usd: num("TEXDOJO_AGENT_MAX_USD", 10.0)?,
            max_runs: num("TEXDOJO_AGENT_MAX_RUNS", 2)?,
            web_search: on("TEXDOJO_AGENT_WEB_SEARCH", true),
            ai_slugs: on("TEXDOJO_AI_SLUGS", true),
            ai_titles: on("TEXDOJO_AI_TITLES", true),
        })
    }
}

/// Prefixes of environment variables restic and its backends read.
const RESTIC_PREFIXES: &[&str] = &[
    "RESTIC_", "AWS_", "B2_", "AZURE_", "GOOGLE_", "OS_", "ST_", "RCLONE_",
];

const DEFAULT_EXEC_ALLOW: &str =
    "kpsewhich,texdoc,latexmk,luaotfload-tool,tlmgr,texcount,biber,bibtex,makeindex,makeglossaries,fc-list,fc-match,lualatex,pdflatex,xelatex";

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn num<T: std::str::FromStr>(name: &str, default: T) -> Result<T> {
    match var(name) {
        Some(v) => v
            .trim()
            .parse()
            .ok()
            .with_context(|| format!("{name} must be a number, got {v:?}")),
        None => Ok(default),
    }
}

fn list(v: &str) -> Vec<String> {
    v.split([',', ' ', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

impl Config {
    pub fn from_env() -> Result<Config> {
        let base_path = normalize_base_path(&var("TEXDOJO_BASE_PATH").unwrap_or_default())?;
        let token = var("TEXDOJO_TOKEN");
        let no_auth = var("TEXDOJO_NO_AUTH").is_some_and(|v| v == "1" || v == "true");
        if token.is_none() && !no_auth {
            bail!("set TEXDOJO_TOKEN (or TEXDOJO_NO_AUTH=1 for local testing)");
        }
        if let Some(t) = &token {
            if t.len() < 16 {
                bail!("TEXDOJO_TOKEN must be at least 16 characters");
            }
        }

        let data_dir = PathBuf::from(var("TEXDOJO_DATA_DIR").unwrap_or_else(|| "./data".into()));
        std::fs::create_dir_all(data_dir.join("documents"))
            .with_context(|| format!("creating {}", data_dir.display()))?;
        let data_dir = data_dir.canonicalize()?;
        let host_data_dir = var("TEXDOJO_HOST_DATA_DIR")
            .unwrap_or_else(|| data_dir.to_string_lossy().into_owned())
            .trim_end_matches('/')
            .to_string();
        let fonts_dir = var("TEXDOJO_FONTS_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| data_dir.join("fonts"));

        let memory_mb: i64 = num("TEXDOJO_MEMORY_MB", 2048)?;
        let limits = Limits {
            memory_bytes: memory_mb * 1024 * 1024,
            cpus: num("TEXDOJO_CPUS", 2.0)?,
            pids: num("TEXDOJO_PIDS", 256)?,
            timeout: Duration::from_secs(num("TEXDOJO_TIMEOUT_SECS", 300)?),
            tmp_bytes: num::<u64>("TEXDOJO_TMP_MB", 512)? * 1024 * 1024,
        };

        let session_limits = Limits {
            memory_bytes: num::<i64>("TEXDOJO_SESSION_MEMORY_MB", memory_mb)? * 1024 * 1024,
            cpus: num("TEXDOJO_SESSION_CPUS", limits.cpus)?,
            pids: num("TEXDOJO_SESSION_PIDS", 512)?,
            timeout: Duration::from_secs(u64::MAX / 4),
            tmp_bytes: limits.tmp_bytes,
        };
        let ssh_listen = match var("TEXDOJO_SSH_LISTEN") {
            Some(v) if v == "off" || v == "0" => None,
            Some(v) => Some(v),
            None => Some("0.0.0.0:2222".into()),
        };
        let backup_at = var("TEXDOJO_BACKUP_AT").unwrap_or_else(|| "03:30".into());
        let backup_at_min = parse_hhmm(&backup_at)
            .with_context(|| format!("TEXDOJO_BACKUP_AT must be HH:MM (UTC), got {backup_at:?}"))?;
        let mut restic_env: Vec<String> = std::env::vars()
            .filter(|(k, v)| !v.is_empty() && RESTIC_PREFIXES.iter().any(|p| k.starts_with(p)))
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        restic_env.sort();

        Ok(Config {
            owner_name: var("TEXDOJO_OWNER_NAME").unwrap_or_else(|| "owner".into()),
            owner_email: var("TEXDOJO_OWNER_EMAIL").unwrap_or_else(|| "owner@texdojo".into()),
            pdf_keep: num("TEXDOJO_PDF_KEEP", 20)?,
            ssh_listen,
            ssh_public_host: var("TEXDOJO_SSH_HOST"),
            ssh_public_port: num("TEXDOJO_SSH_PUBLIC_PORT", 2222)?,
            session_limits,
            session_idle: Duration::from_secs(num::<u64>("TEXDOJO_SESSION_IDLE_MINS", 60)? * 60),
            session_save_every: Duration::from_secs(
                num::<u64>("TEXDOJO_SESSION_SAVE_MINS", 10)?.max(1) * 60,
            ),
            max_sessions: num("TEXDOJO_MAX_SESSIONS", 4)?,
            volume_cache_mb: num("TEXDOJO_VOLUME_CACHE_MB", 256)?,
            package_network: var("TEXDOJO_PACKAGE_NETWORK"),
            package_proxy: var("TEXDOJO_PACKAGE_PROXY"),
            ctan_repository: var("TEXDOJO_CTAN_REPOSITORY"),
            layer_max_bytes: num::<i64>("TEXDOJO_LAYER_MAX_MB", 2048)? * 1024 * 1024,
            layer_timeout: Duration::from_secs(num("TEXDOJO_LAYER_TIMEOUT_SECS", 1200)?),
            backup_at_min,
            restic_image: var("TEXDOJO_RESTIC_IMAGE")
                .unwrap_or_else(|| "restic/restic:0.18.1".into()),
            restic_env,
            mirror_url: var("TEXDOJO_MIRROR_URL"),
            github_token: var("TEXDOJO_GITHUB_TOKEN"),
            github_owner: var("TEXDOJO_GITHUB_OWNER"),
            mirror_key: var("TEXDOJO_MIRROR_KEY").map(PathBuf::from),
            agent: AgentConfig::from_env()?,
            mcp: var("TEXDOJO_MCP").is_none_or(|v| v != "0" && v != "false"),
            public_url: var("TEXDOJO_PUBLIC_URL")
                .map(|u| u.trim().trim_end_matches('/').to_string()),
            listen: var("TEXDOJO_LISTEN").unwrap_or_else(|| "0.0.0.0:8080".into()),
            base_path,
            token,
            data_dir,
            host_data_dir,
            fonts_dir,
            dockerfile: var("TEXDOJO_DOCKERFILE").map(PathBuf::from),
            tex_image: var("TEXDOJO_TEX_IMAGE").unwrap_or_else(|| "texdojo-tex:local".into()),
            base_image: var("TEXDOJO_BASE_IMAGE")
                .unwrap_or_else(|| "texlive/texlive:latest".into()),
            class_repos: list(&var("TEXDOJO_CLASS_REPOS").unwrap_or_default()),
            snippets_class: var("TEXDOJO_SNIPPETS_CLASS")
                .filter(|c| crate::manifest::valid_class(c))
                .or_else(|| {
                    list(&var("TEXDOJO_CLASS_REPOS").unwrap_or_default())
                        .first()
                        .and_then(|r| repo_class_name(r))
                })
                .unwrap_or_else(|| "article".into()),
            snippets_warm: var("TEXDOJO_SNIPPETS_WARM").is_none_or(|v| v != "0" && v != "false"),
            auto_build: var("TEXDOJO_AUTO_BUILD").is_none_or(|v| v != "0" && v != "false"),
            run_user: var("TEXDOJO_RUN_USER").unwrap_or_else(|| "1000:1000".into()),
            limits,
            max_concurrent: num("TEXDOJO_MAX_CONCURRENT", 2)?,
            max_upload_bytes: num::<usize>("TEXDOJO_MAX_UPLOAD_MB", 256)? * 1024 * 1024,
            exec_allow: list(
                &var("TEXDOJO_EXEC_ALLOW").unwrap_or_else(|| DEFAULT_EXEC_ALLOW.into()),
            ),
        })
    }

    /// Folder of one document: `repo.git`, `snap`, `build`, `pdfs`, `sessions`.
    pub fn doc_dir(&self, id: &str) -> PathBuf {
        self.data_dir.join("documents").join(id)
    }

    /// A path under the data folder, as the Docker host sees it.
    pub fn host_path(&self, rel: &str) -> String {
        format!("{}/{rel}", self.host_data_dir)
    }

    pub fn host_doc_dir(&self, id: &str, sub: &str) -> String {
        self.host_path(&format!("documents/{id}/{sub}"))
    }

    /// Whether restic snapshots are configured.
    pub fn snapshots_enabled(&self) -> bool {
        self.restic_env
            .iter()
            .any(|e| e.starts_with("RESTIC_REPOSITORY="))
    }

    /// The paste-ready SSH line for a document.
    pub fn ssh_line(&self, slug: &str) -> Option<String> {
        self.ssh_listen.as_ref()?;
        let host = self.ssh_public_host.as_deref()?;
        Some(if self.ssh_public_port == 22 {
            format!("ssh {slug}@{host}")
        } else {
            format!("ssh -p {} {slug}@{host}", self.ssh_public_port)
        })
    }

    /// `(uid, gid)` of the compile user.
    pub fn run_ids(&self) -> Option<(u32, u32)> {
        let (u, g) = self.run_user.split_once(':')?;
        Some((u.parse().ok()?, g.parse().ok()?))
    }
}

fn parse_hhmm(s: &str) -> Option<u32> {
    let (h, m) = s.trim().split_once(':')?;
    let (h, m): (u32, u32) = (h.parse().ok()?, m.parse().ok()?);
    (h < 24 && m < 60).then_some(h * 60 + m)
}

/// `"texdojo/"` and `"/texdojo"` both become `"/texdojo"`; `"/"` becomes `""`.
pub fn normalize_base_path(p: &str) -> Result<String> {
    let trimmed = p.trim().trim_matches('/');
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed
        .chars()
        .any(|c| !(c.is_ascii_alphanumeric() || "-_./".contains(c)))
    {
        bail!("TEXDOJO_BASE_PATH has unexpected characters: {p:?}");
    }
    Ok(format!("/{trimmed}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_paths() {
        assert_eq!(normalize_base_path("").unwrap(), "");
        assert_eq!(normalize_base_path("/").unwrap(), "");
        assert_eq!(normalize_base_path("texdojo").unwrap(), "/texdojo");
        assert_eq!(normalize_base_path("/texdojo/").unwrap(), "/texdojo");
        assert!(normalize_base_path("/a b").is_err());
        assert_eq!(parse_hhmm("03:30"), Some(210));
        assert_eq!(parse_hhmm("24:00"), None);
    }
}

/// The class a class repo most likely holds: its name without `.git`.
pub fn repo_class_name(url: &str) -> Option<String> {
    let name = url
        .trim()
        .trim_end_matches('/')
        .rsplit(['/', ':'])
        .next()?
        .trim_end_matches(".git")
        .to_string();
    crate::manifest::valid_class(&name).then_some(name)
}

#[cfg(test)]
mod snippet_class_tests {
    #[test]
    fn class_from_repo() {
        assert_eq!(
            super::repo_class_name("https://github.com/lennyitb/lennylab.git").as_deref(),
            Some("lennylab")
        );
        assert_eq!(
            super::repo_class_name("git@github.com:me/myclass").as_deref(),
            Some("myclass")
        );
        assert_eq!(super::repo_class_name("").as_deref(), None);
    }
}
