CREATE TABLE calls (
    id TEXT PRIMARY KEY NOT NULL,
    started_at TEXT NOT NULL,
    ended_at TEXT,
    outcome TEXT NOT NULL CHECK (outcome IN ('active','completed','interrupted'))
);
CREATE TABLE recordings (name TEXT PRIMARY KEY NOT NULL, format TEXT NOT NULL, outcome TEXT NOT NULL);
