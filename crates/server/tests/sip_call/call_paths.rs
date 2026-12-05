use super::{
    failure,
    loopback_extensions::{call, native},
    process::combine,
    registration::register,
    transfer_peer::Peer,
    transfer_reference_configuration::Configuration,
};
use rusterisk_config::{Auth, Config};
use rusterisk_test_support::Wait;
use std::{
    collections::BTreeSet,
    net::{IpAddr, Ipv4Addr, SocketAddr},
};

use rusterisk_server::ControlError;

#[path = "crossed_answers.rs"]
mod crossed_answers;
#[path = "number_cutover.rs"]
mod number_cutover;

#[derive(Clone, Copy)]
pub(super) enum CallPath {
    RegisteredExtensions,
    IncomingTrunk,
    OutgoingTrunk,
}

#[tokio::test]
async fn the_test_trunk_can_call_a_registered_phone() -> Result<(), ControlError> {
    native(CallPath::IncomingTrunk).await
}

#[tokio::test]
async fn a_registered_phone_can_dial_the_test_trunk() -> Result<(), ControlError> {
    native(CallPath::OutgoingTrunk).await
}

#[tokio::test]
#[ignore = "Requires the isolated Asterisk 22.9.0 reference."]
async fn reference_registered_extensions() -> Result<(), ControlError> {
    compare(CallPath::RegisteredExtensions).await
}

#[tokio::test]
#[ignore = "Requires the isolated Asterisk 22.9.0 reference."]
async fn reference_incoming_trunk() -> Result<(), ControlError> {
    compare(CallPath::IncomingTrunk).await
}

#[tokio::test]
#[ignore = "Requires the isolated Asterisk 22.9.0 reference."]
async fn reference_outgoing_trunk() -> Result<(), ControlError> {
    compare(CallPath::OutgoingTrunk).await
}

pub(super) struct Phones {
    alice: Peer,
    bob: Peer,
    gateway: Peer,
}

fn account<'a>(config: &'a Config, name: &str) -> Result<&'a Auth, ControlError> {
    config
        .auth
        .iter()
        .find(|entry| entry.username == name)
        .ok_or(ControlError::Invalid("Missing SIP fixture account"))
}

async fn contact(
    phone: &Peer,
    account: &Auth,
    target: SocketAddr,
    expires: u32,
) -> Result<(), ControlError> {
    let contacts = register(
        &phone.signal,
        target,
        phone.contact()?,
        &account.username,
        account.password.expose(),
        1,
        expires,
    )
    .await?;
    assert_eq!(contacts, usize::from(expires != 0));
    Ok(())
}

impl Phones {
    pub(super) async fn bind(bind: IpAddr, advertised: IpAddr) -> Result<Self, ControlError> {
        Ok(Self {
            alice: Peer::bind(bind, advertised).await?,
            bob: Peer::bind(bind, advertised).await?,
            gateway: Peer::bind(bind, advertised).await?,
        })
    }

    pub(super) fn settings(
        &self,
        directory: &std::path::Path,
    ) -> Result<(String, String), ControlError> {
        let combined = |name: &str| -> Result<String, ControlError> {
            let mut source = std::fs::read_to_string(directory.join(name)).map_err(failure)?;
            source.push_str(
                &std::fs::read_to_string(directory.join(format!("test-line-{name}")))
                    .map_err(failure)?,
            );
            Ok(source)
        };
        let gateway = self.gateway.contact()?;
        let sip = combined("pjsip.conf")?.replace(
            "sip:gateway@127.0.0.1:5070",
            &format!("sip:gateway@{gateway}"),
        );
        Ok((sip, combined("extensions.conf")?))
    }

    async fn incoming_line(
        &self,
        target: SocketAddr,
        gateway: &Auth,
        alice: &Auth,
        bob: &Auth,
        unavailable: u16,
    ) -> Result<(), ControlError> {
        super::test_line::cancel(target, &self.gateway, gateway, [&self.alice, &self.bob]).await?;
        for (answering, account, other, other_name) in [
            (&self.alice, alice, &self.bob, "bob"),
            (&self.bob, bob, &self.alice, "alice"),
        ] {
            let cancelled = super::test_line::ring_until_cancelled(other, other_name);
            tokio::try_join!(
                cancelled,
                super::loopback_extensions::call_during(
                    target,
                    &self.gateway,
                    (&gateway.username, gateway.password.expose()),
                    "5550101",
                    answering,
                    &account.username,
                    async |dialog| {
                        super::test_line::unavailable_consultation(
                            target,
                            answering,
                            account,
                            &dialog,
                            unavailable,
                        )
                        .await
                    }
                )
            )?;
        }
        Ok(())
    }

    async fn reception_fallback(
        &self,
        config: &Config,
        target: SocketAddr,
    ) -> Result<(), ControlError> {
        let charlie = account(config, "charlie")?;
        let third = Peer::bind(
            self.alice.signal.local_addr().map_err(failure)?.ip(),
            self.alice.contact()?.ip(),
        )
        .await?;
        contact(&third, charlie, target, 300).await?;
        let called = tokio::try_join!(
            super::test_line::decline(&self.alice, "alice"),
            super::test_line::decline(&self.bob, "bob"),
            call(
                target,
                &self.gateway,
                account(config, "gateway")?,
                "5550100",
                &third,
                "charlie"
            )
        )
        .map(|_| ());
        combine(called, contact(&third, charlie, target, 0).await)
    }

    pub(super) async fn exercise(
        &self,
        config: &Config,
        target: SocketAddr,
        path: CallPath,
        unavailable: u16,
    ) -> Result<(), ControlError> {
        let alice = account(config, "alice")?;
        let bob = account(config, "bob")?;
        for (phone, auth) in [(&self.alice, alice), (&self.bob, bob)] {
            contact(phone, auth, target, 300).await?;
        }
        let call_result = async {
            match path {
                CallPath::RegisteredExtensions => {
                    call(target, &self.alice, alice, "102", &self.bob, "bob").await?;
                    call(target, &self.bob, bob, "101", &self.alice, "alice").await
                }
                CallPath::IncomingTrunk => {
                    self.incoming_line(
                        target,
                        account(config, "gateway")?,
                        alice,
                        bob,
                        unavailable,
                    )
                    .await?;
                    self.reception_fallback(config, target).await
                }
                CallPath::OutgoingTrunk => {
                    call(target, &self.alice, alice, "901", &self.gateway, "5551200").await
                }
            }
        }
        .await;
        let mut result = call_result;
        for (phone, auth) in [(&self.alice, alice), (&self.bob, bob)] {
            result = combine(result, contact(phone, auth, target, 0).await);
        }
        result
    }
}

async fn compare(path: CallPath) -> Result<(), ControlError> {
    native(path).await?;
    let reference = Configuration::load().await?;
    let previous = BTreeSet::new();
    if !reference.channels().await?.is_empty() {
        return Err(ControlError::Invalid("Reference has active channels"));
    }
    let address = |name| -> Result<Ipv4Addr, ControlError> {
        std::env::var(name)
            .map_err(failure)?
            .parse()
            .map_err(failure)
    };
    let callback = address("RUSTERISK_REFERENCE_CALLBACK_IP")?;
    let server = address("RUSTERISK_REFERENCE_MEDIA_IP")?;
    if callback.is_unspecified()
        || callback.is_multicast()
        || callback.is_broadcast()
        || !server.is_private()
    {
        return Err(ControlError::Invalid("Invalid reference peer address"));
    }
    let phones = Phones::bind(Ipv4Addr::UNSPECIFIED.into(), callback.into()).await?;
    let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config");
    let (sip, extensions) = phones.settings(&source)?;
    let config = Config::parse(
        include_str!("../../../../config/http.conf"),
        include_str!("../../../../config/ari.conf"),
        &sip,
        include_str!("../../../../config/rtp.conf"),
        &extensions,
    )
    .map_err(failure)?;
    let sip = format!(
        "[global]\ntype=global\nendpoint_identifier_order=auth_username,username,ip\n{}",
        sip.replace("127.0.0.1:5060", "0.0.0.0:5060")
            .replace(
                "auth_type=userpass",
                "auth_type=userpass\nsupported_algorithms_uas=MD5"
            )
            .replace(
                "type=endpoint",
                "type=endpoint\nidentify_by=auth_username\ndirect_media=no"
            )
    );
    let result = async {
        reference.install(&sip, extensions.as_bytes()).await?;
        let task = tokio::spawn(async move {
            Wait::Scenario
                .bounded(phones.exercise(&config, SocketAddr::new(server.into(), 5060), path, 404))
                .await
                .map_err(failure)?
        });
        task.await.map_err(failure)??;
        reference.wait_for_channels(&previous).await
    }
    .await;
    let result = combine(result, reference.end_channels(&previous).await);
    combine(result, reference.restore().await)
}
