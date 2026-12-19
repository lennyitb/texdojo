# Self-hosting TeX dojo

TeX dojo needs a Linux host with Docker. The server runs in a container and starts one throwaway container per build or agent session, from a compile image it builds itself on that host (TeX Live + your fonts + your class repos). Every document is a git repository on the server.

## 1. Get the code and configure

```sh
git clone https://github.com/lennyitb/texdojo && cd texdojo
cp .env.example .env
openssl rand -hex 32          # paste into TEXDOJO_TOKEN in .env
```

Edit `.env`:

| Setting | What it does |
|---|---|
| `TEXDOJO_TOKEN` | Bearer token clients must send. Required, 16+ characters. |
| `TEXDOJO_HOME` | Host folder for `data/` (database, document repositories, builds) and `fonts/`. Default `/srv/texdojo`. |
| `TEXDOJO_OWNER_NAME`, `TEXDOJO_OWNER_EMAIL` | Author of commits made with `TEXDOJO_TOKEN`. |
| `TEXDOJO_BASE_PATH` | Sub-path when behind a reverse proxy, e.g. `/texdojo`. |
| `TEXDOJO_PORT` | Host address the server listens on. Default `127.0.0.1:8080`. |
| `TEXDOJO_CLASS_REPOS` | Git URLs of class repos baked into the image, e.g. `https://github.com/lennyitb/lennylab`. |
| `TEXDOJO_BASE_IMAGE` | TeX Live image to build on. Pin a year tag to keep documents stable. |
| `TEXDOJO_MAX_CONCURRENT`, `TEXDOJO_TIMEOUT_SECS`, `TEXDOJO_MEMORY_MB` | Compile limits. |
| `TEXDOJO_VOLUME_CACHE_MB` | Memory for blocks read from folders the editor attaches (256). |
| `TEXDOJO_PDF_KEEP` | PDFs kept per document besides tagged versions. Default 20. |
| `TEXDOJO_SSH_PORT`, `TEXDOJO_SSH_HOST` | SSH gateway port on the host (2222) and the host name shown in connect lines. |
| `TEXDOJO_SESSION_MEMORY_MB`, `TEXDOJO_SESSION_IDLE_MINS`, `TEXDOJO_MAX_SESSIONS` | Agent session limits. |
| `TEXDOJO_PUBLIC_URL`, `TEXDOJO_MCP` | Public URL with the base path, for OAuth (default: from the request's headers); `TEXDOJO_MCP=0` turns the [MCP endpoint](mcp.md) off. |
| `TEXDOJO_LAYER_MAX_MB` | Size cap of one document's package layer. Default 2048. |
| `TEXDOJO_BACKUP_AT`, `RESTIC_*`, `AWS_*` | Nightly snapshots; see [Backups](#6-backups). |
| `TEXDOJO_MIRROR_URL`, `TEXDOJO_MIRROR_KEY` | Optional git mirror; see [Backups](#6-backups). |

Further server settings (environment variables of the `texdojo` service): `TEXDOJO_CPUS` (2), `TEXDOJO_PIDS` (256), `TEXDOJO_TMP_MB` (512), `TEXDOJO_MAX_UPLOAD_MB` (256), `TEXDOJO_EXEC_ALLOW` (programs `texdojo exec` may run), `TEXDOJO_TEX_IMAGE` (tag of the compile image, `texdojo-tex:local`), `TEXDOJO_DOCKERFILE` (your own compile-image Dockerfile), `TEXDOJO_AUTO_BUILD` (build the image at startup when missing, default on), `TEXDOJO_SESSION_CPUS` (2), `TEXDOJO_SESSION_PIDS` (512), `TEXDOJO_SESSION_SAVE_MINS` (10), `TEXDOJO_LAYER_TIMEOUT_SECS` (1200), `TEXDOJO_CTAN_REPOSITORY` (tlmgr mirror for `[tex]` packages), `TEXDOJO_RESTIC_IMAGE` (`restic/restic:0.18.1`), `TEXDOJO_SSH_LISTEN` (`0.0.0.0:2222`, or `off`), `TEXDOJO_LOG` (log filter, e.g. `debug`).

## 2. Add fonts

Put font files (`.otf`, `.ttf`, `.ttc`) in `$TEXDOJO_HOME/fonts`. They go into the compile image, where LuaLaTeX and XeLaTeX find them by family name and by file name, and the image ships with LuaLaTeX's font cache already built.

Commercial fonts can't be redistributed, which is why the compile image is only ever built locally. **Never push `texdojo-tex:local` to a public registry.**

For lennylab (Minion Pro and Myriad Pro), copy the files from the Mac they're installed on:

```sh
# on the Mac: every Minion and Myriad file, whatever its capitalization
cd ~/Library/Fonts && scp $(ls | grep -iE '^(minion|myriad)') homelab:/srv/texdojo/fonts/
```

Font file names are case-sensitive on Linux; keep the names the class asks for (lennylab loads `MYRIADPRO-REGULAR.OTF` and `MinionPro-It.otf` by file name).

## 3. Start

```sh
sudo mkdir -p /srv/texdojo/fonts /srv/texdojo/data
docker compose up -d --build
docker compose logs -f texdojo     # the first start builds the compile image
```

The first start pulls TeX Live (about 5 GB) and builds the compile image, which takes a few minutes. Compiles return `503` until it's ready. `texdojo status` shows the image state.

After changing fonts or when a class repo has new commits:

```sh
texdojo classes sync          # rebuilds only the top layers; streams the build log
```

## 4. Put it behind nginx

TeX dojo speaks plain HTTP; let nginx handle TLS. For a sub-path (`TEXDOJO_BASE_PATH=/texdojo`):

```nginx
location /texdojo/ {
    proxy_pass http://127.0.0.1:8080;        # no trailing slash: keep the /texdojo prefix
    proxy_http_version 1.1;
    proxy_set_header Host $host;
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    proxy_set_header X-Forwarded-Proto $scheme;

    # Compile logs and image builds stream live.
    proxy_buffering off;
    proxy_request_buffering off;
    proxy_read_timeout 900s;

    # File uploads (match TEXDOJO_MAX_UPLOAD_MB).
    client_max_body_size 256m;
}
```

Streaming responses also send `X-Accel-Buffering: no`, so nginx passes them through live even if buffering is on elsewhere.

For the [MCP endpoint](mcp.md) under a sub-path, also send the root OAuth discovery paths to TeX dojo (the three `location ^~ /.well-known/...` lines in [mcp.md](mcp.md#reverse-proxy)).

## 5. Open the SSH port

Agents connect to the SSH gateway directly, not through nginx. Open `TEXDOJO_SSH_PORT` (2222) in the host's firewall and any router port forward. It accepts public keys only, for agents you registered with `texdojo agent add`, and only drops them into a session container. The host key is created on first start in `data/ssh_host_ed25519_key`; `texdojo status` shows its fingerprint.

## 6. Backups

Every document is a git repository under `data/documents/<id>/repo.git`; every push, agent save and restore is a commit. That protects against mistakes, not against losing the disk. For that, TeX dojo takes nightly [restic](https://restic.net) snapshots of the data folder (repositories, a consistent copy of the database, kept PDFs, agent working copies), at `TEXDOJO_BACKUP_AT` (UTC).

Restic is configured only through its own environment variables, so any restic backend works. An S3-compatible bucket (Backblaze B2, Wasabi, AWS, MinIO...) is the usual choice:

```sh
# .env
RESTIC_REPOSITORY=s3:https://s3.us-west-004.backblazeb2.com/my-texdojo-backups
RESTIC_PASSWORD=...            # openssl rand -hex 32; keep a copy outside this server
AWS_ACCESS_KEY_ID=...
AWS_SECRET_ACCESS_KEY=...
```

Other backends take their own variables (`B2_*`, `AZURE_*`, `GOOGLE_*`, `OS_*`, `RCLONE_*`); add them to the `texdojo` service's environment. The repository is created on the first run. Snapshots are pruned to 7 daily, 4 weekly and 12 monthly. Once a month the server restores the latest snapshot into scratch space and checks every repository and the database (a restore drill).

```sh
texdojo backup status     # last snapshot, last drill, warnings; exits 1 when something needs attention
texdojo backup run        # snapshot now
texdojo backup drill      # restore drill now
```

`texdojo backup status` warns when the last good snapshot is older than 36 hours.

**Restoring** onto a new host: install TeX dojo as above, then, with the same restic variables set,

```sh
docker compose stop texdojo
restic restore latest --target /tmp/restore
sudo rsync -a /tmp/restore/data/ /srv/texdojo/data/
sudo mv /srv/texdojo/data/.backup/texdojo.sqlite /srv/texdojo/data/texdojo.db
docker compose up -d
```

**Git mirror (optional, off by default).** Set `TEXDOJO_MIRROR_URL` to a URL template such as `git@github.com:you/{slug}.git` (`{id}` also works) and `TEXDOJO_MIRROR_KEY` to a deploy key file under `TEXDOJO_HOME` that may push there. After every commit the server pushes `main` and tags; failures are retried every 5 minutes and shown in `texdojo backup status`. The remote repositories must already exist.

## 7. Claude agents (optional)

TeX dojo can run Claude in a document's session container. The container never sees your credential: its only network route is the server's model gateway, which swaps a per-run placeholder token for the real one on the way to the Claude API and counts what each run uses.

```sh
# .env
TEXDOJO_SECRET_KEY=<openssl rand -hex 32>   # encrypts stored credentials; keep a copy
```

Then store a credential, from any machine with the CLI:

```sh
claude setup-token               # prints a long-lived claude.ai subscription token
texdojo agent login              # paste it (or a Console API key); it is checked, then stored
texdojo agent credential --test
```

A subscription token is for your own use: credentials are stored per person, so anyone else who runs agents logs in with their own. Per-run limits are the `TEXDOJO_AGENT_*` settings in `.env.example`.

Then `texdojo chat --doc <slug> "..."` starts a run (see [agents.md](agents.md#claude-runs)). The server image carries the agent toolchain (Node, the Claude Agent SDK and `agentd`, about 600 MB); the server copies it into `<data>/.texdojo/agent/<version>` and mounts it read-only into agent sessions, so the TeX image needs nothing extra.

## 8. Automatic updates (optional)

CI moves a `deploy` branch to each commit on `main` that passes its checks. A systemd timer on the server checks that branch every 2 minutes and, when it moved, fast-forwards the checkout and runs `docker compose up -d --build`. If the rebuild fails, it rolls the checkout back and restarts the previous version. Nothing reaches into the server: no SSH keys or secrets in GitHub.

```sh
cd ~/texdojo
# Edit TEXDOJO_REPO_DIR and ExecStart in the .service file if the checkout isn't /home/lenny/texdojo.
sudo cp deploy/texdojo-autodeploy.service deploy/texdojo-autodeploy.timer /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now texdojo-autodeploy.timer
journalctl -u texdojo-autodeploy -f        # watch updates
```

The checkout's owner must be able to `git fetch` without a prompt (an HTTPS credential helper or an SSH key without a passphrase; a read-only deploy key is enough). The updater refuses to touch a checkout with local commits or edits to tracked files; `.env` is untracked, so it's safe. Whatever lands on `main` and passes CI runs on the server, so keep `main` protected.

## Upgrading from the environment-based version

On first start, the new server turns each old environment into a document with the same id, keeping its files as the first commit, and moves the old folders to `data/envs-migrated/`. Folders linked with the old CLI keep working: the new CLI reads their `.texdojo/env.json`. Delete `data/envs-migrated/` once you're happy.

## Security notes

- Each build and session runs with no network, a read-only root filesystem, all capabilities dropped, `no-new-privileges`, a non-root user (`TEXDOJO_RUN_USER`, default `1000:1000`), and memory, CPU, PID and time limits. Builds see the version's files read-only plus an output folder; sessions see only their working copy.
- The server never follows paths an agent can write: it reads and writes session working copies through Docker's archive API, and commits from that.
- Shell escape is limited to TeX Live's restricted list unless a document asks for it in `texdojo.toml` and the owner approves it. `latexmkrc` files are ignored (they are Perl).
- Package layers are built from validated package names, without a shell, on a network that only reaches the allowlisted mirrors.
- The server talks to Docker through a socket proxy that allows only container, exec, image and build calls. Docker access is still root-equivalent on the host, so keep the owner token secret and the HTTP port private.
- Agent tokens are stored hashed. Agents can only open documents in their scope and can't change the main line except through a session merge.
- Claude credentials are encrypted at rest with `TEXDOJO_SECRET_KEY` and never enter a container. Agent containers sit on an internal network whose only peer is the model gateway, which accepts only `/v1/messages` calls carrying a live run's placeholder token and refuses them once the run hits its limits.
- The server runs as root inside its container so it can hand workspace files to the compile user.
- The server container has `/dev/fuse` and `CAP_SYS_ADMIN` so it can mount the filesystem that serves attached folders (`/volumes`), and its data folder is bound with shared propagation so the host sees that mount. Its folders are read-only and each document's containers see only that document's volumes. Drop those three lines from `docker-compose.yml` to turn attaching folders off; the server then runs without them. The host's mount holding `TEXDOJO_HOME` must be shared (systemd makes `/` shared); if it isn't, `docker compose up` says so.
