//! The node does TLS, and checks each certificate. What's here lets code that
//! sets it up say so, and `ClientBuilder::build` answers.

use super::error::Result;

/// A CA of the app's own goes in `combd.toml`, as the `ca` of the `fetch`
/// list's entry, so this isn't one.
#[derive(Clone, Debug)]
pub struct Certificate(());

impl Certificate {
    pub fn from_der(_: &[u8]) -> Result<Certificate> {
        Ok(Certificate(()))
    }
    pub fn from_pem(_: &[u8]) -> Result<Certificate> {
        Ok(Certificate(()))
    }
    pub fn from_pem_bundle(_: &[u8]) -> Result<Vec<Certificate>> {
        Ok(vec![Certificate(())])
    }
}

/// A client's certificate, which a cell can't send.
#[derive(Clone, Debug)]
pub struct Identity(());

impl Identity {
    pub fn from_pem(_: &[u8]) -> Result<Identity> {
        Ok(Identity(()))
    }
    pub fn from_pkcs12_der(_: &[u8], _: &str) -> Result<Identity> {
        Ok(Identity(()))
    }
    pub fn from_pkcs8_pem(_: &[u8], _: &[u8]) -> Result<Identity> {
        Ok(Identity(()))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(u8);

impl Version {
    pub const TLS_1_0: Version = Version(0);
    pub const TLS_1_1: Version = Version(1);
    pub const TLS_1_2: Version = Version(2);
    pub const TLS_1_3: Version = Version(3);
}
