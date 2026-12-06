# HTTP API

All paths are under the base path (e.g. `/texdojo`). Every route except `/healthz` needs `Authorization: Bearer <token>`. Errors are JSON: `{"error": "..."}`.

| Method | Path | Does |
|---|---|---|
| GET | `/healthz` | `{"ok": true, "version": "..."}` (no auth) |
| POST | `/envs` | Create an environment. Body: `{"name", "engine"?, "main"?}`; engine is `lualatex` (default), `xelatex` or `pdflatex`; main defaults to `main.tex`. |
| GET | `/envs` | List environments |
| GET | `/envs/{id}` | Show one |
| DELETE | `/envs/{id}` | Destroy it and its files |
| GET | `/envs/{id}/files` | Manifest: `{"files": {"path": "sha256", ...}}` |
| PUT | `/envs/{id}/files` | Upload a gzipped tarball of files (regular files only, relative paths) |
| DELETE | `/envs/{id}/files` | Delete files. Body: `{"paths": [...]}` |
| POST | `/envs/{id}/compile` | Run latexmk in a fresh container. Body (optional): `{"main"?, "engine"?}`, which also updates the environment. Streams events. |
| POST | `/envs/{id}/exec` | Run an allowed program in a fresh container. Body: `{"cmd": ["kpsewhich", "lennylab.cls"]}`. Streams events. |
| GET | `/envs/{id}/output/{path}` | Fetch a file from the workspace (PDF, log, SyncTeX, ...) |
| GET | `/image` | Compile image state: `{"image", "present", "id", "created", "building", "class_repos"}` |
| POST | `/classes/sync` | Rebuild the compile image (re-clones class repos). Streams events. |

Busy environments (a compile, exec or upload in progress) answer `409`. While the compile image is missing or building, compile and exec answer `503`.

## Streamed events

Streaming routes answer `application/x-ndjson`: one JSON object per line.

```json
{"type":"log","stream":"stdout","text":"Latexmk: applying rule 'lualatex'...\n"}
{"type":"done","exit_code":0,"timed_out":false,"elapsed_ms":1234}
{"type":"error","message":"..."}
```

`exit_code` is `null` when the run was killed at the time limit. The workspace is mounted at `/work` in containers, so SyncTeX and log paths start with `/work/`.
