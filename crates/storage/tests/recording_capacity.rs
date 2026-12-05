use rusterisk_storage::{Recorder, StorageError, Store};

#[test]
fn restart_and_recording_admission_are_independent_of_retained_entries() -> Result<(), StorageError>
{
    let directory = tempfile::tempdir()?;
    drop(Store::open(directory.path())?);
    let recordings = directory.path().join("recordings");
    for index in 0..4097 {
        std::fs::write(recordings.join(format!("entry-{index}")), [])?;
    }
    let mut store = Store::open(directory.path())?;
    store.start_call("incoming", "2026-12-05T00:00:00Z")?;
    let mut recording =
        store.prepare_recording("received", 8000, rusterisk_api::RecordingIfExists::Fail)?;
    recording.write(rusterisk_media::Frame::new(&[1234; 160], 8000)?)?;
    recording.finish()?;
    assert_eq!(store.recordings()?.len(), 1);
    Ok(())
}

#[test]
fn restart_recovers_every_partial_recording_among_unrelated_files() -> Result<(), StorageError> {
    let directory = tempfile::tempdir()?;
    let recordings = directory.path().join("recordings");
    std::fs::create_dir(&recordings)?;
    for index in 0..4031 {
        std::fs::write(recordings.join(format!("entry-{index}")), [])?;
    }
    for index in 0..64 {
        let mut recording =
            Recorder::create(directory.path(), &format!("interrupted-{index}"), 8000)?;
        recording.write(rusterisk_media::Frame::new(&[1234; 160], 8000)?)?;
    }
    let store = Store::open(directory.path())?;
    assert_eq!(store.recordings()?.len(), 64);
    for index in 0..64 {
        assert!(!recordings
            .join(format!("interrupted-{index}.partial"))
            .exists());
        let mut reader = rusterisk_storage::WaveReader::open(
            &recordings.join(format!("interrupted-{index}.wav")),
        )?;
        assert_eq!(
            reader
                .read_frame()?
                .ok_or(StorageError::InvalidWave)?
                .samples(),
            [1234; 160]
        );
    }
    Ok(())
}

#[test]
fn retained_files_leave_staging_and_publication_available() -> Result<(), StorageError> {
    let directory = tempfile::tempdir()?;
    let recordings = directory.path().join("recordings");
    std::fs::create_dir(&recordings)?;
    for index in 0..4095 {
        std::fs::write(recordings.join(format!("entry-{index}")), [])?;
    }
    Recorder::create(directory.path(), "first", 8000)?.cancel()?;
    Recorder::create(directory.path(), "available", 8000)?.finish()?;
    let store = Store::open(directory.path())?;
    assert_eq!(store.recordings()?.len(), 1);
    Ok(())
}

#[test]
fn listing_skips_unrelated_entries_without_consuming_recording_capacity() -> Result<(), StorageError>
{
    let directory = tempfile::tempdir()?;
    let store = Store::open(directory.path())?;
    for index in 0..4097 {
        std::fs::write(
            directory
                .path()
                .join("recordings")
                .join(format!("entry-{index}")),
            [],
        )?;
    }
    assert!(store.recordings()?.is_empty());
    Ok(())
}
