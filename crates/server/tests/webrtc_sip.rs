use rsipstack::sip::{HeadersExt, Method, SipMessage};
use rusterisk_client::{CallEvent, CallState};
use rusterisk_config::{Codec, Dtmf};
#[path = "call_api/phones.rs"]
mod phones;
use rusterisk_core::PeerMediaDirection;
use rusterisk_media::{Frame, MediaError};
use rusterisk_test_support::Wait;
#[path = "webrtc_leg/driver.rs"]
mod webrtc_driver;

use rusterisk_media::MAX_PACKET;
use rusterisk_server::{
    media_link::Channels,
    rtp::SocketPair,
    webrtc::{WebRtcLeg, WebRtcSession, WebRtcStats},
};
use std::{
    net::Ipv4Addr,
    time::{Duration, Instant},
};
use tokio::{
    net::UdpSocket,
    sync::{mpsc, watch},
};
#[path = "webrtc_sip/direction.rs"]
mod direction;
#[path = "webrtc_sip/incoming.rs"]
mod incoming;
#[path = "sip_call/remote_target.rs"]
mod remote_target;

enum CallOrigin {
    Device,
    Controller,
}

enum MediaCycle {
    Duplex,
    HoldResume,
}

fn failure(error: impl std::fmt::Display) -> MediaError {
    MediaError::Transport(error.to_string())
}

struct Application {
    incoming: mpsc::Receiver<Frame>,
    outgoing: mpsc::Sender<Frame>,
    stop: watch::Sender<bool>,
    _direction: watch::Sender<PeerMediaDirection>,
}

const APPLICATION_FRAME_CAPACITY: usize = 3;

fn channels() -> (Channels, Application) {
    let (incoming, input) = mpsc::channel(APPLICATION_FRAME_CAPACITY);
    let (outgoing, output) = mpsc::channel(APPLICATION_FRAME_CAPACITY);
    let (digits, _digits) = mpsc::channel(16);
    let (_commands, commands) = mpsc::channel(8);
    let (completed, _completed) = mpsc::channel(8);
    let (stop, stopped) = watch::channel(false);
    let (directed, direction) = watch::channel(PeerMediaDirection::SendReceive);
    (
        Channels {
            incoming,
            digits,
            outgoing: output,
            commands,
            completed,
            stop: stopped,
            direction,
        },
        Application {
            incoming: input,
            outgoing,
            stop,
            _direction: directed,
        },
    )
}

async fn answer(signal: &UdpSocket) -> Result<(WebRtcSession, direction::Dialog), MediaError> {
    let mut bytes = [0; 16385];
    let (size, server) = Wait::Ready
        .bounded(signal.recv_from(&mut bytes))
        .await
        .map_err(failure)?
        .map_err(failure)?;
    let SipMessage::Request(request) = SipMessage::try_from(&bytes[..size]).map_err(failure)?
    else {
        return Err(MediaError::InvalidPacket);
    };
    assert_eq!(request.method, Method::Invite);
    let sockets = SocketPair::bind(Ipv4Addr::LOCALHOST.into(), 0, 0).map_err(failure)?;
    let local = sockets.local_addr().map_err(failure)?;
    let (session, body) = WebRtcSession::answer(
        sockets,
        local,
        std::str::from_utf8(&request.body).map_err(failure)?,
        &[Codec::Pcmu],
        Instant::now(),
    )?;
    let response = format!("SIP/2.0 200 OK\r\nVia: {}\r\nFrom: {}\r\nTo: {};tag=phone\r\nCall-ID: {}\r\nCSeq: {}\r\nContact: <sip:phone@{}>\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{body}", request.top_via_header().map_err(failure)?.value(), request.from_header().map_err(failure)?.value(), request.to_header().map_err(failure)?.value(), request.call_id_header().map_err(failure)?.value(), request.cseq_header().map_err(failure)?.value(), signal.local_addr().map_err(failure)?, body.len());
    let dialog = direction::Dialog::outgoing(&request, &body, server)?;
    signal
        .send_to(response.as_bytes(), server)
        .await
        .map_err(failure)?;
    Ok((session, dialog))
}

async fn finished(
    mut task: tokio::task::JoinHandle<Result<WebRtcStats, MediaError>>,
) -> Result<WebRtcStats, MediaError> {
    match Wait::Ready.bounded(&mut task).await {
        Ok(result) => result.map_err(failure)?,
        Err(primary) => {
            task.abort();
            match task.await {
                Err(error) if error.is_cancelled() => Err(failure(primary)),
                Err(error) => Err(failure(format!("{primary}; cleanup failed: {error}"))),
                Ok(Err(error)) => Err(failure(format!("{primary}; worker failed: {error}"))),
                Ok(Ok(_)) => Err(failure(primary)),
            }
        }
    }
}

async fn bridge_calls(
    origin: CallOrigin,
    bind: Ipv4Addr,
    cycle: MediaCycle,
) -> Result<(), MediaError> {
    let peers = [
        UdpSocket::bind("127.0.0.1:0").await.map_err(failure)?,
        UdpSocket::bind("127.0.0.1:0").await.map_err(failure)?,
    ];
    let phones = phones::Phones::start(&peers, bind, true, Dtmf::Info, &[Codec::Pcmu])
        .await
        .map_err(failure)?;
    let mut applications = Vec::with_capacity(2);
    let mut jobs = Vec::with_capacity(2);
    let result = Wait::Scenario.bounded(async {
        let mut events = phones.client.events().await.map_err(failure)?;
        assert!(matches!(events.next().await.map_err(failure)?,Some(CallEvent::Snapshot{calls}) if calls.is_empty()));
        let (id,(first,mut dialog),(second,_other)) = match origin {
            CallOrigin::Device => {
                let (first,route,second) = tokio::try_join!(
                    incoming::answer_device(&peers[0],phones.target),
                    async {phones.choose(&mut events).await.map_err(failure)},
                    answer(&peers[1]),
                )?;
                (route,first,second)
            }
            CallOrigin::Controller => {
                let id = phones.dial().await.map_err(failure)?;
                (id,answer(&peers[0]).await?,answer(&peers[1]).await?)
            }
        };
        loop {
            if let CallEvent::Updated{call}=events.next().await.map_err(failure)?.ok_or(MediaError::UnknownStream)? {
                assert_eq!(call.id,id);
                if call.state==CallState::Answered {break;}
                assert_ne!(call.state,CallState::Connected);
            }
        }
        for session in [first,second] {
            let (channels, application) = channels();
            jobs.push(tokio::spawn(webrtc_driver::run(session, channels)));
            applications.push(application);
        }
        let [left, right] = applications.as_mut_slice() else { return Err(MediaError::InvalidRoute); };
        left.incoming.recv().await.ok_or(MediaError::UnknownStream)?;
        right.incoming.recv().await.ok_or(MediaError::UnknownStream)?;
        assert_eq!(phones.client.call(&id).await.map_err(failure)?.state, CallState::Answered);
        let mut clock = tokio::time::interval(Duration::from_millis(20));
        clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut sent = 0;
        let mut audio = [false; 2];
        let mut connected = false;
        while sent < 30 || !audio.iter().all(|received| *received) || !connected {
            tokio::select! {
                _instant = clock.tick(), if sent < 30 => {
                    left.outgoing.try_send(Frame::new(&[4000; 960], 48000)?).map_err(failure)?;
                    right.outgoing.try_send(Frame::new(&[-7000; 960], 48000)?).map_err(failure)?;
                    sent += 1;
                }
                frame = left.incoming.recv() => audio[0] |= frame.ok_or(MediaError::UnknownStream)?.samples().iter().all(|sample| (i32::from(*sample) + 7000).abs() < 300),
                frame = right.incoming.recv() => audio[1] |= frame.ok_or(MediaError::UnknownStream)?.samples().iter().all(|sample| (i32::from(*sample) - 4000).abs() < 300),
                event = events.next() => {
                    if let CallEvent::Updated{call} = event.map_err(failure)?.ok_or(MediaError::UnknownStream)? {
                        assert_eq!(call.id,id);
                        connected = call.state==CallState::Connected;
                    }
                }
            }
        }
        if matches!(cycle, MediaCycle::HoldResume) {
            direction::cycle(&peers[0], &mut dialog, left, right).await?;
        }
        phones.client.end_call(&id).await.map_err(failure)?;
        Ok::<(), MediaError>(())
    }).await.map_err(failure);
    for application in applications {
        application.stop.send_replace(true);
    }
    let mut peer_failure = None;
    for job in jobs {
        match finished(job).await {
            Ok(stats) => {
                assert!(stats.transport_connected);
                assert!(stats.audio.packets_received > 0);
            }
            Err(error) => {
                if peer_failure.is_none() {
                    peer_failure = Some(error);
                }
            }
        }
    }
    let stopped = phones.stop().await;
    result??;
    if let Some(error) = peer_failure {
        return Err(error);
    }
    stopped.map_err(failure)?;
    Ok(())
}

#[tokio::test]
async fn outgoing_sip_calls_answer_before_received_webrtc_audio_and_bridge_both_directions(
) -> Result<(), MediaError> {
    bridge_calls(
        CallOrigin::Controller,
        Ipv4Addr::LOCALHOST,
        MediaCycle::Duplex,
    )
    .await
}

#[tokio::test]
async fn authenticated_incoming_sip_offers_exchange_received_audio_after_answer(
) -> Result<(), MediaError> {
    bridge_calls(CallOrigin::Device, Ipv4Addr::LOCALHOST, MediaCycle::Duplex).await
}

#[tokio::test]
async fn wildcard_signaling_uses_a_routable_local_media_address() -> Result<(), MediaError> {
    bridge_calls(
        CallOrigin::Controller,
        Ipv4Addr::UNSPECIFIED,
        MediaCycle::Duplex,
    )
    .await
}

#[tokio::test]
async fn outgoing_webrtc_direction_updates_stop_and_resume_received_bridge_audio(
) -> Result<(), MediaError> {
    bridge_calls(
        CallOrigin::Controller,
        Ipv4Addr::LOCALHOST,
        MediaCycle::HoldResume,
    )
    .await
}

#[tokio::test]
async fn incoming_webrtc_direction_updates_stop_and_resume_received_bridge_audio(
) -> Result<(), MediaError> {
    bridge_calls(
        CallOrigin::Device,
        Ipv4Addr::LOCALHOST,
        MediaCycle::HoldResume,
    )
    .await
}
