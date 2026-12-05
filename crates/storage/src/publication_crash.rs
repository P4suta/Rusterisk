use super::*;
use rusterisk_api::RecordingIfExists;
use rusterisk_test_support::{accept, child_exit, Wait};
use std::net::{TcpListener, TcpStream};
use std::process::Command;

const ROOT: &str = "RUSTERISK_TEST_PUBLICATION_ROOT";
const PHASE: &str = "RUSTERISK_TEST_PUBLICATION_PHASE";

#[test]
fn a_failed_stage_directory_sync_preserves_the_previous_publication() -> Result<(), StorageError> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let store = Store::open(root)?;
    let mut original = store.prepare_recording("clip", 8000, RecordingIfExists::Fail)?;
    original.write(Frame::new(&[4321; 160], 8000)?)?;
    let path = original.finish()?;
    let expected = std::fs::read(&path)?;
    let generation = store.open_archive("clip")?.1;
    let failed = Recorder::stage(
        &store.connection,
        crate::recording_lease(root)?,
        root,
        "clip",
        8000,
        RecordingIfExists::Overwrite,
        |_| Err(StorageError::Io(std::io::ErrorKind::StorageFull.into())),
    );
    assert!(
        matches!(failed, Err(StorageError::Io(error)) if error.kind() == std::io::ErrorKind::StorageFull)
    );
    drop(store);
    let restarted = Store::open(root)?;
    assert_eq!(std::fs::read(path)?, expected);
    assert_eq!(restarted.open_archive("clip")?.1, generation);
    restarted
        .prepare_recording("clip", 8000, RecordingIfExists::Overwrite)?
        .cancel()?;
    Ok(())
}

fn pause_at_phase() -> Result<(), StorageError> {
    let address = std::env::var("RUSTERISK_TEST_PUBLICATION_CALLBACK")
        .map_err(|_| StorageError::InvalidState)?;
    let mut callback = TcpStream::connect(address)?;
    callback.set_read_timeout(Some(Wait::Ready.duration()))?;
    callback.read_exact(&mut [0])?;
    Err(StorageError::InvalidState)
}

#[test]
fn stop_at_recording_phase() -> Result<(), StorageError> {
    let Some(root) = std::env::var_os(ROOT) else {
        return Ok(());
    };
    let root = Path::new(&root);
    let store = Store::open(root)?;
    let phase = std::env::var(PHASE).map_err(|_| StorageError::InvalidState)?;
    if phase == "intent" {
        journal::Operation::capture(&store.connection, root, "clip", RecordingIfExists::Fail)?;
        return pause_at_phase();
    }
    let mut recorder = Recorder::create(root, "clip", 8000)?;
    recorder.write(Frame::new(&[1234; 160], 8000)?)?;
    recorder.file.sync_all()?;
    match phase.as_str() {
        "writing" => return pause_at_phase(),
        "cancelling" => {
            recorder.operation.cancelling()?;
            return pause_at_phase();
        }
        "completed" | "deleting" => {
            recorder.finish()?;
            if phase == "deleting" {
                let mut store = store;
                journal::begin_deletion(&mut store.connection, &store.recordings, "clip", None)?;
            }
            return pause_at_phase();
        }
        "publishing" | "header" | "linked" | "renamed" => {}
        _ => return Err(StorageError::InvalidState),
    }
    recorder
        .operation
        .publishing(Some(recorder.rate), recorder.bytes)?;
    if phase == "publishing" {
        return pause_at_phase();
    }
    recorder.file.seek(SeekFrom::Start(0))?;
    recorder
        .file
        .write_all(&header(recorder.rate, recorder.bytes))?;
    recorder.file.sync_all()?;
    if phase == "header" {
        return pause_at_phase();
    }
    std::fs::hard_link(&recorder.path, recorder.path.with_extension("wav"))?;
    if phase == "renamed" {
        std::fs::remove_file(&recorder.path)?;
        journal::sync_directory(&store.recordings)?;
    }
    pause_at_phase()
}

#[test]
fn killing_a_writer_at_each_publication_step_preserves_audio_across_two_restarts(
) -> Result<(), StorageError> {
    use rusqlite::OptionalExtension;
    let fixture = tempfile::tempdir()?;
    let mut reference = Recorder::create(fixture.path(), "reference", 8000)?;
    reference.write(Frame::new(&[1234; 160], 8000)?)?;
    let expected = std::fs::read(reference.finish()?)?;
    for (phase, outcome) in [
        ("intent", None),
        ("writing", Some("interrupted")),
        ("publishing", Some("completed")),
        ("header", Some("completed")),
        ("linked", Some("completed")),
        ("renamed", Some("completed")),
        ("completed", Some("completed")),
        ("cancelling", None),
        ("deleting", None),
    ] {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let mut child = Command::new(std::env::current_exe()?)
            .args(["--exact", "publication_crash::stop_at_recording_phase"])
            .env(ROOT, root)
            .env(PHASE, phase)
            .env(
                "RUSTERISK_TEST_PUBLICATION_CALLBACK",
                listener.local_addr()?.to_string(),
            )
            .spawn()?;
        let ready = accept(&listener, Wait::Ready);
        let killed = child.kill();
        let status = child_exit(&mut child, Wait::Ready)?;
        let _callback = ready.map_err(|error| {
            std::io::Error::other(format!("Writer did not reach {phase}: {error}"))
        })?;
        killed?;
        assert!(!status.success());
        let mut generation = None;
        for _ in 0..2 {
            let store = Store::open(root)?;
            let row: Option<String> = store
                .connection
                .query_row(
                    "SELECT outcome FROM recordings WHERE name='clip'",
                    [],
                    |row| row.get(0),
                )
                .optional()?;
            assert_eq!(row.as_deref(), outcome, "{phase}");
            let wav = store.recordings.join("clip.wav");
            assert_eq!(wav.try_exists()?, outcome.is_some(), "{phase}");
            if outcome.is_some() {
                assert_eq!(std::fs::read(&wav)?, expected, "{phase}");
                let (_, token) = store.open_archive("clip")?;
                assert_eq!(generation.get_or_insert(token.clone()), &token);
            }
            assert!(!wav.with_extension("partial").try_exists()?);
            assert_eq!(
                store.connection.query_row(
                    "SELECT count(*) FROM recording_operations",
                    [],
                    |row| row.get::<_, u32>(0)
                )?,
                0
            );
        }
    }
    Ok(())
}
