use futures_util::FutureExt;
use rusterisk_server::ControlError;
use rusterisk_test_support::Wait;
use std::{
    fs::File,
    io::Read,
    net::SocketAddr,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
};

pub fn failure(error: impl std::fmt::Display) -> ControlError {
    ControlError::Adapter(error.to_string())
}

pub fn combine<T>(
    primary: Result<T, ControlError>,
    cleanup: Result<(), ControlError>,
) -> Result<T, ControlError> {
    match (primary, cleanup) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(error), Ok(())) | (Ok(_), Err(error)) => Err(error),
        (Err(primary), Err(cleanup)) => Err(failure(format!(
            "{primary}; process cleanup failed: {cleanup}"
        ))),
    }
}

#[derive(serde::Deserialize)]
struct Log {
    fields: Fields,
}

#[derive(serde::Deserialize)]
struct Fields {
    message: String,
    http: Option<SocketAddr>,
    phone: Option<SocketAddr>,
}

pub struct ChildServer {
    pub(super) child: Child,
    address: SocketAddr,
    pub phone: Option<SocketAddr>,
    pub scenario_limit: Wait,
}

fn terminate(child: &mut Child) -> Result<ExitStatus, ControlError> {
    if let Some(status) = child.try_wait().map_err(failure)? {
        return Ok(status);
    }
    if let Err(primary) = child.kill() {
        return match child.try_wait().map_err(failure)? {
            Some(status) => Ok(status),
            None => Err(failure(primary)),
        };
    }
    rusterisk_test_support::child_exit(child, Wait::Ready).map_err(failure)
}

fn ready_line(
    path: &Path,
    phone_only: bool,
) -> Result<Option<(SocketAddr, Option<SocketAddr>)>, ControlError> {
    let mut bytes = Vec::new();
    File::open(path)
        .map_err(failure)?
        .take(65537)
        .read_to_end(&mut bytes)
        .map_err(failure)?;
    if bytes.len() > 65536 {
        return Err(ControlError::Capacity);
    }
    for line in bytes.split_inclusive(|byte| *byte == b'\n') {
        if line.last() != Some(&b'\n') {
            continue;
        }
        let log: Log = serde_json::from_slice(line)?;
        if log.fields.message == "server ready" {
            let address = if phone_only {
                if log.fields.http.is_some() {
                    return Err(ControlError::Invalid("Unexpected HTTP listener"));
                }
                log.fields
                    .phone
                    .ok_or(ControlError::Invalid("Missing phone listener"))?
            } else {
                log.fields
                    .http
                    .ok_or(ControlError::Invalid("Missing HTTP listener"))?
            };
            let expected =
                address.ip().is_loopback() || (phone_only && address.ip().is_unspecified());
            if !expected || address.port() == 0 {
                return Err(ControlError::Adapter("invalid process listener".into()));
            }
            return Ok(Some((address, log.fields.phone)));
        }
    }
    Ok(None)
}

impl ChildServer {
    pub async fn supervise<T>(
        &mut self,
        scenario: impl std::future::Future<Output = Result<T, ControlError>>,
    ) -> Result<T, ControlError> {
        let outcome = self
            .scenario_limit
            .bounded(std::panic::AssertUnwindSafe(scenario).catch_unwind())
            .await
            .map_err(failure)
            .and_then(|joined| {
                joined.map_err(|payload| {
                    let message = payload
                        .downcast_ref::<String>()
                        .map(String::as_str)
                        .or_else(|| payload.downcast_ref::<&str>().copied())
                        .unwrap_or("unknown panic");
                    failure(format!("Server scenario panicked: {message}"))
                })
            })
            .and_then(|result| result);
        combine(outcome, self.terminate().map(|_| ()))
    }

    pub async fn start(settings: &Path, data: &Path, log: PathBuf) -> Result<Self, ControlError> {
        Self::start_from(
            Path::new(env!("CARGO_BIN_EXE_rusterisk")),
            settings,
            data,
            log,
        )
        .await
    }

    pub async fn start_from(
        binary: &Path,
        settings: &Path,
        data: &Path,
        log: PathBuf,
    ) -> Result<Self, ControlError> {
        let config =
            rusterisk_config::Config::load(settings).map_err(ControlError::Configuration)?;
        let address = if config.http_enabled() {
            config.http.bind
        } else {
            config
                .transports
                .first()
                .ok_or(ControlError::Invalid("Missing phone transport"))?
                .bind
        };
        Self::spawn(binary, settings, data, address, log, !config.http_enabled()).await
    }

    async fn spawn(
        binary: &Path,
        settings: &Path,
        data: &Path,
        address: SocketAddr,
        log: PathBuf,
        phone_only: bool,
    ) -> Result<Self, ControlError> {
        let output = File::create_new(&log).map_err(failure)?;
        let errors = File::create_new(log.with_extension("stderr")).map_err(failure)?;
        let mut changes = rusterisk_test_support::DirectoryChanges::new(&log).map_err(failure)?;
        let child = Command::new(binary)
            .arg("--config-dir")
            .arg(settings)
            .arg("--data-dir")
            .arg(data)
            .stdin(Stdio::null())
            .stdout(Stdio::from(output))
            .stderr(Stdio::from(errors))
            .spawn()
            .map_err(failure)?;
        let mut server = Self {
            child,
            address,
            phone: None,
            scenario_limit: Wait::Scenario,
        };
        #[cfg(windows)]
        let mut recheck = tokio::time::interval(Wait::Quiet.duration());
        let ready = Wait::Ready
            .bounded(async {
                loop {
                    if let Some(status) = server.child.try_wait().map_err(failure)? {
                        return Err(failure(format!("server exited before readiness: {status}")));
                    }
                    if let Some((reported, phone)) = ready_line(&log, phone_only)? {
                        if reported.ip() != address.ip()
                            || (address.port() != 0 && reported != address)
                        {
                            return Err(ControlError::Invalid("Unexpected server listener"));
                        }
                        server.address = reported;
                        server.phone = phone;
                        return Ok(());
                    }
                    #[cfg(windows)]
                    tokio::select! {
                        changed = changes.changed() => changed.map_err(failure)?,
                        _ = recheck.tick() => {}
                    }
                    #[cfg(not(windows))]
                    changes.changed().await.map_err(failure)?;
                }
            })
            .await
            .map_err(|error| failure(format!("server startup log: {error}")))
            .and_then(|result| result);
        match ready {
            Ok(()) => Ok(server),
            Err(primary) => combine(Err(primary), server.terminate().map(|_| ())),
        }
    }

    pub const fn address(&self) -> SocketAddr {
        self.address
    }

    pub fn terminate(&mut self) -> Result<ExitStatus, ControlError> {
        terminate(&mut self.child)
    }
}

impl Drop for ChildServer {
    fn drop(&mut self) {
        if let Err(error) = self.terminate() {
            eprintln!("Failed to reap the server: {error}");
        }
    }
}
