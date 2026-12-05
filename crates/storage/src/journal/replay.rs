use super::{
    action::{Action, Phase},
    publish_catalog, unlink,
};
use crate::{header, read_header, recover, validate_name, StorageError, WaveReader, MAX_RECORDING};
use rusqlite::Connection;
use rusterisk_api::RecordingIfExists;
use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;

struct Pending {
    id: i64,
    name: String,
    operation: String,
    phase: String,
    rate: Option<u32>,
    bytes: Option<u32>,
}

fn read_pending(connection: &Connection) -> Result<Vec<Pending>, StorageError> {
    let mut query = connection.prepare("SELECT id,name,operation,phase,sample_rate,final_bytes FROM recording_operations ORDER BY id LIMIT 32")?;
    let rows = query
        .query_map([], |row| {
            Ok(Pending {
                id: row.get(0)?,
                name: row.get(1)?,
                operation: row.get(2)?,
                phase: row.get(3)?,
                rate: row.get(4)?,
                bytes: row.get(5)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

pub(crate) fn pending(connection: &mut Connection, directory: &Path) -> Result<(), StorageError> {
    loop {
        let rows = read_pending(connection)?;
        if rows.is_empty() {
            return Ok(());
        }
        for entry in rows {
            replay(connection, directory, entry)?;
        }
    }
}

fn replay(
    connection: &mut Connection,
    directory: &Path,
    entry: Pending,
) -> Result<(), StorageError> {
    validate_name(&entry.name)?;
    for extension in ["wav", "partial", "append", "replacement", "copying"] {
        match std::fs::symlink_metadata(directory.join(format!("{}.{extension}", entry.name))) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(StorageError::InvalidName)
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    let (extension, phase) = match Action::parse(&entry.operation, &entry.phase)? {
        Action::Delete => return unlink(connection, directory, &entry.name, entry.id),
        Action::Capture(policy, phase) => (
            match policy {
                RecordingIfExists::Fail => "partial",
                RecordingIfExists::Overwrite => "replacement",
                RecordingIfExists::Append => "append",
            },
            phase,
        ),
        Action::Copy(phase) => {
            let stage = directory.join(format!("{}.copying", entry.name));
            match phase {
                Phase::Writing | Phase::Cancelling => discard(connection, entry.id, &stage)?,
                Phase::Publishing => {
                    match publish_copy(&stage, entry.bytes.ok_or(StorageError::InvalidState)?) {
                        Ok(()) => publish_catalog(connection, entry.id, "completed")?,
                        Err(StorageError::Exists) => {
                            super::mark_cancelling(connection, entry.id)?;
                            discard(connection, entry.id, &stage)?;
                        }
                        Err(error) => return Err(error),
                    }
                }
            }
            return Ok(());
        }
    };
    let stage = directory.join(format!("{}.{extension}", entry.name));
    let outcome = match phase {
        Phase::Writing => "interrupted",
        Phase::Publishing => "completed",
        Phase::Cancelling => return discard(connection, entry.id, &stage),
    };
    let (rate, bytes) = match (entry.rate, entry.bytes) {
        (Some(rate), Some(bytes)) => (rate, bytes),
        (None, None) if phase == Phase::Writing => {
            let Some((rate, bytes)) = captured(&stage, extension == "append")? else {
                return discard(connection, entry.id, &stage);
            };
            connection.execute(
                "UPDATE recording_operations SET sample_rate=?2,final_bytes=?3 WHERE id=?1",
                (entry.id, rate, bytes),
            )?;
            (rate, bytes)
        }
        _ => return Err(StorageError::InvalidState),
    };
    publish(&stage, rate, bytes)?;
    publish_catalog(connection, entry.id, outcome)
}

fn discard(connection: &Connection, id: i64, stage: &Path) -> Result<(), StorageError> {
    match std::fs::remove_file(stage) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    sync_parent(stage)?;
    connection.execute("DELETE FROM recording_operations WHERE id=?1", [id])?;
    Ok(())
}

fn publish_copy(stage: &Path, expected: u32) -> Result<(), StorageError> {
    let destination = stage.with_extension("wav");
    if u64::from(expected) > MAX_RECORDING + 44 {
        return Err(StorageError::Capacity);
    }
    if stage.try_exists()? {
        let mut file = File::open(stage)?;
        if file.metadata()?.len() != u64::from(expected) {
            return Err(StorageError::InvalidState);
        }
        match std::fs::hard_link(stage, &destination) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                match crate::confirm_same_audio(&mut file, &destination) {
                    Err(StorageError::InvalidState) => return Err(StorageError::Exists),
                    result => result?,
                }
            }
            Err(error) => return Err(error.into()),
        }
        drop(file);
        std::fs::remove_file(stage)?;
    }
    if std::fs::metadata(destination)?.len() != u64::from(expected) {
        return Err(StorageError::InvalidState);
    }
    sync_parent(stage)
}

fn captured(stage: &Path, append: bool) -> Result<Option<(u32, u32)>, StorageError> {
    let mut file = match File::open(stage) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let length = file.metadata()?.len();
    if length < 44 {
        return Ok(None);
    }
    if length > MAX_RECORDING + 44 {
        return Err(StorageError::InvalidWave);
    }
    let (rate, prefix) = read_header(&mut file)?;
    let bytes = (length - 44) as u32;
    if append && bytes < prefix {
        return Ok(None);
    }
    Ok(Some((rate, bytes - bytes % 2)))
}

fn publish(stage: &Path, rate: u32, bytes: u32) -> Result<(), StorageError> {
    if !matches!(rate, 8000 | 12000 | 16000 | 24000 | 32000 | 44100 | 48000)
        || u64::from(bytes) > MAX_RECORDING
        || !bytes.is_multiple_of(2)
    {
        return Err(StorageError::InvalidWave);
    }
    if stage.try_exists()? {
        let mut file = OpenOptions::new().read(true).write(true).open(stage)?;
        if file.metadata()?.len() < u64::from(bytes) + 44 {
            return Err(StorageError::InvalidWave);
        }
        file.set_len(u64::from(bytes) + 44)?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&header(rate, bytes))?;
        file.sync_all()?;
        drop(file);
        if !recover(stage)? {
            return Err(StorageError::InvalidWave);
        }
    }
    let audio = WaveReader::open(&stage.with_extension("wav"))?;
    if audio.rate() != rate || audio.sample_count() * 2 != u64::from(bytes) {
        return Err(StorageError::InvalidWave);
    }
    sync_parent(stage)
}

fn sync_parent(path: &Path) -> Result<(), StorageError> {
    super::sync_directory(path.parent().ok_or(StorageError::InvalidState)?)
}
