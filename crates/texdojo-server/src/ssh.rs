//! SSH gateway: `ssh -p 2222 <document>@host`. The username picks the document, the key
//! picks the identity, and every channel lands in that identity's session container for
//! the document. There is no host login.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use bollard::container::LogOutput;
use futures_util::StreamExt;
use russh::keys::{HashAlg, PrivateKey};
use russh::server::{Auth, Msg, Server as _, Session, VerifiedPublicKey};
use russh::{Channel, ChannelId};
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::auth::Caller;
use crate::db::{self, DocRow};
use crate::sessions;
use crate::SharedState;

/// Loads the gateway's host key, creating it on first start.
fn host_key(state: &SharedState) -> Result<PrivateKey> {
    let path = state.cfg.data_dir.join("ssh_host_ed25519_key");
    if let Ok(text) = std::fs::read_to_string(&path) {
        return PrivateKey::from_openssh(text).context("reading the SSH host key");
    }
    let key = PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519)
        .map_err(|e| anyhow::anyhow!("generating the SSH host key: {e}"))?;
    let text = key
        .to_openssh(russh::keys::ssh_key::LineEnding::LF)
        .map_err(|e| anyhow::anyhow!("encoding the SSH host key: {e}"))?;
    std::fs::write(&path, text.as_bytes())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    }
    // Owned by the compile user, so the backup container (which runs as that user) can read it.
    docs_owner(state).apply(&path);
    info!(
        "created SSH host key {}",
        key.public_key().fingerprint(HashAlg::Sha256)
    );
    Ok(key)
}

fn docs_owner(state: &SharedState) -> crate::workspace::Owner {
    crate::docs::owner_ids(state)
}

/// The gateway's host key fingerprint, for `texdojo status`.
pub fn host_fingerprint(state: &SharedState) -> Option<String> {
    let text = std::fs::read_to_string(state.cfg.data_dir.join("ssh_host_ed25519_key")).ok()?;
    let key = PrivateKey::from_openssh(text).ok()?;
    Some(key.public_key().fingerprint(HashAlg::Sha256).to_string())
}

pub async fn serve(state: SharedState) -> Result<()> {
    let listen = state.cfg.ssh_listen.clone().context("SSH is off")?;
    let key = host_key(&state)?;
    let config = russh::server::Config {
        server_id: russh::SshId::Standard("SSH-2.0-TeXdojo".into()),
        methods: russh::MethodSet::from(&[russh::MethodKind::PublicKey][..]),
        auth_rejection_time: Duration::from_secs(1),
        auth_rejection_time_initial: Some(Duration::from_secs(0)),
        keys: vec![key],
        inactivity_timeout: Some(Duration::from_secs(3600)),
        keepalive_interval: Some(Duration::from_secs(30)),
        keepalive_max: 4,
        max_auth_attempts: 6,
        nodelay: true,
        ..Default::default()
    };
    let socket = tokio::net::TcpListener::bind(&listen)
        .await
        .with_context(|| format!("binding SSH on {listen}"))?;
    info!("SSH gateway listening on {listen}");
    let mut gw = Gateway { state };
    gw.run_on_socket(Arc::new(config), &socket).await?;
    Ok(())
}

struct Gateway {
    state: SharedState,
}

impl russh::server::Server for Gateway {
    type Handler = Conn;
    fn new_client(&mut self, peer: Option<std::net::SocketAddr>) -> Conn {
        Conn {
            state: self.state.clone(),
            peer,
            caller: None,
            doc: None,
            conn: Arc::new(Mutex::new(None)),
            channels: HashMap::new(),
        }
    }
}

#[derive(Default)]
struct Chan {
    channel: Option<Channel<Msg>>,
    pty: Option<(u32, u32)>,
    term: Option<String>,
    stdin: Option<mpsc::UnboundedSender<Vec<u8>>>,
    exec_id: Arc<Mutex<Option<String>>>,
}

struct Conn {
    state: SharedState,
    peer: Option<std::net::SocketAddr>,
    caller: Option<Caller>,
    doc: Option<DocRow>,
    /// Keeps the session from idling out while this connection is open.
    conn: Arc<Mutex<Option<sessions::Connection>>>,
    channels: HashMap<ChannelId, Chan>,
}

impl Conn {
    async fn lookup(
        &self,
        user: &str,
        key: &russh::keys::PublicKey,
    ) -> Result<Option<(Caller, DocRow)>> {
        let fp = key.fingerprint(HashAlg::Sha256).to_string();
        let Some(k) = db::key_by_fingerprint(&self.state.db, &fp).await? else {
            return Ok(None);
        };
        let Some(identity) = db::get_identity(&self.state.db, &k.identity_id).await? else {
            return Ok(None);
        };
        let caller = Caller::from_row(&identity);
        let Some(doc) = db::get_document(&self.state.db, user).await? else {
            return Ok(None);
        };
        if doc.archived || !caller.may_open(&doc) {
            return Ok(None);
        }
        Ok(Some((caller, doc)))
    }

    /// Runs `cmd` for a channel in the session container, pumping data both ways.
    fn start(&mut self, id: ChannelId, cmd: Option<String>, session: &mut Session) {
        let (Some(caller), Some(doc)) = (self.caller.clone(), self.doc.clone()) else {
            let _ = session.channel_failure(id);
            return;
        };
        let chan = self.channels.entry(id).or_default();
        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
        chan.stdin = Some(tx);
        let pty = chan.pty;
        let term = chan.term.clone();
        let exec_slot = chan.exec_id.clone();
        let _ = session.channel_success(id);
        let handle = session.handle();
        let state = self.state.clone();
        let conn_slot = self.conn.clone();
        tokio::spawn(async move {
            let res: Result<u32> = async {
                let interactive = cmd.is_none();
                if interactive {
                    let _ = handle
                        .data(id, format!("TeX dojo: opening {} ...\r\n", doc.slug).into_bytes())
                        .await;
                }
                let s = sessions::open(&state, &caller, &doc)
                    .await
                    .map_err(|e| anyhow::anyhow!("{}", e.message()))?;
                let live = state.sessions.get(&s.id).context("session not running")?;
                {
                    let mut slot = conn_slot.lock().unwrap();
                    if slot.is_none() {
                        *slot = Some(sessions::Connection::new(live.clone()));
                    }
                }
                let container = s.container_id.clone().context("session has no container")?;
                if interactive {
                    let _ = handle
                        .data(
                            id,
                            format!(
                                "Session {} on branch {}. Your edits in /work are saved every few minutes; \
                                 `texdojo help` lists commands.\r\n",
                                s.id, s.branch
                            )
                            .into_bytes(),
                        )
                        .await;
                }
                let argv = match &cmd {
                    Some(c) => vec!["sh".into(), "-c".into(), c.clone()],
                    None => vec!["/bin/bash".into(), "-l".into()],
                };
                let mut env = vec![format!("TERM={}", term.unwrap_or_else(|| "xterm-256color".into()))];
                env.push(format!("TEXDOJO_DOCUMENT={}", doc.slug));
                let tty = pty.is_some();
                let mut exec = texdojo_runner::exec_attached(
                    &state.docker,
                    &container,
                    argv,
                    &state.cfg.run_user,
                    texdojo_runner::WORKDIR,
                    tty,
                    env,
                )
                .await?;
                *exec_slot.lock().unwrap() = Some(exec.id.clone());
                if let Some((cols, rows)) = pty {
                    texdojo_runner::resize_exec(&state.docker, &exec.id, cols, rows).await;
                }
                let mut input = exec.input;
                let live2 = live.clone();
                let pump_in = tokio::spawn(async move {
                    while let Some(buf) = rx.recv().await {
                        live2.touch();
                        if input.write_all(&buf).await.is_err() {
                            break;
                        }
                        let _ = input.flush().await;
                    }
                    let _ = input.shutdown().await;
                });
                while let Some(item) = exec.output.next().await {
                    live.touch();
                    match item {
                        Ok(LogOutput::StdErr { message }) => {
                            let _ = handle.extended_data(id, 1, message).await;
                        }
                        Ok(LogOutput::StdOut { message }) | Ok(LogOutput::Console { message }) => {
                            let _ = handle.data(id, message).await;
                        }
                        Ok(LogOutput::StdIn { .. }) => {}
                        Err(e) => {
                            warn!("session exec output: {e}");
                            break;
                        }
                    }
                }
                pump_in.abort();
                Ok(texdojo_runner::exec_exit_code(&state.docker, &exec.id)
                    .await
                    .unwrap_or(0)
                    .clamp(0, 255) as u32)
            }
            .await;
            let code = match res {
                Ok(c) => c,
                Err(e) => {
                    let _ = handle
                        .extended_data(id, 1, format!("texdojo: {e:#}\r\n").into_bytes())
                        .await;
                    1
                }
            };
            let _ = handle.exit_status_request(id, code).await;
            let _ = handle.eof(id).await;
            let _ = handle.close(id).await;
        });
    }
}

impl russh::server::Handler for Conn {
    type Error = anyhow::Error;

    async fn auth_publickey(&mut self, user: &str, key: VerifiedPublicKey<'_>) -> Result<Auth> {
        match self.lookup(user, key.public_key).await {
            Ok(Some((caller, doc))) => {
                info!(peer = ?self.peer, identity = %caller.name, doc = %doc.slug, "SSH login");
                self.caller = Some(caller);
                self.doc = Some(doc);
                Ok(Auth::Accept)
            }
            Ok(None) => Ok(Auth::reject()),
            Err(e) => {
                warn!("SSH auth lookup failed: {e:#}");
                Ok(Auth::reject())
            }
        }
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: russh::server::ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<()> {
        let id = channel.id();
        self.channels.insert(
            id,
            Chan {
                channel: Some(channel),
                ..Default::default()
            },
        );
        reply.accept().await;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn pty_request(
        &mut self,
        channel: ChannelId,
        term: &str,
        col_width: u32,
        row_height: u32,
        _pix_width: u32,
        _pix_height: u32,
        _modes: &[(russh::Pty, u32)],
        session: &mut Session,
    ) -> Result<()> {
        let c = self.channels.entry(channel).or_default();
        c.pty = Some((col_width.max(1), row_height.max(1)));
        c.term = Some(
            term.chars()
                .filter(|c| c.is_ascii_graphic())
                .take(64)
                .collect(),
        );
        let _ = session.channel_success(channel);
        Ok(())
    }

    async fn shell_request(&mut self, channel: ChannelId, session: &mut Session) -> Result<()> {
        self.start(channel, None, session);
        Ok(())
    }

    async fn exec_request(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<()> {
        let cmd = String::from_utf8_lossy(data).into_owned();
        self.start(channel, Some(cmd), session);
        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        channel: ChannelId,
        name: &str,
        session: &mut Session,
    ) -> Result<()> {
        warn!("refused SSH subsystem {name:?}");
        let _ = session.channel_failure(channel);
        Ok(())
    }

    async fn data(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        _session: &mut Session,
    ) -> Result<()> {
        if let Some(tx) = self.channels.get(&channel).and_then(|c| c.stdin.as_ref()) {
            let _ = tx.send(data.to_vec());
        }
        Ok(())
    }

    async fn channel_eof(&mut self, channel: ChannelId, _session: &mut Session) -> Result<()> {
        if let Some(c) = self.channels.get_mut(&channel) {
            c.stdin = None;
        }
        Ok(())
    }

    async fn channel_close(&mut self, channel: ChannelId, _session: &mut Session) -> Result<()> {
        if let Some(mut c) = self.channels.remove(&channel) {
            c.stdin = None;
            c.channel = None;
        }
        Ok(())
    }

    async fn window_change_request(
        &mut self,
        channel: ChannelId,
        col_width: u32,
        row_height: u32,
        _pix_width: u32,
        _pix_height: u32,
        _session: &mut Session,
    ) -> Result<()> {
        if let Some(c) = self.channels.get_mut(&channel) {
            c.pty = Some((col_width.max(1), row_height.max(1)));
            let exec = c.exec_id.lock().unwrap().clone();
            if let Some(exec) = exec {
                let docker = self.state.docker.clone();
                tokio::spawn(async move {
                    texdojo_runner::resize_exec(
                        &docker,
                        &exec,
                        col_width.max(1),
                        row_height.max(1),
                    )
                    .await;
                });
            }
        }
        Ok(())
    }
}
