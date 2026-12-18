# MCP: TeX dojo in any Claude

TeX dojo is also an [MCP](https://modelcontextprotocol.io) server, so Claude in claude.ai (web, desktop, phone), Claude Code and other MCP clients can work on your documents directly: list and create them, read and edit files, run a shell in a document's sandbox, compile, look at pages, and read the history. Whichever chat you're in, the edits land in the same documents.

The endpoint is `<server>/mcp`, for example `https://lenny.zone/texdojo/mcp`. `texdojo mcp url` prints it.

## Connect

**claude.ai / Claude Desktop / Claude mobile.** Settings > Connectors > Add custom connector, and paste the URL. Leave the OAuth client ID and secret empty. A TeX dojo page opens and asks for your owner token (`TEXDOJO_TOKEN`) and a connection name (`claude-ai` by default). The connector then works on every device signed in to that account.

**Claude Code.**

```sh
claude mcp add --transport http --scope user texdojo https://lenny.zone/texdojo/mcp
```

Run `/mcp` in Claude Code to sign in. It's the same page, and its name defaults to `claude-code`. Or skip OAuth and give it an agent token: `claude mcp add ... --header "Authorization: Bearer tdj_..."` (from `texdojo agent add`).

## Tools

| Tool | What it does |
|---|---|
| `list_documents` | Slug, title, tags, last change and last build of every document the connection may open |
| `create_document` | A new document (`article`, `empty`, or a copy of another) |
| `list_files`, `read_file` | The working copy at `/work`, with build output. Text comes back with line numbers, and images as images |
| `write_file`, `edit_file` | Write a file, or replace one exact passage in it |
| `shell` | `bash -c` in the document's container: TeX Live, latexmk, Python, the document's packages, **no network**. 120 s by default, 600 s at most |
| `compile` | The server's real build (the PDF you see, live in the editor's preview), with the TeX errors. `wait: false` starts it and returns at once |
| `view_pdf` | A page of the connection's latest compile (or main's latest build) as an image, waiting for a compile still running. The editor marks the page. `at` ("main.tex:412", a `\label`, "figure 3") opens the page that is on |
| `locate` | Which page a line or range of a `.tex` file, a `\label`, a figure or table, or some words landed on, without rendering it; with no target, every figure and table with its number, label, source lines and page. Line numbers are the connection's working copy, mapped back to the build if it changed since. `compile`'s result also lists the pages the changed lines landed on and the figures and tables that moved |
| `history`, `diff` | Commits on main with their authors and builds, and diffs between revisions |

## How edits land

Each connection is an agent identity named after the connection, with `*` scope (it can open every document). It works in a session like an SSH agent's: a container on its own branch with a working copy at `/work`. The difference is the pace.

- **Before every call** the session catches up with main, so it sees what you and other chats changed.
- **After every call that changes files** the working copy is committed (author = the connection's name, `Via: MCP` trailer) and merged into main right away. A tool's answer says where the change went.
- **On a conflict**, when main changed the same lines during the call, the commit stays on the session branch and waits for `texdojo review`. Claude is told so and can fix it itself.
- **Builds follow the edits.** Once a connection's edits have been quiet for 15 s, main builds on its own, unless a build of that version already ran or is running, so your preview always catches up. If that build, or a compile Claude started without waiting, fails, the connection's next tool result starts with the error.
- Build output (`aux`, `log`, `pdf`, ...) and `.gitignore`d files are never committed.
- An MCP session ends after `TEXDOJO_SESSION_IDLE_MINS` without calls. When the server needs room for another session, it also ends MCP sessions that have been idle for over a minute. Nothing is lost, because everything was already merged.

Connections can't delete, restore, tag, approve shell escape, or manage identities. `create_document` is the one owner action they may take. A document a connection creates is added to its scope.

## Your house style

Keep a style guide for Claude in a document with the short name `house-style`, in its `STYLE.md`: the look you want for documents, classes and one-off files. Claude chats in the editor get it in their instructions, and so does every MCP connection, so "in my usual style" means what the guide says. Edit the file to change it; the next chat or connection reads the new version. Guides over 24 KB are cut at a line break.

## Manage connections

```sh
texdojo mcp ls                 # id, name, app, created, last used
texdojo mcp revoke claude-ai   # every connection with that name (or one id)
texdojo agent scope claude-ai --doc lab-report   # narrow what it may open
```

Revoking takes effect at once: its tokens stop working, and the app has to be approved again.

## Security

- Only the owner can approve a connection, because the consent page asks for `TEXDOJO_TOKEN`. After 10 wrong tokens in 10 minutes, the page stops checking for 10 minutes.
- OAuth 2.1: authorization code with PKCE (S256 only), dynamic client registration, exact redirect URI matching (loopback URIs on any port, for Claude Code). Access tokens last 1 hour. Refresh tokens last 30 days and rotate on every use. A refresh token that comes back after its replacement was issued revokes the whole connection. Tokens are stored only as SHA-256 hashes.
- The shell is the same sandbox as SSH sessions: a non-root user, a read-only root filesystem, no network, and memory, CPU and process limits. It can't reach the server, other documents or the host.
- `TEXDOJO_MCP=0` turns the endpoint and its OAuth server off.

## Reverse proxy

The MCP endpoint and OAuth pages live under the base path, so the usual `location /texdojo/` block already covers them. OAuth clients also look for discovery documents at the root of the domain (RFC 8414, RFC 9728), so send those three paths to TeX dojo too:

```nginx
location ^~ /.well-known/oauth-authorization-server/texdojo { proxy_pass http://127.0.0.1:8080; proxy_set_header Host $host; proxy_set_header X-Forwarded-Proto $scheme; }
location ^~ /.well-known/oauth-protected-resource/texdojo   { proxy_pass http://127.0.0.1:8080; proxy_set_header Host $host; proxy_set_header X-Forwarded-Proto $scheme; }
location ^~ /.well-known/openid-configuration/texdojo       { proxy_pass http://127.0.0.1:8080; proxy_set_header Host $host; proxy_set_header X-Forwarded-Proto $scheme; }
```

The server builds its public URL from the `Host` and `X-Forwarded-Proto` headers. Set `TEXDOJO_PUBLIC_URL` (e.g. `https://lenny.zone/texdojo`) to pin it.
