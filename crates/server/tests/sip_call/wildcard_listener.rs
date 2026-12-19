use super::{
    answer_dialog_at, failure, final_response, finish_bye, invite_at,
    loopback_extensions::dialog_request,
    transfer_lifetime::{combine, finish},
    transfer_peer::{phones, Peer},
    transfer_signals::acknowledge,
    RemoteTarget,
};
use rsipstack::sip::{headers::untyped::ToTypedHeader, HeadersExt, Method, Request, SipMessage};
use rusterisk_server::{media::MediaHub, signaling::Signaling, ControlError, Controller};
use rusterisk_test_support::Wait;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

fn advertised(message: &impl HeadersExt) -> Result<SocketAddr, ControlError> {
    Ok(RemoteTarget::received(message).map_err(failure)?.address)
}

async fn invitation(peer: &Peer) -> Result<Request, ControlError> {
    let mut bytes = vec![0; 16385];
    let size = Wait::Ready
        .bounded(peer.signal.peek(&mut bytes))
        .await
        .map_err(failure)?
        .map_err(failure)?;
    match SipMessage::try_from(&bytes[..size]).map_err(failure)? {
        SipMessage::Request(request) if request.method == Method::Invite => Ok(request),
        SipMessage::Request(_) | SipMessage::Response(_) => {
            Err(ControlError::Invalid("Expected an invitation"))
        }
    }
}

async fn exercise([alice, bob]: [Peer; 2], server: SocketAddr) -> Result<(), ControlError> {
    invite_at(&alice.signal, server, alice.contact()?, alice.media()?).await?;
    let invite = invitation(&bob).await?;
    assert_eq!(advertised(&invite)?, server);
    let via = invite
        .top_via_header()
        .map_err(failure)?
        .typed()
        .map_err(failure)?;
    assert_eq!(via.uri.host_with_port.to_string(), server.to_string());
    let from = invite
        .from_header()
        .map_err(failure)?
        .typed()
        .map_err(failure)?;
    let host = match server.ip() {
        IpAddr::V4(address) => address.to_string(),
        IpAddr::V6(address) => format!("[{address}]"),
    };
    assert_eq!(from.uri.host_with_port.to_string(), host);
    let (_media, _dialog, ack) =
        answer_dialog_at(&bob.signal, bob.contact()?, bob.media()?, Some("100")).await?;
    let answer = final_response(&alice.signal).await?;
    assert_eq!(answer.status_code.code(), 200);
    assert_eq!(advertised(&answer)?, server);
    acknowledge(&bob.signal, &ack).await?;
    dialog_request(&alice, &answer, Method::Ack, 2).await?;
    dialog_request(&alice, &answer, Method::Bye, 3).await?;
    finish_bye(&bob.signal).await
}

async fn hangup_reaches_both_phones(wildcard: IpAddr, local: IpAddr) -> Result<(), ControlError> {
    let alice = Peer::bind(local, local).await?;
    let bob = Peer::bind(local, local).await?;
    let charlie = Peer::bind(local, local).await?;
    let mut config = phones(&bob, &charlie)?;
    config.transports[0].bind = SocketAddr::new(wildcard, 0);
    let (controller, runner, _effects) = Controller::new(config.clone(), 4);
    let (media, hub, notices) = MediaHub::new(4);
    let signaling = Signaling::bind(config, controller.clone(), runner, media, notices).await?;
    let listener = signaling.listeners()?[0].1;
    assert!(listener.ip().is_unspecified());
    let hub = tokio::spawn(hub.run(controller.shutdown_signal()));
    let signaling = tokio::spawn(signaling.run(controller.shutdown_signal()));
    let call = tokio::spawn(exercise(
        [alice, bob],
        SocketAddr::new(local, listener.port()),
    ));
    let mut result = finish(call).await;
    if result.is_ok() {
        result = Wait::Ready
            .bounded(controller.wait_until_idle())
            .await
            .map_err(|_| ControlError::Invalid("The hangup left a live call"))
            .and_then(std::convert::identity);
    }
    controller.shutdown();
    let (signaling, hub) = tokio::join!(finish(signaling), finish(hub));
    combine(combine(result, signaling), hub)
}

#[tokio::test]
async fn a_caller_hangs_up_through_the_address_a_wildcard_listener_advertises(
) -> Result<(), ControlError> {
    hangup_reaches_both_phones(Ipv4Addr::UNSPECIFIED.into(), Ipv4Addr::LOCALHOST.into()).await
}

#[tokio::test]
async fn an_ipv6_wildcard_listener_advertises_the_address_that_reaches_the_phone(
) -> Result<(), ControlError> {
    hangup_reaches_both_phones(Ipv6Addr::UNSPECIFIED.into(), Ipv6Addr::LOCALHOST.into()).await
}
