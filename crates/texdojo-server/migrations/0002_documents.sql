-- Documents replace environments: each is a git repo; builds, sessions and
-- package layers hang off it.

CREATE TABLE documents (
    id                    TEXT PRIMARY KEY NOT NULL,
    slug                  TEXT NOT NULL UNIQUE,
    title                 TEXT NOT NULL,
    tags                  TEXT NOT NULL DEFAULT '[]',
    engine                TEXT NOT NULL,
    main                  TEXT NOT NULL,
    head                  TEXT,
    manifest_hash         TEXT NOT NULL DEFAULT '',
    packages              TEXT NOT NULL DEFAULT '[]',
    shell_escape_requested INTEGER NOT NULL DEFAULT 0,
    shell_escape_approved INTEGER NOT NULL DEFAULT 0,
    last_editor           TEXT,
    created_at            TEXT NOT NULL,
    updated_at            TEXT NOT NULL,
    archived              INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE builds (
    id          TEXT PRIMARY KEY NOT NULL,
    document_id TEXT NOT NULL,
    commit_sha  TEXT NOT NULL,
    status      TEXT NOT NULL,
    started_at  TEXT NOT NULL,
    duration_ms INTEGER,
    exit_code   INTEGER,
    warnings    INTEGER,
    pdf_path    TEXT
);
CREATE INDEX builds_doc ON builds (document_id, started_at);

CREATE TABLE identities (
    id          TEXT PRIMARY KEY NOT NULL,
    name        TEXT NOT NULL UNIQUE,
    kind        TEXT NOT NULL,
    token_hash  TEXT,
    documents   TEXT NOT NULL DEFAULT '[]',
    created_at  TEXT NOT NULL
);

CREATE TABLE ssh_keys (
    fingerprint TEXT PRIMARY KEY NOT NULL,
    identity_id TEXT NOT NULL,
    public_key  TEXT NOT NULL,
    algorithm   TEXT NOT NULL,
    comment     TEXT NOT NULL,
    added_at    TEXT NOT NULL
);

CREATE TABLE sessions (
    id             TEXT PRIMARY KEY NOT NULL,
    document_id    TEXT NOT NULL,
    identity_id    TEXT NOT NULL,
    branch         TEXT NOT NULL,
    base           TEXT NOT NULL,
    last_commit    TEXT,
    container_id   TEXT,
    image          TEXT,
    status         TEXT NOT NULL,
    started_at     TEXT NOT NULL,
    last_active_at TEXT NOT NULL,
    ended_at       TEXT,
    note           TEXT
);
CREATE INDEX sessions_doc ON sessions (document_id, status);

CREATE TABLE doc_images (
    image         TEXT PRIMARY KEY NOT NULL,
    manifest_hash TEXT NOT NULL,
    size_bytes    INTEGER,
    built_at      TEXT NOT NULL,
    last_used_at  TEXT NOT NULL
);

CREATE TABLE mirror_state (
    document_id     TEXT PRIMARY KEY NOT NULL,
    remote          TEXT NOT NULL,
    pushed_sha      TEXT,
    last_error      TEXT,
    last_attempt_at TEXT
);

CREATE TABLE backup_runs (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    kind        TEXT NOT NULL,
    started_at  TEXT NOT NULL,
    finished_at TEXT,
    ok          INTEGER NOT NULL DEFAULT 0,
    message     TEXT NOT NULL DEFAULT ''
);
