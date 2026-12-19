use super::super::loopback_extensions::call_after;
use super::{account, contact, failure, Phones};
use rusterisk_client::{CallEvent, CallState, ChooseDestination, Client, Error};
use rusterisk_config::Config;
use rusterisk_server::ControlError;
use std::net::SocketAddr;

#[path = "phone_media.rs"]
mod media;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AppTrial {
    Offline,
    Late,
    Disconnected,
    Choose,
    Originate,
    Digits,
    Playback,
    Recording,
}

impl AppTrial {
    pub(crate) fn prepare_sound(directory: &std::path::Path) -> Result<(), ControlError> {
        media::prepare_sound(directory)
    }

    pub(crate) fn settings(mut file: String) -> String {
        file.push_str(
            r#"
[applications.desk]
media = true
password = "office-app-pass"
originate_from = ["101"]
destinations = ["102"]
[[routes]]
from = ["gateway"]
number = "5550102"
application = "desk"
destination = "101"
"#,
        );
        file
    }

    pub(crate) async fn exercise(
        self,
        phones: Phones,
        config: &Config,
        target: SocketAddr,
        http: SocketAddr,
        data: &std::path::Path,
    ) -> Result<(), ControlError> {
        let client =
            Client::new(&format!("http://{http}"), "desk", "office-app-pass").map_err(failure)?;
        let desks = [(&phones.alice, "alice"), (&phones.bob, "bob")];
        for (phone, username) in desks {
            contact(phone, account(config, username)?, target, 300).await?;
        }
        match self {
            Self::Offline | Self::Late => {
                fallback(&phones, config, target, &client, self == Self::Late).await?
            }
            Self::Originate | Self::Digits | Self::Playback | Self::Recording => {
                originate(&phones, &client, self, data).await?
            }
            Self::Choose | Self::Disconnected => {
                offer(&phones, config, target, &client, self).await?
            }
        }
        for (phone, username) in desks {
            contact(phone, account(config, username)?, target, 0).await?;
        }
        Ok(())
    }
}

async fn originate(
    phones: &Phones,
    client: &Client,
    trial: AppTrial,
    data: &std::path::Path,
) -> Result<(), ControlError> {
    use super::super::{
        answer_dialog_at, exchange, finish_bye, transfer_signals::acknowledge, AudioPeer,
    };
    use rusterisk_client::{CallId, CallRequest};
    use rusterisk_media::{AudioFormat, RtpSender};
    let id = CallId::try_from("office-appointment".to_owned())?;
    for (from, number) in [("102", "102"), ("101", "901")] {
        let request = CallRequest {
            from: from.into(),
            number: number.into(),
        };
        assert!(matches!(
            client.originate(&id, &request).await,
            Err(Error::Api { status: 403, .. })
        ));
    }
    let request = CallRequest {
        from: "101".into(),
        number: "102".into(),
    };
    for _ in 0..2 {
        let accepted = client.originate(&id, &request).await.map_err(failure)?;
        assert_eq!(accepted.id, id);
        assert_eq!(accepted.state, CallState::Calling);
    }
    let alice = &phones.alice;
    let bob = &phones.bob;
    let (left, _, ack) = answer_dialog_at(
        &alice.signal,
        alice.contact()?,
        alice.media()?,
        Some("alice"),
    )
    .await?;
    acknowledge(&alice.signal, &ack).await?;
    let (right, _, ack) =
        answer_dialog_at(&bob.signal, bob.contact()?, bob.media()?, Some("bob")).await?;
    acknowledge(&bob.signal, &ack).await?;
    let mut caller = AudioPeer {
        socket: &alice.audio,
        target: left,
        sample: 4000,
        sender: RtpSender::new(AudioFormat::Pcmu, 0, [1; 10]).map_err(failure)?,
    };
    let mut peer = AudioPeer {
        socket: &bob.audio,
        target: right,
        sample: -7000,
        sender: RtpSender::new(AudioFormat::Pcmu, 0, [2; 10]).map_err(failure)?,
    };
    exchange(&mut caller, &mut peer, (-7000, 4000)).await?;
    assert_eq!(
        client.call(&id).await.map_err(failure)?.state,
        CallState::Connected
    );
    if trial == AppTrial::Recording {
        media::record(client, &id, &mut caller, &mut peer, data).await?;
    }
    if trial == AppTrial::Playback {
        media::play(client, &id, caller.socket, peer.socket).await?;
        caller.sample = 8000;
        peer.sample = -2000;
        exchange(&mut caller, &mut peer, (-2000, 8000)).await?;
    }
    if trial == AppTrial::Digits {
        media::digits(client, &id, &mut caller, peer.socket, peer.target).await?;
    }
    for _ in 0..2 {
        client.end_call(&id).await.map_err(failure)?;
    }
    tokio::try_join!(finish_bye(&alice.signal), finish_bye(&bob.signal))?;
    assert_eq!(
        client
            .originate(&id, &request)
            .await
            .map_err(failure)?
            .state,
        CallState::Ended
    );
    Ok(())
}

async fn offer(
    phones: &Phones,
    config: &Config,
    target: SocketAddr,
    client: &Client,
    trial: AppTrial,
) -> Result<(), ControlError> {
    let gateway = account(config, "gateway")?;
    let mut events = client.events().await.map_err(failure)?;
    assert_eq!(
        events.next().await.map_err(failure)?,
        Some(CallEvent::Snapshot { calls: Vec::new() })
    );
    let disconnected = trial == AppTrial::Disconnected;
    let handle = async {
        let Some(CallEvent::Incoming { call }) = events.next().await.map_err(failure)? else {
            return Err(ControlError::Invalid("Missing incoming call"));
        };
        assert_eq!(call.state, CallState::AwaitingDestination);
        if disconnected {
            drop(events);
            return Ok(call.id);
        }
        let choice = ChooseDestination {
            destination: "102".into(),
        };
        for _ in 0..2 {
            let selected = client
                .choose_destination(&call.id, &choice)
                .await
                .map_err(failure)?;
            assert_eq!(selected.id, call.id);
            assert_eq!(selected.destination.as_deref(), Some("102"));
        }
        Ok(call.id)
    };
    let mut observed = None;
    let (callee, number) = if disconnected {
        ((&phones.alice, "alice"), "101")
    } else {
        ((&phones.bob, "bob"), "102")
    };
    let conversation = call_after(
        target,
        &phones.gateway,
        gateway,
        "5550102",
        callee,
        0,
        async |_| {
            let mut reconnected = client.events().await.map_err(failure)?;
            let Some(CallEvent::Snapshot { mut calls }) =
                reconnected.next().await.map_err(failure)?
            else {
                return Err(ControlError::Invalid("Missing current calls"));
            };
            assert_eq!(calls.len(), 1);
            let call = calls
                .pop()
                .ok_or(ControlError::Invalid("Missing connected call"))?;
            assert_eq!(call.state, CallState::Connected);
            assert_eq!(call.destination.as_deref(), Some(number));
            observed = Some(call.id);
            Ok(())
        },
    );
    let (id, ()) = tokio::try_join!(handle, conversation)?;
    assert_eq!(observed, Some(id));
    Ok(())
}

async fn fallback(
    phones: &Phones,
    config: &Config,
    target: SocketAddr,
    client: &Client,
    late: bool,
) -> Result<(), ControlError> {
    let gateway = account(config, "gateway")?;
    let mut stream = if late {
        let mut stream = client.events().await.map_err(failure)?;
        assert_eq!(
            stream.next().await.map_err(failure)?,
            Some(CallEvent::Snapshot { calls: Vec::new() })
        );
        Some(stream)
    } else {
        None
    };
    call_after(
        target,
        &phones.gateway,
        gateway,
        "5550102",
        (&phones.alice, "alice"),
        if late { 5 } else { 0 },
        async |_| {
            if let Some(events) = stream.as_mut() {
                let Some(CallEvent::Incoming { call }) = events.next().await.map_err(failure)?
                else {
                    return Err(ControlError::Invalid("Missing incoming call"));
                };
                assert_eq!(call.state, CallState::AwaitingDestination);
                assert!(matches!(
                    client
                        .choose_destination(
                            &call.id,
                            &ChooseDestination {
                                destination: "102".into()
                            }
                        )
                        .await,
                    Err(Error::Api { status: 409, .. })
                ));
            }
            let mut connected = client.events().await.map_err(failure)?;
            let Some(CallEvent::Snapshot { calls }) = connected.next().await.map_err(failure)?
            else {
                return Err(ControlError::Invalid("Missing current calls"));
            };
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].destination.as_deref(), Some("101"));
            assert_eq!(calls[0].state, CallState::Connected);
            Ok(())
        },
    )
    .await
}
