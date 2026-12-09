//! How the domain types are stored: amounts and deadlines as `numeric` (the `token_amount` and
//! `uint64` domains), ids as `uuid`, addresses as 20 bytes, hashes as 32 bytes, and chain ids as
//! `bigint`.

use alloy_primitives::{Address, B256, U256};
use honist_checkout::{Amount, ChainId, Deadline, OrderId, TokenAddress, WalletAddress};
use sqlx::encode::IsNull;
use sqlx::error::BoxDynError;
use sqlx::postgres::types::Oid;
use sqlx::postgres::{PgArgumentBuffer, PgTypeInfo, PgValueFormat, PgValueRef};
use sqlx::{Decode, Encode, Postgres, Type};
use uuid::Uuid;

use crate::AppId;
use sealed::{Numeric, Stored};

/// A domain value in the form the database stores it. sqlx's traits and the domain types both
/// live in other crates, so a query wraps the value: `.bind(Db(amount))` writes it, and
/// `row.try_get::<Db<Amount>, _>("amount")?.0` reads it. Reading refuses what the column type
/// alone allows but the domain type does not: a zero amount, a zero wallet address, a deadline
/// above 2^64 - 1, a chain id below zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Db<T>(pub T);

mod sealed {
    use alloy_primitives::U256;
    use sqlx::error::BoxDynError;

    /// A domain type and the type sqlx already stores, which it converts to and from.
    pub trait Stored: Sized {
        type Raw;
        fn to_raw(&self) -> Result<Self::Raw, BoxDynError>;
        fn from_raw(raw: Self::Raw) -> Result<Self, BoxDynError>;
    }

    /// A `uint256` in Postgres's `numeric` type.
    pub struct Numeric(pub U256);
}

impl<T: Stored> Type<Postgres> for Db<T>
where
    T::Raw: Type<Postgres>,
{
    fn type_info() -> PgTypeInfo {
        T::Raw::type_info()
    }

    fn compatible(ty: &PgTypeInfo) -> bool {
        T::Raw::compatible(ty)
    }
}

impl<'q, T: Stored> Encode<'q, Postgres> for Db<T>
where
    T::Raw: Encode<'q, Postgres>,
{
    fn encode_by_ref(&self, buf: &mut PgArgumentBuffer) -> Result<IsNull, BoxDynError> {
        self.0.to_raw()?.encode(buf)
    }
}

impl<'r, T: Stored> Decode<'r, Postgres> for Db<T>
where
    T::Raw: Decode<'r, Postgres>,
{
    fn decode(value: PgValueRef<'r>) -> Result<Self, BoxDynError> {
        T::from_raw(T::Raw::decode(value)?).map(Db)
    }
}

impl Stored for U256 {
    type Raw = Numeric;
    fn to_raw(&self) -> Result<Numeric, BoxDynError> {
        Ok(Numeric(*self))
    }
    fn from_raw(raw: Numeric) -> Result<Self, BoxDynError> {
        Ok(raw.0)
    }
}

impl Stored for Amount {
    type Raw = Numeric;
    fn to_raw(&self) -> Result<Numeric, BoxDynError> {
        Ok(Numeric(self.get()))
    }
    fn from_raw(raw: Numeric) -> Result<Self, BoxDynError> {
        Ok(Amount::new(raw.0)?)
    }
}

impl Stored for OrderId {
    type Raw = Uuid;
    fn to_raw(&self) -> Result<Uuid, BoxDynError> {
        Ok(self.as_uuid())
    }
    fn from_raw(raw: Uuid) -> Result<Self, BoxDynError> {
        Ok(OrderId::from_uuid(raw))
    }
}

impl Stored for AppId {
    type Raw = Uuid;
    fn to_raw(&self) -> Result<Uuid, BoxDynError> {
        Ok(self.as_uuid())
    }
    fn from_raw(raw: Uuid) -> Result<Self, BoxDynError> {
        Ok(AppId::from_uuid(raw))
    }
}

impl Stored for Address {
    type Raw = [u8; Address::len_bytes()];
    fn to_raw(&self) -> Result<Self::Raw, BoxDynError> {
        Ok(self.0.0)
    }
    fn from_raw(raw: Self::Raw) -> Result<Self, BoxDynError> {
        Ok(Address::from(raw))
    }
}

impl Stored for WalletAddress {
    type Raw = [u8; Address::len_bytes()];
    fn to_raw(&self) -> Result<Self::Raw, BoxDynError> {
        self.get().to_raw()
    }
    fn from_raw(raw: Self::Raw) -> Result<Self, BoxDynError> {
        Ok(WalletAddress::new(Address::from(raw))?)
    }
}

impl Stored for TokenAddress {
    type Raw = [u8; Address::len_bytes()];
    fn to_raw(&self) -> Result<Self::Raw, BoxDynError> {
        self.get().to_raw()
    }
    fn from_raw(raw: Self::Raw) -> Result<Self, BoxDynError> {
        Ok(TokenAddress::new(Address::from(raw))?)
    }
}

impl Stored for B256 {
    type Raw = [u8; B256::len_bytes()];
    fn to_raw(&self) -> Result<Self::Raw, BoxDynError> {
        Ok(self.0)
    }
    fn from_raw(raw: Self::Raw) -> Result<Self, BoxDynError> {
        Ok(B256::from(raw))
    }
}

/// A `numeric`, because `bigint` is signed and a checkout contract's log can carry any uint64.
impl Stored for Deadline {
    type Raw = Numeric;
    fn to_raw(&self) -> Result<Numeric, BoxDynError> {
        Ok(Numeric(U256::from(self.unix_seconds())))
    }
    fn from_raw(raw: Numeric) -> Result<Self, BoxDynError> {
        Ok(Deadline::from_unix_seconds(u64::try_from(raw.0)?))
    }
}

/// `bigint` is signed, so a chain id above `i64::MAX` is refused on write and one below zero on
/// read.
impl Stored for ChainId {
    type Raw = i64;
    fn to_raw(&self) -> Result<i64, BoxDynError> {
        Ok(i64::try_from(self.get())?)
    }
    fn from_raw(raw: i64) -> Result<Self, BoxDynError> {
        Ok(ChainId::new(u64::try_from(raw)?))
    }
}

// Postgres's binary `numeric` format, as `numeric_send` in src/backend/utils/adt/numeric.c
// writes it: digit count, weight, sign, display scale, each a 16-bit big-endian word, then the
// digits in base 10000, most significant first. The value is the sum of digit[i] * 10000^(weight - i).
// Postgres leaves out trailing zero digits, so weight can be above the digit count minus one.

const NUMERIC_OID: Oid = Oid(1700);
const NUMERIC_BASE: u64 = 10_000;
const NUMERIC_POSITIVE: u16 = 0x0000;
const NUMERIC_HEADER_LEN: usize = 8;
const NUMERIC_DIGIT_LEN: usize = 2;

impl Type<Postgres> for Numeric {
    fn type_info() -> PgTypeInfo {
        PgTypeInfo::with_oid(NUMERIC_OID)
    }
}

impl Encode<'_, Postgres> for Numeric {
    fn encode_by_ref(&self, buf: &mut PgArgumentBuffer) -> Result<IsNull, BoxDynError> {
        let digits: Vec<u64> = self.0.to_base_be(NUMERIC_BASE).collect();
        let count = i16::try_from(digits.len())?;
        // Zero has no digits and weight 0.
        let weight = count.saturating_sub(1).max(0);
        let display_scale: u16 = 0;
        buf.extend_from_slice(&count.to_be_bytes());
        buf.extend_from_slice(&weight.to_be_bytes());
        buf.extend_from_slice(&NUMERIC_POSITIVE.to_be_bytes());
        buf.extend_from_slice(&display_scale.to_be_bytes());
        for digit in digits {
            buf.extend_from_slice(&u16::try_from(digit)?.to_be_bytes());
        }
        Ok(IsNull::No)
    }
}

impl Decode<'_, Postgres> for Numeric {
    fn decode(value: PgValueRef<'_>) -> Result<Self, BoxDynError> {
        match value.format() {
            PgValueFormat::Text => decode_text(value.as_str()?).map(Numeric),
            PgValueFormat::Binary => decode_binary(value.as_bytes()?).map(Numeric),
        }
    }
}

/// Postgres's text form, as `numeric_out` writes it: an optional minus sign, decimal digits, and
/// digits after a point when the display scale is above zero ("-1", "1.50", "20000.000"), or
/// "NaN", "Infinity", "-Infinity". Digits after the point are allowed only when all are zero,
/// as the binary decoder below allows them.
fn decode_text(text: &str) -> Result<U256, BoxDynError> {
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    if whole.is_empty() || !whole.bytes().all(|b| b.is_ascii_digit()) {
        return Err(
            format!("numeric value {text} is negative, NaN, or infinite, not a uint256").into(),
        );
    }
    if !fraction.bytes().all(|b| b == b'0') {
        return Err(format!("numeric value {text} is not a whole number").into());
    }
    Ok(U256::from_str_radix(whole, 10)?)
}

fn decode_binary(bytes: &[u8]) -> Result<U256, BoxDynError> {
    let (header, body) = bytes
        .split_at_checked(NUMERIC_HEADER_LEN)
        .ok_or("numeric value shorter than its header")?;
    let word = |at: usize| [header[at], header[at + 1]];
    let count = i16::from_be_bytes(word(0));
    let weight = i16::from_be_bytes(word(2));
    let sign = u16::from_be_bytes(word(4));
    // The display scale is not read: the digits alone say whether the value is whole.
    if sign != NUMERIC_POSITIVE {
        return Err("numeric value is negative, NaN, or infinite, not a uint256".into());
    }
    if body.len() != usize::try_from(count)? * NUMERIC_DIGIT_LEN {
        return Err("numeric digit count does not match its length".into());
    }
    let digits = body
        .chunks_exact(NUMERIC_DIGIT_LEN)
        .map(|digit| u64::from(u16::from_be_bytes([digit[0], digit[1]])));
    // Below zero when the value has digits after the decimal point.
    let trailing_zero_digits = i32::from(weight) + 1 - i32::from(count);
    let trailing_zero_digits =
        usize::try_from(trailing_zero_digits).map_err(|_| "numeric value is not a whole number")?;
    let all_digits = digits.chain(std::iter::repeat_n(0, trailing_zero_digits));
    Ok(U256::from_base_be(NUMERIC_BASE, all_digits)?)
}
