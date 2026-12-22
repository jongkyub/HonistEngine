//! The engine's half of the checkout protocol in `contracts/src/ICheckout.sol`: the order id
//! encoding, the terms digest, the receiver check digest, and the retire digest, signing,
//! `OrderPaid` and `Retired` log decoding, the deadline rule, the receiver check's window, and the
//! code hash a deployment of `contracts/src/Checkout.sol` must have.
//! `docs/checkout-contract.md` is the spec.
//!
//! `sol!` reads `ICheckout.sol` itself into the private `abi` module, so field names, order, and
//! types come from the same file solc compiles, and no other crate can build ABI values by hand.
//! The hand-written domain name and version are pinned by `test-vectors/checkout.json`, which the
//! Foundry tests assert too.

use alloy_primitives::{Address, B256, FixedBytes, Log, U256};
use alloy_sol_types::abi::AbiDecoderConfig;
use alloy_sol_types::{Eip712Domain, EventTopic, SolEvent, SolStruct, eip712_domain, sol_data};
use uuid::Uuid;

mod code;
mod signer;

pub use code::RuntimeCodeError;
pub use signer::{
    OrderSigner, SIGNATURE_LEN, SignError, SignOrderError, SignedOrder, SignerMismatch,
};

mod abi {
    // The path is relative to this crate's manifest directory.
    alloy_sol_types::sol!("../../contracts/src/ICheckout.sol");
}

const DOMAIN_NAME: &str = "HonistCheckout";
const DOMAIN_VERSION: &str = "1";

/// topic0 of `OrderPaid`. The chain reader asks for logs with this topic from its checkout contracts.
pub const ORDER_PAID_TOPIC0: B256 = abi::ICheckout::OrderPaid::SIGNATURE_HASH;

/// topic0 of `Retired`, asked for in the same log request as `OrderPaid`.
pub const RETIRED_TOPIC0: B256 = abi::ICheckout::Retired::SIGNATURE_HASH;

/// An order's id: a UUID, version 7 when the engine creates it. On chain it is `bytes16`, the
/// UUID's 16 bytes unchanged (`docs/adr/0003-bytes16-onchain-order-id.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct OrderId(Uuid);

impl OrderId {
    /// A new time-ordered id for a new order.
    pub fn new_v7() -> Self {
        Self(Uuid::now_v7())
    }

    /// An id read back from storage. Any 16 bytes are a valid on-chain id, so the version is not checked.
    pub const fn from_uuid(id: Uuid) -> Self {
        Self(id)
    }

    pub const fn as_uuid(self) -> Uuid {
        self.0
    }

    /// The `bytes16` value the contract takes, the UUID's bytes in RFC 9562 order.
    pub const fn to_bytes16(self) -> FixedBytes<16> {
        FixedBytes(self.0.into_bytes())
    }

    /// The 32-byte word `OrderPaid` carries as topic 1: the 16 bytes followed by 16 zero bytes.
    pub fn to_topic(self) -> B256 {
        <sol_data::FixedBytes<16> as EventTopic>::encode_topic(&self.to_bytes16()).0
    }

    const fn from_bytes16(raw: FixedBytes<16>) -> Self {
        Self(Uuid::from_bytes(raw.0))
    }
}

/// An exact token amount in base units, above zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Amount(U256);

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("an order amount must be at least 1 base unit")]
pub struct ZeroAmount;

impl Amount {
    pub fn new(base_units: U256) -> Result<Self, ZeroAmount> {
        if base_units.is_zero() {
            return Err(ZeroAmount);
        }
        Ok(Self(base_units))
    }

    pub const fn get(self) -> U256 {
        self.0
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("the zero address is not allowed here")]
pub struct ZeroAddress;

/// A wallet that receives an order's money: a payout wallet or a receiving user's linked wallet.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WalletAddress(Address);

impl WalletAddress {
    pub fn new(address: Address) -> Result<Self, ZeroAddress> {
        if address.is_zero() {
            return Err(ZeroAddress);
        }
        Ok(Self(address))
    }

    pub const fn get(self) -> Address {
        self.0
    }
}

/// An ERC-20 contract an order is paid in. A separate type from `WalletAddress`, so the two
/// cannot be swapped when building `OrderTerms`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TokenAddress(Address);

impl TokenAddress {
    pub fn new(address: Address) -> Result<Self, ZeroAddress> {
        if address.is_zero() {
            return Err(ZeroAddress);
        }
        Ok(Self(address))
    }

    pub const fn get(self) -> Address {
        self.0
    }
}

/// EIP-155 chain id. Base Sepolia is 84532.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ChainId(u64);

impl ChainId {
    pub const fn new(id: u64) -> Self {
        Self(id)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

/// The last unix second at which the contract accepts a payment for an order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Deadline(u64);

impl Deadline {
    pub const fn from_unix_seconds(seconds: u64) -> Self {
        Self(seconds)
    }

    pub const fn unix_seconds(self) -> u64 {
        self.0
    }

    /// The contract's one deadline rule: a payment in a block with timestamp `block_time` goes
    /// through when `block_time <= deadline`. The engine marks an order expired for its deadline
    /// only when this is false for the newest safe block.
    pub const fn admits(self, block_time: u64) -> bool {
        block_time <= self.0
    }
}

/// How many seconds after its `CheckedAt` the contract still takes a receiver check: the contract's
/// `RECEIVER_CHECK_LIFETIME`.
pub const RECEIVER_CHECK_LIFETIME_SECONDS: u64 = 120;

/// The chain time at which the engine found an order's receiver still current, which a receiver
/// check signs as `uint64 checkedAt`. The engine takes it from the newest block it stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CheckedAt(u64);

impl CheckedAt {
    pub const fn from_unix_seconds(seconds: u64) -> Self {
        Self(seconds)
    }

    pub const fn unix_seconds(self) -> u64 {
        self.0
    }

    /// The contract's window rule: a payment in a block with timestamp `block_time` passes the
    /// receiver check when `checked_at <= block_time <= checked_at + RECEIVER_CHECK_LIFETIME_SECONDS`.
    /// The subtraction runs only once `block_time >= checked_at`, so no value overflows.
    pub const fn admits(self, block_time: u64) -> bool {
        block_time >= self.0 && block_time - self.0 <= RECEIVER_CHECK_LIFETIME_SECONDS
    }
}

/// The five fields the engine signs for one order and the contract checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OrderTerms {
    pub order_id: OrderId,
    pub token: TokenAddress,
    pub amount: Amount,
    pub receiver: WalletAddress,
    pub deadline: Deadline,
}

impl OrderTerms {
    fn to_abi(self) -> abi::ICheckout::OrderTerms {
        abi::ICheckout::OrderTerms {
            orderId: self.order_id.to_bytes16(),
            token: self.token.get(),
            amount: self.amount.get(),
            receiver: self.receiver.get(),
            deadline: self.deadline.unix_seconds(),
        }
    }
}

/// One deployed checkout contract: its chain, its address, and the signing address its
/// constructor fixed. Holds no key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CheckoutDeployment {
    pub chain_id: ChainId,
    pub contract: Address,
    pub signer: Address,
}

impl CheckoutDeployment {
    /// The EIP-712 digest the engine stores on the order and signs, and that the contract's
    /// `hashOrderTerms` returns for the same terms.
    pub fn terms_digest(&self, terms: &OrderTerms) -> B256 {
        terms.to_abi().eip712_signing_hash(&self.domain())
    }

    /// The EIP-712 digest of `ReceiverCheck{orderId, receiver, checkedAt}` for the order of `terms`,
    /// the value the contract's `hashReceiverCheck` returns for the same three values. The order id
    /// and the receiver come from `terms`, as the contract takes them from the terms it pays.
    pub fn receiver_check_digest(&self, terms: &OrderTerms, checked_at: CheckedAt) -> B256 {
        abi::ICheckout::ReceiverCheck {
            orderId: terms.order_id.to_bytes16(),
            receiver: terms.receiver.get(),
            checkedAt: checked_at.unix_seconds(),
        }
        .eip712_signing_hash(&self.domain())
    }

    /// The EIP-712 digest of `Retire{checkout: contract}` that flips this contract's retire switch.
    pub fn retire_digest(&self) -> B256 {
        abi::ICheckout::Retire {
            checkout: self.contract,
        }
        .eip712_signing_hash(&self.domain())
    }

    /// Decodes an `OrderPaid` log that this contract emitted. A log from any other address is
    /// refused, because any contract can emit a log with the same topic.
    pub fn decode_order_paid(&self, log: &Log) -> Result<PaymentRecord, DecodeError> {
        let event: abi::ICheckout::OrderPaid = self.decode(log)?;
        Ok(PaymentRecord {
            deployment: *self,
            order_id: OrderId::from_bytes16(event.orderId),
            payer: event.payer,
            receiver: event.receiver,
            token: event.token,
            amount: event.amount,
            deadline: Deadline::from_unix_seconds(event.deadline),
        })
    }

    /// Checks that `log` is the `Retired` log of this contract.
    pub fn decode_retired(&self, log: &Log) -> Result<(), DecodeError> {
        let _: abi::ICheckout::Retired = self.decode(log)?;
        Ok(())
    }

    /// Accepts only the topics and data solc writes for `E`. Strict decoding refuses dirty padding
    /// and any byte past the event's data, which is 96 bytes for `OrderPaid` and none for `Retired`.
    fn decode<E: SolEvent>(&self, log: &Log) -> Result<E, DecodeError> {
        if log.address != self.contract {
            return Err(DecodeError::WrongEmitter {
                expected: self.contract,
                actual: log.address,
            });
        }
        let topic0 = log.topics().first().copied();
        if topic0 != Some(E::SIGNATURE_HASH) {
            return Err(DecodeError::OtherEvent {
                expected: E::SIGNATURE_HASH,
                actual: topic0,
            });
        }
        let solc_only = AbiDecoderConfig::new().strict(true);
        Ok(E::decode_log_data_with_config(&log.data, solc_only)?)
    }

    fn domain(&self) -> Eip712Domain {
        eip712_domain! {
            name: DOMAIN_NAME,
            version: DOMAIN_VERSION,
            chain_id: self.chain_id.get(),
            verifying_contract: self.contract,
        }
    }
}

/// The fields of one `OrderPaid` log, kept as the chain gave them, and the deployment that
/// emitted it. A field is a domain type only where every on-chain value is a valid one, so a
/// zero amount or a zero address in a log is still kept as it was.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PaymentRecord {
    pub deployment: CheckoutDeployment,
    pub order_id: OrderId,
    pub payer: Address,
    pub receiver: Address,
    pub token: Address,
    pub amount: U256,
    pub deadline: Deadline,
}

impl PaymentRecord {
    /// The terms digest these fields give under the emitting contract's domain. A record matches
    /// an order only when this equals the order's stored terms digest.
    pub fn terms_digest(&self) -> B256 {
        let abi_terms = abi::ICheckout::OrderTerms {
            orderId: self.order_id.to_bytes16(),
            token: self.token,
            amount: self.amount,
            receiver: self.receiver,
            deadline: self.deadline.unix_seconds(),
        };
        abi_terms.eip712_signing_hash(&self.deployment.domain())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    #[error("log from {actual}, expected checkout contract {expected}")]
    WrongEmitter { expected: Address, actual: Address },
    /// topic0 is another event's, or the log has no topics.
    #[error("topic0 {actual:?} is not this event's {expected}")]
    OtherEvent {
        expected: B256,
        actual: Option<B256>,
    },
    /// The emitter and topic0 are this event's, but solc would not write these topics or this data.
    #[error("not encoded as solc encodes this event: {0}")]
    Malformed(#[from] alloy_sol_types::Error),
}

#[cfg(test)]
mod vector_tests;
