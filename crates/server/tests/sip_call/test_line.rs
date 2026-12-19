use super::{
    failure, final_response, late_answer, response, start_invitation_as, transfer_peer::Peer,
    Invitation,
};
use rsipstack::sip::{headers::untyped::ToTypedHeader, HeadersExt, Method, Response};
use rusterisk_config::Auth;
use rusterisk_server::ControlError;
use rusterisk_test_support::Wait;
use std::net::SocketAddr;

enum InviteFollowup {
    Cancel,
    Acknowledge,
}

async fn transaction_request(
    phone: &Peer,
    target: SocketAddr,
    number: &str,
    followup: InviteFollowup,
    reply: &Response,
) -> Result<(), ControlError> {
    let uri = format!("sip:{number}@{target}");
    let (method, to) = match followup {
        InviteFollowup::Cancel => (Method::Cancel, format!("<{uri}>")),
        InviteFollowup::Acknowledge => (
            Method::Ack,
            reply.to_header().map_err(failure)?.value().to_owned(),
        ),
    };
    let packet = format!("{method} {uri} SIP/2.0\r\nVia: {}\r\nFrom: {}\r\nTo: {to}\r\nCall-ID: {}\r\nCSeq: {} {method}\r\nMax-Forwards: 70\r\nContent-Length: 0\r\n\r\n",
        reply.top_via_header().map_err(failure)?.value(),
        reply.from_header().map_err(failure)?.value(),
        reply.call_id_header().map_err(failure)?.value(),
        reply.cseq_header().map_err(failure)?.typed().map_err(failure)?.seq);
    phone
        .signal
        .send_to(packet.as_bytes(), target)
        .await
        .map_err(failure)?;
    Ok(())
}

pub(super) async fn invite(
    phone: &Peer,
    target: SocketAddr,
    account: &Auth,
    number: &str,
) -> Result<String, ControlError> {
    let call_id = uuid::Uuid::new_v4().to_string();
    start_invitation_as(
        &phone.signal,
        target,
        phone.contact()?,
        phone.media()?,
        Invitation {
            extension: number,
            call_id: &call_id,
            from_tag: "test-line",
        },
        &account.username,
        account.password.expose(),
    )
    .await?;
    Ok(call_id)
}

pub(super) async fn decline(desk: &Peer, expected: &str) -> Result<(), ControlError> {
    let (invite, target) = late_answer::receive(&desk.signal, Method::Invite).await?;
    assert_eq!(
        invite.uri.auth.as_ref().map(|auth| auth.user.as_str()),
        Some(expected)
    );
    let to = format!("{};tag=busy", invite.to_header().map_err(failure)?.value());
    let busy = late_answer::reply(&invite, "486 Busy Here", &to, "", "")?;
    desk.signal
        .send_to(busy.as_bytes(), target)
        .await
        .map_err(failure)?;
    let (ack, peer) = late_answer::receive(&desk.signal, Method::Ack).await?;
    assert_eq!(peer, target);
    assert_eq!(
        ack.call_id_header().map_err(failure)?,
        invite.call_id_header().map_err(failure)?
    );
    Ok(())
}

pub(super) async fn ring_until_cancelled(desk: &Peer, expected: &str) -> Result<(), ControlError> {
    ring_for(desk, expected, Wait::Ready).await
}

pub(super) async fn ring_for(desk: &Peer, expected: &str, limit: Wait) -> Result<(), ControlError> {
    let (invite, target) = late_answer::receive(&desk.signal, Method::Invite).await?;
    assert_eq!(
        invite.uri.auth.as_ref().map(|auth| auth.user.as_str()),
        Some(expected)
    );
    late_answer::ringing(desk, &invite, target, limit).await
}

pub(super) async fn rejected_invitation(
    caller: &Peer,
    target: SocketAddr,
    account: &Auth,
    number: &str,
    expected_status: u16,
) -> Result<(), ControlError> {
    let id = invite(caller, target, account, number).await?;
    let failed = final_response(&caller.signal).await?;
    assert_eq!(failed.call_id_header().map_err(failure)?.value(), id);
    assert_eq!(failed.status_code.code(), expected_status);
    transaction_request(caller, target, number, InviteFollowup::Acknowledge, &failed).await
}

pub(super) async fn unavailable_consultation(
    target: SocketAddr,
    desk: &Peer,
    account: &Auth,
    dialog: &str,
    expected_status: u16,
) -> Result<(), ControlError> {
    let mut dialog = dialog.to_owned();
    super::update_direction(&desk.signal, &mut dialog, desk.media()?, 1, 2, "sendonly").await?;
    rejected_invitation(desk, target, account, "103", expected_status).await?;
    super::update_direction(&desk.signal, &mut dialog, desk.media()?, 2, 3, "sendrecv").await
}

pub(super) async fn cancel(
    target: SocketAddr,
    gateway: &Peer,
    account: &Auth,
    desks: [&Peer; 2],
) -> Result<(), ControlError> {
    let number = "5550101";
    let call_id = invite(gateway, target, account, number).await?;
    let ((alice, left), (bob, right)) = tokio::try_join!(
        late_answer::receive(&desks[0].signal, Method::Invite),
        late_answer::receive(&desks[1].signal, Method::Invite)
    )?;
    let caller = async {
        let progress = response(&gateway.signal).await?;
        assert!(progress.status_code.code() < 200);
        assert_eq!(progress.call_id_header().map_err(failure)?.value(), call_id);
        transaction_request(gateway, target, number, InviteFollowup::Cancel, &progress).await?;
        let mut statuses = Vec::new();
        for _ in 0..2 {
            let end = final_response(&gateway.signal).await?;
            assert_eq!(end.call_id_header().map_err(failure)?.value(), call_id);
            let method = end
                .cseq_header()
                .map_err(failure)?
                .typed()
                .map_err(failure)?
                .method;
            if method == Method::Invite {
                transaction_request(gateway, target, number, InviteFollowup::Acknowledge, &end)
                    .await?;
            }
            statuses.push((end.status_code.code(), method));
        }
        assert!(statuses.contains(&(200, Method::Cancel)));
        assert!(statuses.contains(&(487, Method::Invite)));
        Ok(())
    };
    tokio::try_join!(
        late_answer::ringing(desks[0], &alice, left, Wait::Ready),
        late_answer::ringing(desks[1], &bob, right, Wait::Ready),
        caller
    )?;
    Ok(())
}
