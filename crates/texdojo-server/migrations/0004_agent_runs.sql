-- Agent runs: one Claude conversation inside a session. Sessions opened for
-- runs are flagged so their container joins the agent network and their
-- branch always waits for review.

ALTER TABLE sessions ADD COLUMN agent INTEGER NOT NULL DEFAULT 0;

CREATE TABLE agent_runs (
    id             TEXT PRIMARY KEY NOT NULL,
    document_id    TEXT NOT NULL,
    session_id     TEXT NOT NULL,
    requested_by   TEXT NOT NULL,
    identity_id    TEXT NOT NULL,
    model          TEXT NOT NULL,
    status         TEXT NOT NULL,
    prompt         TEXT NOT NULL,
    sdk_session_id TEXT,
    turns          INTEGER NOT NULL DEFAULT 0,
    limits         TEXT NOT NULL DEFAULT '{}',
    error          TEXT,
    started_at     TEXT NOT NULL,
    ended_at       TEXT
);
CREATE INDEX agent_runs_doc ON agent_runs (document_id, started_at);
CREATE INDEX agent_runs_session ON agent_runs (session_id, started_at);
