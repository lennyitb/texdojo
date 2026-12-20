//! The volume filesystem: a read-only FUSE mount at `<data>/.texdojo/volfs` whose
//! `<document>/<volume>/...` tree is served on demand by the editors that attached
//! the folders (see `volumes`). Each document's containers bind its folder at
//! `/volumes`; volumes attached later show up there at once, since the folder is
//! the filesystem.
//!
//! The server container must be allowed to mount it (`/dev/fuse`, `CAP_SYS_ADMIN`)
//! and its data folder must be bound with shared propagation, so the Docker host,
//! which makes the binds for compile and session containers, sees the mount. Where
//! the mount fails, attaching folders is turned off and `/volumes` stays empty.

/// The volume filesystem's folder, relative to the data folder.
pub const DIR: &str = ".texdojo/volfs";

#[cfg(target_os = "linux")]
pub use linux::start;

#[cfg(not(target_os = "linux"))]
pub fn start(_state: &crate::SharedState) -> anyhow::Result<()> {
    anyhow::bail!("attached folders need FUSE on Linux")
}

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::HashMap;
    use std::ffi::OsStr;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::SystemTime;

    use anyhow::{Context, Result};
    use fuser::{
        Config, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo,
        LockOwner, MountOption, OpenAccMode, OpenFlags, ReplyAttr, ReplyData, ReplyDirectory,
        ReplyEmpty, ReplyEntry, ReplyOpen, Request, SessionACL,
    };
    use tracing::info;

    use super::DIR;
    use crate::volumes::{skipped, valid_name, Hub, Stat, FRESH};
    use crate::SharedState;

    /// The mount lives as long as the server.
    static SESSION: OnceLock<Mutex<fuser::BackgroundSession>> = OnceLock::new();

    /// Where a node is: the top, a document, a volume, or something in a volume.
    #[derive(Clone, Debug, PartialEq, Eq, Hash)]
    enum Node {
        Root,
        Doc(String),
        Vol(String, String),
        In(String, String, String),
    }

    impl Node {
        fn child(&self, name: &str) -> Option<Node> {
            Some(match self {
                Node::Root => Node::Doc(name.to_string()),
                Node::Doc(d) => Node::Vol(d.clone(), name.to_string()),
                Node::Vol(d, v) => Node::In(d.clone(), v.clone(), name.to_string()),
                Node::In(d, v, p) => Node::In(d.clone(), v.clone(), format!("{p}/{name}")),
            })
        }
    }

    #[derive(Default)]
    struct Inodes {
        by_node: HashMap<Node, u64>,
        nodes: HashMap<u64, Node>,
        next: u64,
    }

    impl Inodes {
        fn ino(&mut self, n: &Node) -> u64 {
            if *n == Node::Root {
                return 1;
            }
            if let Some(i) = self.by_node.get(n) {
                return *i;
            }
            self.next = self.next.max(1) + 1;
            self.by_node.insert(n.clone(), self.next);
            self.nodes.insert(self.next, n.clone());
            self.next
        }
        fn node(&self, ino: u64) -> Option<Node> {
            if ino == 1 {
                return Some(Node::Root);
            }
            self.nodes.get(&ino).cloned()
        }
    }

    /// A folder's entries: inode, kind, name.
    type Listing = Vec<(u64, FileType, String)>;

    struct VolFs {
        hub: Arc<crate::volumes::Hub>,
        documents: PathBuf,
        rt: tokio::runtime::Handle,
        inodes: Arc<Mutex<Inodes>>,
        /// Open files: the size and time their reads are keyed by.
        files: Arc<Mutex<HashMap<u64, Stat>>>,
        /// Open folders: their entries, read when the listing starts.
        dirs: Arc<Mutex<HashMap<u64, Listing>>>,
        next_fh: AtomicU64,
    }

    fn attr(ino: u64, s: Stat) -> FileAttr {
        let t = s.modified();
        FileAttr {
            ino: INodeNo(ino),
            size: if s.dir { 0 } else { s.size },
            blocks: s.size.div_ceil(512),
            atime: t,
            mtime: t,
            ctime: t,
            crtime: t,
            kind: if s.dir {
                FileType::Directory
            } else {
                FileType::RegularFile
            },
            perm: if s.dir { 0o555 } else { 0o444 },
            nlink: if s.dir { 2 } else { 1 },
            uid: 0,
            gid: 0,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    fn dir_stat() -> Stat {
        Stat {
            dir: true,
            size: 0,
            mtime: SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
        }
    }

    fn errno(e: i32) -> Errno {
        Errno::from_i32(e)
    }

    /// What is at a node, from the hub for anything inside a volume.
    async fn stat_of(hub: &Hub, documents: &Path, n: &Node) -> Result<Stat, i32> {
        use crate::volumes::libc_errno::ENOENT;
        match n {
            Node::Root => Ok(dir_stat()),
            Node::Doc(d) => {
                if is_doc(d) && documents.join(d).is_dir() {
                    Ok(dir_stat())
                } else {
                    Err(ENOENT)
                }
            }
            Node::Vol(d, v) => {
                if hub.attached(d, v) {
                    Ok(dir_stat())
                } else {
                    Err(ENOENT)
                }
            }
            Node::In(d, v, p) => hub.stat(d, v, p).await,
        }
    }

    fn is_doc(name: &str) -> bool {
        !name.is_empty()
            && !name.starts_with('.')
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    }

    impl Filesystem for VolFs {
        fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
            let Some(name) = name.to_str() else {
                return reply.error(Errno::ENOENT);
            };
            let Some(p) = self.inodes.lock().unwrap().node(parent.0) else {
                return reply.error(Errno::ENOENT);
            };
            let bad = match &p {
                Node::Doc(_) => !valid_name(name),
                Node::Vol(..) | Node::In(..) => skipped(name),
                Node::Root => false,
            };
            let Some(n) = p.child(name).filter(|_| !bad) else {
                return reply.error(Errno::ENOENT);
            };
            let (hub, docs, inodes) = (
                self.hub.clone(),
                self.documents.clone(),
                self.inodes.clone(),
            );
            self.rt.spawn(async move {
                match stat_of(&hub, &docs, &n).await {
                    Ok(s) => {
                        let ino = inodes.lock().unwrap().ino(&n);
                        reply.entry(&FRESH, &attr(ino, s), Generation(0));
                    }
                    Err(e) => reply.error(errno(e)),
                }
            });
        }

        fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
            let Some(n) = self.inodes.lock().unwrap().node(ino.0) else {
                return reply.error(Errno::ENOENT);
            };
            let (hub, docs) = (self.hub.clone(), self.documents.clone());
            self.rt.spawn(async move {
                match stat_of(&hub, &docs, &n).await {
                    Ok(s) => reply.attr(&FRESH, &attr(ino.0, s)),
                    Err(e) => reply.error(errno(e)),
                }
            });
        }

        fn open(
            &self,
            _req: &Request,
            ino: INodeNo,
            flags: OpenFlags,
            _kill_suid_gid: bool,
            reply: ReplyOpen,
        ) {
            if flags.acc_mode() != OpenAccMode::O_RDONLY {
                return reply.error(Errno::EROFS);
            }
            let Some(n) = self.inodes.lock().unwrap().node(ino.0) else {
                return reply.error(Errno::ENOENT);
            };
            let Node::In(d, v, p) = n else {
                return reply.error(Errno::EISDIR);
            };
            let (hub, files) = (self.hub.clone(), self.files.clone());
            let fh = self.next_fh.fetch_add(1, Ordering::Relaxed);
            self.rt.spawn(async move {
                match hub.stat(&d, &v, &p).await {
                    Ok(s) if s.dir => reply.error(Errno::EISDIR),
                    Ok(s) => {
                        files.lock().unwrap().insert(fh, s);
                        reply.opened(FileHandle(fh), FopenFlags::empty());
                    }
                    Err(e) => reply.error(errno(e)),
                }
            });
        }

        fn read(
            &self,
            _req: &Request,
            ino: INodeNo,
            fh: FileHandle,
            offset: u64,
            size: u32,
            _flags: OpenFlags,
            _lock_owner: Option<LockOwner>,
            reply: ReplyData,
        ) {
            let Some(Node::In(d, v, p)) = self.inodes.lock().unwrap().node(ino.0) else {
                return reply.error(Errno::ENOENT);
            };
            let Some(s) = self.files.lock().unwrap().get(&fh.0).copied() else {
                return reply.error(Errno::EBADF);
            };
            let hub = self.hub.clone();
            self.rt.spawn(async move {
                match hub.read(&d, &v, &p, s, offset, size as u64).await {
                    Ok(data) => reply.data(&data),
                    Err(e) => reply.error(errno(e)),
                }
            });
        }

        fn release(
            &self,
            _req: &Request,
            _ino: INodeNo,
            fh: FileHandle,
            _flags: OpenFlags,
            _lock_owner: Option<LockOwner>,
            _flush: bool,
            reply: ReplyEmpty,
        ) {
            self.files.lock().unwrap().remove(&fh.0);
            reply.ok();
        }

        fn opendir(&self, _req: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
            let Some(n) = self.inodes.lock().unwrap().node(ino.0) else {
                return reply.error(Errno::ENOENT);
            };
            let fh = self.next_fh.fetch_add(1, Ordering::Relaxed);
            let (hub, inodes, dirs) = (self.hub.clone(), self.inodes.clone(), self.dirs.clone());
            self.rt.spawn(async move {
                let children: Result<Vec<(String, bool)>, i32> = match &n {
                    // documents don't see each other
                    Node::Root => Ok(Vec::new()),
                    Node::Doc(d) => Ok(hub.names(d).into_iter().map(|v| (v, true)).collect()),
                    Node::Vol(d, v) => hub
                        .list(d, v, "")
                        .await
                        .map(|l| l.into_iter().map(|(n, s)| (n, s.dir)).collect()),
                    Node::In(d, v, p) => hub
                        .list(d, v, p)
                        .await
                        .map(|l| l.into_iter().map(|(n, s)| (n, s.dir)).collect()),
                };
                match children {
                    Ok(children) => {
                        let mut inos = inodes.lock().unwrap();
                        let mut out = vec![
                            (ino.0, FileType::Directory, ".".to_string()),
                            (ino.0, FileType::Directory, "..".to_string()),
                        ];
                        for (name, dir) in children {
                            let Some(c) = n.child(&name) else { continue };
                            let kind = if dir {
                                FileType::Directory
                            } else {
                                FileType::RegularFile
                            };
                            out.push((inos.ino(&c), kind, name));
                        }
                        drop(inos);
                        dirs.lock().unwrap().insert(fh, out);
                        reply.opened(FileHandle(fh), FopenFlags::empty());
                    }
                    Err(e) => reply.error(errno(e)),
                }
            });
        }

        fn readdir(
            &self,
            _req: &Request,
            _ino: INodeNo,
            fh: FileHandle,
            offset: u64,
            mut reply: ReplyDirectory,
        ) {
            let dirs = self.dirs.lock().unwrap();
            let Some(entries) = dirs.get(&fh.0) else {
                return reply.error(Errno::EBADF);
            };
            for (i, (ino, kind, name)) in entries.iter().enumerate().skip(offset as usize) {
                if reply.add(INodeNo(*ino), (i + 1) as u64, *kind, name) {
                    break;
                }
            }
            reply.ok();
        }

        fn releasedir(
            &self,
            _req: &Request,
            _ino: INodeNo,
            fh: FileHandle,
            _flags: OpenFlags,
            reply: ReplyEmpty,
        ) {
            self.dirs.lock().unwrap().remove(&fh.0);
            reply.ok();
        }

        fn access(
            &self,
            _req: &Request,
            _ino: INodeNo,
            _mask: fuser::AccessFlags,
            reply: ReplyEmpty,
        ) {
            reply.ok();
        }
    }

    /// Takes down a mount a previous run of the server left behind (its process is gone,
    /// so it answers nothing).
    fn unmount_stale(dir: &Path) {
        let Ok(c) = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes()) else {
            return;
        };
        for _ in 0..8 {
            // SAFETY: a plain syscall on a NUL-terminated path.
            if unsafe { libc::umount2(c.as_ptr(), libc::MNT_DETACH) } != 0 {
                break;
            }
            info!(path = %dir.display(), "took down an old volume mount");
        }
    }

    /// Mounts the volume filesystem and tells the hub it is there.
    pub fn start(state: &SharedState) -> Result<()> {
        let dir = state.cfg.data_dir.join(DIR);
        unmount_stale(&dir);
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let fs = VolFs {
            hub: state.volumes.clone(),
            documents: state.cfg.data_dir.join("documents"),
            rt: tokio::runtime::Handle::current(),
            inodes: Default::default(),
            files: Default::default(),
            dirs: Default::default(),
            next_fh: AtomicU64::new(1),
        };
        let mut cfg = Config::default();
        cfg.mount_options = vec![
            MountOption::RO,
            MountOption::FSName("texdojo-volumes".into()),
            MountOption::Subtype("texdojo".into()),
            MountOption::DefaultPermissions,
        ];
        cfg.acl = SessionACL::All;
        cfg.n_threads = Some(2);
        let session = fuser::spawn_mount(fs, &dir, &cfg)
            .with_context(|| format!("mounting the volume filesystem at {}", dir.display()))?;
        let _ = SESSION.set(Mutex::new(session));
        state.volumes.set_mounted();
        info!(path = %dir.display(), "volume filesystem mounted");
        Ok(())
    }
}
