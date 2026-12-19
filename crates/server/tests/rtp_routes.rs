use rsipstack::sip::{HeadersExt, Method, SipMessage};
use rusterisk_client::CallEvent;
use rusterisk_config::{Codec, Dtmf};
#[path = "call_api/phones.rs"]
mod phones;
use rusterisk_media::{AudioFormat, Frame, RtpPacket, RtpSender};
use rusterisk_server::{rtp::SocketPair, ControlError};
use rusterisk_sip::{ReachableAddress, Session};
use rusterisk_test_support::Wait;
use std::{
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};
use tokio::net::UdpSocket;

#[path = "rtp_routes/incoming.rs"]
mod incoming;
#[path = "sip_call/remote_target.rs"]
mod remote_target;

enum CallOrigin {
    Device,
    Controller,
}

fn failure(error: impl std::fmt::Display) -> ControlError {
    ControlError::Adapter(error.to_string())
}

fn destination(body: &[u8]) -> Result<SocketAddr, ControlError> {
    let session = Session::parse(std::str::from_utf8(body).map_err(failure)?, &[Codec::Pcmu])
        .map_err(failure)?;
    if session.remote.ip().is_unspecified() || session.remote.port() == 0 {
        return Err(ControlError::Invalid(
            "An active RTP session advertised an unspecified destination",
        ));
    }
    Ok(session.remote)
}

async fn answer(signal: &UdpSocket, audio: &SocketPair) -> Result<SocketAddr, ControlError> {
    let mut bytes = [0; 16385];
    let (size, server) = signal.recv_from(&mut bytes).await.map_err(failure)?;
    let SipMessage::Request(request) = SipMessage::try_from(&bytes[..size]).map_err(failure)?
    else {
        return Err(ControlError::Invalid("Expected an invitation"));
    };
    assert_eq!(request.method, Method::Invite);
    let target = destination(&request.body)?;
    let offered = Session::parse(
        std::str::from_utf8(&request.body).map_err(failure)?,
        &[Codec::Pcmu],
    )
    .map_err(failure)?;
    let local = audio.local_addr().map_err(failure)?;
    let body = offered
        .answer(ReachableAddress::new(local).map_err(failure)?, 1)
        .map_err(failure)?;
    let response = format!("SIP/2.0 200 OK\r\nVia: {}\r\nFrom: {}\r\nTo: {};tag=phone\r\nCall-ID: {}\r\nCSeq: {}\r\nContact: <sip:phone@{}>\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{body}", request.top_via_header().map_err(failure)?.value(), request.from_header().map_err(failure)?.value(), request.to_header().map_err(failure)?.value(), request.call_id_header().map_err(failure)?.value(), request.cseq_header().map_err(failure)?.value(), signal.local_addr().map_err(failure)?, body.len());
    signal
        .send_to(response.as_bytes(), server)
        .await
        .map_err(failure)?;
    Ok(target)
}

#[tokio::test]
async fn consecutive_sequences_with_a_fixed_timestamp_cannot_validate_a_route(
) -> Result<(), ControlError> {
    let peer = SocketPair::bind(Ipv4Addr::LOCALHOST.into(), 0, 0).map_err(failure)?;
    let target = peer.local_addr().map_err(failure)?;
    for sequence in 0..100 {
        let bytes = RtpPacket::new(
            0,
            sequence,
            160,
            7,
            &[rusterisk_media::mulaw_encode(4000); 160],
        )
        .map_err(failure)?
        .encode()
        .map_err(failure)?;
        peer.data().send_to(&bytes, target).await.map_err(failure)?;
    }
    let result = Wait::Ready
        .bounded(received(&peer, 4000))
        .await
        .map_err(failure)?;
    assert!(
        matches!(result, Err(ControlError::Invalid(_))),
        "{result:?}"
    );
    Ok(())
}

#[path = "rtp/received_pcmu.rs"]
mod received_pcmu;

async fn received(peer: &SocketPair, expected: i32) -> Result<(), ControlError> {
    received_pcmu::receive_six_frames(peer, expected, 100).await
}

async fn exchange(peers: &[SocketPair; 2], targets: &[SocketAddr]) -> Result<(), ControlError> {
    let mut senders = [
        RtpSender::new(AudioFormat::Pcmu, 0, [7; 10]).map_err(failure)?,
        RtpSender::new(AudioFormat::Pcmu, 0, [8; 10]).map_err(failure)?,
    ];
    let transmit = async {
        let mut clock = tokio::time::interval(Duration::from_millis(20));
        clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        for _ in 0..100 {
            clock.tick().await;
            for (index, sample) in [4000, -7000].into_iter().enumerate() {
                let packet = senders[index]
                    .packet(Frame::new(&[sample; 160], 8000).map_err(failure)?)
                    .map_err(failure)?
                    .encode()
                    .map_err(failure)?;
                peers[index]
                    .data()
                    .send_to(&packet, targets[index])
                    .await
                    .map_err(failure)?;
            }
        }
        Err::<(), ControlError>(ControlError::Invalid("Audio exceeded its packet bound"))
    };
    let receive = async {
        tokio::try_join!(received(&peers[0], -7000), received(&peers[1], 4000))?;
        Ok::<(), ControlError>(())
    };
    tokio::select! {
        result = transmit => result,
        result = receive => result,
    }
}

async fn bridge_calls(origin: CallOrigin) -> Result<(), ControlError> {
    let signals = [
        UdpSocket::bind("127.0.0.1:0").await.map_err(failure)?,
        UdpSocket::bind("127.0.0.1:0").await.map_err(failure)?,
    ];
    let audio = [
        SocketPair::bind(Ipv4Addr::LOCALHOST.into(), 0, 0).map_err(failure)?,
        SocketPair::bind(Ipv4Addr::LOCALHOST.into(), 0, 0).map_err(failure)?,
    ];
    let phones = phones::Phones::start(
        &signals,
        Ipv4Addr::UNSPECIFIED,
        false,
        Dtmf::Info,
        &[Codec::Pcmu],
    )
    .await?;
    let result = Wait::Scenario.bounded(async {
            let (id, first, second)=match origin {
                CallOrigin::Device=>{
                    let mut events = phones.client.events().await.map_err(failure)?;
                    assert!(matches!(events.next().await.map_err(failure)?,Some(CallEvent::Snapshot{calls}) if calls.is_empty()));
                    let (first,id,second)=tokio::try_join!(
                        incoming::answer_device(&signals[0], &audio[0], phones.target),
                        phones.choose(&mut events),
                        answer(&signals[1], &audio[1])
                    )?;
                    (id,first,second)
                }
                CallOrigin::Controller=>{
                    let id = phones.dial().await?;
                    (id,answer(&signals[0], &audio[0]).await?,answer(&signals[1], &audio[1]).await?)
                }
            };
            exchange(&audio,&[first,second]).await?;
            phones.client.end_call(&id).await.map_err(failure)?;
            Ok::<(), ControlError>(())
        })
        .await
        .map_err(failure);
    let stopped = phones.stop().await;
    result??;
    stopped
}

#[tokio::test]
async fn wildcard_outgoing_rtp_offers_advertise_received_audio_destinations(
) -> Result<(), ControlError> {
    bridge_calls(CallOrigin::Controller).await
}

#[tokio::test]
async fn wildcard_incoming_rtp_answers_advertise_received_audio_destinations(
) -> Result<(), ControlError> {
    bridge_calls(CallOrigin::Device).await
}

#[tokio::test]
async fn saved_names_conflict_and_an_active_call_recording_finishes_before_shutdown(
) -> Result<(), ControlError> {
    use rusterisk_client::{CallState, MediaRequest};
    let signals = [
        UdpSocket::bind("127.0.0.1:0").await.map_err(failure)?,
        UdpSocket::bind("127.0.0.1:0").await.map_err(failure)?,
    ];
    let audio = [
        SocketPair::bind(Ipv4Addr::LOCALHOST.into(), 0, 0).map_err(failure)?,
        SocketPair::bind(Ipv4Addr::LOCALHOST.into(), 0, 0).map_err(failure)?,
    ];
    let phones = phones::Phones::start(
        &signals,
        Ipv4Addr::LOCALHOST,
        false,
        Dtmf::Info,
        &[Codec::Pcmu],
    )
    .await?;
    let result=Wait::Scenario.bounded(async {
        let mut events=phones.client.events().await.map_err(failure)?;
        let id=phones.dial().await?;
        let targets=[answer(&signals[0],&audio[0]).await?,answer(&signals[1],&audio[1]).await?];
        exchange(&audio,&targets).await?;
        loop {
            if let CallEvent::Updated{call}=events.next().await.map_err(failure)?.ok_or(ControlError::Capacity)?{
                if call.state==CallState::Connected{break;}
            }
        }
        let name=rusterisk_api::ChannelId::try_from("saved".to_owned())?;
        let record=MediaRequest::Record{name:name.clone()};
        phones.client.call_media(&id,&record).await.map_err(failure)?;
        exchange(&audio,&targets).await?;
        phones.client.call_media(&id,&MediaRequest::StopRecording{name:name.clone()}).await.map_err(failure)?;
        assert!(matches!(events.next().await.map_err(failure)?,Some(CallEvent::RecordingFinished{id:call,name:file,stored:true}) if call==id && file==name));
        let conflict=phones.client.call_media(&id,&record).await;
        assert!(matches!(conflict,Err(rusterisk_client::Error::Api{status:409,..})),"{conflict:?}");
        phones.client.call_media(&id,&MediaRequest::Record{name:"shutdown".to_owned().try_into()?}).await.map_err(failure)?;
        exchange(&audio,&targets).await
    }).await;
    let data = phones.shutdown().await?;
    result.map_err(failure)??;
    {
        let store = rusterisk_storage::Store::open(data.path()).map_err(failure)?;
        let files = store.recordings().map_err(failure)?;
        assert_eq!(
            files
                .iter()
                .map(|recording| recording.name.as_str())
                .collect::<Vec<_>>(),
            ["saved", "shutdown"]
        );
    }
    data.close().map_err(failure)
}
