use super::super::{
    answer_dialog_at, exchange, failure, final_response, finish_bye,
    loopback_extensions::{bye_response, dialog_request},
    test_line::invite,
    transfer_signals::acknowledge,
    AudioPeer,
};
use super::{account, contact, Phones};
use rsipstack::sip::{HeadersExt, Method};
use rusterisk_config::{Codec, Config};
use rusterisk_media::{AudioFormat, RtpSender};
use rusterisk_server::ControlError;
use rusterisk_sip::{Session, MAX_MESSAGE};
use rusterisk_test_support::Wait;
use std::net::SocketAddr;

impl Phones {
    pub(crate) async fn crossed_answers(
        &self,
        config: &Config,
        target: SocketAddr,
    ) -> Result<(), ControlError> {
        for (phone, name) in [(&self.alice, "alice"), (&self.bob, "bob")] {
            contact(phone, account(config, name)?, target, 300).await?;
        }
        let number = "5550101";
        let id = invite(&self.gateway, target, account(config, "gateway")?, number).await?;
        let mut alice_packet = vec![0; MAX_MESSAGE + 1];
        let mut bob_packet = vec![0; MAX_MESSAGE + 1];
        let ((alice_size, _), (bob_size, _)) = Wait::Ready
            .bounded(async {
                tokio::try_join!(
                    self.alice.signal.peek_from(&mut alice_packet),
                    self.bob.signal.peek_from(&mut bob_packet)
                )
            })
            .await
            .map_err(failure)?
            .map_err(failure)?;
        assert!(
            alice_size < alice_packet.len() && bob_size < bob_packet.len(),
            "both queued invitations must fit in the receive buffers"
        );
        let ((alice_media, _, alice_ack), (bob_media, _, bob_ack)) = tokio::try_join!(
            answer_dialog_at(
                &self.alice.signal,
                self.alice.contact()?,
                self.alice.media()?,
                Some("alice")
            ),
            answer_dialog_at(
                &self.bob.signal,
                self.bob.contact()?,
                self.bob.media()?,
                Some("bob")
            )
        )?;
        let answer = final_response(&self.gateway.signal).await?;
        assert_eq!(answer.status_code.code(), 200);
        assert_eq!(answer.call_id_header().map_err(failure)?.value(), id);
        dialog_request(&self.gateway, target, &answer, Method::Ack, 2).await?;
        tokio::try_join!(
            acknowledge(&self.alice.signal, &alice_ack),
            acknowledge(&self.bob.signal, &bob_ack)
        )?;
        let (winner, media) = tokio::select! {
            retired = finish_bye(&self.alice.signal) => { retired?; (&self.bob, bob_media) },
            retired = finish_bye(&self.bob.signal) => { retired?; (&self.alice, alice_media) },
        };
        let gateway_media = Session::parse(
            std::str::from_utf8(&answer.body).map_err(failure)?,
            &[Codec::Pcmu],
        )
        .map_err(failure)?
        .remote;
        let mut caller = AudioPeer {
            socket: &self.gateway.audio,
            target: gateway_media,
            sender: RtpSender::new(AudioFormat::Pcmu, 0, [7; 10]).map_err(failure)?,
            sample: 4000,
        };
        let mut desk = AudioPeer {
            socket: &winner.audio,
            target: media,
            sender: RtpSender::new(AudioFormat::Pcmu, 0, [8; 10]).map_err(failure)?,
            sample: -7000,
        };
        exchange(&mut caller, &mut desk, (-7000, 4000)).await?;
        let branch = dialog_request(&self.gateway, target, &answer, Method::Bye, 3).await?;
        let (ended, ()) = tokio::try_join!(
            bye_response(&self.gateway.signal, &id, 3, &branch),
            finish_bye(&winner.signal)
        )?;
        assert_eq!(ended.status_code.code(), 200);
        for (phone, name) in [(&self.alice, "alice"), (&self.bob, "bob")] {
            contact(phone, account(config, name)?, target, 0).await?;
        }
        Ok(())
    }
}
