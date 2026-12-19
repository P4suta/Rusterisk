use super::{
    failure, final_response, late_answer, transfer_peer::Peer, BranchNamespace, RemoteTarget,
};
use rsipstack::sip::{HeadersExt, Method, Request};
use rusterisk_server::ControlError;
use std::net::SocketAddr;

pub(super) async fn send_transfer(
    desk: &Peer,
    target: SocketAddr,
    ack: &Request,
    number: &str,
    sequence: u32,
) -> Result<(), ControlError> {
    let call_id = ack.call_id_header().map_err(failure)?.value();
    let from = ack.from_header().map_err(failure)?.value();
    let to = ack.to_header().map_err(failure)?.value();
    let local = desk.contact()?;
    let branch = BranchNamespace::random()?.branch(0);
    let remote = RemoteTarget::new(ack.uri.clone()).map_err(failure)?;
    let packet = format!("REFER {} SIP/2.0\r\nVia: SIP/2.0/UDP {local};branch={branch};rport\r\nFrom: {from}\r\nTo: {to}\r\nCall-ID: {call_id}\r\nCSeq: {sequence} REFER\r\nContact: <sip:bob@{local}>\r\nRefer-To: <sip:{number}@{target}>\r\nMax-Forwards: 70\r\nContent-Length: 0\r\n\r\n", remote.uri);
    desk.signal
        .send_to(packet.as_bytes(), remote.address)
        .await
        .map_err(failure)?;
    Ok(())
}

pub(super) async fn request_transfer(
    desk: &Peer,
    target: SocketAddr,
    ack: &Request,
    number: &str,
) -> Result<String, ControlError> {
    send_transfer(desk, target, ack, number, 2).await?;
    let call_id = ack.call_id_header().map_err(failure)?.value();
    let reply = final_response(&desk.signal).await?;
    assert_eq!(reply.status_code.code(), 202);
    assert_eq!(reply.call_id_header().map_err(failure)?.value(), call_id);
    Ok(call_id.to_string())
}

pub(super) async fn observe_failure(
    desk: &Peer,
    target: SocketAddr,
    call_id: &str,
    status: &str,
) -> Result<(), ControlError> {
    let ringing = (status == "408 Request Timeout").then_some("180 Ringing");
    for expected in ["100 Trying"].into_iter().chain(ringing).chain([status]) {
        let (notice, remote) = late_answer::receive(&desk.signal, Method::Notify).await?;
        assert_eq!(remote, target);
        assert_eq!(notice.call_id_header().map_err(failure)?.value(), call_id);
        assert_eq!(notice.body, format!("SIP/2.0 {expected}\r\n").as_bytes());
        assert!(notice.headers.iter().any(
            |entry| entry.name().eq_ignore_ascii_case("Event") && entry.value() == "refer;id=2"
        ));
        assert!(notice.headers.iter().any(|entry| entry
            .name()
            .eq_ignore_ascii_case("Subscription-State")
            && entry.value().starts_with(if expected == status {
                "terminated;"
            } else {
                "active;"
            })));
        let reply = late_answer::reply(
            &notice,
            "200 OK",
            notice.to_header().map_err(failure)?.value(),
            "",
            "",
        )?;
        desk.signal
            .send_to(reply.as_bytes(), target)
            .await
            .map_err(failure)?;
    }
    Ok(())
}
