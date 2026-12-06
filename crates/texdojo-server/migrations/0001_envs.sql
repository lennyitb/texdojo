CREATE TABLE envs (
    id               TEXT PRIMARY KEY NOT NULL,
    name             TEXT NOT NULL,
    engine           TEXT NOT NULL,
    main             TEXT NOT NULL,
    created_at       TEXT NOT NULL,
    last_compiled_at TEXT,
    last_exit_code   INTEGER
);
