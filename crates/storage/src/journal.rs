use crate::{validate_name, StorageError, Store};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};
use rusterisk_api::RecordingIfExists;
mod action;
use action::{Action, Phase};
use std::path::{Path, PathBuf};

pub(super) struct Operation {
    database: PathBuf,
    id: i64,
}

impl Operation {
    pub(super) fn capture(
        connection: &Connection,
        root: &Path,
        name: &str,
        policy: RecordingIfExists,
    ) -> Result<Self, StorageError> {
        let id = begin(
            connection,
            name,
            Action::Capture(policy, Phase::Writing),
            None,
        )?;
        Ok(Self {
            database: root.join("calls.sqlite3"),
            id,
        })
    }

    pub(super) fn copy(store: &Store, name: &str, source: &str) -> Result<Self, StorageError> {
        let id = begin(
            &store.connection,
            name,
            Action::Copy(Phase::Writing),
            Some(source),
        )?;
        Ok(Self {
            database: store.recordings.with_file_name("calls.sqlite3"),
            id,
        })
    }

    fn connect(&self) -> Result<Connection, StorageError> {
        let connection = Connection::open_with_flags(
            &self.database,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
        )?;
        connection.busy_timeout(std::time::Duration::from_secs(2))?;
        connection.pragma_update(None, "synchronous", "FULL")?;
        Ok(connection)
    }

    pub(super) fn publishing(&self, rate: Option<u32>, bytes: u32) -> Result<(), StorageError> {
        let changed = self.connect()?.execute(
            "UPDATE recording_operations SET phase='publishing',sample_rate=?2,final_bytes=?3 WHERE id=?1 AND phase='writing'",
            (self.id, rate, bytes)
        )?;
        if changed != 1 {
            return Err(StorageError::InvalidState);
        }
        Ok(())
    }

    pub(super) fn cancelling(&self) -> Result<(), StorageError> {
        mark_cancelling(&self.connect()?, self.id)
    }

    pub(super) fn forget(&self) -> Result<(), StorageError> {
        self.connect()?
            .execute("DELETE FROM recording_operations WHERE id=?1", [self.id])?;
        Ok(())
    }

    pub(super) fn completed(&self) -> Result<(), StorageError> {
        publish_catalog(&mut self.connect()?, self.id, "completed")
    }
}

fn mark_cancelling(connection: &Connection, id: i64) -> Result<(), StorageError> {
    let changed = connection.execute(
        "UPDATE recording_operations SET phase='cancelling' WHERE id=?1
         AND (phase='writing' OR (operation='copy' AND phase='publishing'))",
        [id],
    )?;
    if changed != 1 {
        return Err(StorageError::InvalidState);
    }
    Ok(())
}

fn publish_catalog(
    connection: &mut Connection,
    id: i64,
    outcome: &str,
) -> Result<(), StorageError> {
    let tx = connection.transaction()?;
    if tx.execute(
        "INSERT INTO recordings (name,format,outcome)
                   SELECT name,'wav',?2 FROM recording_operations WHERE id=?1
                   ON CONFLICT(name) DO UPDATE SET outcome=excluded.outcome, generation=excluded.generation",
        (id, outcome),
    )? != 1
    {
        return Err(StorageError::InvalidState);
    }
    tx.execute("DELETE FROM recording_operations WHERE id=?1", [id])?;
    tx.commit()?;
    Ok(())
}

pub(super) fn import_stages(
    connection: &mut Connection,
    directory: &Path,
) -> Result<(), StorageError> {
    let pending: bool =
        connection.query_row("SELECT EXISTS(SELECT 1 FROM staging_import)", [], |row| {
            row.get(0)
        })?;
    if !pending {
        return Ok(());
    }
    const IMPORT_BATCH: usize = 32;
    let mut entries = std::fs::read_dir(directory)?;
    loop {
        let tx = connection.transaction()?;
        for _ in 0..IMPORT_BATCH {
            match entries.next() {
                Some(entry) => import_stage(&tx, entry?)?,
                None => {
                    tx.execute("DELETE FROM staging_import", [])?;
                    tx.commit()?;
                    return Ok(());
                }
            }
        }
        tx.commit()?;
    }
}

fn import_stage(connection: &Connection, entry: std::fs::DirEntry) -> Result<(), StorageError> {
    let path = entry.path();
    let extension = path.extension().and_then(|value| value.to_str());
    let action = match extension {
        Some("partial") => Action::Capture(RecordingIfExists::Fail, Phase::Writing),
        Some("replacement") => Action::Capture(RecordingIfExists::Overwrite, Phase::Writing),
        Some("append") => Action::Capture(RecordingIfExists::Append, Phase::Writing),
        Some("copying") => Action::Copy(Phase::Cancelling),
        _ => return Ok(()),
    };
    if !entry.file_type()?.is_file() {
        return Err(StorageError::InvalidName);
    }
    for other in ["partial", "replacement", "append", "copying"] {
        if Some(other) != extension && path.with_extension(other).try_exists()? {
            return Err(StorageError::InvalidState);
        }
    }
    let name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or(StorageError::InvalidName)?;
    match begin(connection, name, action, None) {
        Ok(_) => Ok(()),
        Err(StorageError::Exists) => {
            let existing: String = connection.query_row(
                "SELECT operation FROM recording_operations WHERE name=?1",
                [name],
                |row| row.get(0),
            )?;
            if existing == action.fields().0 {
                Ok(())
            } else {
                Err(StorageError::InvalidState)
            }
        }
        Err(error) => Err(error),
    }
}

fn begin(
    connection: &Connection,
    name: &str,
    action: Action,
    source: Option<&str>,
) -> Result<i64, StorageError> {
    validate_name(name)?;
    let (operation, phase) = action.fields();
    let inserted = connection.execute(
        "INSERT INTO recording_operations (name,operation,phase,source) VALUES (?1,?2,?3,?4)
         ON CONFLICT(name) DO NOTHING",
        (name, operation, phase, source),
    )?;
    if inserted == 0 {
        return Err(StorageError::Exists);
    }
    Ok(connection.last_insert_rowid())
}

pub(super) fn begin_deletion(
    connection: &mut Connection,
    directory: &Path,
    name: &str,
    generation: Option<&str>,
) -> Result<i64, StorageError> {
    validate_name(name)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if let Some(generation) = generation {
        let current = transaction
            .query_row(
                "SELECT generation FROM recordings WHERE name=?1",
                [name],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        if current.as_deref() != Some(generation) {
            if current.is_none() && !directory.join(format!("{name}.wav")).try_exists()? {
                return Err(StorageError::NotFound);
            }
            return Err(StorageError::Precondition);
        }
    }
    let existing = transaction.query_row(
        "SELECT id FROM recording_operations WHERE name=?1 AND operation='delete' AND phase='deleting'",
        [name], |row| row.get(0),
    ).optional()?;
    let id = match existing {
        Some(id) => id,
        None => {
            super::recording_path(directory, name)?;
            begin(&transaction, name, Action::Delete, None)?
        }
    };
    transaction.commit()?;
    Ok(id)
}

pub(super) fn unlink(
    connection: &mut Connection,
    directory: &Path,
    name: &str,
    id: i64,
) -> Result<(), StorageError> {
    validate_name(name)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let pending: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM recording_operations WHERE id=?1 AND name=?2 AND operation='delete' AND phase='deleting')",
        (id, name), |row| row.get(0),
    )?;
    if !pending {
        return Ok(());
    }
    match std::fs::remove_file(directory.join(format!("{name}.wav"))) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    sync_directory(directory)?;
    transaction.execute("DELETE FROM recordings WHERE name=?1", [name])?;
    transaction.execute("DELETE FROM recording_operations WHERE id=?1", [id])?;
    transaction.commit()?;
    Ok(())
}

pub(super) fn sync_directory(directory: &Path) -> Result<(), StorageError> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x02000000;
        options.write(true).custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
    }
    options.open(directory)?.sync_all()?;
    Ok(())
}

pub(super) mod replay;
