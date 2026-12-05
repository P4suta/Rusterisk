use rusterisk_api::RecordingIfExists;
use rusterisk_storage::{StorageError, Store};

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
