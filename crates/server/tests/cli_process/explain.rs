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
fn explain_keeps_other_routes_when_application_arguments_are_rejected() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let plan = concat!(
        "[office]\n",
        "exten => 101,1,Hangup()\n",
        "exten => 200,1,Dial(PJSIP/bob,20,t)\n",
        "exten => 201,1,Dial(PJSIP/bob,0)\n",
        "exten => 202,1,Dial(SIP/private-peer)\n",
        "exten => 203,1,Dial(PJSIP/bob,private-timeout)\n",
        "exten => 204,1,Set(private-variable)\n",
        "exten => 205,1,Wait(private-duration)\n",
        "exten => 206,1,Goto(101,private-priority)\n",
        "exten => 207,1,Stasis()\n",
        "exten => 208,1,AGI(private-script)\n",
        "exten => 102,1,Dial(PJSIP/alice)\n",
    );
    settings(root.path(), &listener, plan)?;
    let plain = run(root.path(), &[OsStr::new("--check-config")])?;
    assert_eq!(plain.status.code(), Some(2));
    assert_eq!(
        plain.stderr,
        b"rusterisk: extensions.conf:3: unsupported Dial arguments\n"
    );
    let explained = run(
        root.path(),
        &[OsStr::new("--check-config"), OsStr::new("--explain")],
    )?;
    assert_eq!(explained.status.code(), plain.status.code());
    assert_eq!(explained.stderr, plain.stderr);
    let report = String::from_utf8(explained.stdout).map_err(io::Error::other)?;
    for (i, app) in [
        "Dial", "Dial", "Dial", "Dial", "Set", "Wait", "Goto", "Stasis", "AGI",
    ]
    .iter()
    .enumerate()
    {
        let location = format!(
            "extensions.conf:{}  office/{},1  port unsupported {app} ",
            i + 3,
            i + 200
        );
        assert!(report.contains(&location), "missing {location} in {report}");
    }
    assert!(report.contains("office/101,1 Hangup"));
    assert!(report.contains("office/102,1 Dial   PJSIP/alice"));
    assert!(!report.contains("private-"));
    Ok(())
}

#[test]
fn explain_traces_static_numbers_and_labels_call_time_routes_without_binding() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    settings(root.path(), &listener, "[office]\nexten => 10,1,Goto(desk,12,1)\nexten => 11,1,Goto(${TARGET},1)\nexten => _9X.,1,Dial(PJSIP/${EXTEN}@gateway)\n[desk]\nexten => 12,1,Dial(PJSIP/alice&PJSIP/bob)\nsame => n,Dial(PJSIP/charlie)\nexten => 13,1,Stasis(reception)\nsame => n,Goto(desk,12,1)\n")?;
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
        "if Dial returns",
        "PJSIP/charlie",
        "if Stasis returns",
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

#[test]
fn explain_leaves_aliases_of_rejected_priorities_unresolved() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let plan = concat!(
        "[office]\n",
        "exten => 30,1,Goto(101,1)\n",
        "exten => 31,1,Goto(1-0-1,2)\n",
        "exten => 32,1,Goto(lobby,101,1)\n",
        "exten => 101,1,AGI(private-script)\n",
        "exten => 10-1,1,Dial(PJSIP/ambiguous)\n",
        "exten => 1-01,1,Dial(PJSIP/also-ambiguous)\n",
        "exten => 101,2,Dial(PJSIP/charlie)\n",
        "exten => _10X,1,Dial(PJSIP/pattern-fallback)\n",
        "[lobby]\n",
        "exten => 10-1,1,Dial(PJSIP/alice)\n",
    );
    settings(root.path(), &listener, plan)?;
    let output = run(
        root.path(),
        &[OsStr::new("--check-config"), OsStr::new("--explain")],
    )?;
    assert_eq!(output.status.code(), Some(2));
    let report = String::from_utf8(output.stdout).map_err(io::Error::other)?;
    for (start, expected) in [
        ("office/30", "route unresolved in partial dialplan"),
        ("office/31", "PJSIP/charlie"),
        ("office/32", "PJSIP/alice"),
    ] {
        assert!(
            report
                .lines()
                .any(|line| line.starts_with(start) && line.contains(expected)),
            "missing {start} -> {expected} in {report}"
        );
    }
    assert!(!report.contains("PJSIP/ambiguous"));
    assert!(!report.contains("PJSIP/also-ambiguous"));
    Ok(())
}

#[test]
fn explain_identifies_migration_work_and_preserves_the_validation_failure() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    settings(root.path(), &listener, "[office]\nexten => 20,1,Answer()\nsame => n,AGI(private-script,private-value)\nexten => 21,1,Queue(private-queue)\nexten => 22,1,EAGI(private-script,${DB(private-value)})\nexten => 30,1,Goto(31,1)\nexten => 31,1,Dial(PJSIP/bob)\nexten => 32,1,Goto(20,2)\nexten => 40,1,AGI(private-script)\nexten => 40,1,Dial(PJSIP/ambiguous)\n")?;
    let plain = run(root.path(), &[OsStr::new("--check-config")])?;
    assert_eq!(plain.status.code(), Some(2));
    assert_eq!(
        plain.stderr,
        b"rusterisk: extensions.conf:3: unsupported application or arguments\n"
    );
    let output = run(
        root.path(),
        &[OsStr::new("--check-config"), OsStr::new("--explain")],
    )?;
    assert_eq!(output.status.code(), plain.status.code());
    assert_eq!(output.stderr, plain.stderr);
    let report = String::from_utf8(output.stdout).map_err(io::Error::other)?;
    for text in [
        "extensions.conf:3",
        "office/20",
        "AGI",
        "extensions.conf:4",
        "office/21",
        "Queue",
        "extensions.conf:5",
        "EAGI",
        "office/30",
        "PJSIP/bob",
    ] {
        assert!(report.contains(text), "missing {text}: {report}");
    }
    assert!(report
        .lines()
        .any(|line| line.contains("office/32")
            && line.contains("route unresolved in partial dialplan")));
    assert!(!report.contains("PJSIP/ambiguous"));
    assert!(!report.contains("private-"));
    assert!(!report.contains("Configuration valid."));
    Ok(())
}
