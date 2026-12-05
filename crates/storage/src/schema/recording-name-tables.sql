CREATE TABLE recordings (
    name TEXT COLLATE RECORDING_COLLATION PRIMARY KEY NOT NULL,
    format TEXT NOT NULL,
    outcome TEXT NOT NULL,
    generation TEXT NOT NULL DEFAULT (lower(hex(randomblob(16))))
);
CREATE TABLE recording_operations (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT COLLATE RECORDING_COLLATION NOT NULL UNIQUE,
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
