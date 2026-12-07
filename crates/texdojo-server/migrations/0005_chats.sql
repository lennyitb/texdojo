-- Chats: a run records its effort and whether its turns merge into main on
-- their own, and every turn's commit is kept with where it went.

ALTER TABLE agent_runs ADD COLUMN effort TEXT;
ALTER TABLE agent_runs ADD COLUMN accept TEXT NOT NULL DEFAULT 'manual';

CREATE TABLE agent_turns (
    run_id      TEXT NOT NULL,
    turn        INTEGER NOT NULL,
    session_id  TEXT NOT NULL,
    document_id TEXT NOT NULL,
    commit_sha  TEXT NOT NULL,
    status      TEXT NOT NULL,
    main_commit TEXT,
    at          TEXT NOT NULL,
    PRIMARY KEY (run_id, turn)
);
