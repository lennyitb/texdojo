# TeX dojo

Compile each LaTeX document in its own throwaway Docker container, on your own server, from your editor.

- **Sterile per document, shared install.** Every compile starts a fresh container from one compile image (full TeX Live plus your fonts and classes). Only the document's own workspace is mounted, so nothing leaks between documents, and the TeX install lives once, in read-only image layers.
- **Feels local.** `texdojo build main.tex` uploads only changed files, streams the compile log, and drops the PDF, log and SyncTeX file next to your source. LaTeX Workshop in VS Code uses it as its build tool.
- **Your fonts and classes.** Font files and class repos are baked into a locally built image with LuaLaTeX's font cache prebuilt, so compiles of documents like [lennylab](https://github.com/lennyitb/lennylab) reports skip the font scan.
- **Locked down.** No network, read-only root, no capabilities, non-root, resource and time limits; no shell escape beyond TeX Live's restricted list.

## Pieces

| Crate | What |
|---|---|
| `crates/texdojo-server` | The server (axum, SQLite, bollard). Builds the compile image and runs compiles. |
| `crates/texdojo-cli` | The `texdojo` CLI used by you and by VS Code. |
| `crates/texdojo-runner` | Runs one hardened container; also the `texdojo-spike` dev tool that compiles a local folder directly. |
| `crates/texdojo-api` | Wire types shared by server and CLI. |

## Quick start

Server (any Linux host with Docker):

```sh
cp .env.example .env            # set TEXDOJO_TOKEN; put fonts in /srv/texdojo/fonts
docker compose up -d --build
```

Client:

```sh
texdojo login https://your.host/texdojo
cd my-report && texdojo build main.tex
```

- [Self-hosting](docs/self-hosting.md): configuration, fonts, nginx, security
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
