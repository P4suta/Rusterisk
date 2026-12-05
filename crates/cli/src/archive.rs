use crate::{http::Remote, session, Error, RemoteOptions};
use reqwest::{header, Method, StatusCode};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};
use tempfile::NamedTempFile;

const MAX_BYTES: u64 = 1024 * 1024 * 1024 + 44;
const PUBLICATION_HEX_DIGITS: usize = 32;
const MAX_METADATA_BYTES: u64 = 8192;
const MAX_RECORDING_NAME_BYTES: usize = 128;
const CHUNK_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Serialize, Deserialize)]
struct Publication {
    server: String,
    name: String,
    etag: String,
    length: u64,
    sha256: Option<String>,
}

fn strong_tag(tag: &str) -> bool {
    tag.strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .is_some_and(|token| {
            token.len() == PUBLICATION_HEX_DIGITS
                && token.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
}

fn sync_directory(path: &Path) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x02000000;
        options.write(true).custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
    }
    options.open(path)?.sync_all()
}

fn make_directory(path: &Path, sync: &mut impl FnMut(&Path) -> io::Result<()>) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    if path.is_dir() {
        return if path.parent().is_some() {
            sync(parent)
        } else {
            Ok(())
        };
    }
    make_directory(parent, sync)?;
    match fs::create_dir(path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => {}
        Err(e) => return Err(e),
    }
    sync(parent)
}

fn hex_digest(hash: Sha256) -> String {
    hex::encode(hash.finalize())
}

fn digest(path: &Path, length: u64) -> Result<String, Error> {
    let file = File::open(path).map_err(Error::Archive)?;
    if file.metadata().map_err(Error::Archive)?.len() != length || length > MAX_BYTES {
        return Err(Error::Response(
            "Archived audio length differs from the publication",
        ));
    }
    let mut hash = Sha256::new();
    let mut reader = file.take(length + 1);
    let mut buffer = [0; 8192];
    let mut count = 0;
    loop {
        let n = reader.read(&mut buffer).map_err(Error::Archive)?;
        if n == 0 {
            break;
        }
        count += n as u64;
        hash.update(&buffer[..n]);
    }
    if count != length {
        return Err(Error::Response(
            "Archived audio length changed during verification",
        ));
    }
    Ok(hex_digest(hash))
}

fn save(directory: &Path, record: &Publication) -> Result<(), Error> {
    let mut file = NamedTempFile::new_in(directory).map_err(Error::Archive)?;
    serde_json::to_writer(&mut file, record)
        .map_err(|_| Error::Response("Cannot write archive metadata"))?;
    file.as_file().sync_all().map_err(Error::Archive)?;
    file.persist(directory.join("publication.json"))
        .map_err(|e| Error::Archive(e.error))?;
    sync_directory(directory).map_err(Error::Archive)
}

fn load(path: &Path) -> Result<Option<Publication>, Error> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::Archive(e)),
    };
    if file.metadata().map_err(Error::Archive)?.len() > MAX_METADATA_BYTES {
        return Err(Error::Response("Archive metadata exceeds capacity"));
    }
    serde_json::from_reader(file)
        .map(Some)
        .map_err(|_| Error::Response("Invalid archive metadata"))
}

pub fn archive(options: &RemoteOptions, name: &str, output: &Path) -> Result<PathBuf, Error> {
    if name.is_empty()
        || name.len() > MAX_RECORDING_NAME_BYTES
        || matches!(name, "." | "..")
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return Err(Error::Input("Invalid recording name"));
    }
    let (runtime, remote) = session(options)?;
    let directory = output.join(name);
    make_directory(&directory, &mut sync_directory).map_err(Error::Archive)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(directory.join("archive.lock"))
        .map_err(Error::Archive)?;
    lock.try_lock()
        .map_err(|_| Error::Response("Recording archive is in use"))?;
    let audio = directory.join(format!("{name}.wav"));
    let previous = load(&directory.join("publication.json"))?;
    if previous.as_ref().is_some_and(|p| {
        p.server != remote.server()
            || p.name != name
            || !strong_tag(&p.etag)
            || p.length > MAX_BYTES
    }) {
        return Err(Error::Response(
            "Archive metadata identifies a different publication",
        ));
    }
    runtime.block_on(async {
        let record = if audio.try_exists().map_err(Error::Archive)? {
            previous.ok_or(Error::Response("Existing audio has no archive metadata"))?
        } else {
            download(&remote, name, &directory, &audio, previous).await?
        };
        let hash = digest(&audio, record.length)?;
        if record.sha256.as_deref() != Some(hash.as_str()) {
            return Err(Error::Response(
                "Archived audio SHA-256 differs from the publication",
            ));
        }
        sync_directory(&directory).map_err(Error::Archive)?;
        let response = remote
            .builder(
                Method::DELETE,
                &["rusterisk", "recordings", name, "archive"],
            )?
            .header(header::IF_MATCH, &record.etag)
            .timeout(crate::http::REQUEST_TIMEOUT)
            .send()
            .await?;
        if response.status() != StatusCode::NOT_FOUND {
            remote
                .check_status(response, StatusCode::NO_CONTENT)
                .await?;
        }
        Ok(audio)
    })
}

async fn download(
    remote: &Remote<'_>,
    name: &str,
    directory: &Path,
    audio: &Path,
    previous: Option<Publication>,
) -> Result<Publication, Error> {
    let mut response = remote
        .stream(&["rusterisk", "recordings", name, "archive"])
        .await?;
    let etag = response
        .headers()
        .get(header::ETAG)
        .and_then(|v| v.to_str().ok())
        .filter(|v| strong_tag(v))
        .ok_or(Error::Response("A strong publication ETag is required"))?
        .to_owned();
    let length = response
        .content_length()
        .filter(|v| *v <= MAX_BYTES)
        .ok_or(Error::Response("Invalid archive content length"))?;
    let mut record = match previous {
        Some(p) if p.etag == etag && p.length == length => p,
        Some(_) => return Err(Error::Response("Recording changed since the archive began")),
        None => {
            let record = Publication {
                server: remote.server().to_owned(),
                name: name.to_owned(),
                etag,
                length,
                sha256: None,
            };
            save(directory, &record)?;
            record
        }
    };
    let mut file = NamedTempFile::new_in(directory).map_err(Error::Archive)?;
    let mut received = 0u64;
    let mut source = Sha256::new();
    while let Some(chunk) = tokio::time::timeout(CHUNK_TIMEOUT, response.chunk())
        .await
        .map_err(|_| Error::Response("Recording transfer timed out"))??
    {
        received += chunk.len() as u64;
        if received > length {
            return Err(Error::Response("Archive exceeds the published length"));
        }
        file.write_all(&chunk).map_err(Error::Archive)?;
        source.update(&chunk);
    }
    if received != length {
        return Err(Error::Response("Incomplete recording transfer"));
    }
    file.as_file().sync_all().map_err(Error::Archive)?;
    let hash = hex_digest(source);
    if digest(file.path(), length)? != hash
        || record.sha256.as_ref().is_some_and(|saved| *saved != hash)
    {
        return Err(Error::Response(
            "Archived audio SHA-256 differs from the publication",
        ));
    }
    record.sha256 = Some(hash);
    save(directory, &record)?;
    file.persist_noclobber(audio)
        .map_err(|e| Error::Archive(e.error))?;
    Ok(record)
}

#[cfg(test)]
mod directory_tests {
    use super::*;

    #[test]
    fn retry_syncs_the_parent_even_when_the_previous_attempt_created_the_directory(
    ) -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("recording");
        fs::create_dir(&path)?;
        let result = make_directory(&path, &mut |parent| {
            assert_eq!(parent, root.path());
            Err(io::ErrorKind::StorageFull.into())
        });
        assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::StorageFull));
        Ok(())
    }
}
