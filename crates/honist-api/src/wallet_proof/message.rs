//! The EIP-4361 message a wallet signs, built by the engine from its own values only: the text is
//! never taken from a client.

use alloy_primitives::Address;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::origin::PublicOrigin;

/// The EIP-4361 version the message follows.
const SIGN_IN_VERSION: &str = "1";
/// EIP-4361's shortest nonce.
pub const MIN_NONCE_LEN: usize = 8;

/// One EIP-4361 message. Every field is a value the engine holds; the address is the one wallet
/// the message lets sign.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignInMessage {
    /// The engine's public origin, the message's scheme and domain.
    pub origin: PublicOrigin,
    pub address: Address,
    pub statement: Statement,
    /// The page the wallet signs on.
    pub uri: String,
    pub chain_id: u64,
    pub nonce: Nonce,
    pub issued_at: SignInTime,
    pub expires_at: SignInTime,
}

impl SignInMessage {
    /// The text the wallet signs, line by line as EIP-4361's ABNF writes it, with the address in
    /// EIP-55 mixed case.
    pub fn text(&self) -> String {
        format!(
            "{origin} wants you to sign in with your Ethereum account:\n\
             {address}\n\
             \n\
             {statement}\n\
             \n\
             URI: {uri}\n\
             Version: {SIGN_IN_VERSION}\n\
             Chain ID: {chain_id}\n\
             Nonce: {nonce}\n\
             Issued At: {issued_at}\n\
             Expiration Time: {expires_at}",
            origin = self.origin,
            address = self.address.to_checksum(None),
            statement = self.statement.0,
            uri = self.uri,
            chain_id = self.chain_id,
            nonce = self.nonce.0,
            issued_at = self.issued_at.0,
            expires_at = self.expires_at.0,
        )
    }
}

/// A statement EIP-4361 allows: printable ASCII from RFC 3986's reserved and unreserved
/// characters and the space, on one line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Statement(String);

impl Statement {
    pub fn new(text: String) -> Option<Self> {
        let allowed = |b: u8| b.is_ascii_alphanumeric() || b" -._~:/?#[]@!$&'()*+,;=".contains(&b);
        text.bytes().all(allowed).then_some(Self(text))
    }
}

/// An EIP-4361 nonce: at least `MIN_NONCE_LEN` ASCII letters and digits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Nonce(String);

impl Nonce {
    pub fn new(text: String) -> Option<Self> {
        let valid = text.len() >= MIN_NONCE_LEN && text.bytes().all(|b| b.is_ascii_alphanumeric());
        valid.then_some(Self(text))
    }
}

/// A whole second in UTC, written as an RFC 3339 date-time such as `2026-12-10T08:15:00Z`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignInTime(String);

impl SignInTime {
    /// `None` for a time RFC 3339 cannot write, before year 0 or after year 9999.
    pub fn from_unix_seconds(seconds: i64) -> Option<Self> {
        OffsetDateTime::from_unix_timestamp(seconds)
            .ok()?
            .format(&Rfc3339)
            .ok()
            .map(Self)
    }
}
