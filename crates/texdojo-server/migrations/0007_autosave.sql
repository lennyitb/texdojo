-- The rolling autosave commit of each document: while nobody else has seen it,
-- the next autosave replaces it instead of stacking a new commit.
CREATE TABLE autosaves (
    document_id TEXT PRIMARY KEY NOT NULL,
    commit_sha  TEXT NOT NULL,
    since       TEXT NOT NULL,
    sealed      INTEGER NOT NULL DEFAULT 0
);
