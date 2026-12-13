# Clash-resolution end-to-end test

`resolve.mjs` drives a running server through autosave (rolling commit, server-side merge of a
stale save) and a chat turn that clashes with the owner's edits: the resolve run, the merged
result, the recorded resolve turn, Undo resolution and the reviewed flag.

It needs no Claude credential: the server runs `fake-agentd.mjs` instead of agentd. Make a
toolchain folder holding it as `agentd.mjs`, a `node` binary and a `VERSION` file, then start
the server with

```sh
TEXDOJO_AGENT_TOOLCHAIN=/path/to/that/folder TEXDOJO_AGENT_NETWORK=<an internal docker network> \
TEXDOJO_TOKEN=testtoken-0123456789abcdef TEXDOJO_OWNER_NAME=Lenny TEXDOJO_SECRET_KEY=... texdojo-server
node tests/e2e/resolve.mjs
```

The fake reads `JSON {"file", "sleep", "edits": [[line, text], ...]}` messages: it waits, then
sets those lines. Given a resolve prompt, it keeps the main line's side of every clash.
The editor repo's `scripts/autosave-smoke.mjs` runs the same flow through the app.
