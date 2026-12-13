-- What a document is, from the [snippets] section of its texdojo.toml at the head:
-- 'document' (a normal LaTeX document) or 'snippets' (equations and figures, each its own small page).
ALTER TABLE documents ADD COLUMN kind TEXT NOT NULL DEFAULT 'document';
