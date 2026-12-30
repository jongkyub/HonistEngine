//! What an app sends, parsed into domain values before any of it reaches the database or the
//! signer: the request id, the order body, a user id, and an order id.

use alloy_primitives::{Address, B256, U256};
use axum::body::{Body, Bytes, HttpBody, to_bytes};
use axum::http::HeaderMap;
use honist_checkout::{Amount, ChainId};
use http_body_util::LengthLimitError;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::refusal::Refusal;

/// The header that carries the request id (draft-ietf-httpapi-idempotency-key-header).
const IDEMPOTENCY_KEY: &str = "idempotency-key";

/// The longest request id and user id, in bytes. Both are the app's own identifiers, such as a
/// UUID or a database key, and every message about an order carries them.
pub const MAX_ID_LEN: usize = 255;

/// 2^256 - 1, the largest amount, has 78 decimal digits.
const MAX_AMOUNT_DIGITS: usize = 78;

/// The longest order body, in bytes. An order holds a user id of at most `MAX_ID_LEN` bytes, one
/// address, and an amount of at most `MAX_AMOUNT_DIGITS` digits: under 4 KiB of JSON even with
/// every character of every string written as a `\u` escape. 16 KiB leaves room for any spacing
/// and keeps a caller from making the server buffer more.
pub const MAX_ORDER_BODY_BYTES: usize = 16 * 1024;

/// The first bytes of every request hash, so the hash of a purchase can never equal the hash of
/// another kind of request built from the same fields.
const PURCHASE_HASH_DOMAIN: &[u8] = b"honist purchase request v1\0";

/// The app server's id for one order-creation request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestId(String);

impl RequestId {
    /// The one `Idempotency-Key` header. The draft writes the value as a structured-field string
    /// in double quotes, and many clients send it bare, so both forms give the same id.
    pub fn from_headers(headers: &HeaderMap) -> Result<Self, Refusal> {
        let mut values = headers.get_all(IDEMPOTENCY_KEY).iter();
        let value = match (values.next(), values.next()) {
            (None, _) => return Err(Refusal::MissingRequestId),
            (Some(value), None) => value,
            (Some(_), Some(_)) => return Err(Refusal::InvalidRequestId),
        };
        let text = value.to_str().map_err(|_| Refusal::InvalidRequestId)?;
        let id = if text.starts_with('"') {
            decode_sf_string(text).ok_or(Refusal::InvalidRequestId)?
        } else {
            text.to_owned()
        };
        if id.is_empty() {
            return Err(Refusal::MissingRequestId);
        }
        if !is_plain_id(&id) {
            return Err(Refusal::InvalidRequestId);
        }
        Ok(Self(id))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// An RFC 8941 string: printable ASCII in double quotes, with `\"` and `\\` as the only escapes.
fn decode_sf_string(text: &str) -> Option<String> {
    let inner = text.strip_prefix('"')?.strip_suffix('"')?;
    let mut decoded = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next()? {
                escaped @ ('"' | '\\') => decoded.push(escaped),
                _ => return None,
            },
            '"' => return None,
            ' '..='~' => decoded.push(c),
            _ => return None,
        }
    }
    Some(decoded)
}

fn is_plain_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_ID_LEN && !id.chars().any(char::is_control)
}

/// The app's own id for a user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UserId(String);

impl UserId {
    pub fn parse(id: String) -> Result<Self, Refusal> {
        if !is_plain_id(&id) {
            return Err(Refusal::InvalidUserId);
        }
        Ok(Self(id))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// An order request's values. `user_id` is the user who pays. The token is any address here:
/// whether the engine accepts it is a question for the `tokens` table.
#[derive(Debug)]
pub struct OrderRequest {
    pub user_id: UserId,
    pub chain_id: ChainId,
    pub token: Address,
    pub amount: Amount,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OrderBody {
    user_id: String,
    token: TokenBody,
    amount: serde_json::Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TokenBody {
    chain_id: u64,
    address: String,
}

impl OrderRequest {
    /// Reads at most `MAX_ORDER_BODY_BYTES` of `body` and parses them.
    pub async fn read(body: Body) -> Result<Self, Refusal> {
        let bytes = read_body(body, MAX_ORDER_BODY_BYTES).await?;
        Self::parse(&bytes)
    }

    /// Parses `{"user_id", "token": {"chain_id", "address"}, "amount"}`. A field the engine does
    /// not know is refused, so a field the app meant to set is never silently ignored.
    fn parse(body: &[u8]) -> Result<Self, Refusal> {
        let body: OrderBody =
            serde_json::from_slice(body).map_err(|e| Refusal::InvalidBody(e.to_string()))?;
        let token = parse_address(&body.token.address).ok_or_else(|| {
            Refusal::InvalidBody("token.address must be 0x followed by 40 hex digits".to_owned())
        })?;
        let serde_json::Value::String(amount) = body.amount else {
            return Err(Refusal::InvalidAmount);
        };
        Ok(Self {
            user_id: UserId::parse(body.user_id)?,
            chain_id: ChainId::new(body.token.chain_id),
            token,
            amount: parse_amount(&amount)?,
        })
    }

    /// SHA-256 over the parsed values, so two requests that differ only in JSON spacing, key
    /// order, or the case of the token address have one hash. The fixed-width fields come first
    /// and the user id runs to the end, so no two requests share an encoding.
    pub fn request_hash(&self) -> B256 {
        let mut hash = Sha256::new();
        hash.update(PURCHASE_HASH_DOMAIN);
        hash.update(self.chain_id.get().to_be_bytes());
        hash.update(self.token.as_slice());
        hash.update(self.amount.get().to_be_bytes::<{ U256::BYTES }>());
        hash.update(self.user_id.as_str().as_bytes());
        B256::from(<[u8; B256::len_bytes()]>::from(hash.finalize()))
    }
}

/// Reads `body` whole when it holds at most `limit` bytes. A body whose head announces more is
/// refused before any of it is read, and a body that announces no length is refused once more
/// than `limit` bytes of it have arrived, so the engine never holds more of a body it refuses.
async fn read_body(body: Body, limit: usize) -> Result<Bytes, Refusal> {
    if body.size_hint().lower() > limit as u64 {
        return Err(Refusal::BodyTooLarge(limit));
    }
    to_bytes(body, limit).await.map_err(|error| {
        if error.into_inner().is::<LengthLimitError>() {
            Refusal::BodyTooLarge(limit)
        } else {
            Refusal::InvalidBody("the body could not be read".to_owned())
        }
    })
}

/// `0x` and 40 hex digits in any case. The checksum is not required. An order's token address
/// only selects a row of the `tokens` table. A payout page's address names the wallet that will
/// receive an app's money, and it counts only when that wallet's signature over a message that
/// holds the address proves it, so a mistyped address proves nothing.
pub(crate) fn parse_address(text: &str) -> Option<Address> {
    let hex = text.strip_prefix("0x")?;
    if hex.len() != Address::len_bytes() * 2 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    hex.parse().ok()
}

/// A plain decimal integer from 1 to 2^256 - 1, written with no leading zero, so each amount has
/// one written form.
fn parse_amount(text: &str) -> Result<Amount, Refusal> {
    let digits_only = !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    if !digits_only || text.len() > MAX_AMOUNT_DIGITS || (text.len() > 1 && text.starts_with('0')) {
        return Err(Refusal::InvalidAmount);
    }
    let base_units = U256::from_str_radix(text, 10).map_err(|_| Refusal::InvalidAmount)?;
    Amount::new(base_units).map_err(|_| Refusal::InvalidAmount)
}
