use super::run;
use std::{ffi::OsStr, fs, io, net::TcpListener, path::Path};

fn settings(root: &Path, http: &TcpListener, dialplan: &str) -> io::Result<()> {
    let directory = root.join("config");
    fs::create_dir(&directory)?;
    let sample = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config");
    for file in ["ari.conf", "pjsip.conf", "rtp.conf"] {
        fs::copy(sample.join(file), directory.join(file))?;
    }
    fs::write(
        directory.join("http.conf"),
        format!(
            "[general]\nbindaddr=127.0.0.1\nbindport={}\n",
            http.local_addr()?.port()
        ),
    )?;
    fs::write(directory.join("extensions.conf"), dialplan)
}

#[test]
fn explain_traces_static_numbers_and_labels_call_time_routes_without_binding() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    settings(root.path(), &listener, "[office]\nexten => 10,1,Goto(desk,12,1)\nexten => 11,1,Goto(${TARGET},1)\nexten => _9X.,1,Dial(PJSIP/${EXTEN}@gateway)\n[desk]\nexten => 12,1,Dial(PJSIP/alice&PJSIP/bob)\nexten => 13,1,Stasis(reception)\n")?;
    let output = run(
        root.path(),
        &[OsStr::new("--explain"), OsStr::new("--check-config")],
    )?;
    let stdout = String::from_utf8(output.stdout).map_err(io::Error::other)?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    for text in [
        "office/10",
        "Goto",
        "desk/12",
        "PJSIP/alice",
        "PJSIP/bob",
        "office/11",
        "office/_9X.",
        "call time",
        "Stasis",
        "reception",
    ] {
        assert!(stdout.contains(text), "missing {text}: {stdout}");
    }
    assert!(!stdout.contains("development-"));
    assert!(!root.path().join("data").exists());
    for args in [
        &["--explain"][..],
        &["--check-config", "--explain", "--explain"],
    ] {
        let args: Vec<_> = args.iter().map(OsStr::new).collect();
        assert_eq!(run(root.path(), &args)?.status.code(), Some(2));
    }
    Ok(())
}
