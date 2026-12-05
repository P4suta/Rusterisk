use rusterisk_api::RecordingIfExists;
use rusterisk_storage::{StorageError, Store};

#[test]
fn upgrading_saved_case_variants_preserves_only_unambiguous_generations() -> Result<(), StorageError>
{
    let root = tempfile::tempdir()?;
    let recordings = root.path().join("recordings");
    std::fs::create_dir(&recordings)?;
    let seed = tempfile::tempdir()?;
    let wave = rusterisk_storage::Recorder::create(seed.path(), "seed", 8000)?.finish()?;
    for name in ["clip.wav", "CLIP.wav", "solo.wav"] {
        std::fs::copy(&wave, recordings.join(name))?;
    }
    let db = rusqlite::Connection::open(root.path().join("calls.sqlite3"))?;
    db.execute_batch(include_str!(
        "../src/migrations/index-call-history-and-recording-publications.sql"
    ))?;
    db.pragma_update(None, "user_version", 4)?;
    let first = "1".repeat(32);
    let second = "2".repeat(32);
    let solo = "3".repeat(32);
    for (name, token) in [("clip", &first), ("CLIP", &second), ("solo", &solo)] {
        db.execute("INSERT INTO recordings(name,format,outcome,generation) VALUES (?1,'wav','completed',?2)", (name, token))?;
    }
    let mut store = Store::open(root.path())?;
    assert_eq!(store.open_archive("solo")?.1, solo);
    if recordings.join("cLiP.wav").try_exists()? {
        let now = store.open_archive("clip")?.1;
        assert_eq!(store.open_archive("CLIP")?.1, now);
        for token in [first, second] {
            assert_ne!(token, now);
            assert!(matches!(
                store.release_archive("clip", &token),
                Err(StorageError::Precondition)
            ));
        }
    } else {
        assert_eq!(store.open_archive("clip")?.1, first);
        assert_eq!(store.open_archive("CLIP")?.1, second);
    }
    Ok(())
}

#[test]
fn conditional_release_follows_the_recording_directorys_case_rules() -> Result<(), StorageError> {
    let directory = tempfile::tempdir()?;
    let store = Store::open(directory.path())?;
    store
        .prepare_recording("clip", 8000, RecordingIfExists::Fail)?
        .finish()?;
    let aliases = directory.path().join("recordings/CLIP.wav").try_exists()?;
    if !aliases {
        store
            .prepare_recording("CLIP", 8000, RecordingIfExists::Fail)?
            .finish()?;
    }
    let (_, upper) = store.open_archive("CLIP")?;
    let (_, lower) = store.open_archive("clip")?;
    assert_eq!(upper == lower, aliases);
    store
        .prepare_recording("clip", 8000, RecordingIfExists::Overwrite)?
        .finish()?;
    drop(store);
    let mut store = Store::open(directory.path())?;
    if aliases {
        assert!(matches!(
            store.release_archive("CLIP", &upper),
            Err(StorageError::Precondition)
        ));
        assert_eq!(store.open_archive("CLIP")?.1, store.open_archive("clip")?.1);
    } else {
        store.release_archive("CLIP", &upper)?;
        assert!(matches!(
            store.recording("CLIP"),
            Err(StorageError::NotFound)
        ));
    }
    assert!(store.recording("clip").is_ok());
    Ok(())
}

#[test]
fn a_conditional_release_protects_identical_audio_published_again_under_the_same_name(
) -> Result<(), StorageError> {
    let directory = tempfile::tempdir()?;
    let mut store = Store::open(directory.path())?;
    store
        .prepare_recording("call", 8000, RecordingIfExists::Fail)?
        .finish()?;
    let (_, first) = store.open_archive("call")?;
    store
        .prepare_recording("call", 8000, RecordingIfExists::Overwrite)?
        .finish()?;
    let (_, second) = store.open_archive("call")?;
    assert_ne!(first, second);
    assert!(matches!(
        store.release_archive("call", &first),
        Err(StorageError::Precondition)
    ));
    drop(store);
    store = Store::open(directory.path())?;
    assert_eq!(store.open_archive("call")?.1, second);
    store.release_archive("call", &second)?;
    assert!(matches!(
        store.recording("call"),
        Err(StorageError::NotFound)
    ));
    Ok(())
}
