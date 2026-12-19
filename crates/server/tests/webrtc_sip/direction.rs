use super::{failure, remote_target::RemoteTarget, Application, APPLICATION_FRAME_CAPACITY};
use rsipstack::sip::{HeadersExt, Request, Response, SipMessage};
use rusterisk_media::{Frame, MediaError};
use rusterisk_sip::{Direction, DtlsSetup, WebRtcDescription};
use std::{net::SocketAddr, time::Duration};
use tokio::{net::UdpSocket, sync::mpsc::error::TryRecvError};

pub(super) struct Dialog {
    server: SocketAddr,
    remote: RemoteTarget,
    from: String,
    to: String,
    call_id: String,
    sequence: u32,
    description: String,
    security: Vec<String>,
    setup: DtlsSetup,
}

fn security(source: &str) -> Vec<String> {
    source
        .lines()
        .filter(|line| {
            ["a=ice-ufrag:", "a=ice-pwd:", "a=fingerprint:", "a=tls-id:"]
                .iter()
                .any(|prefix| line.starts_with(prefix))
        })
        .map(str::to_owned)
        .collect()
}

impl Dialog {
    pub(super) fn outgoing(
        invite: &Request,
        answer: &str,
        server: SocketAddr,
    ) -> Result<Self, MediaError> {
        let offered = std::str::from_utf8(&invite.body).map_err(failure)?;
        let setup = match WebRtcDescription::parse(answer).map_err(failure)?.setup() {
            DtlsSetup::Active => DtlsSetup::Passive,
            DtlsSetup::Passive => DtlsSetup::Active,
            DtlsSetup::ActPass => return Err(MediaError::InvalidPacket),
        };
        Ok(Self {
            server,
            remote: RemoteTarget::received(invite).map_err(failure)?,
            from: format!("{};tag=phone", invite.to_header().map_err(failure)?.value()),
            to: invite.from_header().map_err(failure)?.value().into(),
            call_id: invite.call_id_header().map_err(failure)?.value().into(),
            sequence: 0,
            description: answer.into(),
            security: security(offered),
            setup,
        })
    }

    pub(super) fn incoming(
        answer: &Response,
        offered: &str,
        server: SocketAddr,
    ) -> Result<Self, MediaError> {
        let local = std::str::from_utf8(&answer.body).map_err(failure)?;
        Ok(Self {
            server,
            remote: RemoteTarget::received(answer).map_err(failure)?,
            from: answer.from_header().map_err(failure)?.value().into(),
            to: answer.to_header().map_err(failure)?.value().into(),
            call_id: answer.call_id_header().map_err(failure)?.value().into(),
            sequence: 2,
            description: offered.into(),
            security: security(local),
            setup: WebRtcDescription::parse(local).map_err(failure)?.setup(),
        })
    }

    async fn update(&mut self, signal: &UdpSocket, direction: Direction) -> Result<(), MediaError> {
        let direction = match direction {
            Direction::SendRecv => "sendrecv",
            Direction::SendOnly => "sendonly",
            Direction::RecvOnly => "recvonly",
            Direction::Inactive => "inactive",
        };
        self.sequence += 1;
        let mut body = String::with_capacity(self.description.len());
        for line in self.description.lines() {
            if let Some(origin) = line.strip_prefix("o=") {
                let fields: Vec<&str> = origin.split_whitespace().collect();
                let [user, id, version, network, family, address] = fields.as_slice() else {
                    return Err(MediaError::InvalidPacket);
                };
                let version = version
                    .parse::<u64>()
                    .map_err(failure)?
                    .checked_add(1)
                    .ok_or(MediaError::Capacity)?;
                body.push_str(&format!(
                    "o={user} {id} {version} {network} {family} {address}\r\n"
                ));
            } else if line.starts_with("a=setup:") {
                body.push_str("a=setup:actpass\r\n");
            } else if !matches!(
                line,
                "a=sendrecv" | "a=sendonly" | "a=recvonly" | "a=inactive"
            ) {
                body.push_str(line);
                body.push_str("\r\n");
            }
        }
        body.push_str(&format!("a={direction}\r\n"));
        let peer = signal.local_addr().map_err(failure)?;
        let sequence = self.sequence;
        let request = format!("INVITE {} SIP/2.0\r\nVia: SIP/2.0/UDP {peer};branch=z9hG4bK-hold-{sequence};rport\r\nFrom: {}\r\nTo: {}\r\nCall-ID: {}\r\nCSeq: {sequence} INVITE\r\nContact: <sip:phone@{peer}>\r\nMax-Forwards: 70\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{body}", self.remote.uri, self.from, self.to, self.call_id, body.len());
        signal
            .send_to(request.as_bytes(), self.remote.address)
            .await
            .map_err(failure)?;
        let mut bytes = [0; 16385];
        let answered = loop {
            let (size, source) = signal.recv_from(&mut bytes).await.map_err(failure)?;
            assert_eq!(source, self.server);
            let response = match SipMessage::try_from(&bytes[..size]).map_err(failure)? {
                SipMessage::Response(response) => response,
                SipMessage::Request(request) if request.method == rsipstack::sip::Method::Ack => {
                    continue
                }
                SipMessage::Request(_) => return Err(MediaError::InvalidPacket),
            };
            if response.cseq_header().map_err(failure)?.value() == format!("{sequence} INVITE") {
                break response;
            }
        };
        assert_eq!(answered.status_code.code(), 200);
        let answer = std::str::from_utf8(&answered.body).map_err(failure)?;
        assert_eq!(security(answer), self.security);
        assert_eq!(
            WebRtcDescription::parse(answer).map_err(failure)?.setup(),
            self.setup
        );
        self.remote = RemoteTarget::received(&answered).map_err(failure)?;
        let ack = format!("ACK {} SIP/2.0\r\nVia: SIP/2.0/UDP {peer};branch=z9hG4bK-hold-ack-{sequence};rport\r\nFrom: {}\r\nTo: {}\r\nCall-ID: {}\r\nCSeq: {sequence} ACK\r\nMax-Forwards: 70\r\nContent-Length: 0\r\n\r\n", self.remote.uri, self.from, self.to, self.call_id);
        signal
            .send_to(ack.as_bytes(), self.remote.address)
            .await
            .map_err(failure)?;
        self.description = body;
        Ok(())
    }
}

pub(super) async fn cycle(
    signal: &UdpSocket,
    dialog: &mut Dialog,
    left: &mut Application,
    right: &mut Application,
) -> Result<(), MediaError> {
    for direction in [
        Direction::Inactive,
        Direction::SendOnly,
        Direction::RecvOnly,
    ] {
        dialog.update(signal, direction).await?;
        restricted(left, right, direction).await?;
        dialog.update(signal, Direction::SendRecv).await?;
        resumed(left, right).await?;
    }
    Ok(())
}

fn begin_measurement(
    left: &mut Application,
    right: &mut Application,
) -> Result<tokio::time::Instant, MediaError> {
    for application in [left, right] {
        for _ in 0..APPLICATION_FRAME_CAPACITY {
            match application.incoming.try_recv() {
                Ok(_frame) => {}
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Err(MediaError::UnknownStream),
            }
        }
    }
    Ok(tokio::time::Instant::now())
}

fn validate_samples(frame: &Frame, expected: Option<i32>) -> Result<bool, MediaError> {
    let expected =
        expected.ok_or_else(|| MediaError::Transport("Held WebRTC still received audio".into()))?;
    if frame
        .samples()
        .iter()
        .all(|sample| (i32::from(*sample) - expected).abs() < 300)
    {
        Ok(true)
    } else if expected != 0
        && frame
            .samples()
            .iter()
            .all(|sample| i32::from(*sample).abs() < 300)
    {
        Ok(false)
    } else {
        let minimum = frame.samples().iter().min();
        let maximum = frame.samples().iter().max();
        Err(MediaError::Transport(format!(
            "Expected WebRTC sample {expected}, received range {minimum:?} to {maximum:?}"
        )))
    }
}

async fn restricted(
    left: &mut Application,
    right: &mut Application,
    direction: Direction,
) -> Result<(), MediaError> {
    let (left_sample, right_sample) = match direction {
        Direction::Inactive => (None, 0),
        Direction::SendOnly => (None, 4000),
        Direction::RecvOnly => (Some(-7000), 0),
        Direction::SendRecv => return Err(MediaError::InvalidRoute),
    };
    let started = begin_measurement(left, right)?;
    let mut clock = tokio::time::interval(Duration::from_millis(20));
    clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut received = [0; 2];
    while started.elapsed() < Duration::from_millis(500) {
        tokio::select! {
            _instant = clock.tick() => {
                left.outgoing.try_send(Frame::new(&[4000; 960], 48000)?).map_err(failure)?;
                right.outgoing.try_send(Frame::new(&[-7000; 960], 48000)?).map_err(failure)?;
            }
            frame = left.incoming.recv() => {
                let frame = frame.ok_or(MediaError::UnknownStream)?;
                if started.elapsed() >= Duration::from_millis(100) {
                    received[0] += usize::from(validate_samples(&frame, left_sample)?);
                }
            }
            frame = right.incoming.recv() => {
                let frame = frame.ok_or(MediaError::UnknownStream)?;
                if started.elapsed() >= Duration::from_millis(100) {
                    received[1] += usize::from(validate_samples(&frame, Some(right_sample))?);
                }
            }
        }
    }
    if left_sample.is_some() {
        assert!(received[0] >= 8);
    }
    assert!(received[1] >= 8);
    Ok(())
}

async fn resumed(left: &mut Application, right: &mut Application) -> Result<(), MediaError> {
    let _started = begin_measurement(left, right)?;
    let mut clock = tokio::time::interval(Duration::from_millis(20));
    clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut received = [0; 2];
    while !received.iter().all(|received| *received >= 6) {
        tokio::select! {
            _instant = clock.tick() => {
                left.outgoing.try_send(Frame::new(&[4000; 960], 48000)?).map_err(failure)?;
                right.outgoing.try_send(Frame::new(&[-7000; 960], 48000)?).map_err(failure)?;
            }
            frame = left.incoming.recv() => {
                let matches = frame.ok_or(MediaError::UnknownStream)?.samples().iter().all(|sample| (i32::from(*sample) + 7000).abs() < 300);
                received[0] = if matches { received[0] + 1 } else { 0 };
            }
            frame = right.incoming.recv() => {
                let matches = frame.ok_or(MediaError::UnknownStream)?.samples().iter().all(|sample| (i32::from(*sample) - 4000).abs() < 300);
                received[1] = if matches { received[1] + 1 } else { 0 };
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        begin_measurement, failure, security, validate_samples, Dialog, Direction, DtlsSetup,
        Frame, HeadersExt, MediaError, RemoteTarget, Request, SipMessage, UdpSocket,
    };
    use crate::{channels, APPLICATION_FRAME_CAPACITY};
    use rsipstack::sip::{Method, Uri};
    use rusterisk_test_support::Wait;
    use tokio::sync::mpsc::error::TryRecvError;

    async fn request(socket: &UdpSocket) -> Result<Request, MediaError> {
        let mut bytes = [0; 4096];
        let (size, _) = socket.recv_from(&mut bytes).await.map_err(failure)?;
        match SipMessage::try_from(&bytes[..size]).map_err(failure)? {
            SipMessage::Request(request) => Ok(request),
            SipMessage::Response(_) => Err(MediaError::InvalidPacket),
        }
    }

    #[tokio::test]
    async fn a_direction_answer_moves_the_browser_call() -> Result<(), MediaError> {
        let phone = UdpSocket::bind("127.0.0.1:0").await.map_err(failure)?;
        let server = UdpSocket::bind("127.0.0.1:0").await.map_err(failure)?;
        let moved = UdpSocket::bind("127.0.0.1:0").await.map_err(failure)?;
        let address = server.local_addr().map_err(failure)?;
        let next = moved.local_addr().map_err(failure)?;
        let description = format!("v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 0\r\nc=IN IP4 0.0.0.0\r\na=mid:0\r\na=ice-ufrag:peer\r\na=ice-pwd:PasswordForTheFixture22\r\na=fingerprint:sha-256 {}00\r\na=setup:active\r\na=rtcp-mux\r\n", "00:".repeat(31));
        let uri = Uri::try_from(format!("sip:fixture@{address}")).map_err(failure)?;
        let mut dialog = Dialog {
            server: address,
            remote: RemoteTarget::new(uri).map_err(failure)?,
            from: "<sip:phone@localhost>;tag=phone".into(),
            to: "<sip:fixture@localhost>;tag=fixture".into(),
            call_id: "browser-direction".into(),
            sequence: 0,
            description: description.clone(),
            security: security(&description),
            setup: DtlsSetup::Active,
        };
        let answer = async {
            let invite = request(&server).await?;
            let response = format!("SIP/2.0 200 OK\r\nVia: {}\r\nFrom: {}\r\nTo: {}\r\nCall-ID: {}\r\nCSeq: {}\r\nContact: <sip:fixture@{next}>\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{description}", invite.top_via_header().map_err(failure)?.value(), invite.from_header().map_err(failure)?.value(), invite.to_header().map_err(failure)?.value(), invite.call_id_header().map_err(failure)?.value(), invite.cseq_header().map_err(failure)?.value(), description.len());
            server
                .send_to(response.as_bytes(), phone.local_addr().map_err(failure)?)
                .await
                .map_err(failure)?;
            request(&moved).await
        };
        let ((), acknowledgement) = Wait::Io
            .bounded(async { tokio::try_join!(dialog.update(&phone, Direction::SendOnly), answer) })
            .await
            .map_err(failure)??;
        assert_eq!(acknowledgement.method, Method::Ack);
        assert_eq!(dialog.remote.address, next);
        Ok(())
    }

    #[test]
    fn empty_mixer_ticks_can_separate_received_voice_frames() -> Result<(), MediaError> {
        let silent = Frame::new(&[0; 960], 48000)?;
        let voice = Frame::new(&[4000; 960], 48000)?;
        assert!(validate_samples(&voice, Some(4000))?);
        assert!(!validate_samples(&silent, Some(4000))?);
        assert!(validate_samples(&voice, Some(4000))?);
        assert!(validate_samples(&voice, Some(0)).is_err());
        assert!(validate_samples(&voice, Some(-7000)).is_err());
        assert!(validate_samples(&silent, None).is_err());
        Ok(())
    }

    #[test]
    fn pcm_queued_before_measurement_cannot_be_counted_as_new_direction_leakage(
    ) -> Result<(), MediaError> {
        for queued in 1..=APPLICATION_FRAME_CAPACITY {
            let (left_channels, mut left) = channels();
            let (right_channels, mut right) = channels();
            for _ in 0..queued {
                left_channels
                    .incoming
                    .try_send(Frame::new(&[4000; 960], 48000)?)
                    .map_err(failure)?;
                right_channels
                    .incoming
                    .try_send(Frame::new(&[4000; 960], 48000)?)
                    .map_err(failure)?;
            }
            let _started = begin_measurement(&mut left, &mut right)?;
            for (incoming, expected) in [(&mut left.incoming, None), (&mut right.incoming, Some(0))]
            {
                match incoming.try_recv() {
                    Ok(frame) => {
                        validate_samples(&frame, expected)?;
                    }
                    Err(TryRecvError::Empty) => {}
                    Err(TryRecvError::Disconnected) => return Err(MediaError::UnknownStream),
                }
            }
        }
        Ok(())
    }

    #[test]
    fn pcm_arriving_after_measurement_begins_still_fails_the_direction_validator(
    ) -> Result<(), MediaError> {
        for expected in [None, Some(0)] {
            let (_left_channels, mut left) = channels();
            let (right_channels, mut right) = channels();
            let _started = begin_measurement(&mut left, &mut right)?;
            right_channels
                .incoming
                .try_send(Frame::new(&[4000; 960], 48000)?)
                .map_err(failure)?;
            let frame = right.incoming.try_recv().map_err(failure)?;
            assert!(matches!(
                validate_samples(&frame, expected),
                Err(MediaError::Transport(_))
            ));
        }
        Ok(())
    }
}
