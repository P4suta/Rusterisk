#[path = "support/time.rs"]
pub mod test_time;
use axum::{
    http::{HeaderMap, StatusCode},
    routing::{on, MethodFilter},
    Router,
};
use std::{
    io,
    process::{Output, Stdio},
};
use tokio::{net::TcpListener, process::Command};

mod support;

async fn invoke(arguments: &[&str], password: &[u8]) -> io::Result<Output> {
    let child = Command::new(env!("CARGO_BIN_EXE_rusterisk-cli"))
        .args(arguments)
        .env_remove("REQUEST_METHOD")
        .env("HTTP_PROXY", "http://127.0.0.1:0")
        .env("NO_PROXY", "")
        .kill_on_drop(true)
        .stdin(support::password_input(password)?)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    crate::test_time::Wait::Ready
        .bounded(child.wait_with_output())
        .await?
}

async fn exchange(
    command: &str,
    method: MethodFilter,
    path: &str,
    status: StatusCode,
    body: &'static str,
) -> io::Result<Output> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let origin = format!("http://{}", listener.local_addr()?);
    let router = Router::new().route(
        path,
        on(method, move |headers: HeaderMap| async move {
            if headers
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                == Some("Basic dGVzdDpzYW1wbGU=")
            {
                (status, body)
            } else {
                (StatusCode::UNAUTHORIZED, "")
            }
        }),
    );
    let arguments = [
        command,
        "--server",
        &origin,
        "--username",
        "test",
        "--password-stdin",
    ];
    tokio::select! {
        result = invoke(&arguments, b"sample\r\n") => result,
        result = axum::serve(listener, router) => Err(io::Error::other(format!("fixture stopped: {result:?}"))),
    }
}

#[tokio::test]
async fn loopback_commands_bypass_the_proxy_and_require_completed_responses() -> io::Result<()> {
    let ping = exchange(
        "ping",
        MethodFilter::GET,
        "/ari/asterisk/ping",
        StatusCode::OK,
        r#"{"ping":"pong","timestamp":"2026-11-20T00:00:00Z","asterisk_id":"telephone"}"#,
    )
    .await?;
    assert!(
        ping.status.success(),
        "{}",
        String::from_utf8_lossy(&ping.stderr)
    );
    assert_eq!(ping.stdout, b"pong\n");
    let malformed = exchange(
        "ping",
        MethodFilter::GET,
        "/ari/asterisk/ping",
        StatusCode::OK,
        "{}",
    )
    .await?;
    assert!(!malformed.status.success());
    let success = exchange(
        "reload",
        MethodFilter::POST,
        "/rusterisk/configuration/reload",
        StatusCode::NO_CONTENT,
        "",
    )
    .await?;
    assert!(
        success.status.success(),
        "{}",
        String::from_utf8_lossy(&success.stderr)
    );
    assert_eq!(success.stdout, b"Configuration reloaded.\n");
    let pending = exchange(
        "reload",
        MethodFilter::POST,
        "/rusterisk/configuration/reload",
        StatusCode::ACCEPTED,
        "",
    )
    .await?;
    assert_eq!(pending.status.code(), Some(1));
    assert!(pending.stdout.is_empty());
    assert!(String::from_utf8_lossy(&pending.stderr).contains("202"));
    Ok(())
}

#[tokio::test]
async fn archiving_verifies_saved_bytes_and_retries_only_the_original_publication() -> io::Result<()>
{
    use axum::response::IntoResponse;
    use axum::routing::get;
    use std::future::IntoFuture;
    const TAG: &str = "\"11111111111111111111111111111111\"";
    let root = tempfile::tempdir()?;
    let audio = root.path().join("desk/desk.wav");
    let manifest = root.path().join("desk/publication.json");
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let origin = format!("http://{}", listener.local_addr()?);
    let (trace, mut requests) = tokio::sync::mpsc::channel(4);
    let reads = trace.clone();
    let (replacement, changed) = tokio::sync::watch::channel(false);
    let stored = audio.clone();
    let router = Router::new().route(
        "/rusterisk/recordings/desk/archive",
        get(move || {
            let trace = reads.clone();
            async move {
                if trace.try_send("get").is_err() {
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
                ([("etag", TAG)], &b"known audio"[..]).into_response()
            }
        })
        .delete(move |headers: HeaderMap| {
            let trace = trace.clone();
            let stored = stored.clone();
            let manifest = manifest.clone();
            let changed = *changed.borrow();
            async move {
                if headers.get("if-match").and_then(|v| v.to_str().ok()) != Some(TAG)
                    || std::fs::read(stored).ok().as_deref() != Some(b"known audio")
                    || !manifest.is_file()
                    || trace.try_send("delete").is_err()
                {
                    return StatusCode::BAD_REQUEST;
                }
                if changed {
                    StatusCode::PRECONDITION_FAILED
                } else {
                    StatusCode::SERVICE_UNAVAILABLE
                }
            }
        }),
    );
    let server = tokio::spawn(axum::serve(listener, router).into_future());
    let arguments = [
        "recordings",
        "archive",
        "desk",
        "--output-dir",
        root.path()
            .to_str()
            .ok_or(io::Error::other("invalid test path"))?,
        "--server",
        &origin,
        "--username",
        "test",
        "--password-stdin",
    ];
    let result = async {
        let first = invoke(&arguments, b"sample\n").await?;
        assert_eq!(first.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&first.stderr).contains("503"));
        assert_eq!(requests.try_recv().ok(), Some("get"));
        assert_eq!(requests.try_recv().ok(), Some("delete"));
        replacement.send_replace(true);
        let second = invoke(&arguments, b"sample\n").await?;
        assert!(String::from_utf8_lossy(&second.stderr).contains("412"));
        assert_eq!(requests.try_recv().ok(), Some("delete"));
        std::fs::write(&audio, b"wrong audio")?;
        let corrupt = invoke(&arguments, b"sample\n").await?;
        assert!(String::from_utf8_lossy(&corrupt.stderr).contains("SHA-256"));
        assert!(requests.try_recv().is_err());
        Ok(())
    }
    .await;
    server.abort();
    match server.await {
        Err(e) if e.is_cancelled() => {}
        Err(e) => return Err(io::Error::other(e)),
        Ok(r) => r?,
    }
    result
}

#[tokio::test]
async fn an_interrupted_download_keeps_the_server_copy_and_resumes_the_same_publication(
) -> io::Result<()> {
    use crate::test_time::Wait;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    const TAG: &str = "\"22222222222222222222222222222222\"";
    let directory = tempfile::tempdir()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let origin = format!("http://{}", listener.local_addr()?);
    let args = [
        "recordings",
        "archive",
        "clip",
        "--output-dir",
        directory
            .path()
            .to_str()
            .ok_or(io::Error::other("Invalid test path"))?,
        "--server",
        &origin,
        "--username",
        "reader",
        "--password-stdin",
    ];
    for interrupted in [true, false] {
        let requests = async {
            let (stream, _) = listener.accept().await?;
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            stream.read_line(&mut line).await?;
            assert!(line.starts_with("GET /rusterisk/recordings/clip/archive "));
            while line != "\r\n" {
                line.clear();
                if stream.read_line(&mut line).await? == 0 {
                    return Err(io::Error::other("Unexpected end of request"));
                }
            }
            let payload = if interrupted { "aud" } else { "audio" };
            stream.get_mut().write_all(format!("HTTP/1.1 200 OK\r\nETag: {TAG}\r\nContent-Length: 5\r\nConnection: close\r\n\r\n{payload}").as_bytes()).await?;
            stream.get_mut().shutdown().await?;
            drop(stream);
            if interrupted {
                return Ok(());
            }
            let (stream, _) = listener.accept().await?;
            let mut stream = BufReader::new(stream);
            let mut lines = Vec::new();
            for _ in 0..24 {
                let mut line = String::new();
                stream.read_line(&mut line).await?;
                if line == "\r\n" {
                    break;
                }
                lines.push(line.trim().to_ascii_lowercase());
            }
            assert!(
                lines.first().is_some_and(
                    |line| line.starts_with("delete /rusterisk/recordings/clip/archive ")
                )
            );
            assert!(lines.contains(&format!("if-match: {TAG}")));
            assert_eq!(
                std::fs::read(directory.path().join("clip/clip.wav"))?,
                b"audio"
            );
            stream
                .get_mut()
                .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                .await?;
            Ok(())
        };
        let (output, ()) = Wait::Ready
            .bounded(async { tokio::try_join!(invoke(&args, b"sample\n"), requests) })
            .await??;
        assert_eq!(output.status.success(), !interrupted);
        assert_eq!(
            directory.path().join("clip/clip.wav").try_exists()?,
            !interrupted
        );
        let metadata: serde_json::Value = serde_json::from_slice(&std::fs::read(
            directory.path().join("clip/publication.json"),
        )?)?;
        assert_eq!(metadata["etag"], TAG);
    }
    Ok(())
}

#[tokio::test]
async fn history_reads_an_authenticated_page_and_prints_its_cursor() -> io::Result<()> {
    let page = exchange("history", MethodFilter::GET, "/rusterisk/call-history", StatusCode::OK,
        r#"{"records":[{"id":"a","channel":"desk","generation":1,"started_at":"start","ended_at":null,"outcome":"active"}],"next_cursor":"2.1"}"#).await?;
    assert!(
        page.status.success(),
        "{}",
        String::from_utf8_lossy(&page.stderr)
    );
    let output = String::from_utf8_lossy(&page.stdout);
    assert!(output.contains("desk") && output.contains("2.1"));
    Ok(())
}

#[tokio::test]
async fn command_line_help_and_input_failures_work_without_a_server() -> io::Result<()> {
    let subcommand_help = invoke(&["reload", "--help"], b"").await?;
    assert!(subcommand_help.status.success());
    assert!(String::from_utf8_lossy(&subcommand_help.stdout).contains("--server"));
    let unknown = invoke(&["unrecognized", "--help"], b"").await?;
    assert_eq!(unknown.status.code(), Some(2));
    let help = invoke(&["--help"], b"").await?;
    assert!(help.status.success());
    let usage = String::from_utf8_lossy(&help.stdout);
    assert!(
        usage.contains("ping") && usage.contains("reload") && usage.contains("--password-stdin")
    );
    for command in [
        "history",
        "doctor storage",
        "recordings archive NAME --output-dir",
    ] {
        assert!(usage.contains(command), "missing command: {command}");
    }
    let version = invoke(&["--version"], b"").await?;
    assert_eq!(
        String::from_utf8_lossy(&version.stdout).trim(),
        concat!("rusterisk-cli ", env!("CARGO_PKG_VERSION"))
    );
    let invalid = invoke(
        &[
            "ping",
            "--server",
            "http://127.0.0.1:9",
            "--username",
            "test",
            "--password-stdin",
        ],
        b"sample\nextra\n",
    )
    .await?;
    assert_eq!(invalid.status.code(), Some(2));
    assert!(invalid.stdout.is_empty());
    assert!(!String::from_utf8_lossy(&invalid.stderr).contains("sample"));
    Ok(())
}
