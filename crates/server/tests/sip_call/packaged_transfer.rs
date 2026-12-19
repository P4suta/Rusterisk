use super::super::{
    attended_transfer, blind_transfer, failure, released_addresses::rebind, transfer_peer::Peer,
};
use super::{account, contact, Phones};
use rusterisk_config::Config;
use rusterisk_server::ControlError;
use std::net::{Ipv4Addr, SocketAddr};
use tokio::sync::mpsc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TransferTrial {
    Direct,
    Attended,
    RetryAfterBusy,
}

impl TransferTrial {
    pub(crate) fn settings(mut office: String) -> String {
        office.push_str(
            r#"
[extensions.105]
username = "phone"
password = "test-password"
[extensions.100]
password = "bob-password"
[extensions.200]
password = "charlie-password"
"#,
        );
        office
    }

    pub(crate) async fn exercise(
        self,
        phones: Phones,
        config: &Config,
        target: SocketAddr,
    ) -> Result<(), ControlError> {
        let ip = Ipv4Addr::LOCALHOST.into();
        let third = Peer::bind(ip, ip).await?;
        for (phone, user) in [
            (&phones.alice, "phone"),
            (&phones.bob, "100"),
            (&third, "200"),
        ] {
            contact(phone, account(config, user)?, target, 300).await?;
        }
        let (ports, mut observed) = mpsc::channel(5);
        let count = match self {
            Self::Direct => {
                blind_transfer::registered([phones.alice, phones.bob, third], target, ports)
                    .await?;
                3
            }
            Self::Attended | Self::RetryAfterBusy => {
                let retry = (self == Self::RetryAfterBusy).then_some("105");
                let consultation = Peer::bind(ip, ip).await?;
                attended_transfer::registered(
                    [phones.alice, phones.bob, consultation, third],
                    target,
                    ports,
                    retry,
                )
                .await?;
                4 + usize::from(retry.is_some())
            }
        };
        let mut released = Vec::with_capacity(2 * count);
        for _ in 0..count {
            let address = observed.try_recv().map_err(failure)?;
            let control = address
                .port()
                .checked_add(1)
                .ok_or(ControlError::Capacity)?;
            released.extend([address, SocketAddr::new(address.ip(), control)]);
        }
        rebind(released).await
    }
}
