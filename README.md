# TeX dojo

Versioned LaTeX documents, compiled in throwaway Docker containers on your own server, from your editor, and safe to hand to AI agents.

- **Sterile per document, shared install.** Every compile starts a fresh container from one compile image (full TeX Live plus your fonts and classes). Only the document's own workspace is mounted, so nothing leaks between documents, and the TeX install lives once, in read-only image layers.
- **Feels local.** `texdojo build main.tex` uploads only changed files, streams the compile log, and drops the PDF, log and SyncTeX file next to your source. LaTeX Workshop in VS Code uses it as its build tool.
- **Your fonts and classes.** Font files and class repos are baked into a locally built image with LuaLaTeX's font cache prebuilt, so compiles of documents like [lennylab](https://github.com/lennyitb/lennylab) reports skip the font scan.
- **Every change is a version.** Each document is a git repository on the server: `texdojo log`, `diff`, `tag`, `restore`, `pull`, and PDFs kept for tagged versions and recent builds.
- **A sandbox for agents.** Give an agent its own identity and an SSH line (`ssh -p 2222 report@your.host`). It works on its own branch in its own offline container; its work merges back when the main line hasn't moved, or waits for your review.
- **Per-document packages.** A `texdojo.toml` adds Python, Debian or CTAN packages as a cached layer, fetched only through an allowlisting proxy. Shell escape needs your approval.
- **Backed up.** Nightly restic snapshots to any backend (S3-compatible by default), monthly restore drills, and an optional git mirror.
- **Locked down.** No network, read-only root, no capabilities, non-root, resource and time limits.

## Pieces

| Crate | What |
|---|---|
| `crates/texdojo-server` | The server (axum, SQLite, bollard, libgit2, russh): documents, builds, sessions, SSH gateway, backups. |
| `crates/texdojo-cli` | The `texdojo` CLI used by you and by VS Code. |
| `crates/texdojo-runner` | Runs one hardened container; also the `texdojo-spike` dev tool that compiles a local folder directly. |
| `crates/texdojo-api` | Wire types shared by server and CLI. |

## Quick start

Server (any Linux host with Docker):

```sh
cp .env.example .env            # set TEXDOJO_TOKEN (and restic settings); put fonts in /srv/texdojo/fonts
docker compose up -d --build    # HTTP on 127.0.0.1:8080 (put nginx in front), SSH on 2222
```

Client:

```sh
texdojo login https://your.host/texdojo
texdojo new "My report" && cd my-report
texdojo build                   # push, compile, download the PDF
```

- [Self-hosting](docs/self-hosting.md): configuration, fonts, nginx, SSH, backups, security
- [Agents](docs/agents.md): identities, SSH sessions, review, `texdojo.toml` packages, shell escape
- [MCP](docs/mcp.md): use TeX dojo from claude.ai, Claude Desktop and Claude Code (a shell in each document's sandbox)
- [VS Code](docs/vscode.md): installing the CLI and the LaTeX Workshop recipe
- [HTTP API](docs/api.md)

## Development

```sh
cargo test
TEXDOJO_TOKEN=dev-token-0123456789 TEXDOJO_DATA_DIR=./data cargo run -p texdojo-server
TEXDOJO_URL=http://127.0.0.1:8080 TEXDOJO_TOKEN=dev-token-0123456789 cargo run -p texdojo-cli -- build examples/hello/main.tex
cargo run -p texdojo-runner -- examples/hello     # compile directly in texlive/texlive, no server
```

## License

MIT
