use crate::{recording_path, validate_name, StorageError, Store, WaveReader};
use rusqlite::Connection;
use rusterisk_api::StoredRecording;
use std::fs::{DirEntry, ReadDir};

const BATCH: usize = 32;

fn wave_name(entry: DirEntry) -> Result<Option<String>, StorageError> {
    let path = entry.path();
    if path.extension().is_none_or(|ext| ext != "wav") || !entry.file_type()?.is_file() {
        return Ok(None);
    }
    let name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or(StorageError::InvalidName)?;
    validate_name(name)?;
    Ok(Some(name.to_owned()))
}

pub struct RecordingListing {
    directory: Option<ReadDir>,
    names: Connection,
    after: String,
}

impl Store {
    pub fn recording_listing(&self) -> Result<RecordingListing, StorageError> {
        let directory = std::fs::read_dir(&self.recordings)?;
        // SQLite removes its private temporary database when the connection closes.
        let names = Connection::open("")?;
        names.execute_batch(
            "PRAGMA cache_size=-128; PRAGMA journal_mode=OFF;
            CREATE TABLE names(name TEXT PRIMARY KEY) WITHOUT ROWID;",
        )?;
        Ok(RecordingListing {
            directory: Some(directory),
            names,
            after: String::new(),
        })
    }

    pub fn startup_reconciliation(&self) -> Result<Option<CatalogReconciliation>, StorageError> {
        self.existing_data
            .then(|| self.reconcile_catalog())
            .transpose()
    }

    pub fn reconcile_catalog(&self) -> Result<CatalogReconciliation, StorageError> {
        Ok(CatalogReconciliation {
            directory: Some(std::fs::read_dir(&self.recordings)?),
            after: String::new(),
            failure: None,
        })
    }
}

impl RecordingListing {
    pub fn scan_batch(&mut self) -> Result<bool, StorageError> {
        let Some(directory) = &mut self.directory else {
            return Ok(true);
        };
        let tx = self.names.transaction()?;
        for _ in 0..BATCH {
            let Some(entry) = directory.next() else {
                self.directory = None;
                break;
            };
            if let Some(name) = wave_name(entry?)? {
                tx.execute("INSERT OR IGNORE INTO names VALUES (?1)", [name])?;
            }
        }
        tx.commit()?;
        Ok(self.directory.is_none())
    }

    pub fn next_page(&mut self) -> Result<Vec<StoredRecording>, StorageError> {
        if self.directory.is_some() {
            return Err(StorageError::InvalidState);
        }
        let mut query = self
            .names
            .prepare("SELECT name FROM names WHERE name>?1 ORDER BY name LIMIT ?2")?;
        let rows = query
            .query_map((&self.after, BATCH as u32), |row| {
                Ok(StoredRecording {
                    name: row.get(0)?,
                    format: "wav".into(),
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        if let Some(last) = rows.last() {
            self.after.clone_from(&last.name);
        }
        Ok(rows)
    }
}

pub struct CatalogReconciliation {
    directory: Option<ReadDir>,
    after: String,
    failure: Option<StorageError>,
}

fn valid_audio(directory: &std::path::Path, name: &str) -> Result<bool, StorageError> {
    match recording_path(directory, name).and_then(|path| WaveReader::open(&path)) {
        Ok(_) => Ok(true),
        Err(StorageError::NotFound | StorageError::InvalidWave | StorageError::InvalidName) => {
            Ok(false)
        }
        Err(StorageError::Io(error))
            if matches!(
                error.kind(),
                std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::NotFound
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

impl CatalogReconciliation {
    pub fn advance(&mut self, store: &mut Store) -> Result<bool, StorageError> {
        if let Some(directory) = &mut self.directory {
            let transaction = store.connection.transaction()?;
            for _ in 0..BATCH {
                let Some(entry) = directory.next() else {
                    self.directory = None;
                    break;
                };
                let result = (|| {
                    let name = match wave_name(entry?) {
                        Ok(Some(name)) => name,
                        Ok(None) | Err(StorageError::InvalidName) => return Ok(()),
                        Err(error) => return Err(error),
                    };
                    if valid_audio(&store.recordings, &name)? {
                        transaction.execute("INSERT OR IGNORE INTO recordings(name,format,outcome) VALUES (?1,'wav','completed')", [name])?;
                    }
                    Ok(())
                })();
                if let Err(error) = result {
                    self.failure.get_or_insert(error);
                }
            }
            transaction.commit()?;
            return Ok(false);
        }
        let names = {
            let mut query = store
                .connection
                .prepare("SELECT name FROM recordings WHERE name>?1 ORDER BY name LIMIT ?2")?;
            let rows = query
                .query_map((&self.after, BATCH as u32), |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            rows
        };
        for name in &names {
            match valid_audio(&store.recordings, name) {
                Ok(true) => {}
                Ok(false) => {
                    store.connection.execute("DELETE FROM recordings WHERE name=?1 AND NOT EXISTS (SELECT 1 FROM recording_operations WHERE name=?1)", [name])?;
                }
                Err(error) => {
                    self.failure.get_or_insert(error);
                }
            }
        }
        if let Some(last) = names.last() {
            self.after.clone_from(last);
        }
        if names.len() == BATCH {
            return Ok(false);
        }
        self.failure.take().map_or(Ok(true), Err)
    }
}
