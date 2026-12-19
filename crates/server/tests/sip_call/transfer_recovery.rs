use super::super::super::{
    failed_transfer::{observe_failure, request_transfer},
    loopback_extensions::{call, call_during},
    survivor_shutdown, test_line,
    transfer_peer::Peer,
    update_direction,
};
use super::super::{account, contact};
use rusterisk_server::ControlError;
use std::net::{Ipv4Addr, SocketAddr};

#[tokio::test]
async fn a_busy_target_leaves_fresh_audio_in_both_directions() -> Result<(), ControlError> {
    check_recovery(Recovery::Busy).await
}

#[tokio::test]
async fn an_unanswered_target_leaves_fresh_audio_in_both_directions() -> Result<(), ControlError> {
    check_recovery(Recovery::Unanswered).await
}

#[tokio::test]
async fn cancelling_a_consultation_restores_fresh_audio_to_the_original_pair(
) -> Result<(), ControlError> {
    check_recovery(Recovery::CancelledConsultation).await
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Recovery {
    Busy,
    Unanswered,
    CancelledConsultation,
}

async fn check_recovery(recovery: Recovery) -> Result<(), ControlError> {
    super::run(Recovery::settings, async |phones, config, target| {
        recovery.exercise(phones, config, target).await
    })
    .await
}

impl Recovery {
    pub(crate) fn settings(text: String) -> String {
        text.replace("[extensions.103]", "[extensions.103]\ntimeout = 2")
    }

    pub(crate) async fn exercise(
        self,
        phones: &super::Phones,
        config: &super::Config,
        target: SocketAddr,
    ) -> Result<(), ControlError> {
        let ip = Ipv4Addr::LOCALHOST.into();
        let third = Peer::bind(ip, ip).await?;
        let alice = account(config, "alice")?;
        let bob = account(config, "bob")?;
        let charlie = account(config, "charlie")?;
        for (phone, user) in [
            (&phones.alice, alice),
            (&phones.bob, bob),
            (&third, charlie),
        ] {
            contact(phone, user, target, 300).await?;
        }
        let desk = &phones.bob;
        call_during(
            target,
            &phones.alice,
            (&alice.username, alice.password.expose()),
            "102",
            desk,
            "bob",
            async |mut dialog| {
                update_direction(&desk.signal, &mut dialog, desk.media()?, 1, 2, "sendonly")
                    .await?;
                match self {
                    Recovery::CancelledConsultation => {
                        let consultation = Peer::bind(ip, ip).await?;
                        call(target, &consultation, bob, "103", &third, "charlie").await?;
                    }
                    Recovery::Unanswered => {
                        let call_id = request_transfer(
                            desk,
                            target,
                            &survivor_shutdown::dialog(&dialog)?,
                            "103",
                        )
                        .await?;
                        tokio::try_join!(
                            test_line::ring_until_cancelled(&third, "charlie"),
                            observe_failure(desk, target, &call_id, "408 Request Timeout")
                        )?;
                    }
                    Recovery::Busy => {
                        let call_id = request_transfer(
                            desk,
                            target,
                            &survivor_shutdown::dialog(&dialog)?,
                            "103",
                        )
                        .await?;
                        tokio::try_join!(
                            test_line::decline(&third, "charlie"),
                            observe_failure(desk, target, &call_id, "486 Busy Here")
                        )?;
                    }
                }
                update_direction(&desk.signal, &mut dialog, desk.media()?, 3, 3, "sendrecv").await
            },
        )
        .await?;
        call(target, desk, bob, "103", &third, "charlie").await?;
        for (phone, user) in [(&phones.alice, alice), (desk, bob), (&third, charlie)] {
            contact(phone, user, target, 0).await?;
        }
        Ok(())
    }
}
