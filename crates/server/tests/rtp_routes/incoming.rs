use super::{destination, failure, remote_target::RemoteTarget};
use rsipstack::sip::{
    headers::{
        auth::{Algorithm, AuthQop},
        typed::WwwAuthenticate,
    },
    services::DigestGenerator,
    HeadersExt, Method, Response, SipMessage, Uri,
};
use rusterisk_config::Codec;
use rusterisk_server::{rtp::SocketPair, ControlError};
use rusterisk_sip::{Direction, ReachableAddress, Session, SessionSecurity};
use std::net::SocketAddr;
use tokio::net::UdpSocket;

fn invite(peer: SocketAddr, body: &str, sequence: u32, authorization: &str) -> String {
    format!("INVITE sip:100@localhost SIP/2.0\r\nVia: SIP/2.0/UDP {peer};branch=z9hG4bK-rtp-{sequence};rport\r\nFrom: <sip:device@localhost>;tag=device\r\nTo: <sip:100@localhost>\r\nCall-ID: rtp-incoming\r\nCSeq: {sequence} INVITE\r\nContact: <sip:phone@{peer}>\r\nMax-Forwards: 70\r\n{authorization}Content-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{body}", body.len())
}

async fn response(signal: &UdpSocket, target: SocketAddr) -> Result<Response, ControlError> {
    let mut bytes = [0; 16385];
    let (size, source) = signal.recv_from(&mut bytes).await.map_err(failure)?;
    assert_eq!(source, target);
    match SipMessage::try_from(&bytes[..size]).map_err(failure)? {
        SipMessage::Response(response) => Ok(response),
        SipMessage::Request(_) => Err(ControlError::Invalid("Expected a response")),
    }
}

async fn ack(
    signal: &UdpSocket,
    target: SocketAddr,
    response: &Response,
    sequence: u32,
) -> Result<(), ControlError> {
    let peer = signal.local_addr().map_err(failure)?;
    let (uri, destination, branch) = if response.status_code.code() < 300 {
        let remote = RemoteTarget::received(response).map_err(failure)?;
        (
            remote.uri.to_string(),
            remote.address,
            format!("z9hG4bK-rtp-ack-{sequence}"),
        )
    } else {
        (
            "sip:100@localhost".into(),
            target,
            format!("z9hG4bK-rtp-{sequence}"),
        )
    };
    let bytes = format!("ACK {uri} SIP/2.0\r\nVia: SIP/2.0/UDP {peer};branch={branch};rport\r\nFrom: {}\r\nTo: {}\r\nCall-ID: rtp-incoming\r\nCSeq: {sequence} ACK\r\nMax-Forwards: 70\r\nContent-Length: 0\r\n\r\n", response.from_header().map_err(failure)?.value(), response.to_header().map_err(failure)?.value());
    signal
        .send_to(bytes.as_bytes(), destination)
        .await
        .map_err(failure)?;
    Ok(())
}

pub(super) async fn answer_device(
    signal: &UdpSocket,
    audio: &SocketPair,
    target: SocketAddr,
) -> Result<SocketAddr, ControlError> {
    let local = audio.local_addr().map_err(failure)?;
    let body = Session {
        remote: local,
        codec: Codec::Pcmu,
        payload_type: 0,
        telephone: None,
        direction: Direction::SendRecv,
        security: SessionSecurity::Rtp,
    }
    .answer(ReachableAddress::new(local).map_err(failure)?, 1)
    .map_err(failure)?;
    let peer = signal.local_addr().map_err(failure)?;
    signal
        .send_to(invite(peer, &body, 1, "").as_bytes(), target)
        .await
        .map_err(failure)?;
    let challenged = response(signal, target).await?;
    assert_eq!(challenged.status_code.code(), 401);
    ack(signal, target, &challenged, 1).await?;
    let challenge = WwwAuthenticate::parse(
        challenged
            .www_authenticate_header()
            .ok_or(ControlError::Invalid("Missing authentication challenge"))?
            .value(),
    )
    .map_err(failure)?;
    let uri = Uri::try_from("sip:100@localhost").map_err(failure)?;
    let qop = AuthQop::Auth {
        cnonce: "rtp-client".into(),
        nc: 1,
    };
    let digest = DigestGenerator {
        username: "phone",
        password: "test-password",
        nonce: &challenge.nonce,
        uri: &uri,
        realm: &challenge.realm,
        method: &Method::Invite,
        qop: Some(&qop),
        algorithm: Algorithm::Md5,
    }
    .compute();
    let authorization = format!("Authorization: Digest username=\"phone\", realm=\"{}\", nonce=\"{}\", uri=\"sip:100@localhost\", response=\"{digest}\", algorithm=MD5, qop=auth, cnonce=\"rtp-client\", nc=00000001\r\n", challenge.realm, challenge.nonce);
    signal
        .send_to(invite(peer, &body, 2, &authorization).as_bytes(), target)
        .await
        .map_err(failure)?;
    let answered = loop {
        let response = response(signal, target).await?;
        if response.status_code.code() >= 200 {
            break response;
        }
    };
    assert_eq!(answered.status_code.code(), 200);
    let audio = destination(&answered.body)?;
    ack(signal, target, &answered, 2).await?;
    Ok(audio)
}
