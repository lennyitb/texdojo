# Self-hosting TeX dojo

TeX dojo needs a Linux host with Docker. The server runs in a container and starts one throwaway container per compile, from a compile image it builds itself on that host (TeX Live + your fonts + your class repos).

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
| `TEXDOJO_HOME` | Host folder for `data/` (database and workspaces) and `fonts/`. Default `/srv/texdojo`. |
| `TEXDOJO_BASE_PATH` | Sub-path when behind a reverse proxy, e.g. `/texdojo`. |
| `TEXDOJO_PORT` | Host address the server listens on. Default `127.0.0.1:8080`. |
| `TEXDOJO_CLASS_REPOS` | Git URLs of class repos baked into the image, e.g. `https://github.com/lennyitb/lennylab`. |
| `TEXDOJO_BASE_IMAGE` | TeX Live image to build on. Pin a year tag to keep documents stable. |
| `TEXDOJO_MAX_CONCURRENT`, `TEXDOJO_TIMEOUT_SECS`, `TEXDOJO_MEMORY_MB` | Compile limits. |

Further server settings (environment variables of the `texdojo` service): `TEXDOJO_CPUS` (2), `TEXDOJO_PIDS` (256), `TEXDOJO_TMP_MB` (512), `TEXDOJO_MAX_UPLOAD_MB` (256), `TEXDOJO_EXEC_ALLOW` (programs `texdojo exec` may run), `TEXDOJO_TEX_IMAGE` (tag of the compile image, `texdojo-tex:local`), `TEXDOJO_DOCKERFILE` (your own compile-image Dockerfile), `TEXDOJO_AUTO_BUILD` (build the image at startup when missing, default on), `TEXDOJO_LOG` (log filter, e.g. `debug`).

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

## Security notes

- Each compile runs with no network, a read-only root filesystem, all capabilities dropped, `no-new-privileges`, a non-root user (`TEXDOJO_RUN_USER`, default `1000:1000`), and memory, CPU, PID and time limits. Only the document's own workspace is mounted.
- Shell escape is limited to TeX Live's restricted list, and `latexmkrc` files are ignored (they are Perl).
- The server talks to Docker through a socket proxy that allows only container, image and build calls. Docker access is still root-equivalent on the host, so keep the token secret and the port private.
- The server runs as root inside its container so it can hand workspace files to the compile user.
