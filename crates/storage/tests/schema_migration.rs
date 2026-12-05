use rusqlite::Connection;
use rusterisk_storage::{StorageError, Store};

#[test]
fn a_standalone_writer_cannot_upgrade_a_running_released_server() -> Result<(), StorageError> {
    let root = tempfile::tempdir()?;
    let running = std::fs::File::create(root.path().join(".rusterisk.lock"))?;
    running.lock()?;
    let db = Connection::open(root.path().join("calls.sqlite3"))?;
    db.execute_batch(include_str!(
        "../src/migrations/create-call-and-recording-tables.sql"
    ))?;
    db.pragma_update(None, "user_version", 1)?;
    assert!(matches!(
        rusterisk_storage::Recorder::create(root.path(), "saved", 8000),
        Err(StorageError::InUse)
    ));
    assert_eq!(
        db.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        1
    );
    drop(running);
    drop(Store::open(root.path())?);
    rusterisk_storage::Recorder::create(root.path(), "saved", 8000)?.finish()?;
    Ok(())
}

#[test]
fn standalone_capture_leaves_a_stopped_released_store_for_explicit_upgrade(
) -> Result<(), StorageError> {
    let root = tempfile::tempdir()?;
    let recordings = root.path().join("recordings");
    std::fs::create_dir(&recordings)?;
    std::fs::write(recordings.join("saved.wav"), b"published audio")?;
    std::fs::write(recordings.join("unfinished.partial"), b"pending audio")?;
    let db = Connection::open(root.path().join("calls.sqlite3"))?;
    for sql in [
        include_str!("../src/migrations/create-call-and-recording-tables.sql"),
        include_str!("../src/migrations/identify-channel-generations.sql"),
        include_str!("../src/migrations/journal-recording-operations.sql"),
    ] {
        db.execute_batch(sql)?;
    }
    db.execute_batch("PRAGMA user_version=3; INSERT INTO calls(id,channel,generation,started_at,outcome) VALUES ('desk','desk','1','start','active')")?;
    assert!(matches!(
        rusterisk_storage::Recorder::create(root.path(), "saved", 8000),
        Err(StorageError::Exists)
    ));
    assert_eq!(
        db.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        3
    );
    for policy in [
        rusterisk_api::RecordingIfExists::Fail,
        rusterisk_api::RecordingIfExists::Overwrite,
        rusterisk_api::RecordingIfExists::Append,
    ] {
        assert!(matches!(
            rusterisk_storage::Recorder::create_with_policy(root.path(), "available", 8000, policy),
            Err(StorageError::RecoveryRequired)
        ));
    }
    assert_eq!(
        db.pragma_query_value(None, "journal_mode", |row| row.get::<_, String>(0))?,
        "delete"
    );
    assert_eq!(
        db.query_row("SELECT outcome FROM calls WHERE id='desk'", [], |row| {
            row.get::<_, String>(0)
        })?,
        "active"
    );
    assert_eq!(
        std::fs::read(recordings.join("saved.wav"))?,
        b"published audio"
    );
    assert_eq!(
        std::fs::read(recordings.join("unfinished.partial"))?,
        b"pending audio"
    );
    Ok(())
}

#[test]
fn conflicting_case_aliases_in_a_released_journal_roll_back_the_upgrade() -> Result<(), StorageError>
{
    let root = tempfile::tempdir()?;
    let recordings = root.path().join("recordings");
    std::fs::create_dir(&recordings)?;
    std::fs::write(recordings.join("probe"), [])?;
    if !recordings.join("PROBE").try_exists()? {
        return Ok(());
    }
    let db = Connection::open(root.path().join("calls.sqlite3"))?;
    db.execute_batch(include_str!(
        "../src/migrations/index-call-history-and-recording-publications.sql"
    ))?;
    db.execute_batch("PRAGMA user_version=4; INSERT INTO recording_operations(name,operation,phase) VALUES ('CLIP','create','writing'),('clip','overwrite','writing');")?;
    assert!(Store::open(root.path()).is_err());
    assert_eq!(
        db.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        4
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM recording_operations", [], |row| row
            .get::<_, u32>(
            0
        ))?,
        2
    );
    Ok(())
}

#[test]
fn an_unknown_schema_leaves_journal_mode_and_recordings_untouched() -> Result<(), StorageError> {
    let directory = tempfile::tempdir()?;
    let db = Connection::open(directory.path().join("calls.sqlite3"))?;
    db.execute("CREATE TABLE unrelated(value TEXT)", [])?;
    for version in [999, 0] {
        db.pragma_update(None, "user_version", version)?;
        assert!(matches!(
            Store::open(directory.path()),
            Err(StorageError::UnknownSchema)
        ));
        assert_eq!(
            db.pragma_query_value(None, "journal_mode", |row| row.get::<_, String>(0))?,
            "delete"
        );
        assert!(!directory.path().join("recordings").exists());
    }
    Ok(())
}

#[test]
fn every_released_format_converges_on_the_fresh_schema_and_preserves_existing_calls(
) -> Result<(), StorageError> {
    let migrations = [
        include_str!("../src/migrations/create-call-and-recording-tables.sql"),
        include_str!("../src/migrations/identify-channel-generations.sql"),
        include_str!("../src/migrations/journal-recording-operations.sql"),
    ];
    let mut expected = None;
    for version in 0..=migrations.len() {
        let directory = tempfile::tempdir()?;
        let db = Connection::open(directory.path().join("calls.sqlite3"))?;
        for sql in &migrations[..version] {
            db.execute_batch(sql)?;
        }
        if version == 1 {
            db.execute(
                "INSERT INTO calls (id,started_at,outcome) VALUES ('desk','legacy','completed')",
                [],
            )?;
        } else if version > 1 {
            db.execute("INSERT INTO calls (id,channel,generation,started_at,outcome) VALUES ('desk','line',?1,'legacy','completed')", [u64::MAX.to_string()])?;
        }
        db.pragma_update(None, "user_version", version as u32)?;
        let store = Store::open(directory.path())?;
        let mut schema =
            db.prepare("SELECT sql FROM sqlite_schema WHERE sql IS NOT NULL ORDER BY name")?;
        let schema = schema
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(expected.get_or_insert_with(|| schema.clone()), &schema);
        assert_eq!(
            db.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
            5
        );
        if version != 0 {
            let records = store.history_page(1, None)?.records;
            assert_eq!(records.len(), 1);
            assert_eq!(records[0].started_at, "legacy");
            let (channel, generation) = if version == 1 {
                ("desk", 0)
            } else {
                ("line", u64::MAX)
            };
            assert_eq!(records[0].channel, channel);
            assert_eq!(records[0].generation, generation);
        }
        let mut plan = db.prepare(
            "EXPLAIN QUERY PLAN UPDATE calls SET outcome='interrupted' WHERE outcome='active'",
        )?;
        let details = plan
            .query_map([], |row| row.get::<_, String>(3))?
            .collect::<Result<Vec<_>, _>>()?;
        assert!(details.iter().any(|detail| detail.contains("active_calls")));
    }
    Ok(())
}

#[test]
fn an_unsuccessful_upgrade_restores_the_tables_and_previous_version() -> Result<(), StorageError> {
    let dir = tempfile::tempdir()?;
    let db = Connection::open(dir.path().join("calls.sqlite3"))?;
    db.execute_batch(include_str!(
        "../src/migrations/create-call-and-recording-tables.sql"
    ))?;
    db.execute_batch(include_str!(
        "../src/migrations/identify-channel-generations.sql"
    ))?;
    db.execute_batch("INSERT INTO calls(id,channel,generation,started_at,outcome) VALUES ('bad','desk','-1','raw','active'); PRAGMA user_version=2")?;
    assert!(Store::open(dir.path()).is_err());
    assert_eq!(
        db.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        2
    );
    assert_eq!(
        db.query_row("SELECT generation FROM calls WHERE id='bad'", [], |row| row
            .get::<_, String>(0))?,
        "-1"
    );
    assert_eq!(db.query_row("SELECT count(*) FROM sqlite_master WHERE name IN ('recording_operations','previous_calls')", [], |row| row.get::<_,u32>(0))?, 0);
    Ok(())
}

#[test]
fn legacy_stages_are_imported_once_and_journal_recovery_preserves_the_bytes(
) -> Result<(), StorageError> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let recordings = root.join("recordings");
    std::fs::create_dir(&recordings)?;
    let fixture = tempfile::tempdir()?;
    let mut recorder = rusterisk_storage::Recorder::create(fixture.path(), "seed", 8000)?;
    recorder.write(rusterisk_media::Frame::new(&[2345; 160], 8000)?)?;
    let bytes = std::fs::read(recorder.finish()?)?;
    std::fs::write(recordings.join("old.partial"), &bytes)?;
    for _ in 0..2 {
        let _store = Store::open(root)?;
        assert_eq!(std::fs::read(recordings.join("old.wav"))?, bytes);
    }
    std::fs::write(recordings.join("unregistered.partial"), &bytes)?;
    drop(Store::open(root)?);
    assert!(recordings.join("unregistered.partial").is_file());
    assert!(!recordings.join("unregistered.wav").exists());
    Ok(())
}

#[test]
fn ambiguous_legacy_stages_keep_the_import_pending_until_the_conflict_is_resolved(
) -> Result<(), StorageError> {
    let root = tempfile::tempdir()?;
    let seed = tempfile::tempdir()?;
    let source = rusterisk_storage::Recorder::create(seed.path(), "example", 8000)?.finish()?;
    let files = root.path().join("recordings");
    std::fs::create_dir(&files)?;
    for name in ["clip.partial", "clip.replacement"] {
        std::fs::copy(&source, files.join(name))?;
    }
    assert!(matches!(
        Store::open(root.path()),
        Err(StorageError::InvalidState)
    ));
    let db = Connection::open(root.path().join("calls.sqlite3"))?;
    assert_eq!(
        db.query_row("SELECT count(*) FROM staging_import", [], |row| row
            .get::<_, u32>(0))?,
        1
    );
    assert!(
        files.join("clip.partial").try_exists()? && files.join("clip.replacement").try_exists()?
    );
    std::fs::remove_file(files.join("clip.replacement"))?;
    drop(Store::open(root.path())?);
    assert_eq!(
        std::fs::read(source)?,
        std::fs::read(files.join("clip.wav"))?
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM staging_import", [], |row| row
            .get::<_, u32>(0))?,
        0
    );
    Ok(())
}

#[test]
fn database_constraints_reject_invalid_generations_channels_and_journal_states(
) -> Result<(), StorageError> {
    let directory = tempfile::tempdir()?;
    let _store = Store::open(directory.path())?;
    let db = Connection::open(directory.path().join("calls.sqlite3"))?;
    for (channel, generation) in [
        ("", "0"),
        ("desk", "-1"),
        ("desk", "18446744073709551616"),
        ("desk", "00"),
        ("desk\0suffix", "1"),
        ("desk", "1\0suffix"),
    ] {
        assert!(db.execute("INSERT INTO calls(id,channel,generation,started_at,outcome) VALUES ('invalid',?1,?2,'start','active')", (channel,generation)).is_err());
    }
    assert!(db.execute("INSERT INTO calls(id,channel,generation,started_at,outcome) VALUES ('binary',X'61',X'31','start','active')", []).is_err());
    assert!(db.execute("INSERT INTO recording_operations(name,operation,phase) VALUES ('invalid','append','deleting')", []).is_err());
    Ok(())
}
