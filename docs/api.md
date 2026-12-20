# HTTP API

All paths are under the base path (e.g. `/texdojo`). Every route except `/healthz` needs `Authorization: Bearer <token>`: the owner's `TEXDOJO_TOKEN`, or an agent token (`tdj_...`) made with `texdojo agent add`. Errors are JSON: `{"error": "..."}`.

Agents only see the documents in their scope (others answer `404`). Routes marked **owner** answer `403` to agents. `{id}` accepts a document's id or its slug. Revisions (`rev`, `from`, `to`) accept a commit, a short commit, a tag, `main` or `HEAD`, and `~N` suffixes.

## Documents

| Method | Path | Does |
|---|---|---|
| GET | `/healthz` | `{"ok", "version"}` (no auth) |
| GET | `/whoami` | `{"id", "name", "kind", "documents", "ssh"}` |
| GET | `/documents` | List. Query: `q` (title/slug search), `tag`, `editor` (last editor's name), `archived=true` |
| POST | `/documents` | **owner.** Create. Body: `{"title", "slug"?, "engine"?, "main"?, "tags"?, "template"?}`; template is `article` (default), `snippets` (a snippet document, see below), `empty`, or another document to copy. `title` is the friendly name (lists, exported PDF name); `slug` is the short path name. Without a slug the server asks Claude for a short one (the caller's stored credential, else the owner's; `TEXDOJO_AI_SLUGS=0` turns this off) and falls back to one made from the title |
| GET | `/documents/{id}` | One document: head commit, tags, last edit and editor, last build and last good build, shell-escape state, SSH line |
| PATCH | `/documents/{id}` | **owner.** `{"title"?, "slug"?, "tags"?, "engine"?, "main"?, "archived"?}`. A new slug frees the old one; agent scopes that named the old slug are moved to the document's id. SSH logins and the git mirror's `{slug}` use the new one |
| DELETE | `/documents/{id}?confirm=<slug>` | **owner.** Delete for good. Only archived documents |
| GET | `/documents/{id}/files?rev=&since=` | `{"commit", "files": {"path": "<git blob id>"}}`; with `since` (a commit) also `"renamed": [[from, to]]` and `"deleted"` since then, renames found by similarity like `git diff -M` |
| POST | `/documents/{id}/files/ops` | **owner.** Rename, delete and create files as one commit on main: `{"ops": [{"op": "move", "from", "to"}, {"op": "delete", "path"}, {"op": "create", "path", "text"?}, {"op": "restore", "path", "rev"}], "update_refs"?: true, "main"?, "message"?}`. See [File operations](#file-operations) |
| PUT | `/documents/{id}/files` | **owner.** Sync: a gzipped tarball whose first entry is `.texdojo/sync.json` = `{"base", "delete": [...], "message"?, "autosave"?, "merge"?}`, then the changed files. Makes one commit → `{"written", "deleted", "commit", "committed", "merged", "rolled"}`. `409` if `base` isn't the current head (pull first), unless `merge` is set: then the upload is three-way merged with the head and only a same-line clash answers `409` (see [Autosave](#autosave)) |
| GET | `/documents/{id}/archive?rev=` | The files of a version as `.tar.gz` |
| GET | `/documents/{id}/versions?limit=&author=&rev=` | History: `[{"commit", "parents", "author", "agent", "session", "message", "time", "tags", "build", "has_pdf", "boards_only"}]`. `boards_only`: every file the commit changed is a snippet board (`.snippets/`) |
| GET | `/documents/{id}/diff?from=&to=` | Unified diff (text) |
| POST | `/documents/{id}/tags` | **owner.** `{"name", "rev"?}` |
| POST | `/documents/{id}/unwrap` | `{"path", "text", "from"?, "to"?}` → `{"text", "joined"}`: joins hard-wrapped prose lines in `text` (a `.tex` file's contents, saved or not) between lines `from` and `to` (1-based, inclusive; the whole text when left out), the owner's lines too, with the rules of the automatic unwrap, so the PDF doesn't change. Saves nothing. The editor's `:Unwrap` |
| POST | `/documents/{id}/restore` | **owner.** `{"rev"}`: new commit with that version's files |
| GET | `/documents/{id}/events` | The document's change feed, streamed until the client hangs up (see below) |

### File operations

`POST /documents/{id}/files/ops` applies its ops in order to the files at main's head (not to a client's copy, so a rename never carries stale text) and makes one commit, sealing any open autosave first. The answer is `{"commit", "committed", "renamed": [[from, to]], "deleted", "created", "main", "refs": [{"file", "count"}]}`.

- `restore` brings back a file or folder as it was at `rev` (for example `<commit>~1` to undo a delete); like `create`, it refuses a path that is taken.
- A path ending in `/` is a folder: `move` and `delete` act on every file under it. Moving onto an existing folder (or a `to` ending in `/`) puts the file or folder inside it.
- `409`, and nothing changes, when a source is missing, a target is taken, or a path is invalid or guarded: `texdojo.toml`, `texdojo.lock`, `.texdojo/` and `.snippets/` (boards have their own API).
- Renaming the main file moves the document's `main`. Deleting it is refused unless `main` names another `.tex` file that exists afterwards.
- Comment threads on a renamed file move with it; threads on a deleted file are kept with `"orphaned": true`.
- With `update_refs` (the default), `.tex`/`.sty`/`.cls` files that name a renamed file by its exact path in `\input`, `\include`, `\subfile`, `\includegraphics`, `\includepdf`, `\includesvg`, `\addbibresource`, `\bibliography`, `\lstinputlisting`, `\inputminted` or `\verbatiminput` (with or without the extension TeX would add) are rewritten in the same commit.
- MCP connections working on the document are told what moved at their next tool call.
- When the owner deletes a file that a chat turn edited, the owner's delete wins at the turn's merge; the merge commit names the dropped files. Renames on either side merge like `git merge` (rename detection), so edits to the old path land in the new one; this holds for stale autosaves too.

### Spelling

American English, checked by Aspell on the server (the `aspell` and `aspell-en` packages; without them every word passes and `available` is false). British spellings count as errors. A document's own words are in its `texdojo.toml` under `[spell] words = [...]`; each person's own words are in `<data dir>/spell/<identity>.txt`.

| Method | Path | Body → answer |
|---|---|---|
| POST | `/documents/{id}/spell/check` | `{"words": [...]}` (at most 5000) → `{"available", "unknown": [{"word", "british"?}]}`. `british` is the American spelling of a British one. The document's and the caller's own words pass |
| POST | `/documents/{id}/spell/suggest` | `{"word"}` → `{"suggestions": [...], "british"?}`, best first (Aspell's bad-spellers mode) |
| POST | `/documents/{id}/spell/ask` | `{"word", "sentence"}` → `{"word"}`: Claude Haiku's guess at the word meant, from the sentence, or `null` (no credential, no guess) |
| POST | `/documents/{id}/spell/words` | `{"word", "scope": "document" \| "personal", "remove"?}` → `{"scope", "words", "commit"?}`. A document word is a commit on main changing `texdojo.toml` |

Agents can't commit new misspellings to a `.tex` file's prose (lines they added; words already in the file pass). MCP `write_file` and `edit_file` refuse such an edit; an MCP `shell` call's changes stay uncommitted until they are fixed; a chat turn's agent is told after each edit and can't end its turn while some remain (it gives up after three tries). agentd asks the model gateway's `POST /texdojo/spell` with its run token.

### Autosave

The editor saves on its own a second or two after you pause. Each of those saves sets `"autosave": true`, and they fold into one rolling commit instead of hundreds:

- When the head is the document's open autosave commit, the next autosave replaces it (same parent, new files) rather than stacking a new commit. The message lists the files, e.g. `Edit intro.tex, method.tex (autosave)`, and the commit carries an `Autosave: true` trailer.
- The rolling commit is sealed, so the next autosave starts a new one, as soon as anything else could have seen it: a build of it, a tag on it, an agent or MCP session whose branch holds it, a manual save (which folds its own changes into the open commit first), any other commit on main, or 10 minutes after it started.
- `"merge": true` lets a save made from an older version land: the server three-way merges it with the head. The client must pull afterwards, since the head now holds changes its copy lacks. The CLI doesn't set it.

## Builds

| Method | Path | Does |
|---|---|---|
| POST | `/documents/{id}/builds` | Compile a version. Body (optional): `{"rev"?, "main"?, "engine"?}`. Streams events |
| GET | `/documents/{id}/builds/{bid}/log` | A running build's log so far, then the rest as it comes (the same ndjson events as the build's own stream); `404` once it has ended |
| GET | `/documents/{id}/builds` | Recent builds: commit, status (`running`, `ok`, `failed`, `timeout`, `error`), time, warnings, whether a PDF is kept |
| GET | `/documents/{id}/pdf?rev=` | The kept PDF of a version (tags and the last `TEXDOJO_PDF_KEEP` builds keep theirs). `Content-Disposition` names it after the friendly name, e.g. `Lab 8 - RC circuits.pdf` |
| GET | `/documents/{id}/output/{path}` | A file from the latest build's output folder (log, SyncTeX, aux; `{stem}.snippets.json` for a snippet document) |
| GET | `/documents/{id}/snippets?rev=` | A snippet document's build of a version: `{"commit", "snippets": [{"line", "end_line", "title", "page", "bbox", "offset", "errors"}], "errors"}` |
| GET | `/documents/{id}/snippets/pdf?rev=&page=` | The snippet build's cropped PDF, or with `page` only that snippet's page, named after its title |
| GET | `/documents/{id}/boards?rev=` | Snippet boards (`.snippets/<name>.tex`): name, path, link, snippet titles. See [boards.md](boards.md) |
| POST | `/documents/{id}/boards?dry_run=` | **owner** (unless `dry_run`). New board, empty or from a figure: `{"name"?, "label"?, "line"?, "end_line"?, "file"?, "empty"?}`. With `empty` and a figure, the board has no variants and builds only the Current tile (the editor's Edit in place); it is named `<figure>-live` |
| DELETE | `/documents/{id}/boards/{name}` | **owner.** Delete a board |
| POST | `/documents/{id}/boards/{name}/build?rev=` | Build a board with the document's preamble; ndjson events |
| GET | `/documents/{id}/boards/{name}/build?rev=` | A board's kept build (snippets as above, plus `current` and `notes`) |
| GET | `/documents/{id}/boards/{name}/pdf?rev=&page=` | Its cropped PDF, or one page |
| POST | `/documents/{id}/boards/{name}/promote` | **owner** (unless `dry_run`). `{"snippet", "force"?, "dry_run"?}`: put a variant into the linked figure; 409 if the figure changed since |
| POST | `/documents/{id}/exec` | Run an allowed program (`TEXDOJO_EXEC_ALLOW`) against the head, read-only. Body: `{"cmd": [...]}`. Streams events |
| POST | `/documents/{id}/approve` | **owner.** `{"approve": true\|false}` (default true): approve or revoke the shell escape `texdojo.toml` asks for |
| GET | `/documents/{id}/deps` | Packages in the head's `texdojo.toml`, the layer image and whether it's built |
| POST | `/documents/{id}/deps/apply` | Build the package layer now. Streams events |

### Snippet documents

A document whose `texdojo.toml` has a `[snippets]` section (`"kind": "snippets"` in its listing) is a snippet document. Its main file (`snippets.tex` from the `snippets` template) holds only snippets, each started by a `\snippet{title}` line (`\snippet[3in]{title}` sets a wider or narrower box) and ended by the next. Lines before the first snippet are shared setup; packages go in an optional `preamble.tex`. The server writes the document wrapper at build time:

```toml
[snippets]
class = "lennylab"   # TEXDOJO_SNIPPETS_CLASS, else the first class repo's name, else article
options = "11pt"
```

A build runs the engine once (no latexmk) and sets every snippet as its own page, cropped to its ink. One broken snippet does not fail the build: its errors are listed on that snippet. After a build the server keeps the next one warm: an engine in a container with the preamble already loaded, waiting for the body, so the next edit builds in well under a second when only the snippets changed. Any other file changing (the preamble, `texdojo.toml`, figures) makes the next build a cold one. A warm build left unused for 10 minutes is stopped; `TEXDOJO_SNIPPETS_WARM=0` turns them off.

Builds of one document run one at a time: a build asked for while another runs waits for it (up to 10 minutes) and says so in its log. A build of the same files as the last passing build reuses its PDF instead of compiling again. While the compile image is missing or building, builds answer `503`.

## Agent sessions

| Method | Path | Does |
|---|---|---|
| POST | `/documents/{id}/sessions` | Open (or reuse) the caller's session: a working copy on branch `session/<sid>` in its own container |
| GET | `/documents/{id}/sessions` | Sessions of a document |
| GET | `/sessions?status=` | Sessions you can see (`active`, `review`, `merged`, `closed`) |
| GET | `/sessions/{sid}` | One session |
| POST | `/sessions/{sid}/exec` | Run a command in the session container. Body: `{"cmd": [...]}`. Streams events |
| PUT | `/sessions/{sid}/files` | Upload a gzipped tarball into the working copy |
| GET | `/sessions/{sid}/archive` | The working copy as `.tar.gz` |
| POST | `/sessions/{sid}/save` | `{"message"?}`: commit the working copy on the session branch |
| POST | `/sessions/{sid}/end` | Save, merge back (fast-forward when main hasn't moved, else status `review`), remove the container |
| POST | `/sessions/{sid}/merge` | **owner.** Merge a `review` branch into main (`409` listing conflicting paths) |
| POST | `/sessions/{sid}/discard` | **owner.** Drop a session branch |

## Identities and keys (owner)

| Method | Path | Does |
|---|---|---|
| GET/POST | `/identities` | List; create an agent `{"name", "documents": ["slug" or "*"], "ssh_key"?}` → `{"identity", "token"}` (the token is shown once) |
| PATCH/DELETE | `/identities/{id}` | Change its documents; delete it (its sessions end) |
| POST | `/identities/{id}/token` | New token (the old one stops working) |
| GET/POST | `/keys` | List; add `{"public_key": "<OpenSSH public key>", "identity"?}` |
| DELETE | `/keys/{fingerprint}` | Remove a key |

## Claude agents

| Method | Path | Does |
|---|---|---|
| GET | `/agent/credentials` | **owner.** Your stored Claude credential, masked: `{"configured", "kind": "oauth"\|"api_key", "hint", "created_at", "last_used_at"}` |
| PUT | `/agent/credentials` | **owner.** Store `{"secret", "kind"?, "verify"?}`. The kind is detected from the prefix (`sk-ant-oat…` subscription token, `sk-ant-api…` API key); unless `verify` is `false`, a tiny request checks it first |
| DELETE | `/agent/credentials` | **owner.** Remove it |
| POST | `/agent/credentials/test` | **owner.** Check the stored credential → `{"ok", "kind", "status", "message"}` |

| POST | `/documents/{id}/agent/runs` | **owner.** Start a Claude run: `{"prompt", "model"?, "effort"?, "accept"?, "session"?, "limits"?: {"turns", "minutes", "tokens", "usd"}}` → 201 with the run. `session` is an open agent session id, `"new"` for a fresh one (one chat = one session), or left out to reuse the agent's session. `effort` is `low`, `medium`, `high`, `xhigh` or `max` (default: `TEXDOJO_AGENT_EFFORT`, else the model's own). `accept` is `"auto"` (default: each turn merges into main) or `"manual"` (turns stay on the session branch). Limits can only be lowered below the server's. Runs beyond `TEXDOJO_AGENT_MAX_RUNS` start as `queued` |
| GET | `/agent/runs?document=&status=&limit=` | Runs you can see, newest first. `status` takes a comma list |
| GET | `/agent/runs/{rid}` | One run: `{"id", "document", "slug", "session", "requested_by", "agent", "model", "effort", "accept", "status", "prompt", "title", "turns", "limits", "usage", "error", "started_at", "ended_at", "last_seq"}` |
| GET | `/agent/runs/{rid}/events?after=<seq>` | The run's events from after `seq` (or `Last-Event-ID`), then live until `done`. ndjson, or SSE with `Accept: text/event-stream` |
| POST | `/agent/runs/{rid}/messages` | `{"text"}`: steer. Joins the current turn if Claude is working → 202 `{"queued"}` |
| POST | `/agent/runs/{rid}/interrupt` | End the current turn; the run stays open for the next message |
| POST | `/agent/runs/{rid}/model` | `{"model"?, "effort"?}`: switch model or effort from the next request on |
| POST | `/agent/runs/{rid}/title` | `{"title"}`: renames the run's chat (every run of its session). `title` is otherwise set by Claude Haiku after the chat's first reply (`TEXDOJO_AI_TITLES`, on by default), and null until then |
| POST | `/agent/runs/{rid}/accept` | **owner.** `{"mode": "auto"\|"manual"}`. Switching to `auto` merges the turns waiting on the branch; if they clash with main, a resolve run starts in the chat |
| GET | `/agent/runs/{rid}/turns` | The run's turns: `[{"turn", "commit", "status": "branch"\|"merged"\|"conflict"\|"reverted", "main_commit", "at", "kind": "turn"\|"resolve", "resolves_main", "resolves_tip", "paths", "reviewed"}]` |
| POST | `/agent/runs/{rid}/turns/{n}/revert` | **owner.** Undo a merged turn on main as a new commit (`409` when later changes touch the same lines). An idle chat follows main. Undoing a resolve turn puts back the owner's text and drops the clashing change it carried in |
| POST | `/agent/runs/{rid}/turns/{n}/reviewed` | **owner.** Mark a resolve turn as looked at |
| POST | `/agent/runs/{rid}/stop` | End the run. What Claude changed is committed first |
| GET | `/agent/usage?since=` | Usage since an RFC 3339 time or `7d` (default 30 days): `{"since", "runs", "total", "by_requester", "by_document", "by_model"}`. Owners see everyone's |

Run statuses: `queued`, `starting`, `running`, then one of `done`, `stopped`, `limit` (a limit tripped), `failed`, `interrupted` (the server restarted under it). Usage is `{"calls", "input_tokens", "output_tokens", "cache_read_tokens", "cache_write_tokens", "web_searches", "cost_usd"}`, with cost at API prices whatever the credential.

Run events carry a sequence number, `{"seq", "type", ...}`:

| Type | Body |
|---|---|
| `status` | `{"status": "queued"\|"starting"\|"running", "session"?, "model"?, "resume"?}` |
| `user` | `{"text"}`: a prompt or message, as sent |
| `sdk` | `{"message"}`: a Claude Agent SDK message as-is (assistant text, tool calls, tool results, results) |
| `turn_end` | `{"subtype", "interrupted", "idle"}` |
| `commit` | `{"commit", "branch", "message"}`: the turn's work, committed on the session branch |
| `merge` | `{"status": "merged", "main", "fast_forward", "turns"}`, `{"status": "conflict", "paths"}`, `{"status": "deferred"}` (Claude is still working; merged after the turn), or `{"status": "error", "message"}` |
| `revert` | `{"turn", "main"}`: a turn was undone on main |
| `resolve` | A turn clashed with the owner's edits. On the clashing run: `{"status": "queued", "paths"}`, then, as it ends, `{"status": "started", "run", "attempt"}` naming the resolve run that took over. On the resolve run: `{"status": "started", "paths", "attempt", "main", "tip"}` first (its prompt is TeX dojo's, not a person's), then `{"status": "merged", "main", "turns"}` or `{"status": "failed", "paths", "message"}` (markers left). `{"status": "gave_up", "paths"}`: after two tries the turn waits for review. `{"status": "error", "message"}` |
| `build` | `{"status": "started"\|"ok"\|"failed"\|"timeout"\|"error"\|"skipped", "build_id", "commit", ...}` |
| `title` | `{"title"}`: the chat got a title (suggested after its first reply, or renamed) |
| `usage` | Usage so far |
| `limit` | `{"limit": "turns"\|"minutes"\|"tokens"\|"dollars"}` |
| `accepted`, `rejected`, `interrupted`, `model` | Acknowledgements from the harness |
| `stderr`, `error` | `{"text"}` / `{"message"}` |
| `done` | `{"status", "limit"}`: the last event |

In accept-edits mode (`"accept": "auto"`) each turn's commit merges into main right away: a fast-forward when main hasn't moved, else a merge commit, after which the session's `/work` is updated in place. Before each turn the chat also catches up with main, so Claude sees the owner's latest edits. Agent sessions still end in `review` if anything is left unmerged.

When a turn clashes with main (the owner edited the same lines during the turn), the same chat gets a **resolve run** as soon as the run ends (a new run in the same session, so it resumes the conversation): main is merged into `/work` with diff3 conflict markers (`<<<<<<< this chat`, `||||||| before both`, `=======`, `>>>>>>> your edits (main)`) in the clashing files, and Claude is asked to keep both intents, keep the owner's text where they contradict, remove the markers and build. The resolve turn's commit has main as its second parent, so it merges cleanly. It is recorded as a turn with `"kind": "resolve"` and `"reviewed": false`. If markers are left, the clashing files go back to Claude's version; after two tries the turn waits for review as before. A message sent mid-turn carries a note for Claude naming the files the owner changed on main since the turn began.

Agent containers don't call these. They reach only the model gateway (port 8790 on the internal `texdojo-agents` network), which accepts `POST /v1/messages` and `/v1/messages/count_tokens` with a per-run placeholder token and forwards them with the real credential.

## Volumes

A volume is a local folder the editor attaches read-only to a document, as a network drive. Every session and build container of the document sees it at `/volumes/<name>`. Nothing is copied when it attaches: the server's FUSE filesystem asks the editor for what is opened there, over a stream the editor keeps open, and caches the blocks it read (`TEXDOJO_VOLUME_CACHE_MB`) for as long as the file's size and modification time stay the same. Hidden files and `node_modules` are left out. Volumes are never committed. One whose editor has been disconnected for 3 minutes is ejected; until then reads fail and the editor reconnects. A failed build whose log names an ejected volume says so.

| Method | Path | Does |
|---|---|---|
| GET | `/documents/{id}/volumes` | `[{"name", "connected", "idle_secs"}]` |
| GET | `/documents/{id}/volumes/{name}/serve` | **owner.** Attach (or reconnect) for as long as this ndjson stream stays open. Lines: `{"op":"hello"}` first, `{"op":"ping"}` every 20 s, and requests `{"id","op":"stat"\|"list"\|"read","path"[,"offset","length"]}` with `path` relative to the folder (`""` is its top). `503` when the server can't mount FUSE |
| POST | `/documents/{id}/volumes/{name}/answers/{rid}` | **owner.** Answer request `rid`: for `stat` `{"kind":"file"\|"dir","size","mtime"}` (mtime in ms), for `list` `{"entries":[{"name","kind","size","mtime"}]}`, for `read` the bytes; or `?error=ENOENT` (`EACCES`, `ENOTDIR`, `EISDIR`, `EIO`) |
| DELETE | `/documents/{id}/volumes/{name}` | **owner.** Eject |

## MCP

`POST /mcp` is the [MCP endpoint](mcp.md) (Streamable HTTP, JSON responses). It takes the owner token, an agent token or an OAuth access token, and answers `401` with a `WWW-Authenticate` pointer to `/.well-known/oauth-protected-resource/mcp` otherwise. OAuth lives at `/.well-known/oauth-authorization-server`, `/oauth/register`, `/oauth/authorize`, `/oauth/token` and `/oauth/revoke`.

| Method | Path | Does |
|---|---|---|
| GET | `/mcp/connections` | **owner.** Approved connections: id, identity, app, created, last used, revoked |
| DELETE | `/mcp/connections/{id or name}` | **owner.** Revoke one connection, or every connection of that name |

## Server

| Method | Path | Does |
|---|---|---|
| GET | `/image` | Compile image state |
| POST | `/classes/sync` | **owner.** Rebuild the compile image (re-clones class repos). Streams events |
| GET | `/packages/usage` | Which extra packages documents use, and the layer images on disk |
| GET | `/backups/status` | Snapshot and mirror state, with `warnings` (no good snapshot in 36 hours, failed drill, mirror behind) |
| POST | `/backups/run`, `/backups/drill` | **owner.** Snapshot now; restore the latest snapshot into scratch space and verify it. Stream events |

## Streamed events

Streaming routes answer `application/x-ndjson`: one JSON object per line.

```json
{"type":"started","build_id":"...","commit":"..."}
{"type":"log","stream":"stdout","text":"Latexmk: applying rule 'lualatex'...\n"}
{"type":"done","exit_code":0,"timed_out":false,"elapsed_ms":1234}
{"type":"error","message":"..."}
```

`exit_code` is `null` when the run was killed at the time limit. Builds see the version's files read-only at `/work` and write to `/build`, so SyncTeX and log paths start with `/work/` (the CLI rewrites them to local paths).

### Change feed

`GET /documents/{id}/events` tells a client (the editor) that the document changed, whoever changed it: a save, the CLI, an MCP tool call, an accepted agent turn, a restore. It opens with the current head, so a client that reconnects learns what it missed, then sends:

```json
{"type":"head","commit":"<new tip of main>","editor":"claude-ai"}
{"type":"build","build_id":"...","commit":"...","status":"running","by":{"name":"claude-code","agent":true,"session":"..."},"on_main":true}
{"type":"build","build_id":"...","commit":"...","status":"failed","by":{...},"on_main":true,"error":"Undefined control sequence. (main.tex:12)"}
{"type":"view","by":{"name":"claude-code","agent":true},"commit":"...","page":4}
{"type":"keepalive"}
```

`head` comes whenever main moves (`editor` is the identity that moved it, left out when unknown). `build` comes when any build of the document starts (`running`) and when it ends, `status` as in the builds list. `by` says who started it: `name` (an identity), `agent` (Claude: a chat, an MCP connection, an agent's SSH session), `auto` (TeX dojo built an agent's work when it went quiet), `session` and `run` (the chat it came from). `on_main` is false for a chat turn still on its own branch. `error` is the first TeX error of a build that did not pass. `view` comes when Claude looks at a page (`view_pdf`, `texdojo view`), or at a board's snippet (`board`, `snippet`). `keepalive` comes after 20 s of quiet, and the server checks the head again then, so a move it missed still shows up.
