# Agents, sessions and packages

TeX dojo is also a sandbox for AI agents. An agent gets its own identity, a scope of documents, and a session: a private working copy of a document in its own container, on its own git branch. The main line only changes when the session ends and merges cleanly, or when you merge it after review.

## Give an agent access

```sh
texdojo agent add claude-1 --doc lab-report --key ~/agent_key.pub   # prints its token once
texdojo agent scope claude-1 --doc lab-report --doc thesis          # change what it may open ('*' = all)
texdojo agent token claude-1                                        # new token; the old one stops working
texdojo agent ls
texdojo agent rm claude-1                                           # its sessions end first
```

The agent can then connect over SSH (the paste-ready line is in `texdojo show` and `texdojo connect`):

```sh
ssh -p 2222 lab-report@lenny.zone
```

The username is the document's slug, and the key decides who is connecting. Or it can use the HTTP API with its token (`texdojo session open|exec|save|end`).

`texdojo ssh-config` writes `<slug>.texdojo` host entries into `~/.ssh/config`, so `ssh lab-report.texdojo` works too.

## Inside a session

The agent lands in `/work`, a copy of the document's head on branch `session/<id>`, as a non-root user, with no network, a read-only root filesystem, and memory, CPU and process limits. Everything in the compile image is there (TeX Live, fonts, classes, and the document's extra packages).

```sh
texdojo save -m "Rewrite the method section"   # commit /work on the session branch
texdojo status                                 # branch, base, last save
texdojo deps apply                             # rebuild the package layer after editing texdojo.toml
texdojo end                                    # save, merge back, close the session
texdojo help
```

Work is also saved every 10 minutes and when the session ends. A session with no connection ends after `TEXDOJO_SESSION_IDLE_MINS` (60).

When it ends, the branch is fast-forwarded into main if main hasn't moved since the session started. Otherwise it waits for you:

```sh
texdojo review                  # branches waiting for review
texdojo review diff <session>   # what the agent changed
texdojo review merge <session>  # three-way merge into main (stops on conflicts)
texdojo review discard <session>
```

Agent commits carry the agent as author plus `Agent:` and `Session:` trailers, so `texdojo log` shows who wrote what, and `texdojo log --author claude-1` filters by it.

Agents can't push to main directly, tag, restore, approve shell escape, manage identities, or see documents outside their scope.

## Extra packages: texdojo.toml

A document can ask for packages beyond the compile image:

```toml
[python]
packages = ["numpy", "matplotlib==3.9.2"]

[apt]
packages = ["gnuplot"]

[tex]
packages = ["some-ctan-package"]

[build]
shell_escape = true
```

The server builds a per-document layer on top of the compile image, keyed by a hash of the package list, so documents with the same list share one. Python packages go into a virtualenv on the `PATH`. Builds and sessions of that document use the layer; containers stay offline.

- Layers are built on an internal network whose only exit is the `pkgproxy` allowlist (Debian, PyPI, CTAN mirrors). Edit `docker/pkgproxy/squid.conf` to allow another mirror.
- A layer may add at most `TEXDOJO_LAYER_MAX_MB` (2048) and take at most `TEXDOJO_LAYER_TIMEOUT_SECS` (1200) to build.
- Unused layers are deleted nightly. `texdojo packages` shows which packages documents use, so common ones can move into the base image.

## Shell escape

`[build] shell_escape = true` only takes effect after the owner approves it:

```sh
texdojo approve lab-report          # or --revoke
```

Agents can request it in `texdojo.toml` but can't approve it. Turning it off clears the approval, so turning it back on needs a new one. Without approval, builds use TeX Live's restricted list and say so in the log.

## Your house style

Keep a style guide for Claude in a document with the short name `house-style`, in its `STYLE.md`: the look you want for documents, classes and one-off files. Claude chats in the editor get it in their instructions, and so does every MCP connection, so "in my usual style" means what the guide says. Edit the file to change it; the next chat or connection reads the new version. Guides over 24 KB are cut at a line break.

## Claude runs

The server can run Claude itself, inside a session, with the Claude Agent SDK. You chat; Claude edits `/work` with Claude Code's shell and file tools and the `texdojo` helper; every turn becomes a commit and a build.

```sh
texdojo agent login                         # paste a token from `claude setup-token` (or --api-key)
texdojo chat --doc lab-report "Tighten the abstract and fix the overfull boxes"
texdojo chat --session new --effort high "Redo figure 3 as a two-panel plot"   # a fresh chat
texdojo chat --manual "Try a shorter conclusion"   # keep turns on the branch for review
texdojo chat attach <run>                   # follow a run again, from the start
texdojo chat say <run> "Keep the second paragraph"
texdojo chat interrupt <run>                # end the current turn, keep the run
texdojo chat stop <run>                     # end the run
texdojo chat ls
texdojo agent usage --since 7d              # tokens and estimated cost by person, document, model
```

How it works:

- **The run's session.** A run opens (or reuses) a session for the agent identity `claude` on the document, marked as an agent session. `--session new` starts a fresh one, so a document can have many chats, each on its own branch. Its commits are authored by `claude`, with `Run:` and `On-behalf-of:` trailers beside `Agent:` and `Session:`. A later run in the same session resumes the conversation, even after a deploy.
- **Accept edits (default).** Each turn's commit merges into main as soon as the turn ends; pull to get it. If a turn conflicts with main it waits on the branch for review. Before each turn the chat catches up with main, so Claude sees your latest edits. A merged turn can be undone on its own as a new commit (`POST /agent/runs/<run>/turns/<n>/revert`).
- **Clashes resolve themselves.** If you edited the same lines while a turn ran, the chat gets a resolve run as soon as the turn ends (same conversation): your edits and its work meet in `/work` between conflict markers, and Claude keeps both where they fit and your text where they contradict. The result merges into main and is flagged for review. Undoing it (`POST /agent/runs/<run>/turns/<n>/revert`) puts your text back. After two failed tries the turn waits for review.
- **Manual mode.** With `--manual` (or `"accept": "manual"`) turns stay on the session branch. Switching a run to accept edits merges what is waiting. Claude's sessions always end in review if anything is left unmerged (`texdojo review`).
- **Building.** Inside a chat, `texdojo build` saves the working copy and compiles it with the server's real build (its own container and limits, the PDF the person sees), then prints the result and the TeX errors; the full log is at `/run/texdojo/build.log`. Claude is told to use it rather than compile in the session, where it shares memory with LuaLaTeX, and where the person can't see the build: every `texdojo build` shows in the editor's preview as it runs.
- **Looking at pages.** `texdojo view [page...] [--dpi N]` renders pages of the session's latest build (waiting for one that is still running) to `/run/texdojo/view/page-N.png`, which Claude opens with its Read tool; `texdojo board view <name> [snippet]` does the same for a board's tile. The editor marks the page Claude looked at and, with Follow Claude on, scrolls there. `texdojo view main.tex:412` (or a `\label`, or `figure 3`) renders the page that line landed on.
- **Finding pages.** `texdojo where <target>` says which page a line, range, `\label`, figure or table is on without rendering it, and `texdojo where` alone lists every figure and table with its page. After a passing `texdojo build`, the output lists the pages the changed lines landed on, the figures and tables that changed page and any change in page count. Lookups use the session's latest build (its SyncTeX and `.aux`, kept beside each kept PDF) and map line numbers from the working copy back to that build, so edits since don't skew them. Built for LuaLaTeX, where SyncTeX's word-space records carry the right line.
- **Waiting is Claude's call.** `texdojo build --no-wait` starts the build and returns. Claude is briefed to wait and look after changes that affect layout, and to skip the wait otherwise: the turn gets built when it ends anyway (reusing the PDF when Claude already built those files), and if a build Claude started without waiting fails, Claude gets a message in its turn, at most twice per message from you (between turns, or past that, the chat shows the failure with a Fix it button and nothing starts on its own). Neither the end-of-turn build nor the MCP quiet build ever prompts Claude. Chat sessions get `TEXDOJO_AGENT_MEMORY_MB` (1536) on top of the session memory for Claude itself, and commands may run in the foreground for 10 minutes.
- **Chats park when idle.** Only `TEXDOJO_MAX_SESSIONS` (4) session containers run at once. When a new chat needs room, or a chat sits idle for `TEXDOJO_SESSION_IDLE_MINS`, the least recently used idle chat is parked: its container stops, but its branch, files and conversation stay, and its next run starts it again. Chats are parked after a server restart too.
- **Effort.** `--effort low|medium|high|xhigh|max` (default `TEXDOJO_AGENT_EFFORT`, else the model's own). Model and effort can change mid-run.
- **Volumes.** The editor can attach a local folder read-only; it shows up at `/volumes/<name>` in every session and build container of the document and is never committed. It is a network drive: nothing is copied when it attaches, and each file is read from the person's computer when something opens it. It is ejected 3 minutes after the editor's connection drops.
- **The credential stays on the server.** Agent containers join only the internal `texdojo-agents` network, where the server's model gateway is the one thing to reach. The container holds a placeholder token that works only for that run; the gateway swaps in the real credential on the way to the Claude API. `WebFetch` is off; `WebSearch` runs on Anthropic's side (`TEXDOJO_AGENT_WEB_SEARCH=0` turns it off). Packages still come only from `texdojo.toml`.
- **Limits.** Per run: 100 turns, 60 minutes, 2M tokens (uncached input, cache writes and output), and $10 for API keys (`TEXDOJO_AGENT_MAX_*`). A run can ask for less, not more. A run that hits one stops cleanly and its work is committed. At most `TEXDOJO_AGENT_MAX_RUNS` (2) runs go at once; more wait in line.
- **Transcripts.** Every event of a run is kept in `agent/runs/<run>.ndjson` in the data folder, so clients can replay it. Transcripts of runs that ended more than `TEXDOJO_AGENT_TRANSCRIPT_DAYS` (90) days ago are removed; the runs and their usage stay. Runs that were going when the server stopped are marked `interrupted`; start a new run to carry on.

The API is in [api.md](api.md#claude-agents).
