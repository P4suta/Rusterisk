use rusterisk_api::RecordingIfExists;
use rusterisk_media::Frame;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
mod catalog;
mod history;
mod journal;
mod preparation;
mod recording_copy;
mod recording_file;
mod schema;
pub use history::CallHistoryChange;
pub use preparation::RecordingPreparation;
pub use recording_copy::RecordingCopy;
pub use recording_file::{RecordingChunk, StoredRecordingReader};
pub use rusterisk_api::history::{CallOutcome, CallRecord};

const MAX_RECORDING: u64 = 1024 * 1024 * 1024;
pub use catalog::{CatalogReconciliation, RecordingListing};

#[derive(Debug)]
pub enum StorageError {
    Io(std::io::Error),
    PublicationCleanup {
        operation: std::io::Error,
        cleanup: std::io::Error,
    },
    Database(rusqlite::Error),
    Migration(rusqlite_migration::Error),
    Precondition,
    InvalidCursor,
    Media(rusterisk_media::MediaError),
    InvalidName,
    InvalidWave,
    InvalidState,
    Capacity,
    UnknownSchema,
    RecoveryRequired,
    InUse,
    Exists,
    NotFound,
    Unsupported,
}

impl std::fmt::Display for StorageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(f, "recording I/O: {error}"),
            Self::PublicationCleanup { operation, cleanup } => {
                write!(
                    f,
                    "recording publication failed: {operation}, stage cleanup failed: {cleanup}"
                )
            }
            Self::Database(error) => write!(f, "metadata: {error}"),
            Self::Migration(error) => write!(f, "storage migration: {error}"),
            Self::InvalidCursor => f.write_str("invalid history cursor"),
            Self::Precondition => f.write_str("recording publication has changed"),
            Self::Media(error) => write!(f, "{error}"),
            Self::InvalidName => f.write_str("invalid recording or call name"),
            Self::InvalidWave => f.write_str("invalid PCM wave file"),
            Self::InvalidState => f.write_str("invalid storage transition"),
            Self::Capacity => f.write_str("recording capacity exceeded"),
            Self::UnknownSchema => f.write_str("unsupported database schema"),
            Self::RecoveryRequired => f.write_str("open the store before starting a recording"),
            Self::InUse => f.write_str("storage directory is already in use"),
            Self::Exists => f.write_str("recording already exists"),
            Self::NotFound => f.write_str("recording not found"),
            Self::Unsupported => f.write_str("unsupported recording operation"),
        }
    }
}

impl StorageError {
    pub fn recording_failure(&self) -> rusterisk_api::diagnosis::RecordingFailure {
        use rusterisk_api::diagnosis::RecordingFailure;
        match self {
            Self::Io(error) if error.kind() == std::io::ErrorKind::StorageFull => {
                RecordingFailure::DiskFull
            }
            Self::Database(error)
                if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DiskFull) =>
            {
                RecordingFailure::DiskFull
            }
            Self::Database(_)
            | Self::Migration(_)
            | Self::UnknownSchema
            | Self::RecoveryRequired => RecordingFailure::Database,
            Self::Capacity => RecordingFailure::Capacity,
            Self::Exists | Self::InUse | Self::Precondition => RecordingFailure::Conflict,
            Self::InvalidWave | Self::Media(_) => RecordingFailure::InvalidAudio,
            Self::Io(_) | Self::PublicationCleanup { .. } => RecordingFailure::Io,
            Self::InvalidName
            | Self::InvalidState
            | Self::InvalidCursor
            | Self::NotFound
            | Self::Unsupported => RecordingFailure::InvalidRequest,
        }
    }
}

impl std::error::Error for StorageError {}
impl From<std::io::Error> for StorageError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}
impl From<rusqlite::Error> for StorageError {
    fn from(value: rusqlite::Error) -> Self {
        Self::Database(value)
    }
}
impl From<rusterisk_media::MediaError> for StorageError {
    fn from(value: rusterisk_media::MediaError) -> Self {
        Self::Media(value)
    }
}

fn parse_outcome(value: &str) -> Result<CallOutcome, StorageError> {
    match value {
        "active" => Ok(CallOutcome::Active),
        "completed" => Ok(CallOutcome::Completed),
        "interrupted" => Ok(CallOutcome::Interrupted),
        _ => Err(StorageError::InvalidState),
    }
}

#[cfg(test)]
mod publication_crash;

pub struct Store {
    connection: rusqlite::Connection,
    recordings: PathBuf,
    existing_data: bool,
    _lock: File,
}

fn lock_file(path: &Path, shared: bool) -> Result<File, StorageError> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?;
    let result = if shared {
        file.try_lock_shared()
    } else {
        file.try_lock()
    };
    result.map_err(|error| match error {
        std::fs::TryLockError::WouldBlock => StorageError::InUse,
        std::fs::TryLockError::Error(error) => StorageError::Io(error),
    })?;
    Ok(file)
}

fn recording_lease(root: &Path) -> Result<File, StorageError> {
    lock_file(&root.join(".rusterisk-recording-recovery.lock"), true)
}

impl Store {
    pub fn open(root: &Path) -> Result<Self, StorageError> {
        Self::open_checked(root, |_, _| Ok(()))
    }

    fn open_checked(
        root: &Path,
        check: impl FnOnce(i64, &Path) -> Result<(), StorageError>,
    ) -> Result<Self, StorageError> {
        std::fs::create_dir_all(root)?;
        let lock = lock_file(&root.join(".rusterisk.lock"), false)?;
        let _recovery = lock_file(&root.join(".rusterisk-recording-recovery.lock"), false)?;
        let (mut connection, version) = schema::connect(&root.join("calls.sqlite3"))?;
        let recordings = root.join("recordings");
        check(version, &recordings)?;
        connection.pragma_update(None, "journal_mode", "WAL")?;
        connection.pragma_update(None, "synchronous", "FULL")?;
        let new_directory = match std::fs::create_dir(&recordings) {
            Ok(()) => {
                journal::sync_directory(root)?;
                true
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => false,
            Err(error) => return Err(error.into()),
        };
        if !std::fs::symlink_metadata(&recordings)?.is_dir() {
            return Err(StorageError::InvalidName);
        }
        schema::migrate(&mut connection, version, &recordings)?;
        let existing_data = !(version == 0 && new_directory);
        if existing_data {
            connection.execute("UPDATE calls SET outcome='interrupted', ended_at=COALESCE(ended_at, strftime('%Y-%m-%dT%H:%M:%fZ','now')) WHERE outcome='active'", [])?;
            journal::import_stages(&mut connection, &recordings)?;
            journal::replay::pending(&mut connection, &recordings)?;
        } else {
            connection.execute("DELETE FROM staging_import", [])?;
        }
        Ok(Self {
            connection,
            recordings,
            existing_data,
            _lock: lock,
        })
    }

    pub fn start_call(&mut self, id: &str, timestamp: &str) -> Result<(), StorageError> {
        validate_name(id)?;
        if timestamp.len() > 64 {
            return Err(StorageError::Capacity);
        }
        self.connection.execute(
            "INSERT INTO calls (id,channel,generation,started_at,started_order,outcome) VALUES (?1,?1,'0',?2,?3,'active')",
            (id, timestamp, schema::history_order(timestamp)),
        )?;
        Ok(())
    }

    pub fn finish_call(
        &mut self,
        id: &str,
        outcome: CallOutcome,
        timestamp: &str,
    ) -> Result<(), StorageError> {
        if outcome == CallOutcome::Active || timestamp.len() > 64 {
            return Err(StorageError::InvalidState);
        }
        let updated = self.connection.execute(
            "UPDATE calls SET outcome=?1, ended_at=?2 WHERE id=?3 AND outcome='active'",
            (outcome.as_str(), timestamp, id),
        )?;
        if updated == 0 && self.call_outcome(id)? != outcome {
            return Err(StorageError::InvalidState);
        }
        Ok(())
    }

    pub fn call_outcome(&self, id: &str) -> Result<CallOutcome, StorageError> {
        let value: String =
            self.connection
                .query_row("SELECT outcome FROM calls WHERE id=?1", [id], |row| {
                    row.get(0)
                })?;
        parse_outcome(&value)
    }

    pub fn recording_finished(&mut self, name: &str) -> Result<(), StorageError> {
        validate_name(name)?;
        self.connection.execute("INSERT INTO recordings (name,format,outcome) VALUES (?1,'wav','completed') ON CONFLICT(name) DO UPDATE SET outcome='completed'", [name])?;
        Ok(())
    }

    pub fn recording(&self, name: &str) -> Result<rusterisk_api::StoredRecording, StorageError> {
        recording_path(&self.recordings, name)?;
        Ok(rusterisk_api::StoredRecording {
            name: name.to_owned(),
            format: "wav".into(),
        })
    }

    pub fn open_recording(&self, name: &str) -> Result<StoredRecordingReader, StorageError> {
        StoredRecordingReader::open(&recording_path(&self.recordings, name)?)
    }

    pub fn open_archive(
        &self,
        name: &str,
    ) -> Result<(StoredRecordingReader, String), StorageError> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.connection,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let pending: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM recording_operations WHERE name=?1 AND phase IN ('publishing','deleting'))", [name], |row| row.get(0))?;
        if pending {
            return Err(StorageError::Exists);
        }
        let reader = self.open_recording(name)?;
        tx.execute(
            "INSERT OR IGNORE INTO recordings(name,format,outcome) VALUES (?1,'wav','completed')",
            [name],
        )?;
        let generation = tx.query_row(
            "SELECT generation FROM recordings WHERE name=?1",
            [name],
            |row| row.get(0),
        )?;
        tx.commit()?;
        Ok((reader, generation))
    }

    pub fn release_archive(&mut self, name: &str, generation: &str) -> Result<(), StorageError> {
        let id = journal::begin_deletion(
            &mut self.connection,
            &self.recordings,
            name,
            Some(generation),
        )?;
        journal::unlink(&mut self.connection, &self.recordings, name, id)
    }

    pub fn prepare_recording_copy(
        &self,
        source: &str,
        destination: &str,
    ) -> Result<RecordingCopy, StorageError> {
        RecordingCopy::create(self, source, destination)
    }

    pub fn delete_recording(&mut self, name: &str) -> Result<(), StorageError> {
        let id = journal::begin_deletion(&mut self.connection, &self.recordings, name, None)?;
        journal::unlink(&mut self.connection, &self.recordings, name, id)
    }

    pub fn recordings(&self) -> Result<Vec<rusterisk_api::StoredRecording>, StorageError> {
        let mut listing = self.recording_listing()?;
        while !listing.scan_batch()? {}
        let mut output = Vec::new();
        loop {
            let page = listing.next_page()?;
            if page.is_empty() {
                return Ok(output);
            }
            output.extend(page);
        }
    }
}

fn recording_path(directory: &Path, name: &str) -> Result<PathBuf, StorageError> {
    validate_name(name)?;
    let path = directory.join(format!("{name}.wav"));
    let metadata = std::fs::symlink_metadata(&path).map_err(recording_io_error)?;
    if metadata.file_type().is_symlink() {
        return Err(StorageError::InvalidName);
    }
    if !metadata.is_file() {
        return Err(StorageError::NotFound);
    }
    Ok(path)
}

fn validate_name(name: &str) -> Result<(), StorageError> {
    rusterisk_api::ChannelId::try_from(name.to_owned()).map_err(|_| StorageError::InvalidName)?;
    Ok(())
}

fn recording_io_error(error: std::io::Error) -> StorageError {
    if error.kind() == std::io::ErrorKind::NotFound {
        StorageError::NotFound
    } else {
        StorageError::Io(error)
    }
}

fn header(rate: u32, bytes: u32) -> [u8; 44] {
    let mut header = [0u8; 44];
    header[..4].copy_from_slice(b"RIFF");
    header[4..8].copy_from_slice(&(36 + bytes).to_le_bytes());
    header[8..16].copy_from_slice(b"WAVEfmt ");
    header[16..20].copy_from_slice(&16u32.to_le_bytes());
    header[20..22].copy_from_slice(&1u16.to_le_bytes());
    header[22..24].copy_from_slice(&1u16.to_le_bytes());
    header[24..28].copy_from_slice(&rate.to_le_bytes());
    header[28..32].copy_from_slice(&(rate * 2).to_le_bytes());
    header[32..34].copy_from_slice(&2u16.to_le_bytes());
    header[34..36].copy_from_slice(&16u16.to_le_bytes());
    header[36..40].copy_from_slice(b"data");
    header[40..44].copy_from_slice(&bytes.to_le_bytes());
    header
}

fn read_header(file: &mut File) -> Result<(u32, u32), StorageError> {
    let mut bytes = [0u8; 44];
    file.read_exact(&mut bytes)?;
    let rate = u32::from_le_bytes([bytes[24], bytes[25], bytes[26], bytes[27]]);
    let size = u32::from_le_bytes([bytes[40], bytes[41], bytes[42], bytes[43]]);
    if !matches!(rate, 8000 | 12000 | 16000 | 24000 | 32000 | 44100 | 48000)
        || u64::from(size) > MAX_RECORDING
        || !size.is_multiple_of(2)
        || bytes != header(rate, size)
    {
        return Err(StorageError::InvalidWave);
    }
    Ok((rate, size))
}

pub struct Recorder {
    _lease: File,
    operation: journal::Operation,
    file: File,
    path: PathBuf,
    rate: u32,
    bytes: u32,
    prefix_bytes: u32,
    publication: Publication,
}

#[derive(Clone, Copy)]
enum Publication {
    Create,
    Replace,
}

impl Recorder {
    pub fn create(root: &Path, name: &str, rate: u32) -> Result<Self, StorageError> {
        Self::create_with_policy(root, name, rate, RecordingIfExists::Fail)
    }

    pub fn create_with_policy(
        root: &Path,
        name: &str,
        rate: u32,
        policy: RecordingIfExists,
    ) -> Result<Self, StorageError> {
        let mut preparation = RecordingPreparation::create(root, name, rate, policy)?;
        while !preparation.is_ready() {
            preparation.advance()?;
        }
        preparation.into_recorder()
    }

    fn stage(
        connection: &rusqlite::Connection,
        lease: File,
        root: &Path,
        name: &str,
        rate: u32,
        policy: RecordingIfExists,
        sync_stage: impl FnOnce(&Path) -> Result<(), StorageError>,
    ) -> Result<(Self, Option<WaveReader>), StorageError> {
        let publication = match policy {
            RecordingIfExists::Fail => Publication::Create,
            RecordingIfExists::Overwrite | RecordingIfExists::Append => Publication::Replace,
        };
        let directory = root.join("recordings");
        std::fs::create_dir_all(&directory)?;
        if std::fs::symlink_metadata(&directory)?
            .file_type()
            .is_symlink()
        {
            return Err(StorageError::InvalidName);
        }
        if matches!(publication, Publication::Create)
            && directory.join(format!("{name}.wav")).exists()
        {
            return Err(StorageError::Exists);
        }
        let extension = match policy {
            RecordingIfExists::Fail => "partial",
            RecordingIfExists::Overwrite => "replacement",
            RecordingIfExists::Append => "append",
        };
        for staging in ["partial", "replacement", "append", "copying"] {
            if directory.join(format!("{name}.{staging}")).try_exists()? {
                return Err(StorageError::Exists);
            }
        }
        let completed = directory.join(format!("{name}.wav"));
        let source = if policy == RecordingIfExists::Append && completed.try_exists()? {
            if std::fs::symlink_metadata(&completed)?
                .file_type()
                .is_symlink()
            {
                return Err(StorageError::InvalidName);
            }
            let source = WaveReader::open(&completed)?;
            if source.rate != rate {
                return Err(StorageError::InvalidWave);
            }
            Some(source)
        } else {
            None
        };
        let path = directory.join(format!("{name}.{extension}"));
        let operation = journal::Operation::capture(connection, root, name, policy)?;
        let opened = OpenOptions::new()
            .create_new(true)
            .write(true)
            .read(true)
            .open(&path);
        let mut file = match opened {
            Ok(file) => file,
            Err(error) => {
                operation.forget()?;
                return Err(if error.kind() == std::io::ErrorKind::AlreadyExists {
                    StorageError::Exists
                } else {
                    error.into()
                });
            }
        };
        let prefix_bytes = source.as_ref().map(|source| source.remaining).unwrap_or(0);
        if let Err(error) = file
            .write_all(&header(rate, prefix_bytes))
            .and_then(|()| file.sync_all())
            .map_err(StorageError::Io)
            .and_then(|()| sync_stage(&directory))
        {
            operation.cancelling()?;
            drop(file);
            std::fs::remove_file(&path)?;
            journal::sync_directory(&directory)?;
            operation.forget()?;
            return Err(error);
        }
        Ok((
            Self {
                _lease: lease,
                operation,
                file,
                path,
                rate,
                bytes: 0,
                prefix_bytes,
                publication,
            },
            source,
        ))
    }

    pub fn write(&mut self, frame: Frame) -> Result<(), StorageError> {
        let frame = frame.resample(self.rate)?;
        let size = frame.samples().len() * 2;
        if u64::from(self.bytes) + size as u64 > MAX_RECORDING {
            return Err(StorageError::Capacity);
        }
        let mut bytes = [0u8; rusterisk_media::MAX_SAMPLES * 2];
        for (pair, sample) in bytes.as_chunks_mut::<2>().0.iter_mut().zip(frame.samples()) {
            *pair = sample.to_le_bytes();
        }
        self.file.write_all(&bytes[..size])?;
        self.bytes += size as u32;
        Ok(())
    }

    pub fn finish(self) -> Result<PathBuf, StorageError> {
        self.finish_with_tail_trim(0)
    }

    pub fn finish_with_tail_trim(mut self, milliseconds: u64) -> Result<PathBuf, StorageError> {
        let maximum = self
            .bytes
            .checked_sub(self.prefix_bytes)
            .ok_or(StorageError::InvalidState)?;
        let samples = milliseconds.saturating_mul(u64::from(self.rate)) / 1000;
        let trim = samples.saturating_mul(2).min(u64::from(maximum));
        self.bytes -= trim as u32;
        self.file.sync_all()?;
        self.operation.publishing(Some(self.rate), self.bytes)?;
        self.file.set_len(u64::from(self.bytes) + 44)?;
        self.file.seek(SeekFrom::Start(0))?;
        self.file.write_all(&header(self.rate, self.bytes))?;
        self.file.sync_all()?;
        let destination = self.path.with_extension("wav");
        drop(self.file);
        match self.publication {
            Publication::Create => {
                std::fs::hard_link(&self.path, &destination)?;
                std::fs::remove_file(&self.path)?;
            }
            Publication::Replace => std::fs::rename(&self.path, &destination)?,
        }
        journal::sync_directory(destination.parent().ok_or(StorageError::InvalidState)?)?;
        self.operation.completed()?;
        Ok(destination)
    }

    pub fn cancel(self) -> Result<(), StorageError> {
        self.operation.cancelling()?;
        drop(self.file);
        std::fs::remove_file(&self.path)?;
        journal::sync_directory(self.path.parent().ok_or(StorageError::InvalidState)?)?;
        self.operation.forget()
    }
}

fn recover(path: &Path) -> Result<bool, StorageError> {
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    let length = file.metadata()?.len();
    if !(44..=MAX_RECORDING + 44).contains(&length) {
        return Err(StorageError::InvalidWave);
    }
    let (rate, declared) = read_header(&mut file)?;
    if path.extension().is_some_and(|value| value == "append") && length < u64::from(declared) + 44
    {
        drop(file);
        std::fs::remove_file(path)?;
        return Ok(false);
    }
    let bytes = (length - 44) / 2 * 2;
    file.set_len(bytes + 44)?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(&header(rate, bytes as u32))?;
    file.sync_all()?;
    let destination = path.with_extension("wav");
    if path
        .extension()
        .is_some_and(|value| value == "replacement" || value == "append")
    {
        drop(file);
        std::fs::rename(path, destination)?;
        return Ok(true);
    }
    match std::fs::hard_link(path, &destination) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            confirm_same_audio(&mut file, &destination)?;
        }
        Err(error) => return Err(error.into()),
    }
    drop(file);
    std::fs::remove_file(path)?;
    Ok(true)
}

fn confirm_same_audio(file: &mut File, destination: &Path) -> Result<(), StorageError> {
    let mut completed = File::open(destination)?;
    if completed.metadata()?.len() != file.metadata()?.len() {
        return Err(StorageError::InvalidState);
    }
    file.seek(SeekFrom::Start(0))?;
    let mut left = [0u8; 8192];
    let mut right = [0u8; 8192];
    loop {
        let size = file.read(&mut left)?;
        if size == 0 {
            break;
        }
        completed.read_exact(&mut right[..size])?;
        if left[..size] != right[..size] {
            return Err(StorageError::InvalidState);
        }
    }
    Ok(())
}

pub struct WaveReader {
    file: File,
    rate: u32,
    length: u32,
    remaining: u32,
}

impl WaveReader {
    pub fn sample_count(&self) -> u64 {
        u64::from(self.length) / 2
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    pub fn sample_position(&self) -> u64 {
        u64::from(self.length - self.remaining) / 2
    }

    pub fn metadata(&self) -> Result<std::fs::Metadata, StorageError> {
        self.file.metadata().map_err(StorageError::from)
    }

    pub fn seek_sample(&mut self, sample: u64) -> Result<u64, StorageError> {
        let sample = sample.min(u64::from(self.length) / 2);
        let bytes = u32::try_from(sample * 2).map_err(|_| StorageError::Capacity)?;
        self.file.seek(SeekFrom::Start(44 + u64::from(bytes)))?;
        self.remaining = self.length - bytes;
        Ok(sample)
    }

    pub fn open(path: &Path) -> Result<Self, StorageError> {
        Self::from_file(File::open(path)?)
    }

    pub fn from_file(mut file: File) -> Result<Self, StorageError> {
        file.seek(SeekFrom::Start(0))?;
        let (rate, remaining) = read_header(&mut file)?;
        if u64::from(remaining) + 44 != file.metadata()?.len() || !remaining.is_multiple_of(2) {
            return Err(StorageError::InvalidWave);
        }
        Ok(Self {
            file,
            rate,
            length: remaining,
            remaining,
        })
    }
    pub fn read_frame(&mut self) -> Result<Option<Frame>, StorageError> {
        if self.remaining == 0 {
            return Ok(None);
        }
        let size = (self.rate as usize / 50 * 2).min(self.remaining as usize);
        let mut bytes = [0u8; rusterisk_media::MAX_SAMPLES * 2];
        self.file.read_exact(&mut bytes[..size])?;
        let mut samples = [0i16; rusterisk_media::MAX_SAMPLES];
        for (sample, pair) in samples.iter_mut().zip(bytes[..size].as_chunks::<2>().0) {
            *sample = i16::from_le_bytes(*pair);
        }
        self.remaining -= size as u32;
        Ok(Some(Frame::new(&samples[..size / 2], self.rate)?))
    }
}

#[test]
fn a_full_database_rejects_recording_intent_before_replacing_published_audio(
) -> Result<(), StorageError> {
    use rusterisk_api::{diagnosis::RecordingFailure, RecordingIfExists};
    let directory = tempfile::tempdir()?;
    let store = Store::open(directory.path())?;
    let mut recording = store.prepare_recording("clip", 8000, RecordingIfExists::Fail)?;
    recording.write(Frame::new(&[4321; 160], 8000)?)?;
    let path = recording.finish()?;
    let bytes = std::fs::read(&path)?;
    let token = store.open_archive("clip")?.1;
    store.connection.execute_batch("CREATE TABLE filler(data BLOB); CREATE TRIGGER grow_intent AFTER INSERT ON recording_operations BEGIN INSERT INTO filler VALUES (zeroblob(1048576)); END;")?;
    let pages: u32 = store
        .connection
        .pragma_query_value(None, "page_count", |row| row.get(0))?;
    store
        .connection
        .pragma_update(None, "max_page_count", pages)?;
    let result = store.prepare_recording("clip", 8000, RecordingIfExists::Overwrite);
    assert!(
        matches!(result, Err(ref error) if error.recording_failure() == RecordingFailure::DiskFull)
    );
    assert_eq!(std::fs::read(&path)?, bytes);
    assert!(!path.with_extension("replacement").try_exists()?);
    assert_eq!(store.open_archive("clip")?.1, token);
    store.connection.execute_batch("DROP TRIGGER grow_intent")?;
    drop(store);
    let reopened = Store::open(directory.path())?;
    reopened
        .prepare_recording("clip", 8000, RecordingIfExists::Overwrite)?
        .finish()?;
    assert_ne!(reopened.open_archive("clip")?.1, token);
    Ok(())
}

#[test]
fn opening_an_empty_store_does_not_allocate_a_temporary_catalog() -> Result<(), StorageError> {
    let root = tempfile::tempdir()?;
    let store = Store::open(root.path())?;
    let pages: i64 = store
        .connection
        .query_row("PRAGMA temp.page_count", [], |row| row.get(0))?;
    assert_eq!(pages, 0);
    Ok(())
}
