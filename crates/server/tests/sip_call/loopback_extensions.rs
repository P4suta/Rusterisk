use super::{
    answer_dialog_at,
    call_paths::{AppTrial, CallPath, Phones, Recovery, TransferTrial},
    exchange, failure, final_response, finish_bye,
    process::{combine, ChildServer},
    registrar::{refresh, Scope},
    start_invitation_as,
    transfer_peer::Peer,
    transfer_signals::acknowledge,
    AudioPeer, BranchNamespace, Invitation, RemoteTarget,
};
use rsipstack::sip::{headers::untyped::ToTypedHeader, HeadersExt, Method, Response};
use rusterisk_config::{Auth, Config};
use rusterisk_media::{AudioFormat, RtpSender};
use rusterisk_server::ControlError;
use rusterisk_sip::Session;
use std::{
    fs,
    net::{Ipv4Addr, SocketAddr},
    path::Path,
};

pub(super) async fn dialog_request(
    phone: &Peer,
    answer: &Response,
    method: Method,
    sequence: u32,
) -> Result<String, ControlError> {
    let remote = RemoteTarget::received(answer).map_err(failure)?;
    let branch = BranchNamespace::random()?.branch(0).to_string();
    let packet = format!("{method} {} SIP/2.0\r\nVia: SIP/2.0/UDP {};branch={branch};rport\r\nFrom: {}\r\nTo: {}\r\nCall-ID: {}\r\nCSeq: {sequence} {method}\r\nMax-Forwards: 70\r\nContent-Length: 0\r\n\r\n",
        remote.uri, phone.contact()?, answer.from_header().map_err(failure)?.value(),
        answer.to_header().map_err(failure)?.value(), answer.call_id_header().map_err(failure)?.value());
    phone
        .signal
        .send_to(packet.as_bytes(), remote.address)
        .await
        .map_err(failure)?;
    Ok(branch)
}

#[tokio::test]
async fn a_hangup_waits_for_the_matching_final_response() -> Result<(), ControlError> {
    let socket = tokio::net::UdpSocket::bind("127.0.0.1:0")
        .await
        .map_err(failure)?;
    let destination = socket.local_addr().map_err(failure)?;
    let expected = "z9hG4bK-current";
    for (status, sequence, branch, call_id) in [
        ("200 OK", "2 INVITE", expected, "call"),
        ("200 OK", "3 BYE", "z9hG4bK-delayed", "call"),
        ("200 OK", "4 BYE", expected, "call"),
        ("200 OK", "3 BYE", expected, "other"),
        ("180 Ringing", "3 BYE", expected, "call"),
        ("202 Accepted", "3 BYE", expected, "call"),
    ] {
        let reply = format!("SIP/2.0 {status}\r\nVia: SIP/2.0/UDP {destination};branch={branch}\r\nFrom: <sip:a@localhost>;tag=a\r\nTo: <sip:b@localhost>;tag=b\r\nCall-ID: {call_id}\r\nCSeq: {sequence}\r\nContent-Length: 0\r\n\r\n");
        socket
            .send_to(reply.as_bytes(), destination)
            .await
            .map_err(failure)?;
    }
    assert_eq!(
        bye_response(&socket, "call", 3, expected)
            .await?
            .status_code
            .code(),
        202
    );
    Ok(())
}

pub(super) async fn bye_response(
    signal: &tokio::net::UdpSocket,
    call_id: &str,
    sequence: u32,
    branch: &str,
) -> Result<Response, ControlError> {
    super::final_response_matching(signal, |response| {
        let cseq = response
            .cseq_header()
            .map_err(failure)?
            .typed()
            .map_err(failure)?;
        let via = response
            .top_via_header()
            .map_err(failure)?
            .typed()
            .map_err(failure)?;
        Ok(cseq.method == Method::Bye
            && cseq.seq == sequence
            && via.branch().is_some_and(|sent| sent.value() == branch)
            && response.call_id_header().map_err(failure)?.value() == call_id)
    })
    .await
}

pub(super) async fn call(
    target: SocketAddr,
    caller: &Peer,
    account: &Auth,
    number: &str,
    callee: &Peer,
    expected_user: &str,
) -> Result<(), ControlError> {
    call_during(
        target,
        caller,
        (&account.username, account.password.expose()),
        number,
        callee,
        expected_user,
        async |_| Ok(()),
    )
    .await
}

pub(super) async fn call_during(
    target: SocketAddr,
    caller: &Peer,
    (username, password): (&str, &str),
    number: &str,
    callee: &Peer,
    expected_user: &str,
    connected: impl AsyncFnOnce(String) -> Result<(), ControlError>,
) -> Result<(), ControlError> {
    start_invitation_as(
        &caller.signal,
        target,
        caller.contact()?,
        caller.media()?,
        Invitation {
            extension: number,
            call_id: &uuid::Uuid::new_v4().to_string(),
            from_tag: "calling-phone",
        },
        username,
        password,
    )
    .await
    .map_err(|error| failure(format!("INVITE {number} authentication: {error}")))?;
    connected_call(caller, number, callee, expected_user, connected).await
}

/// Answers one phone of a group after both phones ring.
pub(super) async fn group_call_during(
    target: SocketAddr,
    caller: &Peer,
    account: &Auth,
    number: &str,
    (callee, expected_user): (&Peer, &str),
    (other, other_user): (&Peer, &str),
    connected: impl AsyncFnOnce(String) -> Result<(), ControlError>,
) -> Result<(), ControlError> {
    use super::test_line;
    test_line::invite(caller, target, account, number).await?;
    // An immediate answer can end the group call before the server invites the other phone.
    for phone in [callee, other] {
        rusterisk_test_support::Wait::Ready
            .bounded(phone.signal.peek_from(&mut [0; 1]))
            .await
            .map_err(|error| failure(format!("INVITE {number} group: {error}")))?
            .map_err(failure)?;
    }
    tokio::try_join!(
        test_line::ring_until_cancelled(other, other_user),
        connected_call(caller, number, callee, expected_user, connected)
    )?;
    Ok(())
}

pub(super) async fn call_after(
    target: SocketAddr,
    caller: &Peer,
    account: &Auth,
    number: &str,
    (callee, expected_user): (&Peer, &str),
    seconds: u64,
    connected: impl AsyncFnOnce(String) -> Result<(), ControlError>,
) -> Result<(), ControlError> {
    use rusterisk_test_support::Wait;
    use std::time::Duration;
    let started = tokio::time::Instant::now();
    super::test_line::invite(caller, target, account, number).await?;
    let expected = Duration::from_secs(seconds);
    let limit = if expected >= Wait::Scenario.duration() {
        Wait::Forwarding
    } else {
        Wait::Scenario
    };
    limit
        .bounded(callee.signal.peek_from(&mut [0; 1]))
        .await
        .map_err(failure)?
        .map_err(failure)?;
    let elapsed = started.elapsed();
    assert!(
        elapsed + Duration::from_millis(1) >= expected,
        "Phone rang early after {elapsed:?}"
    );
    assert!(
        elapsed < expected + Wait::Io.duration(),
        "Phone rang late after {elapsed:?}"
    );
    connected_call(caller, number, callee, expected_user, connected).await
}

async fn connected_call(
    caller: &Peer,
    number: &str,
    callee: &Peer,
    expected_user: &str,
    connected: impl AsyncFnOnce(String) -> Result<(), ControlError>,
) -> Result<(), ControlError> {
    let caller_answer = async {
        let answer = final_response(&caller.signal).await?;
        if answer.status_code.code() != 200 {
            return Err(failure(format!(
                "Extension {number} returned {}",
                answer.status_code
            )));
        }
        dialog_request(caller, &answer, Method::Ack, 2).await?;
        Ok(answer)
    };
    let callee_answer = async {
        let (media, dialog, ack) = answer_dialog_at(
            &callee.signal,
            callee.contact()?,
            callee.media()?,
            Some(expected_user),
        )
        .await?;
        acknowledge(&callee.signal, &ack).await?;
        Ok((media, dialog))
    };
    let (answer, (remote, dialog)) = tokio::try_join!(caller_answer, callee_answer)
        .map_err(|error| failure(format!("INVITE {number} answer: {error}")))?;
    let session = Session::parse(
        std::str::from_utf8(&answer.body).map_err(failure)?,
        &[rusterisk_config::Codec::Pcmu],
    )
    .map_err(failure)?;
    let mut left = AudioPeer {
        socket: &caller.audio,
        target: session.remote,
        sender: RtpSender::new(AudioFormat::Pcmu, 0, [7; 10]).map_err(failure)?,
        sample: 4000,
    };
    let mut right = AudioPeer {
        socket: &callee.audio,
        target: remote,
        sender: RtpSender::new(AudioFormat::Pcmu, 0, [8; 10]).map_err(failure)?,
        sample: -7000,
    };
    exchange(&mut left, &mut right, (-7000, 4000))
        .await
        .map_err(|error| failure(format!("RTP {number}: {error}")))?;
    connected(dialog).await?;
    recover_after_reordered_audio(&mut left, &mut right).await?;
    let branch = dialog_request(caller, &answer, Method::Bye, 3).await?;
    let call_id = answer.call_id_header().map_err(failure)?.value();
    let (reply, ()) = tokio::try_join!(
        bye_response(&caller.signal, call_id, 3, &branch),
        finish_bye(&callee.signal)
    )
    .map_err(|error| failure(format!("BYE {number}: {error}")))?;
    if reply.status_code.code() != 200 {
        return Err(ControlError::Invalid(
            "Expected the caller's hangup to succeed",
        ));
    }
    Ok(())
}

#[test]
fn packaged_trials_use_both_shipped_directories_and_run_the_cli() {
    let root = Path::new("extracted");
    let trials = packaged_trials(root);
    assert_eq!(trials.len(), 22);
    assert!(trials.iter().any(|(kind, source)| matches!(
        kind,
        NativeTrial::Calls(CallPath::RegisteredExtensions)
    ) && source == &root.join("config")));
    for trial in [
        NativeTrial::Calls(CallPath::IncomingTrunk),
        NativeTrial::Calls(CallPath::OutgoingTrunk),
        NativeTrial::CrossedAnswers,
        NativeTrial::Cutover,
        NativeTrial::Recovery(Recovery::Busy),
        NativeTrial::Recovery(Recovery::Unanswered),
        NativeTrial::Recovery(Recovery::CancelledConsultation),
        NativeTrial::Transfer(TransferTrial::Direct),
        NativeTrial::Transfer(TransferTrial::Attended),
        NativeTrial::Transfer(TransferTrial::RetryAfterBusy),
        NativeTrial::Refresh(Scope::Origin),
        NativeTrial::Refresh(Scope::Proxy),
        NativeTrial::Unanswered,
        NativeTrial::App(AppTrial::Offline),
        NativeTrial::App(AppTrial::Late),
        NativeTrial::App(AppTrial::Disconnected),
        NativeTrial::App(AppTrial::Choose),
        NativeTrial::App(AppTrial::Originate),
        NativeTrial::App(AppTrial::Digits),
        NativeTrial::App(AppTrial::Playback),
        NativeTrial::App(AppTrial::Recording),
    ] {
        assert!(trials.contains(&(trial, root.join("office"))));
    }
}

async fn recover_after_reordered_audio(
    left: &mut AudioPeer<'_>,
    right: &mut AudioPeer<'_>,
) -> Result<(), ControlError> {
    let earlier = |peer: &mut AudioPeer<'_>| -> Result<rusterisk_media::EncodedRtp, ControlError> {
        peer.sender
            .packet(rusterisk_media::Frame::new(&[peer.sample; 160], 8000).map_err(failure)?)
            .map_err(failure)?
            .encode()
            .map_err(failure)
    };
    let mut delivery = tokio::time::interval(std::time::Duration::from_millis(30));
    delivery.tick().await;
    let delayed = [earlier(left)?, earlier(right)?];
    left.send().await?;
    right.send().await?;
    delivery.tick().await;
    for (socket, target, packet) in [
        (left.socket, left.target, &delayed[0]),
        (right.socket, right.target, &delayed[1]),
    ] {
        socket
            .data()
            .send_to(packet, target)
            .await
            .map_err(failure)?;
    }
    left.sample = -3000;
    right.sample = 8000;
    exchange(left, right, (8000, -3000)).await
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NativeTrial {
    Calls(CallPath),
    Cutover,
    CrossedAnswers,
    Recovery(Recovery),
    Transfer(TransferTrial),
    Refresh(Scope),
    Unanswered,
    App(AppTrial),
}

#[tokio::test]
async fn the_source_phone_receives_the_selected_local_sound() -> Result<(), ControlError> {
    run_native(NativeTrial::App(AppTrial::Playback)).await
}

#[tokio::test]
async fn the_saved_recording_contains_audio_from_both_phones() -> Result<(), ControlError> {
    run_native(NativeTrial::App(AppTrial::Recording)).await
}

#[tokio::test]
async fn the_app_and_phones_exchange_digits_during_the_call() -> Result<(), ControlError> {
    run_native(NativeTrial::App(AppTrial::Digits)).await
}

#[tokio::test]
async fn a_retried_request_connects_only_the_authorized_phones_once() -> Result<(), ControlError> {
    run_native(NativeTrial::App(AppTrial::Originate)).await
}

#[tokio::test]
async fn a_repeated_destination_choice_rings_one_phone_and_preserves_the_id(
) -> Result<(), ControlError> {
    run_native(NativeTrial::App(AppTrial::Choose)).await
}

#[tokio::test]
async fn a_disconnected_app_sends_the_live_call_to_the_configured_phone() -> Result<(), ControlError>
{
    run_native(NativeTrial::App(AppTrial::Disconnected)).await
}

#[tokio::test]
async fn an_offline_app_and_a_late_choice_reach_the_configured_phone() -> Result<(), ControlError> {
    run_native(NativeTrial::App(AppTrial::Offline)).await?;
    run_native(NativeTrial::App(AppTrial::Late)).await
}

#[tokio::test]
async fn two_registered_phones_exchange_audio_on_the_shipped_extensions() -> Result<(), ControlError>
{
    native(CallPath::RegisteredExtensions).await
}

#[tokio::test]
async fn two_desks_answering_the_same_trunk_call_leave_one_media_peer() -> Result<(), ControlError>
{
    run_native(NativeTrial::CrossedAnswers).await
}

#[tokio::test]
async fn a_test_number_can_cut_over_and_roll_back_while_the_original_call_carries_audio(
) -> Result<(), ControlError> {
    run_native(NativeTrial::Cutover).await
}

pub(super) async fn native(path: CallPath) -> Result<(), ControlError> {
    run_native(NativeTrial::Calls(path)).await
}

#[tokio::test]
async fn office_calls_and_transfers_work_on_a_wildcard_listener() -> Result<(), ControlError> {
    for trial in [
        NativeTrial::Calls(CallPath::RegisteredExtensions),
        NativeTrial::Calls(CallPath::IncomingTrunk),
        NativeTrial::Calls(CallPath::OutgoingTrunk),
        NativeTrial::CrossedAnswers,
        NativeTrial::Recovery(Recovery::Busy),
        NativeTrial::Transfer(TransferTrial::Direct),
        NativeTrial::Transfer(TransferTrial::Attended),
    ] {
        run_on(trial, Ipv4Addr::UNSPECIFIED)
            .await
            .map_err(|error| failure(format!("{trial:?}: {error}")))?;
    }
    Ok(())
}

async fn run_native(trial: NativeTrial) -> Result<(), ControlError> {
    run_on(trial, Ipv4Addr::LOCALHOST).await
}

async fn run_on(trial: NativeTrial, listener: Ipv4Addr) -> Result<(), ControlError> {
    let directory = if matches!(trial, NativeTrial::Calls(CallPath::RegisteredExtensions)) {
        "../../config"
    } else {
        "../../examples/office"
    };
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join(directory);
    run(
        trial,
        listener,
        &source,
        Path::new(env!("CARGO_BIN_EXE_rusterisk")),
        None,
    )
    .await
}

fn packaged_trials(root: &Path) -> [(NativeTrial, std::path::PathBuf); 22] {
    let office = root.join("office");
    [
        (
            NativeTrial::Calls(CallPath::RegisteredExtensions),
            root.join("config"),
        ),
        (NativeTrial::Calls(CallPath::IncomingTrunk), office.clone()),
        (NativeTrial::Calls(CallPath::OutgoingTrunk), office.clone()),
        (NativeTrial::CrossedAnswers, office.clone()),
        (NativeTrial::Recovery(Recovery::Busy), office.clone()),
        (NativeTrial::Recovery(Recovery::Unanswered), office.clone()),
        (
            NativeTrial::Recovery(Recovery::CancelledConsultation),
            office.clone(),
        ),
        (NativeTrial::Transfer(TransferTrial::Direct), office.clone()),
        (
            NativeTrial::Transfer(TransferTrial::Attended),
            office.clone(),
        ),
        (
            NativeTrial::Transfer(TransferTrial::RetryAfterBusy),
            office.clone(),
        ),
        (NativeTrial::Refresh(Scope::Origin), office.clone()),
        (NativeTrial::Refresh(Scope::Proxy), office.clone()),
        (NativeTrial::Unanswered, office.clone()),
        (NativeTrial::App(AppTrial::Offline), office.clone()),
        (NativeTrial::App(AppTrial::Late), office.clone()),
        (NativeTrial::App(AppTrial::Disconnected), office.clone()),
        (NativeTrial::App(AppTrial::Choose), office.clone()),
        (NativeTrial::App(AppTrial::Originate), office.clone()),
        (NativeTrial::App(AppTrial::Digits), office.clone()),
        (NativeTrial::App(AppTrial::Playback), office.clone()),
        (NativeTrial::App(AppTrial::Recording), office.clone()),
        (NativeTrial::Cutover, office),
    ]
}

async fn packaged(root: &Path) -> Result<(), ControlError> {
    let bin = root.join("bin");
    let executable = |name: &str| bin.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    let cli = executable("rusterisk-cli");
    for (trial, source) in packaged_trials(root) {
        run(
            trial,
            Ipv4Addr::LOCALHOST,
            &source,
            &executable("rusterisk"),
            Some(cli.clone()),
        )
        .await?;
    }
    Ok(())
}

async fn run(
    trial: NativeTrial,
    listener: Ipv4Addr,
    source: &Path,
    binary: &Path,
    cli: Option<std::path::PathBuf>,
) -> Result<(), ControlError> {
    let ip = Ipv4Addr::LOCALHOST.into();
    let phones = Phones::bind(ip, ip).await?;
    let root = tempfile::tempdir().map_err(failure)?;
    let file = phones.office_settings(source)?;
    let registrar = if matches!(trial, NativeTrial::Refresh(_)) {
        Some(
            tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
                .await
                .map_err(failure)?,
        )
    } else {
        None
    };
    let file = match trial {
        NativeTrial::Refresh(_) => {
            let peer = registrar
                .as_ref()
                .ok_or(ControlError::ServiceClosed)?
                .local_addr()
                .map_err(failure)?;
            format!(
                r#"{file}
[trunks.provider]
username = "account"
password = "sample"
contact = "sip:line@{peer}"
registrar = "SIP:127.0.0.1:0{};transport=UDP;extension=%61b"
address = "sip:line@provider.example"
contact_user = "line+1"
"#,
                peer.port()
            )
        }
        NativeTrial::App(_) => AppTrial::settings(file),
        NativeTrial::Recovery(_) => Recovery::settings(file),
        NativeTrial::Transfer(_) => TransferTrial::settings(file),
        NativeTrial::Calls(_)
        | NativeTrial::Cutover
        | NativeTrial::CrossedAnswers
        | NativeTrial::Unanswered => file,
    };
    let settings = root.path().join("config");
    fs::create_dir(&settings).map_err(failure)?;
    let access = if matches!(trial, NativeTrial::App(_)) {
        "http = \"127.0.0.1:0\"\n"
    } else if matches!(trial, NativeTrial::Cutover) {
        "http = \"127.0.0.1:0\"\n[management]\nusername = \"operator\"\npassword = \"control-pass\"\n"
    } else {
        ""
    };
    fs::write(
        settings.join("rusterisk.toml"),
        format!("sip = \"{listener}:0\"\n{access}{file}"),
    )
    .map_err(failure)?;
    let config = Config::load(&settings).map_err(failure)?;
    assert_eq!(
        config.http_enabled(),
        matches!(trial, NativeTrial::Cutover | NativeTrial::App(_))
    );
    let data = root.path().join("data");
    if let NativeTrial::App(AppTrial::Playback) = trial {
        AppTrial::prepare_sound(&data)?;
    }
    let log = root.path().join("phones.log");
    let mut server = if cli.is_some() {
        ChildServer::start_from(binary, &settings, &data, log).await?
    } else {
        ChildServer::start(&settings, &data, log).await?
    };
    if matches!(trial, NativeTrial::Unanswered) {
        server.scenario_limit = rusterisk_test_support::Wait::Forwarding;
    }
    let management = server.address();
    let bound = server
        .phone
        .ok_or(ControlError::Invalid("Missing startup phone address"))?;
    assert_eq!(bound.ip(), listener);
    let target = SocketAddr::new(ip, bound.port());
    let mut workers = tokio::task::JoinSet::new();
    let snapshot = config.clone();
    match trial {
        NativeTrial::Calls(path) => {
            workers.spawn(async move { phones.exercise(&snapshot, target, path, 603).await })
        }
        NativeTrial::CrossedAnswers => {
            workers.spawn(async move { phones.crossed_answers(&snapshot, target).await })
        }
        NativeTrial::Unanswered => {
            workers.spawn(async move { phones.unanswered(&snapshot, target).await })
        }
        NativeTrial::Recovery(recovery) => {
            workers.spawn(async move { recovery.exercise(&phones, &snapshot, target).await })
        }
        NativeTrial::App(app) => workers.spawn(async move {
            app.exercise(phones, &snapshot, target, management, &data)
                .await
        }),
        NativeTrial::Transfer(transfer) => {
            workers.spawn(async move { transfer.exercise(phones, &snapshot, target).await })
        }
        NativeTrial::Refresh(scope) => workers.spawn(async move {
            refresh(
                registrar.as_ref().ok_or(ControlError::ServiceClosed)?,
                scope,
            )
            .await
        }),
        NativeTrial::Cutover => workers.spawn(async move {
            let user = snapshot
                .users
                .first()
                .ok_or(ControlError::Invalid("Missing management account"))?;
            let client = rusterisk_client::Client::new(
                &format!("http://{management}"),
                &user.name,
                user.password.expose(),
            )
            .map_err(failure)?;
            phones
                .cutover(&snapshot, target, &settings, &client)
                .await?;
            let report = client.diagnose_runtime().await.map_err(failure)?;
            assert_eq!(report.call_slots.active, 0);
            if let Some(cli) = cli.as_deref() {
                check_cli(cli, &snapshot, management).await?;
            }
            Ok(())
        }),
    };
    let result = server
        .supervise(async {
            workers
                .join_next()
                .await
                .ok_or(ControlError::ServiceClosed)?
                .map_err(failure)?
        })
        .await;
    workers.shutdown().await;
    let result = combine(result, super::normal_logs::files(root.path(), &config));
    let result = combine(result, super::released_addresses::rebind([bound]).await);
    combine(result, root.close().map_err(failure))
}

#[tokio::test]
#[ignore = "Requires an extracted native server distribution."]
async fn the_packaged_phones_and_cli_handle_office_calls() -> Result<(), ControlError> {
    let root = std::env::var_os("RUSTERISK_PACKAGED_ROOT")
        .map(std::path::PathBuf::from)
        .ok_or(ControlError::Invalid(
            "An extracted server distribution is required",
        ))?;
    packaged(&root).await
}

async fn check_cli(cli: &Path, config: &Config, address: SocketAddr) -> Result<(), ControlError> {
    use std::process::Stdio;
    use tokio::{io::AsyncWriteExt, process::Command};
    let version = Command::new(cli)
        .arg("--version")
        .kill_on_drop(true)
        .output()
        .await
        .map_err(failure)?;
    if !version.status.success()
        || !version.stdout.starts_with(b"rusterisk-cli ")
        || !version.stderr.is_empty()
    {
        return Err(ControlError::Invalid("Packaged CLI version failed"));
    }
    let user = config
        .users
        .first()
        .ok_or(ControlError::Invalid("Missing management account"))?;
    for command in [
        &["doctor", "extension", "102", "101"][..],
        &["doctor", "runtime"],
    ] {
        let mut child = Command::new(cli)
            .args(command)
            .args([
                "--server",
                &format!("http://{address}"),
                "--username",
                &user.name,
                "--password-stdin",
                "--json",
            ])
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(failure)?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or(ControlError::Invalid("CLI input is unavailable"))?;
        stdin
            .write_all(user.password.expose().as_bytes())
            .await
            .map_err(failure)?;
        drop(stdin);
        let output = child.wait_with_output().await.map_err(failure)?;
        if !output.status.success() || !output.stderr.is_empty() {
            return Err(failure(format!(
                "Packaged CLI diagnosis failed: {}",
                String::from_utf8_lossy(&output.stderr)
            )));
        }
        let report: serde_json::Value = serde_json::from_slice(&output.stdout)?;
        let sdk = rusterisk_client::Client::new(
            &format!("http://{address}"),
            &user.name,
            user.password.expose(),
        )
        .map_err(failure)?;
        if command.get(1) == Some(&"extension") {
            let route = sdk
                .diagnose_extension("102", "101")
                .await
                .map_err(failure)?;
            assert_eq!(
                serde_json::from_value::<rusterisk_api::diagnosis::RouteDiagnosis>(report.clone())?,
                route
            );
            assert_eq!(report["destinations"][0]["endpoint"], "101");
        } else {
            let runtime = sdk.diagnose_runtime().await.map_err(failure)?;
            assert_eq!(
                report["call_slots"],
                serde_json::to_value(runtime.call_slots)?
            );
            assert_eq!(report["call_slots"]["active"], 0);
            assert_eq!(report["call_slots"]["limit"], 64);
        }
    }
    Ok(())
}
