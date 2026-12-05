INSERT INTO calls(sequence,id,channel,generation,started_at,started_order,ended_at,outcome)
    SELECT rowid,id,channel,generation,started_at,history_order(started_at),ended_at,outcome FROM previous_calls;
DROP TABLE previous_calls;
INSERT INTO recording_operations SELECT * FROM previous_operations;
DROP TABLE previous_operations;
INSERT INTO recordings(name,format,outcome) SELECT name,format,outcome FROM previous_recordings;
DROP TABLE previous_recordings;
