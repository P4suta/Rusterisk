use super::super::{
    failure,
    loopback_extensions::{call, call_during},
    transfer_peer::Peer,
};
use super::{account, contact, Phones};
use rusterisk_api::diagnosis::Registration;
use rusterisk_client::Client;
use rusterisk_config::Config;
use rusterisk_server::ControlError;
use std::{
    fs,
    net::{Ipv4Addr, SocketAddr},
    path::Path,
};

async fn destinations(
    client: &Client,
    expected: &[(&str, Registration)],
) -> Result<(), ControlError> {
    let diagnosis = client
        .diagnose_extension("from-line", "5550101")
        .await
        .map_err(failure)?;
    let actual = diagnosis
        .destinations
        .iter()
        .map(|d| (d.endpoint.as_deref().unwrap_or(""), d.registration))
        .collect::<Vec<_>>();
    assert_eq!(actual, expected);
    Ok(())
}

impl Phones {
    pub(crate) async fn cutover(
        &self,
        config: &Config,
        target: SocketAddr,
        directory: &Path,
        client: &Client,
    ) -> Result<(), ControlError> {
        let gateway = account(config, "gateway")?;
        let charlie = account(config, "charlie")?;
        let local = Ipv4Addr::LOCALHOST.into();
        let third = Peer::bind(local, local).await?;
        let second_line = Peer::bind(local, local).await?;
        let file = directory.join("extensions.conf");
        let backup = fs::read_to_string(&file).map_err(failure)?;
        let replacement = backup.replacen(
            "5550101,1,Dial(PJSIP/alice&PJSIP/bob,15)",
            "5550101,1,Dial(PJSIP/charlie,15)",
            1,
        );
        assert_ne!(backup, replacement);
        contact(&self.alice, account(config, "alice")?, target, 300).await?;
        contact(&third, charlie, target, 300).await?;
        let group = [
            ("alice", Registration::Present),
            ("bob", Registration::Absent),
        ];
        destinations(client, &group).await?;
        call_during(
            target,
            &self.gateway,
            (&gateway.username, gateway.password.expose()),
            "5550101",
            &self.alice,
            "alice",
            async |_| {
                fs::write(&file, replacement).map_err(failure)?;
                client.reload_configuration().await.map_err(failure)?;
                destinations(client, &[("charlie", Registration::Present)]).await?;
                call(target, &second_line, gateway, "5550101", &third, "charlie")
                    .await
                    .map_err(|error| failure(format!("cutover call to Charlie: {error}")))?;
                contact(&third, charlie, target, 0).await?;
                super::super::test_line::rejected_invitation(
                    &second_line,
                    target,
                    gateway,
                    "5550101",
                    603,
                )
                .await?;
                destinations(client, &[("charlie", Registration::Absent)]).await?;
                fs::write(&file, backup).map_err(failure)?;
                client.reload_configuration().await.map_err(failure)?;
                contact(&self.bob, account(config, "bob")?, target, 300).await?;
                destinations(
                    client,
                    &[
                        ("alice", Registration::Present),
                        ("bob", Registration::Present),
                    ],
                )
                .await?;
                tokio::try_join!(
                    super::super::test_line::ring_until_cancelled(&self.alice, "alice"),
                    call(target, &second_line, gateway, "5550101", &self.bob, "bob")
                )
                .map_err(|error| failure(format!("restored call to Bob: {error}")))?;
                contact(&self.bob, account(config, "bob")?, target, 0).await
            },
        )
        .await?;
        contact(&self.alice, account(config, "alice")?, target, 0).await
    }
}
