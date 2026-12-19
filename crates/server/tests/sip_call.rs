use rsipstack::sip::{
    headers::{
        auth::{Algorithm, AuthQop},
        typed::WwwAuthenticate,
    },
    services::DigestGenerator,
    Method, Uri,
};
use rsipstack::sip::{HeadersExt, Request, SipMessage};
use rusterisk_config::{Codec, Config};
use rusterisk_media::{AudioFormat, Frame, RtpPacket, RtpSender};
use rusterisk_server::rtp::SocketPair;
use rusterisk_server::ControlError;
use rusterisk_sip::{Direction, DtmfFormat, ReachableAddress, Session};
use rusterisk_test_support::Wait;
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;
#[path = "sip_call/call_paths.rs"]
mod call_paths;
#[path = "sip_call/late_answer.rs"]
mod late_answer;
#[path = "sip_call/loopback_extensions.rs"]
mod loopback_extensions;
#[path = "sip_call/normal_logs.rs"]
mod normal_logs;
#[path = "process_recovery/process.rs"]
mod process;
#[path = "outbound_registration/registrar.rs"]
mod registrar;
#[path = "sip_call/wire.rs"]
mod wire;
use wire::{finish_bye, response};
#[path = "sip_call/registration.rs"]
mod registration;
#[path = "sip_call/released_addresses.rs"]
mod released_addresses;
#[path = "sip_call/remote_target.rs"]
mod remote_target;
use remote_target::RemoteTarget;
#[path = "sip_call/test_line.rs"]
mod test_line;
#[path = "sip_call/test_probe.rs"]
mod test_probe;
#[path = "sip_call/wildcard_listener.rs"]
mod wildcard_listener;
use tokio::net::UdpSocket;

#[path = "sip_transfer/acknowledgements.rs"]
mod acknowledgements;
#[path = "sip_transfer/attended.rs"]
mod attended_transfer;
#[path = "sip_transfer/blind.rs"]
mod blind_transfer;
#[path = "sip_transfer/failed_attempt.rs"]
mod failed_transfer;
#[path = "sip_transfer/survivor_shutdown.rs"]
mod survivor_shutdown;
#[path = "sip_transfer/lifetime.rs"]
mod transfer_lifetime;
#[path = "sip_transfer/peer.rs"]
mod transfer_peer;
#[path = "sip_transfer/reference_configuration.rs"]
mod transfer_reference_configuration;
#[path = "sip_transfer/signals.rs"]
mod transfer_signals;
#[path = "sip_transfer/transaction_tests.rs"]
mod transfer_transaction_tests;
#[path = "sip_transfer/transaction_identity.rs"]
mod transfer_transactions;
use acknowledgements::AckIdentity;
use transfer_transactions::BranchNamespace;

fn failure(error: impl std::fmt::Display) -> ControlError {
    ControlError::Adapter(error.to_string())
}
async fn answer(signal: &UdpSocket, audio: &SocketPair) -> Result<SocketAddr, ControlError> {
    answer_dialog(signal, audio)
        .await
        .map(|(address, _ack)| address)
}

async fn answer_dialog(
    signal: &UdpSocket,
    audio: &SocketPair,
) -> Result<(SocketAddr, String), ControlError> {
    answer_dialog_at(
        signal,
        signal.local_addr().map_err(failure)?,
        audio.local_addr().map_err(failure)?,
        None,
    )
    .await
    .map(|(media, ack, _identity)| (media, ack))
}

async fn answer_dialog_at(
    signal: &UdpSocket,
    contact: SocketAddr,
    audio: SocketAddr,
    expected_user: Option<&str>,
) -> Result<(SocketAddr, String, AckIdentity), ControlError> {
    use rsipstack::sip::headers::untyped::ToTypedHeader;

    let mut bytes = vec![0; 16385];
    let (size, peer) = Wait::Ready
        .bounded(signal.recv_from(&mut bytes))
        .await
        .map_err(failure)?
        .map_err(failure)?;
    let request = match SipMessage::try_from(&bytes[..size]).map_err(failure)? {
        SipMessage::Request(request) => request,
        SipMessage::Response(_) => return Err(ControlError::Invalid("Expected an invitation")),
    };
    if let Some(user) = expected_user {
        assert_eq!(
            request.uri.auth.as_ref().map(|auth| auth.user.as_str()),
            Some(user),
            "INVITE Request-URI"
        );
    }
    let tagged_to = format!(
        "{};tag=phone",
        request.to_header().map_err(failure)?.value()
    );
    let acknowledgement = AckIdentity::for_invitation(&request, peer, tagged_to.clone())?;
    let offered = Session::parse(
        std::str::from_utf8(&request.body).map_err(failure)?,
        &[Codec::Pcmu],
    )
    .map_err(failure)?;
    let local = ReachableAddress::new(audio).map_err(failure)?;
    let body = offered.answer(local, 1).map_err(failure)?;
    let reply = format!("SIP/2.0 200 OK\r\nVia: {}\r\nFrom: {}\r\nTo: {tagged_to}\r\nCall-ID: {}\r\nCSeq: {}\r\nContact: <sip:phone@{contact}>\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{body}", request.top_via_header().map_err(failure)?.value(), request.from_header().map_err(failure)?.value(), request.call_id_header().map_err(failure)?.value(), request.cseq_header().map_err(failure)?.value(), body.len());
    signal
        .send_to(reply.as_bytes(), peer)
        .await
        .map_err(failure)?;
    let branch = BranchNamespace::random()?.branch(0);
    let remote = request
        .contact_header()
        .map_err(failure)?
        .typed()
        .map_err(failure)?
        .uri;
    let ack = format!("ACK {remote} SIP/2.0\r\nVia: SIP/2.0/UDP {};branch={branch};rport\r\nFrom: {};tag=phone\r\nTo: {}\r\nCall-ID: {}\r\nCSeq: 2 ACK\r\nMax-Forwards: 70\r\nContent-Length: 0\r\n\r\n", contact, request.to_header().map_err(failure)?.value(), request.from_header().map_err(failure)?.value(), request.call_id_header().map_err(failure)?.value());
    Ok((offered.remote, ack, acknowledgement))
}

#[path = "rtp/received_pcmu.rs"]
mod received_pcmu;
use received_pcmu::receive_six_frames;

fn drain_received_audio(peer: &SocketPair) -> Result<(), ControlError> {
    let mut bytes = [0; 1501];
    for _ in 0..128 {
        match peer.data().try_recv_from(&mut bytes) {
            Ok((size, _)) => {
                RtpPacket::parse(&bytes[..size]).map_err(failure)?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(()),
            Err(error) => return Err(failure(error)),
        }
    }
    Err(ControlError::Capacity)
}

async fn update_direction(
    signal: &UdpSocket,
    ack: &mut String,
    audio: SocketAddr,
    sequence: u32,
    version: u64,
    direction: &str,
) -> Result<(), ControlError> {
    use rsipstack::sip::headers::untyped::ToTypedHeader;

    let contact = SocketAddr::new(audio.ip(), signal.local_addr().map_err(failure)?.port());
    let body = Session {
        remote: audio,
        codec: Codec::Pcmu,
        payload_type: 0,
        telephone: Some(DtmfFormat::new(101, 8000).map_err(failure)?),
        direction: Direction::SendRecv,
        security: rusterisk_sip::SessionSecurity::Rtp,
    }
    .answer(ReachableAddress::new(audio).map_err(failure)?, 1)
    .map_err(failure)?
    .replace("o=rusterisk 1 1 IN", &format!("o=rusterisk 1 {version} IN"))
    .replace("a=sendrecv", &format!("a={direction}"));
    let SipMessage::Request(mut template) = SipMessage::try_from(ack.as_str()).map_err(failure)?
    else {
        return Err(ControlError::Invalid("Expected direction acknowledgement"));
    };
    let target = RemoteTarget::new(template.uri.clone())
        .map_err(failure)?
        .address;
    let transactions = BranchNamespace::random()?;
    let call_id = template
        .call_id_header()
        .map_err(failure)?
        .value()
        .to_owned();
    let packet = |template: &mut Request, transaction| {
        let via = template
            .top_via_header()
            .map_err(failure)?
            .typed()
            .map_err(failure)?
            .with_branch(transactions.branch(transaction).to_string().into());
        *template.via_header_mut().map_err(failure)? = via.into();
        Ok::<_, ControlError>(template.to_string())
    };
    let offer = packet(&mut template, 0)?.replace("ACK sip:", "INVITE sip:")
        .replace("CSeq: 2 ACK", &format!("CSeq: {sequence} INVITE"))
        .replace("Content-Length: 0\r\n\r\n", &format!("Contact: <sip:phone@{}>\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{body}", contact, body.len()));
    signal
        .send_to(offer.as_bytes(), target)
        .await
        .map_err(failure)?;
    let answered = final_response_matching(signal, |reply| {
        let cseq = reply
            .cseq_header()
            .map_err(failure)?
            .typed()
            .map_err(failure)?;
        Ok(cseq.seq == sequence
            && cseq.method == Method::Invite
            && reply.call_id_header().map_err(failure)?.value() == call_id)
    })
    .await?;
    assert_eq!(answered.status_code.code(), 200);
    let remote = RemoteTarget::received(&answered).map_err(failure)?;
    template.uri = remote.uri;
    *ack = template.to_string();
    let reply = packet(&mut template, 1)?.replace("CSeq: 2 ACK", &format!("CSeq: {sequence} ACK"));
    signal
        .send_to(reply.as_bytes(), remote.address)
        .await
        .map_err(failure)?;
    Ok(())
}

struct AudioPeer<'a> {
    socket: &'a SocketPair,
    target: SocketAddr,
    sender: RtpSender,
    sample: i16,
}

impl AudioPeer<'_> {
    async fn send(&mut self) -> Result<(), ControlError> {
        let packet = self
            .sender
            .packet(Frame::new(&[self.sample; 160], 8000).map_err(failure)?)
            .map_err(failure)?
            .encode()
            .map_err(failure)?;
        self.socket
            .data()
            .send_to(&packet, self.target)
            .await
            .map_err(failure)?;
        Ok(())
    }
}

async fn stable_audio(peer: &SocketPair, expected: i32) -> Result<(), ControlError> {
    receive_six_frames(peer, expected, 100).await
}

#[tokio::test]
async fn repeating_one_matching_rtp_packet_cannot_validate_two_way_audio(
) -> Result<(), ControlError> {
    let peer = SocketPair::bind(Ipv4Addr::LOCALHOST.into(), 0, 0).map_err(failure)?;
    let target = peer.local_addr().map_err(failure)?;
    let bytes = RtpPacket::new(0, 36, 160, 7, &[rusterisk_media::mulaw_encode(4000); 160])
        .map_err(failure)?
        .encode()
        .map_err(failure)?;
    for _ in 0..100 {
        peer.data().send_to(&bytes, target).await.map_err(failure)?;
    }
    assert!(matches!(
        stable_audio(&peer, 4000).await,
        Err(ControlError::Invalid(_))
    ));
    Ok(())
}

#[tokio::test]
async fn pcmu_audio_with_an_unnegotiated_payload_type_cannot_validate_a_call(
) -> Result<(), ControlError> {
    let ip = Ipv4Addr::LOCALHOST.into();
    let peer = SocketPair::bind(ip, 0, 0).map_err(failure)?;
    let mut sender = RtpSender::new(AudioFormat::Pcmu, 8, [3; 10]).map_err(failure)?;
    let frame = Frame::new(&[4000; 160], 8000).map_err(failure)?;
    for _ in 0..100 {
        let packet = sender
            .packet(frame)
            .map_err(failure)?
            .encode()
            .map_err(failure)?;
        peer.data()
            .send_to(&packet, peer.local_addr().map_err(failure)?)
            .await
            .map_err(failure)?;
    }
    assert!(stable_audio(&peer, 4000).await.is_err());
    Ok(())
}

async fn exchange(
    left: &mut AudioPeer<'_>,
    right: &mut AudioPeer<'_>,
    expected: (i32, i32),
) -> Result<(), ControlError> {
    let first = left.socket;
    let second = right.socket;
    for peer in [first, second] {
        let mut bytes = [0; 1501];
        for _ in 0..100 {
            match peer.data().try_recv_from(&mut bytes) {
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) => return Err(failure(error)),
            }
        }
    }
    let transmit = async {
        let mut tick = tokio::time::interval(Duration::from_millis(20));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        for _ in 0..100 {
            tick.tick().await;
            left.send().await?;
            right.send().await?;
        }
        Err::<(), ControlError>(ControlError::Invalid(
            "Audio verification exceeded its packet bound",
        ))
    };
    let receive = async {
        tokio::try_join!(
            stable_audio(first, expected.0),
            stable_audio(second, expected.1)
        )?;
        Ok::<(), ControlError>(())
    };
    tokio::select! {
        result = transmit => result?,
        result = receive => result?,
    }
    Ok(())
}

async fn final_response(signal: &UdpSocket) -> Result<rsipstack::sip::Response, ControlError> {
    final_response_matching(signal, |_| Ok(true)).await
}

async fn final_response_matching(
    signal: &UdpSocket,
    matches: impl Fn(&rsipstack::sip::Response) -> Result<bool, ControlError>,
) -> Result<rsipstack::sip::Response, ControlError> {
    Wait::Ready
        .bounded(async {
            for _ in 0..8 {
                let response = response(signal).await?;
                if response.status_code.code() >= 200 && matches(&response)? {
                    return Ok(response);
                }
            }
            Err(ControlError::Capacity)
        })
        .await
        .map_err(failure)?
}

async fn invite_at(
    signal: &UdpSocket,
    target: SocketAddr,
    local: SocketAddr,
    audio: SocketAddr,
) -> Result<(), ControlError> {
    start_invitation(
        signal,
        target,
        local,
        audio,
        Invitation {
            extension: "100",
            call_id: "incoming-test",
            from_tag: "caller",
        },
    )
    .await
}

struct Invitation<'a> {
    extension: &'a str,
    call_id: &'a str,
    from_tag: &'a str,
}

async fn start_invitation(
    signal: &UdpSocket,
    target: SocketAddr,
    local: SocketAddr,
    audio: SocketAddr,
    invitation: Invitation<'_>,
) -> Result<(), ControlError> {
    start_invitation_as(
        signal,
        target,
        local,
        audio,
        invitation,
        "phone",
        "test-password",
    )
    .await
}

async fn start_invitation_as(
    signal: &UdpSocket,
    target: SocketAddr,
    local: SocketAddr,
    audio: SocketAddr,
    invitation: Invitation<'_>,
    username: &str,
    password: &str,
) -> Result<(), ControlError> {
    let Invitation {
        extension,
        call_id,
        from_tag,
    } = invitation;
    let uri = Uri::try_from(format!("sip:{extension}@{target}")).map_err(failure)?;
    let body = Session {
        remote: audio,
        codec: Codec::Pcmu,
        payload_type: 0,
        telephone: Some(DtmfFormat::new(101, 8000).map_err(failure)?),
        direction: Direction::SendRecv,
        security: rusterisk_sip::SessionSecurity::Rtp,
    }
    .answer(ReachableAddress::new(audio).map_err(failure)?, 1)
    .map_err(failure)?;
    let transactions = BranchNamespace::random()?;
    let packet = |sequence: u32, authorization: &str| {
        let branch = transactions.branch(sequence);
        format!("INVITE {uri} SIP/2.0\r\nVia: SIP/2.0/UDP {local};branch={branch};rport\r\nFrom: <sip:spoofed@localhost>;tag={from_tag}\r\nTo: <{uri}>\r\nCall-ID: {call_id}\r\nCSeq: {sequence} INVITE\r\nContact: <sip:phone@{local}>\r\nMax-Forwards: 70\r\n{authorization}Content-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{body}", body.len())
    };
    signal
        .send_to(packet(1, "").as_bytes(), target)
        .await
        .map_err(failure)?;
    let challenge = final_response(signal).await?;
    if challenge.status_code.code() != 401 {
        return Err(ControlError::Invalid(
            "Missing invitation authentication challenge",
        ));
    }
    let branch = transactions.branch(1);
    let ack = format!("ACK {uri} SIP/2.0\r\nVia: SIP/2.0/UDP {local};branch={branch};rport\r\nFrom: {}\r\nTo: {}\r\nCall-ID: {}\r\nCSeq: 1 ACK\r\nMax-Forwards: 70\r\nContent-Length: 0\r\n\r\n", challenge.from_header().map_err(failure)?.value(), challenge.to_header().map_err(failure)?.value(), challenge.call_id_header().map_err(failure)?.value());
    signal
        .send_to(ack.as_bytes(), target)
        .await
        .map_err(failure)?;
    let challenge = WwwAuthenticate::parse(
        challenge
            .www_authenticate_header()
            .ok_or(ControlError::Capacity)?
            .value(),
    )
    .map_err(failure)?;
    let qop = AuthQop::Auth {
        cnonce: "test-client".into(),
        nc: 1,
    };
    let digest = DigestGenerator {
        username,
        password,
        nonce: &challenge.nonce,
        uri: &uri,
        realm: &challenge.realm,
        method: &Method::Invite,
        qop: Some(&qop),
        algorithm: Algorithm::Md5,
    }
    .compute();
    let authorization = format!("Authorization: Digest username=\"{username}\", realm=\"{}\", nonce=\"{}\", uri=\"{uri}\", response=\"{digest}\", algorithm=MD5, qop=auth, cnonce=\"test-client\", nc=00000001\r\n", challenge.realm, challenge.nonce);
    signal
        .send_to(packet(2, &authorization).as_bytes(), target)
        .await
        .map_err(failure)?;
    Ok(())
}
