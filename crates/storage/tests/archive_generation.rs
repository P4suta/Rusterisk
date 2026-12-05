use rusterisk_api::RecordingIfExists;
use rusterisk_storage::{StorageError, Store};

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
