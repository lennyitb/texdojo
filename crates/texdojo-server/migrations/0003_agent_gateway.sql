-- Claude credentials (encrypted with TEXDOJO_SECRET_KEY) and per-call usage
-- for the agent model gateway. Both are keyed by the person who asked, so a
-- second user later brings their own credential and gets their own counts.

CREATE TABLE agent_credentials (
    identity_id  TEXT PRIMARY KEY NOT NULL,
    kind         TEXT NOT NULL,
    secret       BLOB NOT NULL,
    hint         TEXT NOT NULL,
    created_at   TEXT NOT NULL,
    last_used_at TEXT
);

CREATE TABLE agent_usage (
    id                 INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id             TEXT NOT NULL,
    requester_id       TEXT NOT NULL,
    document_id        TEXT NOT NULL,
    model              TEXT NOT NULL,
    credential_kind    TEXT NOT NULL,
    status             INTEGER NOT NULL,
    input_tokens       INTEGER NOT NULL DEFAULT 0,
    output_tokens      INTEGER NOT NULL DEFAULT 0,
    cache_read_tokens  INTEGER NOT NULL DEFAULT 0,
    cache_write_tokens INTEGER NOT NULL DEFAULT 0,
    web_searches       INTEGER NOT NULL DEFAULT 0,
    cost_usd           REAL NOT NULL DEFAULT 0,
    at                 TEXT NOT NULL
);
CREATE INDEX agent_usage_run ON agent_usage (run_id);
CREATE INDEX agent_usage_at ON agent_usage (at, requester_id);
