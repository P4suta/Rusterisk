CREATE TABLE calls (
    sequence INTEGER PRIMARY KEY AUTOINCREMENT,
    id TEXT NOT NULL UNIQUE,
    channel TEXT NOT NULL CHECK (
        typeof(channel)='text' AND instr(channel,char(0))=0 AND length(channel) BETWEEN 1 AND 128
        AND channel NOT IN ('.','..') AND channel NOT GLOB '*[^a-zA-Z0-9._-]*'
    ),
    generation TEXT NOT NULL CHECK (
        typeof(generation)='text' AND instr(generation,char(0))=0
        AND length(generation) BETWEEN 1 AND 20 AND generation NOT GLOB '*[^0-9]*'
        AND (generation = '0' OR substr(generation,1,1) <> '0')
        AND (length(generation) < 20 OR generation <= '18446744073709551615')
    ),
    started_at TEXT NOT NULL,
    started_order BLOB NOT NULL DEFAULT X'',
    ended_at TEXT,
    outcome TEXT NOT NULL CHECK (outcome IN ('active','completed','interrupted'))
);
CREATE INDEX active_calls ON calls(sequence) WHERE outcome='active';
CREATE INDEX calls_by_start ON calls(started_order DESC,id);
CREATE TABLE recording_operations (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL UNIQUE,
    operation TEXT NOT NULL,
    phase TEXT NOT NULL,
    source TEXT,
    final_bytes INTEGER CHECK (final_bytes BETWEEN 0 AND 1073741868),
    sample_rate INTEGER,
    CHECK ((operation IN ('create','overwrite','append','copy') AND phase IN ('writing','publishing','cancelling'))
        OR (operation='delete' AND phase='deleting')),
    CHECK ((operation='copy' AND (source IS NOT NULL OR phase='cancelling')) OR (operation<>'copy' AND source IS NULL)),
    CHECK (phase<>'publishing' OR (final_bytes IS NOT NULL AND (operation='copy' OR sample_rate IS NOT NULL)))
);
CREATE TABLE recordings (
    name TEXT PRIMARY KEY NOT NULL,
    format TEXT NOT NULL,
    outcome TEXT NOT NULL,
    generation TEXT NOT NULL DEFAULT (lower(hex(randomblob(16))))
);
CREATE TABLE staging_import (pending INTEGER PRIMARY KEY CHECK (pending=1));
INSERT INTO staging_import VALUES (1);
