INSERT OR IGNORE INTO recordings SELECT * FROM prior_recordings ORDER BY name COLLATE BINARY;
UPDATE recordings SET generation=lower(hex(randomblob(16))) WHERE name IN (
    SELECT name FROM prior_recordings GROUP BY name COLLATE RECORDING_COLLATION HAVING count(*)>1
);
DROP TABLE prior_recordings;

INSERT INTO recording_operations SELECT * FROM prior_operations;
UPDATE sqlite_sequence SET seq=max(seq,coalesce((SELECT seq FROM sqlite_sequence WHERE name='prior_operations'),0))
    WHERE name='recording_operations';
DROP TABLE prior_operations;
