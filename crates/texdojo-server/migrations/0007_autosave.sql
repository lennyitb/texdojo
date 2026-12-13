-- The rolling autosave commit of each document: while nobody else has seen it,
-- the next autosave replaces it instead of stacking a new commit.
CREATE TABLE autosaves (
    document_id TEXT PRIMARY KEY NOT NULL,
    commit_sha  TEXT NOT NULL,
    since       TEXT NOT NULL,
    sealed      INTEGER NOT NULL DEFAULT 0
);

-- Resolve turns: when a chat's turn clashes with the owner's edits, the chat gets a
-- turn to resolve it. `kind` is 'turn' or 'resolve'; a resolve turn keeps the main
-- line it merged with (`resolves_main`), the chat's tip before it (`resolves_tip`),
-- the clashing paths, and whether the owner has looked at it.
ALTER TABLE agent_turns ADD COLUMN kind TEXT NOT NULL DEFAULT 'turn';
ALTER TABLE agent_turns ADD COLUMN resolves_main TEXT;
ALTER TABLE agent_turns ADD COLUMN resolves_tip TEXT;
ALTER TABLE agent_turns ADD COLUMN paths TEXT;
ALTER TABLE agent_turns ADD COLUMN reviewed INTEGER NOT NULL DEFAULT 1;
