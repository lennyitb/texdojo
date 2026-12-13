-- Chat titles: a short title Claude suggests after a chat's first reply, or the one the
-- person gave it. Kept on every run of the chat (the runs of one session).

ALTER TABLE agent_runs ADD COLUMN title TEXT;
