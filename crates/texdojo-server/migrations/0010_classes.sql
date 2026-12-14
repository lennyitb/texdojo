-- Class documents: their GitHub links, release requests from agents, and one-off
-- server tasks (the move of image-baked classes into class documents).

CREATE TABLE class_remotes (
    document_id TEXT PRIMARY KEY REFERENCES documents(id) ON DELETE CASCADE,
    repo        TEXT NOT NULL,          -- owner/name, or the URL for non-GitHub remotes
    url         TEXT NOT NULL,          -- https clone URL
    branch      TEXT NOT NULL DEFAULT 'main', -- the remote branch main follows
    state       TEXT NOT NULL DEFAULT 'syncing',
    detail      TEXT,
    remote_head TEXT,                   -- GitHub's main at the last fetch
    last_sync   TEXT,
    created_at  TEXT NOT NULL
);

CREATE TABLE release_requests (
    id           TEXT PRIMARY KEY,
    document_id  TEXT NOT NULL REFERENCES documents(id) ON DELETE CASCADE,
    version      TEXT NOT NULL,
    commit_sha   TEXT NOT NULL,
    requested_by TEXT NOT NULL,
    note         TEXT NOT NULL DEFAULT '',
    created_at   TEXT NOT NULL
);

CREATE TABLE server_tasks (
    name    TEXT PRIMARY KEY,
    done_at TEXT NOT NULL
);
