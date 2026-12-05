CREATE TABLE recording_name_comparison (
    singleton INTEGER PRIMARY KEY CHECK (singleton=1),
    case_sensitive INTEGER NOT NULL CHECK (case_sensitive IN (0,1))
);
INSERT INTO recording_name_comparison VALUES (1,1);
