# TeX dojo

A LaTeX server for one person and their AI agents. It is one half of a pair: the other is the [TeX dojo editor](https://github.com/lennyitb/texdojo-editor).

![The way of the TeX dojo: server and editor as yin and yang](docs/img/yinyang.svg)

- **A free-range space for AI agents.** Every document gets its own offline, locked-down container with a full TeX Live, your fonts and classes, and its own packages from a `texdojo.toml`. An agent can run anything there and break nothing that matters. Reach it by SSH (`ssh -p 2222 report@your.host`), through the [MCP connector](docs/mcp.md) in claude.ai or Claude Code, or from the editor.
- **A managed document library.** Each document is a git repository: every save is a version, with log, diff, tag and restore, and PDFs kept for tags and recent builds. Nightly restic backups go to any backend.
- **An agent harness that forgives mistakes.** Claude runs server-side in the document's sandbox, one commit per turn. Turns merge into main when nothing clashes and can be undone one by one; when your edits and Claude's collide, it resolves the clash in your favor and shows you what it did.

The [homepage](https://texdojo.lenny.zone) says the same in fewer words. Borrow any idea you like.

## Quick start

On any Linux host with Docker:

```sh
cp .env.example .env            # set TEXDOJO_TOKEN; put fonts in /srv/texdojo/fonts
docker compose up -d --build    # HTTP on 127.0.0.1:8080 (put nginx in front), SSH on 2222
```

Then from your machine:

```sh
texdojo login https://your.host/texdojo
texdojo new "My report" && cd my-report
texdojo build                   # push, compile, download the PDF
```

## Docs

- [Self-hosting](docs/self-hosting.md): configuration, fonts, nginx, SSH, backups, security
- [Agents](docs/agents.md): identities, SSH sessions, review, packages, shell escape
- [MCP](docs/mcp.md): use TeX dojo from claude.ai, Claude Desktop and Claude Code
- [Snippet boards](docs/boards.md): try variants of a figure next to the document
- [Document classes](docs/classes.md): write a class, try it on sample documents, sync it with GitHub, pin it in documents
- [VS Code](docs/vscode.md): the CLI as a LaTeX Workshop recipe
- [HTTP API](docs/api.md)

## Development

The server is Rust (axum, SQLite, bollard, libgit2, russh) in `crates/texdojo-server`; the CLI is `crates/texdojo-cli`.

```sh
cargo test
TEXDOJO_TOKEN=dev-token-0123456789 TEXDOJO_DATA_DIR=./data cargo run -p texdojo-server
cargo run -p texdojo-runner -- examples/hello     # compile a folder directly, no server
```

## License

MIT
