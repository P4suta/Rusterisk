use rsipstack::sip::{headers::typed::Contact, HeadersExt, Uri};
use rusterisk_sip::SipError;
use std::net::SocketAddr;

/// The destination of each request after a phone receives Contact.
pub(crate) struct RemoteTarget {
    pub(crate) uri: Uri,
    pub(crate) address: SocketAddr,
}

impl RemoteTarget {
    pub(crate) fn received(message: &impl HeadersExt) -> Result<Self, SipError> {
        Self::new(Contact::parse(message.contact_header()?.value())?.uri)
    }

    // A host can route `0.0.0.0` to itself, so delivery alone would accept a wildcard address.
    // The check stays independent of the server's own address type.
    pub(crate) fn new(uri: Uri) -> Result<Self, SipError> {
        let address: SocketAddr = uri.host_with_port.to_string().parse()?;
        let ip = address.ip().to_canonical();
        if address.port() == 0 || ip.is_unspecified() || ip.is_multicast() {
            return Err(SipError::InvalidPacket);
        }
        Ok(Self { uri, address })
    }
}

#[test]
fn a_phone_refuses_a_contact_that_cannot_be_a_destination() -> Result<(), SipError> {
    for (host, accepted) in [
        ("127.0.0.1:5060", true),
        ("[::1]:5060", true),
        ("0.0.0.0:5060", false),
        ("[::]:5060", false),
        ("[::ffff:0.0.0.0]:5060", false),
        ("224.0.0.1:5060", false),
        ("127.0.0.1:0", false),
    ] {
        let target = RemoteTarget::new(Uri::try_from(format!("sip:phone@{host}"))?);
        assert_eq!(target.is_ok(), accepted, "{host}");
    }
    Ok(())
}
