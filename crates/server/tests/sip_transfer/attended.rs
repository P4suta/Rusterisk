use super::{
    answer_dialog_at, exchange, failure, final_response,
    released_addresses::rebind,
    start_invitation,
    transfer_lifetime::{combine, finish},
    transfer_peer::Peer,
    transfer_signals::{acknowledge, RequestRoute, TransferSignals},
    AudioPeer, BranchNamespace, Invitation, RemoteTarget,
};
use rsipstack::sip::{headers::untyped::ToTypedHeader, HeadersExt, Request, Response};
use rusterisk_config::Codec;
use rusterisk_media::{AudioFormat, RtpSender};
use rusterisk_server::{media::MediaHub, signaling::Signaling, ControlError, Controller};
use rusterisk_sip::Session;
use rusterisk_test_support::Wait;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use tokio::sync::mpsc;
#[path = "recording_handoff.rs"]
mod recording;
#[path = "attended_reference.rs"]
mod reference;
use super::survivor_shutdown;

struct Dialog {
    answer: Response,
    callee: Request,
    callee_peer: SocketAddr,
    caller_media: SocketAddr,
    callee_media: SocketAddr,
}

async fn connect(
    caller: &Peer,
    callee: &Peer,
    target: SocketAddr,
    invitation: Invitation<'_>,
    media_ports: &mpsc::Sender<SocketAddr>,
) -> Result<Dialog, ControlError> {
    let dialed = match invitation.extension {
        "700" => "100",
        number => number,
    };
    start_invitation(
        &caller.signal,
        target,
        caller.contact()?,
        caller.media()?,
        invitation,
    )
    .await?;
    let (callee_media, callee_dialog, expected_ack) = answer_dialog_at(
        &callee.signal,
        callee.contact()?,
        callee.media()?,
        Some(dialed),
    )
    .await?;
    media_ports.try_send(callee_media).map_err(failure)?;
    let answer = final_response(&caller.signal).await?;
    if answer.status_code.code() != 200 {
        return Err(failure(format!(
            "Expected answered consultation, received {}",
            answer.status_code.code()
        )));
    }
    let caller_media = Session::parse(
        std::str::from_utf8(&answer.body).map_err(failure)?,
        &[Codec::Pcmu],
    )
    .map_err(failure)?
    .remote;
    media_ports.try_send(caller_media).map_err(failure)?;
    let remote = RemoteTarget::received(&answer).map_err(failure)?;
    let branch = BranchNamespace::random()?.branch(0);
    let ack = format!("ACK {} SIP/2.0\r\nVia: SIP/2.0/UDP {};branch={branch};rport\r\nFrom: {}\r\nTo: {}\r\nCall-ID: {}\r\nCSeq: 2 ACK\r\nMax-Forwards: 70\r\nContent-Length: 0\r\n\r\n", remote.uri, caller.contact()?, answer.from_header().map_err(failure)?.value(), answer.to_header().map_err(failure)?.value(), answer.call_id_header().map_err(failure)?.value());
    caller
        .signal
        .send_to(ack.as_bytes(), remote.address)
        .await
        .map_err(failure)?;
    acknowledge(&callee.signal, &expected_ack).await?;
    let callee = survivor_shutdown::dialog(&callee_dialog)?;
    Ok(Dialog {
        answer,
        callee,
        callee_peer: expected_ack.peer(),
        caller_media,
        callee_media,
    })
}

#[derive(Clone, Copy)]
enum Exercise {
    Consultation,
    Transfer,
    RetireSource,
    BusyAfterHandoff(&'static str),
    RetryAfterBusy(&'static str),
    PeerEnded(Survivor),
}

#[derive(Clone, Copy)]
enum Survivor {
    Bob,
    Charlie,
}

enum CallListeners {
    Shared,
    Tracked,
    Separate,
}

async fn current_call(
    controller: &Controller,
    destination: &str,
) -> Result<rusterisk_api::calls::CallId, ControlError> {
    use axum::{body::Body, http::Request};
    use base64::Engine;
    use futures_util::StreamExt;
    use rusterisk_api::calls::{CallEvent, CallState};
    use tower::ServiceExt;
    let login = base64::engine::general_purpose::STANDARD.encode("desk:app-pass");
    let request = Request::get("/events")
        .header("Authorization", format!("Basic {login}"))
        .body(Body::empty())
        .map_err(failure)?;
    let response = rusterisk_server::http::router(controller.clone())
        .oneshot(request)
        .await
        .map_err(failure)?;
    let mut events = response.into_body().into_data_stream();
    let first = Wait::Ready
        .bounded(events.next())
        .await
        .map_err(failure)?
        .ok_or(ControlError::Invalid("Missing snapshot"))?
        .map_err(failure)?;
    let CallEvent::Snapshot { calls } = serde_json::from_slice(&first).map_err(failure)? else {
        return Err(ControlError::Invalid("Expected a snapshot"));
    };
    let [call] = calls.as_slice() else {
        return Err(failure(format!(
            "Expected one live call to {destination}, found {calls:?}"
        )));
    };
    assert_eq!(call.number, "700");
    assert_eq!(call.state, CallState::Connected);
    assert_eq!(call.destination.as_deref(), Some(destination));
    Ok(call.id.clone())
}

async fn retry_transfer(
    desk: &Peer,
    dialog: &Request,
    target: SocketAddr,
    phone: &Peer,
    number: &str,
) -> Result<(SocketAddr, Request, SocketAddr), ControlError> {
    use super::transfer_signals::ReferEvent;
    let remote = RemoteTarget::new(dialog.uri.clone()).map_err(failure)?;
    let mut signals = TransferSignals::in_dialog(dialog, remote, RequestRoute::Direct(target))?;
    super::failed_transfer::send_transfer(desk, target, dialog, number, 3).await?;
    signals.accepted(&desk.signal, target).await?;
    signals.awaiting_answer(&desk.signal, target).await?;
    let (media, answered, ack) = answer_dialog_at(
        &phone.signal,
        phone.contact()?,
        phone.media()?,
        Some("phone"),
    )
    .await?;
    tokio::try_join!(
        acknowledge(&phone.signal, &ack),
        signals.settled(&desk.signal, target)
    )?;
    assert_eq!(signals.event()?, ReferEvent::Numbered);
    Ok((media, survivor_shutdown::dialog(&answered)?, ack.peer()))
}

struct Tracker<'a> {
    controller: Controller,
    media: recording::Observation<'a>,
}

async fn exercise(
    peers: [Peer; 4],
    targets: [SocketAddr; 2],
    media_ports: mpsc::Sender<SocketAddr>,
    operation: Exercise,
    requests: [RequestRoute; 2],
    tracker: Option<Tracker<'_>>,
) -> Result<(), ControlError> {
    let [first, bob, second, charlie] = peers;
    let [target, consultation_target] = targets;
    let initial = connect(
        &first,
        &bob,
        target,
        Invitation {
            extension: if tracker.is_some() { "700" } else { "100" },
            call_id: "attended-source",
            from_tag: "source-caller",
        },
        &media_ports,
    )
    .await
    .map_err(|error| failure(format!("source dialog: {error}")))?;
    let mut first_voice = AudioPeer {
        socket: &first.audio,
        target: initial.caller_media,
        sender: RtpSender::new(AudioFormat::Pcmu, 0, [11; 10]).map_err(failure)?,
        sample: 4000,
    };
    let mut bob_voice = AudioPeer {
        socket: &bob.audio,
        target: initial.callee_media,
        sender: RtpSender::new(AudioFormat::Pcmu, 0, [12; 10]).map_err(failure)?,
        sample: -7000,
    };
    if let Some(app) = &tracker {
        app.media.before_consultation(&app.controller).await?;
    }
    let consultation = connect(
        &second,
        &charlie,
        consultation_target,
        Invitation {
            extension: "200",
            call_id: "attended-consultation",
            from_tag: "consultation-caller",
        },
        &media_ports,
    )
    .await
    .map_err(|error| failure(format!("consultation dialog: {error}")))?;
    let mut second_voice = AudioPeer {
        socket: &second.audio,
        target: consultation.caller_media,
        sender: RtpSender::new(AudioFormat::Pcmu, 0, [13; 10]).map_err(failure)?,
        sample: 5000,
    };
    let mut charlie_voice = AudioPeer {
        socket: &charlie.audio,
        target: consultation.callee_media,
        sender: RtpSender::new(AudioFormat::Pcmu, 0, [14; 10]).map_err(failure)?,
        sample: 9000,
    };
    let source_audio = async {
        exchange(&mut first_voice, &mut bob_voice, (-7000, 4000))
            .await
            .map_err(|error| failure(format!("source received audio: {error}")))
    };
    let consultation_audio = async {
        exchange(&mut second_voice, &mut charlie_voice, (9000, 5000))
            .await
            .map_err(|error| failure(format!("consultation received audio: {error}")))
    };
    tokio::try_join!(source_audio, consultation_audio)?;
    let tracked = match &tracker {
        Some(app) => Some((&app.controller, current_call(&app.controller, "100").await?)),
        None => None,
    };
    let capture = match (
        tracker.as_ref().and_then(|app| app.media.recording()),
        &tracked,
    ) {
        (Some(client), Some((_, id))) => {
            Some(recording::Capture::start(client, id, &mut first_voice, &mut bob_voice).await?)
        }
        _ => None,
    };
    if matches!(operation, Exercise::Consultation) {
        return Ok(());
    }
    let remote = RemoteTarget::received(&initial.answer).map_err(failure)?;
    let referred = RemoteTarget::received(&consultation.answer)
        .map_err(failure)?
        .uri;
    let local = consultation
        .answer
        .to_header()
        .map_err(failure)?
        .typed()
        .map_err(failure)?;
    let remote_tag = consultation
        .answer
        .from_header()
        .map_err(failure)?
        .typed()
        .map_err(failure)?;
    let replaces = format!(
        "{}%3Bto-tag%3D{}%3Bfrom-tag%3D{}",
        consultation
            .answer
            .call_id_header()
            .map_err(failure)?
            .value(),
        local
            .tag()
            .ok_or(ControlError::Invalid("Missing consultation local tag"))?
            .value(),
        remote_tag
            .tag()
            .ok_or(ControlError::Invalid("Missing consultation remote tag"))?
            .value(),
    );
    let branch = BranchNamespace::random()?.branch(0);
    let refer = format!("REFER {} SIP/2.0\r\nVia: SIP/2.0/UDP {};branch={branch};rport\r\nFrom: {}\r\nTo: {}\r\nCall-ID: {}\r\nCSeq: 3 REFER\r\nContact: <sip:phone@{}>\r\nRefer-To: <{referred}?Replaces={replaces}>\r\nMax-Forwards: 70\r\nContent-Length: 0\r\n\r\n", remote.uri, first.contact()?, initial.answer.from_header().map_err(failure)?.value(), initial.answer.to_header().map_err(failure)?.value(), initial.answer.call_id_header().map_err(failure)?.value(), first.contact()?);
    first
        .signal
        .send_to(refer.as_bytes(), remote.address)
        .await
        .map_err(failure)?;
    let [source_requests, consultation_requests] = requests;
    let mut source = TransferSignals::new(&initial.answer, source_requests)?;
    source
        .accepted(&first.signal, target)
        .await
        .map_err(|error| failure(format!("attended REFER acceptance: {error}")))?;
    let consultation_peer = consultation.callee_peer;
    let consultation_dialog = consultation.callee;
    let mut consultation = TransferSignals::new(&consultation.answer, consultation_requests)?;
    let source_ended = async {
        let result = match operation {
            Exercise::RetireSource => {
                source
                    .retire_source(&first.signal, target, first.contact()?)
                    .await
            }
            Exercise::Consultation
            | Exercise::Transfer
            | Exercise::BusyAfterHandoff(_)
            | Exercise::RetryAfterBusy(_)
            | Exercise::PeerEnded(_) => source.settled(&first.signal, target).await,
        };
        result.map_err(|error| failure(format!("attended source termination: {error}")))
    };
    let consultation_ended = async {
        consultation
            .consultation_ended(&second.signal, consultation_target)
            .await
            .map_err(|error| failure(format!("consultation termination: {error}")))
    };
    let mut handoff_audio_verified = false;
    let received_audio = async {
        exchange(&mut bob_voice, &mut charlie_voice, (9000, -7000))
            .await
            .map_err(|error| failure(format!("attended received audio: {error}")))?;
        handoff_audio_verified = true;
        Ok::<(), ControlError>(())
    };
    if let Err(error) = tokio::try_join!(source_ended, consultation_ended, received_audio) {
        return Err(failure(format!(
            "{error}; source={:?}; consultation={:?}; handoff_audio_verified={handoff_audio_verified}",
            source.observed(),
            consultation.observed()
        )));
    }
    if let Some(capture) = capture {
        capture.finish(&mut bob_voice, &mut charlie_voice).await?;
    }
    if let Exercise::BusyAfterHandoff(number) | Exercise::RetryAfterBusy(number) = operation {
        let call_id =
            super::failed_transfer::request_transfer(&bob, target, &initial.callee, number).await?;
        tokio::try_join!(
            super::test_line::decline(&first, "phone"),
            super::failed_transfer::observe_failure(&bob, target, &call_id, "486 Busy Here")
        )?;
    }
    if matches!(
        operation,
        Exercise::RetireSource | Exercise::BusyAfterHandoff(_) | Exercise::RetryAfterBusy(_)
    ) {
        bob_voice.sample = -5000;
        charlie_voice.sample = 10000;
        exchange(&mut bob_voice, &mut charlie_voice, (10000, -5000))
            .await
            .map_err(|error| {
                failure(format!(
                    "post-retirement received audio: {error}; source={:?}; consultation={:?}",
                    source.observed(),
                    consultation.observed()
                ))
            })?;
    }
    if let Some((controller, id)) = &tracked {
        assert_eq!(&current_call(controller, "200").await?, id);
    }
    println!("Observed attended transfer event={:?}", source.event()?);
    match operation {
        Exercise::Consultation | Exercise::Transfer => Ok(()),
        Exercise::RetireSource
        | Exercise::BusyAfterHandoff(_)
        | Exercise::PeerEnded(Survivor::Bob) => {
            survivor_shutdown::end(
                &bob,
                &initial.callee,
                &charlie,
                &consultation_dialog,
                [target, consultation_peer],
            )
            .await?;
            if matches!(operation, Exercise::RetireSource) {
                super::loopback_extensions::call_during(
                    target,
                    &first,
                    ("phone", "test-password"),
                    "100",
                    &bob,
                    "100",
                    async |_| Ok(()),
                )
                .await?;
            }
            Ok(())
        }
        Exercise::RetryAfterBusy(number) => {
            let (media, dialog, peer) =
                retry_transfer(&bob, &initial.callee, target, &first, number).await?;
            media_ports.try_send(media).map_err(failure)?;
            let mut recipient = AudioPeer {
                socket: &first.audio,
                target: media,
                sender: RtpSender::new(AudioFormat::Pcmu, 0, [15; 10]).map_err(failure)?,
                sample: -12000,
            };
            charlie_voice.sample = 6000;
            exchange(&mut recipient, &mut charlie_voice, (6000, -12000)).await?;
            if let Some((controller, id)) = tracked {
                assert_eq!(current_call(controller, number).await?, id);
                if let Some(app) = &tracker {
                    app.media.after_retry(&id).await?;
                }
            }
            survivor_shutdown::end(
                &first,
                &dialog,
                &charlie,
                &consultation_dialog,
                [peer, consultation_peer],
            )
            .await
        }
        Exercise::PeerEnded(Survivor::Charlie) => {
            survivor_shutdown::end(
                &charlie,
                &consultation_dialog,
                &bob,
                &initial.callee,
                [consultation_target, initial.callee_peer],
            )
            .await
        }
    }
}

pub(super) async fn registered(
    peers: [Peer; 4],
    target: SocketAddr,
    ports: mpsc::Sender<SocketAddr>,
    retry: Option<&'static str>,
) -> Result<(), ControlError> {
    exercise(
        peers,
        [target, target],
        ports,
        retry.map_or(Exercise::RetireSource, Exercise::RetryAfterBusy),
        [RequestRoute::Direct(target), RequestRoute::Direct(target)],
        None,
    )
    .await
}

async fn native(operation: Exercise) -> Result<(), ControlError> {
    native_on(operation, CallListeners::Shared).await
}

async fn native_on(operation: Exercise, layout: CallListeners) -> Result<(), ControlError> {
    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let first = Peer::bind(ip, ip).await?;
    let bob = Peer::bind(ip, ip).await?;
    let second = Peer::bind(ip, ip).await?;
    let charlie = Peer::bind(ip, ip).await?;
    let mut config = if matches!(layout, CallListeners::Tracked) {
        super::transfer_peer::with_routes(
            &bob,
            &charlie,
            r#"
[applications.desk]
password = "app-pass"
destinations = ["100"]
[[routes]]
from = ["101"]
number = "700"
application = "desk"
destination = "100"
"#,
        )?
    } else {
        super::transfer_peer::phones(&bob, &charlie)?
    };
    if let Exercise::BusyAfterHandoff(_) | Exercise::RetryAfterBusy(_) = operation {
        let desk = config
            .aors
            .iter_mut()
            .find(|aor| aor.name == "phone")
            .ok_or(ControlError::Invalid("Missing transfer destination"))?;
        desk.contact = Some(format!("sip:phone@{}", first.contact()?));
    }
    if matches!(layout, CallListeners::Separate) {
        let mut transport = config
            .transports
            .iter()
            .find(|transport| transport.name == "udp")
            .ok_or(ControlError::Invalid("Missing source transport"))?
            .clone();
        transport.name = "consultation-udp".into();
        config.transports.push(transport);
        let mut endpoint = config
            .endpoints
            .iter()
            .find(|endpoint| endpoint.name == "101")
            .ok_or(ControlError::Invalid("Missing source endpoint"))?
            .clone();
        endpoint.name = "104".into();
        endpoint.transport = "consultation-udp".into();
        *config
            .endpoints
            .iter_mut()
            .find(|entry| entry.name == "104")
            .ok_or(ControlError::Invalid("Missing consultation endpoint"))? = endpoint;
        config
            .endpoints
            .iter_mut()
            .find(|endpoint| endpoint.name == "200")
            .ok_or(ControlError::Invalid("Missing consultation target"))?
            .transport = "consultation-udp".into();
    }
    let (controller, runner, _effects) = Controller::new(config.clone(), 8);
    let (media, hub, notices) = MediaHub::new(8);
    let signaling = Signaling::bind(config, controller.clone(), runner, media, notices).await?;
    let listeners = signaling.listeners()?;
    let target = listeners
        .iter()
        .find(|(name, _)| name == "udp")
        .ok_or(ControlError::Invalid("Missing source listener"))?
        .1;
    let consultation = match layout {
        CallListeners::Shared | CallListeners::Tracked => target,
        CallListeners::Separate => {
            let consultation = listeners
                .iter()
                .find(|(name, _)| name == "consultation-udp")
                .ok_or(ControlError::Invalid("Missing consultation listener"))?
                .1;
            assert_ne!(consultation, target);
            consultation
        }
    };
    let mut addresses = Vec::with_capacity(20 + listeners.len());
    addresses.extend(listeners.into_iter().map(|(_, address)| address));
    for peer in [&first, &bob, &second, &charlie] {
        addresses.extend(peer.addresses()?);
    }
    let hub = tokio::spawn(hub.run(controller.shutdown_signal()));
    let signaling = tokio::spawn(signaling.run(controller.shutdown_signal()));
    let port_count = 4 + usize::from(matches!(operation, Exercise::RetryAfterBusy(_)));
    let (media_ports, mut server_ports) = mpsc::channel(port_count);
    let worker = tokio::spawn(exercise(
        [first, bob, second, charlie],
        [target, consultation],
        media_ports,
        operation,
        [
            RequestRoute::Direct(target),
            RequestRoute::Direct(consultation),
        ],
        matches!(layout, CallListeners::Tracked).then(|| Tracker {
            controller: controller.clone(),
            media: recording::Observation::Snapshot,
        }),
    ));
    let mut result = finish(worker).await;
    if result.is_ok()
        && matches!(
            operation,
            Exercise::RetireSource
                | Exercise::BusyAfterHandoff(_)
                | Exercise::RetryAfterBusy(_)
                | Exercise::PeerEnded(_)
        )
    {
        let idle = Wait::Ready
            .bounded(controller.wait_until_idle())
            .await
            .map_err(|_| ControlError::Invalid("Attended transfer left a live channel"));
        result = idle.and_then(|observation| observation);
    }
    controller.shutdown();
    let (signaling, hub) = tokio::join!(finish(signaling), finish(hub),);
    for cleanup in [signaling, hub] {
        result = combine(result, cleanup);
    }
    for _ in 0..port_count {
        match server_ports.try_recv() {
            Ok(address) => {
                addresses.push(address);
                match address.port().checked_add(1) {
                    Some(port) => addresses.push(SocketAddr::new(address.ip(), port)),
                    None => result = combine(result, Err(ControlError::Capacity)),
                }
            }
            Err(mpsc::error::TryRecvError::Disconnected) => break,
            Err(error) => {
                result = combine(result, Err(failure(error)));
                break;
            }
        }
    }
    combine(result, rebind(addresses).await)
}

#[tokio::test]
async fn a_transfer_retry_on_the_same_dialog_delivers_fresh_audio_to_the_new_phone(
) -> Result<(), ControlError> {
    native_on(Exercise::RetryAfterBusy("101"), CallListeners::Tracked).await
}

#[tokio::test]
async fn a_busy_transfer_after_consultation_keeps_the_same_call_and_audio(
) -> Result<(), ControlError> {
    native_on(Exercise::BusyAfterHandoff("101"), CallListeners::Tracked).await
}

#[tokio::test]
async fn tracked_call_keeps_its_id_after_an_attended_transfer() -> Result<(), ControlError> {
    native_on(Exercise::Transfer, CallListeners::Tracked).await
}

#[tokio::test]
async fn source_and_consultation_dialogs_exchange_known_audio_and_release_ports(
) -> Result<(), ControlError> {
    native(Exercise::Consultation).await
}

#[tokio::test]
async fn attended_refer_reuses_consultation_audio_and_retires_both_source_dialogs(
) -> Result<(), ControlError> {
    native(Exercise::Transfer).await
}

#[tokio::test]
async fn completed_attended_source_retirement_preserves_both_surviving_audio_streams(
) -> Result<(), ControlError> {
    native(Exercise::RetireSource).await
}

#[tokio::test]
async fn ending_either_surviving_dialog_releases_its_peer_after_attended_audio(
) -> Result<(), ControlError> {
    for peer in [Survivor::Bob, Survivor::Charlie] {
        native(Exercise::PeerEnded(peer)).await?;
    }
    Ok(())
}

#[tokio::test]
async fn attended_consultation_on_another_listener_preserves_known_audio_and_source_routes(
) -> Result<(), ControlError> {
    native_on(Exercise::Transfer, CallListeners::Separate).await
}

#[tokio::test]
#[ignore = "Requires the isolated Asterisk 22.9.0 reference."]
async fn reference_attended_transfer_matches_native_received_audio() -> Result<(), ControlError> {
    println!("Comparing attended transfer against the native server");
    native(Exercise::RetireSource)
        .await
        .map_err(|error| failure(format!("native attended transfer: {error}")))?;
    println!("Comparing attended transfer against Asterisk 22.9.0");
    reference::compare()
        .await
        .map_err(|error| failure(format!("Asterisk attended transfer: {error}")))
}
