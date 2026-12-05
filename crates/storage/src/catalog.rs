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
        self.check_rows(store, valid_audio)
    }

    fn check_rows(
        &mut self,
        store: &Store,
        mut check_audio: impl FnMut(&std::path::Path, &str) -> Result<bool, StorageError>,
    ) -> Result<bool, StorageError> {
        let publications = {
            let mut query = store.connection.prepare(
                "SELECT name,generation FROM recordings WHERE name>?1 ORDER BY name LIMIT ?2",
            )?;
            let rows = query
                .query_map((&self.after, BATCH as u32), |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            rows
        };
        for (name, generation) in &publications {
            match check_audio(&store.recordings, name) {
                Ok(true) => {}
                Ok(false) => {
                    store.connection.execute(
                        "DELETE FROM recordings WHERE name=?1 AND generation=?2
                         AND NOT EXISTS (SELECT 1 FROM recording_operations WHERE name=?1)",
                        (name, generation),
                    )?;
                }
                Err(error) => {
                    self.failure.get_or_insert(error);
                }
            }
        }
        if let Some((name, _)) = publications.last() {
            self.after.clone_from(name);
        }
        if publications.len() == BATCH {
            return Ok(false);
        }
        self.failure.take().map_or(Ok(true), Err)
    }
}

#[test]
fn a_missing_file_observed_before_publication_cannot_retire_the_new_generation(
) -> Result<(), StorageError> {
    let root = tempfile::tempdir()?;
    let mut store = Store::open(root.path())?;
    let path = crate::Recorder::create(root.path(), "clip", 8000)?.finish()?;
    let (_, original) = store.open_archive("clip")?;
    std::fs::remove_file(path)?;
    let mut scan = store.reconcile_catalog()?;
    while scan.directory.is_some() {
        scan.advance(&mut store)?;
    }
    let mut published = None;
    assert!(scan.check_rows(&store, |directory, name| {
        let valid = valid_audio(directory, name)?;
        assert!(!valid);
        crate::Recorder::create(root.path(), name, 8000)?.finish()?;
        published = Some(store.open_archive(name)?.1);
        Ok(valid)
    })?);
    let published = published.ok_or(StorageError::InvalidState)?;
    assert_ne!(published, original);
    assert_eq!(store.open_archive("clip")?.1, published);
    assert!(matches!(
        store.release_archive("clip", &original),
        Err(StorageError::Precondition)
    ));
    store.release_archive("clip", &published)?;
    Ok(())
}
