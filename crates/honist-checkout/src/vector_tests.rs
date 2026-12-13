//! Checks this crate against `test-vectors/checkout.json`, which `test-vectors/generate.sh` builds
//! with `cast` alone. `contracts/test/Vectors.t.sol` checks the contract against the same file.
//!
//! Every struct below denies unknown fields, and the workspace denies warnings, so a field added to
//! the file fails these tests until a test reads it. The tests name every entry they expect, so an
//! entry deleted from the file fails them too.

use std::collections::BTreeSet;
use std::future::Future;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use alloy_primitives::{
    Address, B256, Bytes, FixedBytes, Log, LogData, Signature, U256, keccak256, uint,
};
use alloy_signer::{Signer, SignerSync};
use alloy_signer_local::PrivateKeySigner;
use alloy_sol_types::{SolStruct, SolType, sol_data};
use serde::Deserialize;
use uuid::Uuid;

use super::*;

const VECTORS_PATH: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../test-vectors/checkout.json"
);

/// The orders the vectors sign: the smallest amount, and the largest amount with the largest
/// deadline, so every bit of `uint256 amount` and `uint64 deadline` reaches the digest.
const ORDER_NAMES: [&str; 2] = ["amount_one", "amount_max"];

/// The receiver checks the vectors sign: the smallest order at its deadline, and the largest order
/// at the window cases' check time and at the largest `uint64` time, so every bit of `uint64
/// checkedAt` reaches the digest.
const RECEIVER_CHECK_NAMES: [&str; 3] = [
    "amount_one_at_deadline",
    "amount_max_at_1700000000",
    "amount_max_at_max",
];

/// What a test that signs every vector order, a receiver check of each, and then the retire data
/// asks of the key backend.
const SIGNING_CALLS: usize = 2 * ORDER_NAMES.len() + 1;

/// Each negative case changes one input of a signed order's digest, the one its name says.
const NEGATIVE_CASE_NAMES: [&str; 3] = ["other_chain", "other_contract", "other_amount"];

/// Base mainnet. The vectors sign for Base Sepolia, and a signature for one must be dead on the other.
const BASE_MAINNET_CHAIN_ID: u64 = 8453;

const TWO_POW_32: u64 = 1 << 32;

/// The timestamp of `uint64` that a signed 64-bit read turns negative.
const TWO_POW_63: u64 = 1 << 63;

/// The secp256k1 group order, from the comment in OpenZeppelin 5.7.0 `ECDSA.tryRecover`.
const SECP256K1_N: U256 =
    uint!(0xFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFEBAAEDCE6AF48A03BBFD25E8CD0364141_U256);

/// The largest s OpenZeppelin 5.7.0 `ECDSA.tryRecover` accepts, half the group order.
const TRY_RECOVER_MAX_S: U256 =
    uint!(0x7FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF5D576E7357A4501DDFE92F46681B20A0_U256);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Vectors {
    signer: SignerVector,
    domain: DomainVector,
    order_terms: TypeVector,
    order_ids: Vec<OrderIdVector>,
    orders: Vec<OrderVector>,
    order_paid_log: OrderPaidLogVector,
    deadline_cases: Vec<DeadlineCase>,
    retire: RetireVector,
    receiver_check: ReceiverCheckTypeVector,
    receiver_checks: Vec<ReceiverCheckVector>,
    receiver_check_window_cases: Vec<WindowCase>,
    negative_cases: Vec<NegativeCase>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SignerVector {
    private_key: String,
    address: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DomainVector {
    name: String,
    version: String,
    chain_id: String,
    verifying_contract: String,
    #[serde(rename = "type")]
    type_string: String,
    type_hash: String,
    separator: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TypeVector {
    #[serde(rename = "type")]
    type_string: String,
    type_hash: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OrderIdVector {
    uuid: String,
    bytes16: String,
    word: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OrderVector {
    name: String,
    uuid: String,
    order_id: String,
    token: String,
    amount: String,
    receiver: String,
    deadline: String,
    struct_hash: String,
    digest: String,
    signature: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OrderPaidLogVector {
    order: String,
    emitter: String,
    payer: String,
    topics: Vec<String>,
    data: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeadlineCase {
    order: String,
    deadline: String,
    block_time: String,
    pays: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RetireVector {
    #[serde(rename = "type")]
    type_string: String,
    type_hash: String,
    checkout: String,
    struct_hash: String,
    digest: String,
    signature: String,
    retired_topic0: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReceiverCheckTypeVector {
    #[serde(rename = "type")]
    type_string: String,
    type_hash: String,
    lifetime: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReceiverCheckVector {
    name: String,
    order: String,
    order_id: String,
    receiver: String,
    checked_at: String,
    struct_hash: String,
    digest: String,
    signature: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WindowCase {
    check: String,
    checked_at: String,
    block_time: String,
    pays: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NegativeCase {
    name: String,
    signed_order: String,
    chain_id: String,
    verifying_contract: String,
    order_id: String,
    token: String,
    amount: String,
    receiver: String,
    deadline: String,
    digest: String,
    signature: String,
}

impl Vectors {
    fn load() -> Self {
        let text = std::fs::read_to_string(VECTORS_PATH)
            .unwrap_or_else(|e| panic!("read {VECTORS_PATH}: {e}"));
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("parse {VECTORS_PATH}: {e}"))
    }

    fn deployment(&self) -> CheckoutDeployment {
        CheckoutDeployment {
            chain_id: ChainId::new(parse(&self.domain.chain_id)),
            contract: parse(&self.domain.verifying_contract),
            signer: parse(&self.signer.address),
        }
    }

    fn key(&self) -> PrivateKeySigner {
        parse(&self.signer.private_key)
    }

    fn order_signer(&self) -> OrderSigner {
        OrderSigner::new(self.deployment(), Arc::new(self.key()))
            .expect("the vector key is the vector signer")
    }

    fn order(&self, name: &str) -> &OrderVector {
        let mut found = self.orders.iter().filter(|order| order.name == name);
        let order = found
            .next()
            .unwrap_or_else(|| panic!("no order named {name}"));
        assert!(found.next().is_none(), "two orders named {name}");
        order
    }

    fn receiver_check(&self, name: &str) -> &ReceiverCheckVector {
        let mut found = self
            .receiver_checks
            .iter()
            .filter(|check| check.name == name);
        let check = found
            .next()
            .unwrap_or_else(|| panic!("no receiver check named {name}"));
        assert!(found.next().is_none(), "two receiver checks named {name}");
        check
    }
}

impl ReceiverCheckVector {
    fn checked_at(&self) -> CheckedAt {
        CheckedAt::from_unix_seconds(parse(&self.checked_at))
    }
}

impl OrderVector {
    fn terms(&self) -> OrderTerms {
        terms(
            &self.order_id,
            &self.token,
            &self.amount,
            &self.receiver,
            &self.deadline,
        )
    }

    /// The `OrderPaid` log the contract emits when `payer` pays this order, written word by word
    /// as solc writes it: topics topic0, orderId right-padded, payer and receiver left-padded; data
    /// token left-padded, amount, deadline left-padded.
    fn order_paid_log(&self, emitter: Address, payer: Address) -> Log {
        let order_id: FixedBytes<16> = parse(&self.order_id);
        let topics = vec![
            ORDER_PAID_TOPIC0,
            B256::right_padding_from(order_id.as_slice()),
            payer.into_word(),
            parse::<Address>(&self.receiver).into_word(),
        ];
        let data = [
            parse::<Address>(&self.token).into_word(),
            B256::from(parse::<U256>(&self.amount)),
            B256::from(U256::from(parse::<u64>(&self.deadline))),
        ]
        .concat();
        Log::new(emitter, topics, data.into()).expect("four topics")
    }
}

impl NegativeCase {
    fn terms(&self) -> OrderTerms {
        terms(
            &self.order_id,
            &self.token,
            &self.amount,
            &self.receiver,
            &self.deadline,
        )
    }
}

fn terms(order_id: &str, token: &str, amount: &str, receiver: &str, deadline: &str) -> OrderTerms {
    OrderTerms {
        order_id: order_id_from_bytes16_hex(order_id),
        token: TokenAddress::new(parse(token)).expect("vector token is not zero"),
        amount: Amount::new(parse(amount)).expect("vector amount is not zero"),
        receiver: WalletAddress::new(parse(receiver)).expect("vector receiver is not zero"),
        deadline: Deadline::from_unix_seconds(parse(deadline)),
    }
}

/// Reads a `bytes16` hex value back into an order id. The vectors write it as exactly 16 bytes.
fn order_id_from_bytes16_hex(hex: &str) -> OrderId {
    OrderId::from_uuid(Uuid::from_bytes(parse::<FixedBytes<16>>(hex).0))
}

fn parse<T>(text: &str) -> T
where
    T: FromStr,
    T::Err: std::fmt::Debug,
{
    text.parse()
        .unwrap_or_else(|e| panic!("cannot parse {text:?}: {e:?}"))
}

fn signature_bytes(hex: &str) -> [u8; SIGNATURE_LEN] {
    let raw: Bytes = parse(hex);
    raw.as_ref()
        .try_into()
        .unwrap_or_else(|_| panic!("{hex} is not {SIGNATURE_LEN} bytes"))
}

/// Chain ids, all different from the vector's, that a chain id cut to its low 32 bits changes
/// (2^32, the vector's id plus 2^32, 2^63, 2^64 - 1) or leaves alone (2^32 - 1, the largest id of
/// 32 bits, which is where the cut would send 2^64 - 1).
fn wide_chain_ids(vector_chain_id: u64) -> [u64; 5] {
    let ids = [
        u64::from(u32::MAX),
        TWO_POW_32,
        vector_chain_id + TWO_POW_32,
        TWO_POW_63,
        u64::MAX,
    ];
    assert!(!ids.contains(&vector_chain_id));
    ids
}

/// A log with any number of topics, which `Log::new` refuses above four.
fn log_with_topics(emitter: Address, topics: Vec<B256>, data: Bytes) -> Log {
    Log {
        address: emitter,
        data: LogData::new_unchecked(topics, data),
    }
}

/// The address OpenZeppelin 5.7.0 `ECDSA.tryRecover` returns with `NoError` for a 65-byte
/// signature, the contract's only signature rule. `None` where it returns an error: s above
/// `TRY_RECOVER_MAX_S`, v other than 27 or 28, or `ecrecover` finding no key.
fn contract_recovers(signature: &[u8; SIGNATURE_LEN], digest: B256) -> Option<Address> {
    const ACCEPTED_V: [u8; 2] = [27, 28];
    let word = B256::len_bytes();
    let s = U256::from_be_slice(&signature[word..2 * word]);
    let v = signature[SIGNATURE_LEN - 1];
    if s > TRY_RECOVER_MAX_S || !ACCEPTED_V.contains(&v) {
        return None;
    }
    Signature::from_raw_array(signature)
        .ok()?
        .recover_address_from_prehash(&digest)
        .ok()
}

/// The text of the error `Fault::Fails` returns, so a test can tell the backend's own error from
/// one `OrderSigner` made up.
const BACKEND_DOWN: &str = "the key service is down";

/// What a key backend can get wrong while it still reports the right address.
enum Fault {
    SignsWithOtherKey(PrivateKeySigner),
    FlipsParity,
    SignsHashOfDigest,
    ReturnsHighS,
    /// A signature with r equal to zero, from which no address can be recovered.
    ReturnsUnrecoverable,
    /// No signature at all: the call returns `BACKEND_DOWN` as an error.
    Fails,
}

/// A key backend around the vector key, as a cloud key service would sit behind `Signer`. It
/// reports the vector key's address, applies `fault` to every signature, and counts its calls.
struct TestKey {
    key: PrivateKeySigner,
    fault: Option<Fault>,
    calls: AtomicUsize,
}

impl TestKey {
    fn new(vectors: &Vectors, fault: Option<Fault>) -> Arc<Self> {
        Arc::new(Self {
            key: vectors.key(),
            fault,
            calls: AtomicUsize::new(0),
        })
    }

    fn sign_now(&self, hash: &B256) -> alloy_signer::Result<Signature> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(match &self.fault {
            None => self.key.sign_hash_sync(hash)?,
            Some(Fault::SignsWithOtherKey(other)) => other.sign_hash_sync(hash)?,
            Some(Fault::FlipsParity) => {
                let signature = self.key.sign_hash_sync(hash)?;
                signature.with_parity(!signature.v())
            }
            Some(Fault::SignsHashOfDigest) => self.key.sign_hash_sync(&keccak256(hash))?,
            Some(Fault::ReturnsHighS) => high_s(self.key.sign_hash_sync(hash)?),
            Some(Fault::ReturnsUnrecoverable) => {
                let signature = self.key.sign_hash_sync(hash)?;
                Signature::new(U256::ZERO, signature.s(), signature.v())
            }
            Some(Fault::Fails) => return Err(alloy_signer::Error::other(BACKEND_DOWN)),
        })
    }
}

/// The other valid signature over the same digest: s replaced by n - s, parity flipped.
fn high_s(low: Signature) -> Signature {
    Signature::new(low.r(), SECP256K1_N - low.s(), !low.v())
}

type SignFuture<'a> = Pin<Box<dyn Future<Output = alloy_signer::Result<Signature>> + Send + 'a>>;

/// `Signer` is an `async_trait`, written out here so the tests need no `async-trait` dependency.
impl Signer for TestKey {
    fn sign_hash<'s, 'h, 'f>(&'s self, hash: &'h B256) -> SignFuture<'f>
    where
        's: 'f,
        'h: 'f,
        Self: 'f,
    {
        Box::pin(async move { self.sign_now(hash) })
    }

    fn address(&self) -> Address {
        self.key.address()
    }

    fn chain_id(&self) -> Option<u64> {
        None
    }

    fn set_chain_id(&mut self, _chain_id: Option<u64>) {}
}

#[test]
fn signer_and_domain_strings_match_vectors() {
    let vectors = Vectors::load();
    assert_eq!(
        vectors.key().address(),
        parse::<Address>(&vectors.signer.address)
    );
    assert_eq!(DOMAIN_NAME, vectors.domain.name);
    assert_eq!(DOMAIN_VERSION, vectors.domain.version);
}

#[test]
fn domain_type_and_separator_match_vectors() {
    let vectors = Vectors::load();
    let domain = vectors.deployment().domain();
    let type_hash: B256 = parse(&vectors.domain.type_hash);
    assert_eq!(domain.encode_type(), vectors.domain.type_string);
    assert_eq!(keccak256(&vectors.domain.type_string), type_hash);
    assert_eq!(domain.type_hash(), type_hash);
    assert_eq!(domain.separator(), parse::<B256>(&vectors.domain.separator));
}

#[test]
fn order_terms_type_from_sol_file_matches_vectors() {
    let vectors = Vectors::load();
    let type_hash: B256 = parse(&vectors.order_terms.type_hash);
    assert_eq!(
        abi::ICheckout::OrderTerms::eip712_encode_type(),
        vectors.order_terms.type_string
    );
    assert_eq!(keccak256(&vectors.order_terms.type_string), type_hash);
    assert_eq!(
        vectors
            .order(ORDER_NAMES[0])
            .terms()
            .to_abi()
            .eip712_type_hash(),
        type_hash
    );
}

/// uuid -> bytes16 -> 32-byte word -> bytes16 -> uuid, for the id of every vector order.
#[test]
fn order_ids_round_trip_through_bytes16_and_word() {
    let vectors = Vectors::load();
    let order_uuids: BTreeSet<&str> = ORDER_NAMES
        .iter()
        .map(|name| vectors.order(name).uuid.as_str())
        .collect();
    let case_uuids: BTreeSet<&str> = vectors
        .order_ids
        .iter()
        .map(|case| case.uuid.as_str())
        .collect();
    assert_eq!(case_uuids, order_uuids);
    for case in &vectors.order_ids {
        let uuid: Uuid = parse(&case.uuid);
        let id = OrderId::from_uuid(uuid);
        let bytes16: FixedBytes<16> = parse(&case.bytes16);
        let word: B256 = parse(&case.word);

        assert_eq!(id.to_bytes16(), bytes16, "{}", case.uuid);
        assert_eq!(id.to_topic(), word, "{}", case.uuid);
        let back = <sol_data::FixedBytes<16> as SolType>::abi_decode_validate(word.as_slice())
            .unwrap_or_else(|e| panic!("{}: word is not a canonical bytes16: {e}", case.uuid));
        assert_eq!(back, bytes16, "{}", case.uuid);
        assert_eq!(
            OrderId::from_bytes16(back)
                .as_uuid()
                .hyphenated()
                .to_string(),
            case.uuid
        );
    }
}

/// Each order's struct hash and digest, and the signature `OrderSigner` makes with the vector key,
/// are the vector's bytes.
#[tokio::test]
async fn orders_digest_and_signature_match_vectors() {
    let vectors = Vectors::load();
    let deployment = vectors.deployment();
    let signer = vectors.order_signer();
    let names: BTreeSet<&str> = vectors.orders.iter().map(|o| o.name.as_str()).collect();
    assert_eq!(names, BTreeSet::from(ORDER_NAMES));
    for name in ORDER_NAMES {
        let order = vectors.order(name);
        let terms = order.terms();
        let digest: B256 = parse(&order.digest);
        assert_eq!(
            terms.order_id.as_uuid(),
            parse::<Uuid>(&order.uuid),
            "{name}"
        );

        assert_eq!(
            terms.to_abi().eip712_hash_struct(),
            parse::<B256>(&order.struct_hash),
            "{name}"
        );
        assert_eq!(deployment.terms_digest(&terms), digest, "{name}");

        let signed = signer.sign_order(terms).await.expect("local key signs");
        assert_eq!(signed.terms(), &terms, "{name}");
        assert_eq!(signed.deployment(), &deployment, "{name}");
        assert_eq!(signed.terms_digest(), digest, "{name}");
        assert_eq!(
            signed.signature(),
            &signature_bytes(&order.signature),
            "{name}"
        );
        assert_eq!(
            contract_recovers(signed.signature(), digest),
            Some(deployment.signer),
            "{name}"
        );
    }
}

/// The log built for the vector log's order is the vector log byte for byte, so the builder writes
/// what solc writes. Then the log built for every vector order decodes to that order's fields, and
/// the record's digest is the order's `cast` digest.
#[test]
fn order_paid_log_of_each_vector_order_decodes_to_its_fields_and_digest() {
    let vectors = Vectors::load();
    let deployment = vectors.deployment();
    let case = &vectors.order_paid_log;
    let payer: Address = parse(&case.payer);

    let built = vectors
        .order(&case.order)
        .order_paid_log(parse(&case.emitter), payer);
    let topics: Vec<B256> = case.topics.iter().map(|topic| parse(topic)).collect();
    assert_eq!(built.address, deployment.contract);
    assert_eq!(built.topics(), topics.as_slice());
    assert_eq!(built.data.data, parse::<Bytes>(&case.data));

    for name in ORDER_NAMES {
        let order = vectors.order(name);
        let record = deployment
            .decode_order_paid(&order.order_paid_log(deployment.contract, payer))
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        let expected = PaymentRecord {
            deployment,
            order_id: OrderId::from_uuid(parse(&order.uuid)),
            payer,
            receiver: parse(&order.receiver),
            token: parse(&order.token),
            amount: parse(&order.amount),
            deadline: Deadline::from_unix_seconds(parse(&order.deadline)),
        };
        assert_eq!(record, expected, "{name}");
        assert_eq!(
            record.terms_digest(),
            parse::<B256>(&order.digest),
            "{name}"
        );
    }
}

/// Decodes the `OrderPaid` log of each vector order under `other`, a deployment that differs from
/// the vector's, and requires the record's digest to be the digest `other` gives the same terms,
/// which is not the digest the vector's deployment gives them.
fn assert_record_digest_is_the_emitting_deployments(vectors: &Vectors, other: CheckoutDeployment) {
    let vector_deployment = vectors.deployment();
    assert_ne!(other, vector_deployment);
    let payer: Address = parse(&vectors.order_paid_log.payer);
    for name in ORDER_NAMES {
        let order = vectors.order(name);
        let terms = order.terms();
        let record = other
            .decode_order_paid(&order.order_paid_log(other.contract, payer))
            .unwrap_or_else(|e| panic!("{name} under {other:?}: {e}"));
        assert_eq!(record.deployment, other, "{name}");
        assert_eq!(
            record.terms_digest(),
            other.terms_digest(&terms),
            "{name} under {other:?}"
        );
        assert_ne!(
            record.terms_digest(),
            vector_deployment.terms_digest(&terms),
            "{name} under {other:?}"
        );
    }
}

/// A record's digest is the one of the chain its log came from: the chain of the deployment that
/// decoded it, not the vectors' Base Sepolia.
#[test]
fn payment_record_digest_uses_the_chain_id_of_its_deployment() {
    let vectors = Vectors::load();
    let deployment = vectors.deployment();
    let chain_ids = [BASE_MAINNET_CHAIN_ID]
        .into_iter()
        .chain(wide_chain_ids(deployment.chain_id.get()));
    for chain_id in chain_ids {
        assert_record_digest_is_the_emitting_deployments(
            &vectors,
            CheckoutDeployment {
                chain_id: ChainId::new(chain_id),
                ..deployment
            },
        );
    }
}

/// A record's digest is the one of the contract that emitted its log, not the vectors' contract.
#[test]
fn payment_record_digest_uses_the_contract_address_of_its_deployment() {
    let vectors = Vectors::load();
    let deployment = vectors.deployment();
    for contract in [Address::repeat_byte(0x11), Address::repeat_byte(0xEE)] {
        assert_record_digest_is_the_emitting_deployments(
            &vectors,
            CheckoutDeployment {
                contract,
                ..deployment
            },
        );
    }
}

/// The cases sit one second before the deadline, on it, and one second after it, so they pin the
/// inclusive boundary.
#[test]
fn deadline_cases_match_vectors() {
    const ONE_SECOND: i128 = 1;
    let vectors = Vectors::load();
    let mut offsets = BTreeSet::new();
    for case in &vectors.deadline_cases {
        let deadline = vectors.order(&case.order).terms().deadline;
        let block_time: u64 = parse(&case.block_time);
        assert_eq!(deadline.unix_seconds(), parse::<u64>(&case.deadline));
        assert_eq!(
            deadline.admits(block_time),
            case.pays,
            "block time {block_time}"
        );
        offsets.insert(i128::from(block_time) - i128::from(deadline.unix_seconds()));
    }
    assert_eq!(offsets, BTreeSet::from([-ONE_SECOND, 0, ONE_SECOND]));
}

/// The contract compares `uint64` values, so a deadline or a block time at or above 2^63 is a large
/// number and never a negative one. Each deadline here has block times on both sides of it, and
/// of 2^63.
#[test]
fn deadline_admits_compares_as_unsigned_64_bit_numbers() {
    // (deadline, block_time, the contract takes the payment)
    let cases = [
        (0, 0, true),
        (0, 1, false),
        (TWO_POW_63 - 1, 0, true),
        (TWO_POW_63 - 1, TWO_POW_63 - 2, true),
        (TWO_POW_63 - 1, TWO_POW_63 - 1, true),
        (TWO_POW_63 - 1, TWO_POW_63, false),
        (TWO_POW_63 - 1, TWO_POW_63 + 1, false),
        (TWO_POW_63 - 1, u64::MAX, false),
        (TWO_POW_63, 0, true),
        (TWO_POW_63, TWO_POW_63 - 1, true),
        (TWO_POW_63, TWO_POW_63, true),
        (TWO_POW_63, TWO_POW_63 + 1, false),
        (TWO_POW_63, u64::MAX, false),
        (u64::MAX, 0, true),
        (u64::MAX, TWO_POW_63 - 1, true),
        (u64::MAX, TWO_POW_63, true),
        (u64::MAX, u64::MAX - 1, true),
        (u64::MAX, u64::MAX, true),
    ];
    for (deadline, block_time, pays) in cases {
        assert_eq!(
            Deadline::from_unix_seconds(deadline).admits(block_time),
            pays,
            "deadline {deadline}, block time {block_time}"
        );
    }
}

#[tokio::test]
async fn retire_matches_vectors() {
    let vectors = Vectors::load();
    let deployment = vectors.deployment();
    let retire = &vectors.retire;
    let type_hash: B256 = parse(&retire.type_hash);
    let digest: B256 = parse(&retire.digest);
    let abi_retire = abi::ICheckout::Retire {
        checkout: parse(&retire.checkout),
    };

    assert_eq!(
        abi::ICheckout::Retire::eip712_encode_type(),
        retire.type_string
    );
    assert_eq!(keccak256(&retire.type_string), type_hash);
    assert_eq!(abi_retire.eip712_type_hash(), type_hash);
    assert_eq!(abi_retire.checkout, deployment.contract);
    assert_eq!(
        abi_retire.eip712_hash_struct(),
        parse::<B256>(&retire.struct_hash)
    );
    assert_eq!(deployment.retire_digest(), digest);

    let signature = vectors
        .order_signer()
        .sign_retire()
        .await
        .expect("local key signs");
    assert_eq!(signature, signature_bytes(&retire.signature));
    assert_eq!(
        contract_recovers(&signature, digest),
        Some(deployment.signer)
    );

    let retired_topic0: B256 = parse(&retire.retired_topic0);
    assert_eq!(RETIRED_TOPIC0, retired_topic0);
    let log = Log::new(deployment.contract, vec![retired_topic0], Bytes::new()).expect("one topic");
    deployment
        .decode_retired(&log)
        .expect("the contract's Retired log decodes");
}

/// The type string `sol!` reads from `ICheckout.sol` is the vector's, and so is the lifetime.
#[test]
fn receiver_check_type_from_sol_file_and_lifetime_match_vectors() {
    let vectors = Vectors::load();
    let check = &vectors.receiver_check;
    let type_hash: B256 = parse(&check.type_hash);
    assert_eq!(
        abi::ICheckout::ReceiverCheck::eip712_encode_type(),
        check.type_string
    );
    assert_eq!(keccak256(&check.type_string), type_hash);
    let first = vectors.receiver_check(RECEIVER_CHECK_NAMES[0]);
    let abi_check = abi::ICheckout::ReceiverCheck {
        orderId: parse(&first.order_id),
        receiver: parse(&first.receiver),
        checkedAt: parse(&first.checked_at),
    };
    assert_eq!(abi_check.eip712_type_hash(), type_hash);
    assert_eq!(
        RECEIVER_CHECK_LIFETIME_SECONDS,
        parse::<u64>(&check.lifetime)
    );
}

/// Each receiver check names its order's id and receiver. Its struct hash and digest, and the
/// signature `OrderSigner` makes with the vector key, are the vector's bytes, and the contract's
/// signature rule recovers the signer from that signature.
#[tokio::test]
async fn receiver_checks_digest_and_signature_match_vectors() {
    let vectors = Vectors::load();
    let deployment = vectors.deployment();
    let signer = vectors.order_signer();
    let names: BTreeSet<&str> = vectors
        .receiver_checks
        .iter()
        .map(|check| check.name.as_str())
        .collect();
    assert_eq!(names, BTreeSet::from(RECEIVER_CHECK_NAMES));
    for name in RECEIVER_CHECK_NAMES {
        let check = vectors.receiver_check(name);
        let terms = vectors.order(&check.order).terms();
        let checked_at = check.checked_at();
        let digest: B256 = parse(&check.digest);
        assert_eq!(
            terms.order_id.to_bytes16(),
            parse::<FixedBytes<16>>(&check.order_id),
            "{name}"
        );
        assert_eq!(
            terms.receiver.get(),
            parse::<Address>(&check.receiver),
            "{name}"
        );

        let abi_check = abi::ICheckout::ReceiverCheck {
            orderId: terms.order_id.to_bytes16(),
            receiver: terms.receiver.get(),
            checkedAt: checked_at.unix_seconds(),
        };
        assert_eq!(
            abi_check.eip712_hash_struct(),
            parse::<B256>(&check.struct_hash),
            "{name}"
        );
        assert_eq!(
            deployment.receiver_check_digest(&terms, checked_at),
            digest,
            "{name}"
        );

        let signature = signer
            .sign_receiver_check(&terms, checked_at)
            .await
            .expect("local key signs");
        assert_eq!(signature, signature_bytes(&check.signature), "{name}");
        assert_eq!(
            contract_recovers(&signature, digest),
            Some(deployment.signer),
            "{name}"
        );
    }
}

/// The cases sit one second before the check time, on it, on the last second of the window, and
/// one second after it, so they pin both inclusive ends.
#[test]
fn receiver_check_window_cases_match_vectors() {
    const ONE_SECOND: i128 = 1;
    let vectors = Vectors::load();
    let lifetime = i128::from(RECEIVER_CHECK_LIFETIME_SECONDS);
    let mut offsets = BTreeSet::new();
    for case in &vectors.receiver_check_window_cases {
        let checked_at = vectors.receiver_check(&case.check).checked_at();
        let block_time: u64 = parse(&case.block_time);
        assert_eq!(checked_at.unix_seconds(), parse::<u64>(&case.checked_at));
        assert_eq!(
            checked_at.admits(block_time),
            case.pays,
            "block time {block_time}"
        );
        offsets.insert(i128::from(block_time) - i128::from(checked_at.unix_seconds()));
    }
    assert_eq!(
        offsets,
        BTreeSet::from([-ONE_SECOND, 0, lifetime, lifetime + ONE_SECOND])
    );
}

/// The contract compares `uint64` check times with `uint256` block times and subtracts only once
/// the block time is not below the check time, so nothing wraps at either end of `u64`.
#[test]
fn checked_at_admits_holds_at_both_ends_of_u64() {
    const LIFETIME: u64 = RECEIVER_CHECK_LIFETIME_SECONDS;
    // (checked_at, block_time, the contract takes the payment)
    let cases = [
        (0, 0, true),
        (0, LIFETIME, true),
        (0, LIFETIME + 1, false),
        (1, 0, false),
        (TWO_POW_63, TWO_POW_63 - 1, false),
        (TWO_POW_63, TWO_POW_63 + LIFETIME, true),
        (TWO_POW_63, TWO_POW_63 + LIFETIME + 1, false),
        (u64::MAX - LIFETIME, u64::MAX, true),
        (u64::MAX - LIFETIME - 1, u64::MAX, false),
        (u64::MAX, u64::MAX - 1, false),
        (u64::MAX, u64::MAX, true),
        (u64::MAX, 0, false),
    ];
    for (checked_at, block_time, pays) in cases {
        assert_eq!(
            CheckedAt::from_unix_seconds(checked_at).admits(block_time),
            pays,
            "checked at {checked_at}, block time {block_time}"
        );
    }
}

/// The receiver check digest changes with each of its three values and with the chain and the
/// contract, and it is never the terms digest of the same order: the contract takes one signature
/// for neither the other's place nor another order's, receiver's, time's, chain's, or contract's.
#[test]
fn receiver_check_digest_changes_with_each_input() {
    let vectors = Vectors::load();
    let deployment = vectors.deployment();
    let check = vectors.receiver_check(RECEIVER_CHECK_NAMES[0]);
    let terms = vectors.order(&check.order).terms();
    let checked_at = check.checked_at();
    let digest = deployment.receiver_check_digest(&terms, checked_at);

    let other_order = OrderTerms {
        order_id: vectors.order(ORDER_NAMES[1]).terms().order_id,
        ..terms
    };
    let other_receiver = OrderTerms {
        receiver: WalletAddress::new(Address::repeat_byte(0x11)).expect("not zero"),
        ..terms
    };
    let changed = [
        deployment.receiver_check_digest(&other_order, checked_at),
        deployment.receiver_check_digest(&other_receiver, checked_at),
        deployment.receiver_check_digest(
            &terms,
            CheckedAt::from_unix_seconds(checked_at.unix_seconds() + 1),
        ),
        CheckoutDeployment {
            chain_id: ChainId::new(BASE_MAINNET_CHAIN_ID),
            ..deployment
        }
        .receiver_check_digest(&terms, checked_at),
        CheckoutDeployment {
            contract: Address::repeat_byte(0x11),
            ..deployment
        }
        .receiver_check_digest(&terms, checked_at),
        deployment.terms_digest(&terms),
        deployment.retire_digest(),
    ];
    assert_ne!(other_order.order_id, terms.order_id);
    for (index, other) in changed.into_iter().enumerate() {
        assert_ne!(other, digest, "change #{index}");
    }
    // Only the order id and the receiver of the terms reach the digest.
    let other_amount_and_deadline = OrderTerms {
        amount: Amount::new(U256::MAX).expect("not zero"),
        deadline: Deadline::from_unix_seconds(u64::MAX),
        ..terms
    };
    assert_eq!(
        deployment.receiver_check_digest(&other_amount_and_deadline, checked_at),
        digest
    );
}

/// Each case keeps a signed order's signature and changes the one input of the digest its name
/// says. This crate computes the same changed digest, and the signature does not recover the
/// signer over it.
#[test]
fn negative_cases_do_not_recover_the_signer() {
    let vectors = Vectors::load();
    let signer_address = vectors.deployment().signer;
    let names: BTreeSet<&str> = vectors
        .negative_cases
        .iter()
        .map(|case| case.name.as_str())
        .collect();
    assert_eq!(names, BTreeSet::from(NEGATIVE_CASE_NAMES));
    for case in &vectors.negative_cases {
        let signed = vectors.order(&case.signed_order);
        let signed_terms = signed.terms();
        let terms = case.terms();
        assert_eq!(case.signature, signed.signature, "{}", case.name);
        assert_eq!(terms.order_id, signed_terms.order_id, "{}", case.name);
        assert_eq!(terms.token, signed_terms.token, "{}", case.name);
        assert_eq!(terms.receiver, signed_terms.receiver, "{}", case.name);
        assert_eq!(terms.deadline, signed_terms.deadline, "{}", case.name);

        let deployment = CheckoutDeployment {
            chain_id: ChainId::new(parse(&case.chain_id)),
            contract: parse(&case.verifying_contract),
            signer: signer_address,
        };
        let changed: BTreeSet<&str> = [
            (
                "other_chain",
                deployment.chain_id != vectors.deployment().chain_id,
            ),
            (
                "other_contract",
                deployment.contract != vectors.deployment().contract,
            ),
            ("other_amount", terms.amount != signed_terms.amount),
        ]
        .into_iter()
        .filter_map(|(name, differs)| differs.then_some(name))
        .collect();
        assert_eq!(changed, BTreeSet::from([case.name.as_str()]));

        let digest = deployment.terms_digest(&terms);
        assert_eq!(digest, parse::<B256>(&case.digest), "{}", case.name);
        assert_ne!(digest, parse::<B256>(&signed.digest), "{}", case.name);
        assert_ne!(
            contract_recovers(&signature_bytes(&case.signature), digest),
            Some(signer_address),
            "{}",
            case.name
        );
    }
}

/// The domain carries the chain id and the contract address, so changing either alone changes both
/// digests.
#[test]
fn digests_change_with_only_the_chain_id_or_only_the_contract() {
    let vectors = Vectors::load();
    let deployment = vectors.deployment();
    let terms = vectors.order(ORDER_NAMES[0]).terms();
    let other_chain = CheckoutDeployment {
        chain_id: ChainId::new(BASE_MAINNET_CHAIN_ID),
        ..deployment
    };
    let other_contract = CheckoutDeployment {
        contract: Address::repeat_byte(0x11),
        ..deployment
    };
    assert_ne!(other_chain.chain_id, deployment.chain_id);
    for other in [other_chain, other_contract] {
        assert_ne!(
            other.terms_digest(&terms),
            deployment.terms_digest(&terms),
            "{other:?}"
        );
        assert_ne!(
            other.retire_digest(),
            deployment.retire_digest(),
            "{other:?}"
        );
    }
}

/// The domain holds the whole `uint256` chain id the contract reads from `block.chainid`. Chain ids
/// that share their low 32 bits, or sit at the top of `u64`, make different domains, so different
/// digests for the same terms and for the retire data.
#[test]
fn digests_follow_every_bit_of_a_64_bit_chain_id() {
    let vectors = Vectors::load();
    let deployment = vectors.deployment();
    let terms = vectors.order(ORDER_NAMES[0]).terms();
    let chain_ids: Vec<u64> = [deployment.chain_id.get()]
        .into_iter()
        .chain(wide_chain_ids(deployment.chain_id.get()))
        .collect();

    let mut terms_digests = BTreeSet::new();
    let mut retire_digests = BTreeSet::new();
    for &chain_id in &chain_ids {
        let on_chain = CheckoutDeployment {
            chain_id: ChainId::new(chain_id),
            ..deployment
        };
        assert_eq!(
            on_chain.domain().chain_id,
            Some(U256::from(chain_id)),
            "chain id {chain_id}"
        );
        terms_digests.insert(on_chain.terms_digest(&terms));
        retire_digests.insert(on_chain.retire_digest());
    }
    assert_eq!(terms_digests.len(), chain_ids.len(), "{chain_ids:?}");
    assert_eq!(retire_digests.len(), chain_ids.len(), "{chain_ids:?}");
}

#[test]
fn order_paid_log_from_another_contract_is_refused() {
    let vectors = Vectors::load();
    let deployment = vectors.deployment();
    let other_contract = Address::repeat_byte(0x11);
    let order = vectors.order(ORDER_NAMES[0]);
    let payer: Address = parse(&vectors.order_paid_log.payer);
    let foreign = order.order_paid_log(other_contract, payer);
    assert!(matches!(
        deployment.decode_order_paid(&foreign),
        Err(DecodeError::WrongEmitter { expected, actual }) if expected == deployment.contract && actual == other_contract
    ));
    assert!(matches!(
        deployment.decode_retired(&foreign),
        Err(DecodeError::WrongEmitter { .. })
    ));
}

/// A log of another event, which the chain reader skips, is a different error from a log of this
/// event that solc did not write, which the chain reader alerts on.
#[test]
fn log_of_another_event_is_told_apart_from_a_malformed_log() {
    let vectors = Vectors::load();
    let deployment = vectors.deployment();
    let payer: Address = parse(&vectors.order_paid_log.payer);
    let order_paid = vectors
        .order(ORDER_NAMES[0])
        .order_paid_log(deployment.contract, payer);
    let retired =
        Log::new(deployment.contract, vec![RETIRED_TOPIC0], Bytes::new()).expect("one topic");
    let no_topics = Log::new(deployment.contract, Vec::new(), Bytes::new()).expect("no topics");

    assert!(matches!(
        deployment.decode_retired(&order_paid),
        Err(DecodeError::OtherEvent { expected, actual }) if expected == RETIRED_TOPIC0 && actual == Some(ORDER_PAID_TOPIC0)
    ));
    assert!(matches!(
        deployment.decode_order_paid(&retired),
        Err(DecodeError::OtherEvent { expected, actual }) if expected == ORDER_PAID_TOPIC0 && actual == Some(RETIRED_TOPIC0)
    ));
    assert!(matches!(
        deployment.decode_order_paid(&no_topics),
        Err(DecodeError::OtherEvent { actual: None, .. })
    ));
    assert!(matches!(
        deployment.decode_retired(&no_topics),
        Err(DecodeError::OtherEvent { actual: None, .. })
    ));

    let missing_receiver = Log::new(
        deployment.contract,
        order_paid.topics()[..3].to_vec(),
        order_paid.data.data,
    )
    .expect("three topics");
    assert!(matches!(
        deployment.decode_order_paid(&missing_receiver),
        Err(DecodeError::Malformed(_))
    ));
}

#[test]
fn order_paid_log_with_dirty_padding_is_refused() {
    let vectors = Vectors::load();
    let deployment = vectors.deployment();
    let payer: Address = parse(&vectors.order_paid_log.payer);
    let clean = vectors
        .order(ORDER_NAMES[0])
        .order_paid_log(deployment.contract, payer);
    let mut topics = clean.topics().to_vec();
    let last = B256::len_bytes() - 1;
    topics[1].0[last] = 1;
    let log = Log::new(deployment.contract, topics, clean.data.data).expect("four topics");
    assert!(matches!(
        deployment.decode_order_paid(&log),
        Err(DecodeError::Malformed(_))
    ));
}

/// solc writes 96 data bytes for `OrderPaid` and none for `Retired`. One more byte, or one more
/// zero word, is refused.
#[test]
fn log_with_data_past_what_solc_writes_is_refused() {
    let vectors = Vectors::load();
    let deployment = vectors.deployment();
    let payer: Address = parse(&vectors.order_paid_log.payer);
    let order_paid = vectors
        .order(ORDER_NAMES[0])
        .order_paid_log(deployment.contract, payer);
    for extra in [1, B256::len_bytes()] {
        let mut data = order_paid.data.data.to_vec();
        data.resize(data.len() + extra, 0);
        let long = Log::new(
            deployment.contract,
            order_paid.topics().to_vec(),
            data.into(),
        )
        .expect("four topics");
        assert!(
            matches!(
                deployment.decode_order_paid(&long),
                Err(DecodeError::Malformed(_))
            ),
            "{extra} extra bytes"
        );

        let retired = Log::new(
            deployment.contract,
            vec![RETIRED_TOPIC0],
            vec![0; extra].into(),
        )
        .expect("one topic");
        assert!(
            matches!(
                deployment.decode_retired(&retired),
                Err(DecodeError::Malformed(_))
            ),
            "{extra} extra bytes"
        );
    }
}

/// How many topics past what solc writes the two tests below add to a log, and with which value.
/// Three extra topics take `Retired` to the 4 topics `Log::new` allows and `OrderPaid` past them.
fn extra_topic_cases() -> impl Iterator<Item = (usize, B256)> {
    const MOST_EXTRA_TOPICS: usize = 3;
    (1..=MOST_EXTRA_TOPICS)
        .flat_map(|extra| [B256::ZERO, B256::repeat_byte(0xEE)].map(|topic| (extra, topic)))
}

/// solc writes 4 topics for `OrderPaid`. A log with more topics is not one the contract emitted,
/// so the decoder does not read its first 4 topics and drop the rest.
#[test]
fn order_paid_log_with_topics_past_what_solc_writes_is_refused() {
    const ORDER_PAID_TOPICS: usize = 4;
    let vectors = Vectors::load();
    let deployment = vectors.deployment();
    let payer: Address = parse(&vectors.order_paid_log.payer);
    let order_paid = vectors
        .order(ORDER_NAMES[0])
        .order_paid_log(deployment.contract, payer);
    assert_eq!(order_paid.topics().len(), ORDER_PAID_TOPICS);
    for (extra, extra_topic) in extra_topic_cases() {
        let mut topics = order_paid.topics().to_vec();
        topics.resize(ORDER_PAID_TOPICS + extra, extra_topic);
        let long = log_with_topics(deployment.contract, topics, order_paid.data.data.clone());
        assert_eq!(long.topics().len(), ORDER_PAID_TOPICS + extra);
        assert!(
            matches!(
                deployment.decode_order_paid(&long),
                Err(DecodeError::Malformed(_))
            ),
            "{extra} extra topics of {extra_topic}"
        );
    }
}

/// solc writes 1 topic for `Retired`, its topic0. One more topic is refused, not dropped.
#[test]
fn retired_log_with_topics_past_what_solc_writes_is_refused() {
    const RETIRED_TOPICS: usize = 1;
    let vectors = Vectors::load();
    let deployment = vectors.deployment();
    for (extra, extra_topic) in extra_topic_cases() {
        let topics = [vec![RETIRED_TOPIC0], vec![extra_topic; extra]].concat();
        let long = log_with_topics(deployment.contract, topics, Bytes::new());
        assert_eq!(long.topics().len(), RETIRED_TOPICS + extra);
        assert!(
            matches!(
                deployment.decode_retired(&long),
                Err(DecodeError::Malformed(_))
            ),
            "{extra} extra topics of {extra_topic}"
        );
    }
}

#[test]
fn order_signer_refuses_a_key_for_another_signer() {
    let vectors = Vectors::load();
    let deployment = vectors.deployment();
    let other_key = PrivateKeySigner::random();
    let other_address = other_key.address();
    let refused = OrderSigner::new(deployment, Arc::new(other_key)).err();
    assert_eq!(
        refused,
        Some(SignerMismatch {
            deployment_signer: deployment.signer,
            key_address: other_address
        })
    );
}

/// A payment to the checkout contract or to the token contract succeeds on chain and the tokens can
/// never leave, so `sign_order` refuses both before the key is asked.
#[tokio::test]
async fn order_signer_refuses_a_receiver_that_strands_the_money() {
    let vectors = Vectors::load();
    let deployment = vectors.deployment();
    let key = TestKey::new(&vectors, None);
    let signer = OrderSigner::new(deployment, key.clone()).expect("the vector key");
    let terms = vectors.order(ORDER_NAMES[0]).terms();
    let to = |receiver: Address| OrderTerms {
        receiver: WalletAddress::new(receiver).expect("not zero"),
        ..terms
    };

    let checkout = deployment.contract;
    assert!(matches!(
        signer.sign_order(to(checkout)).await,
        Err(SignOrderError::ReceiverIsCheckout(receiver)) if receiver == checkout
    ));
    let token = terms.token.get();
    assert!(matches!(
        signer.sign_order(to(token)).await,
        Err(SignOrderError::ReceiverIsToken(receiver)) if receiver == token
    ));
    assert_eq!(key.calls.load(Ordering::SeqCst), 0);

    signer.sign_order(terms).await.expect("the vector receiver");
    assert_eq!(key.calls.load(Ordering::SeqCst), 1);
}

/// A backend with `fault` gives a signature the contract refuses, so `OrderSigner` returns an
/// error and no signature, for every vector order and for the retire data.
async fn assert_no_signature_with(fault: Fault) {
    let vectors = Vectors::load();
    let deployment = vectors.deployment();
    let signer = OrderSigner::new(deployment, TestKey::new(&vectors, Some(fault)))
        .expect("the backend reports the vector address");
    for name in ORDER_NAMES {
        assert!(matches!(
            signer.sign_order(vectors.order(name).terms()).await,
            Err(SignOrderError::Sign(SignError::NotSigner { expected, .. })) if expected == deployment.signer
        ));
    }
    for name in RECEIVER_CHECK_NAMES {
        let check = vectors.receiver_check(name);
        let terms = vectors.order(&check.order).terms();
        assert!(
            matches!(
                signer.sign_receiver_check(&terms, check.checked_at()).await,
                Err(SignError::NotSigner { expected, .. }) if expected == deployment.signer
            ),
            "{name}"
        );
    }
    assert!(matches!(
        signer.sign_retire().await,
        Err(SignError::NotSigner { expected, .. }) if expected == deployment.signer
    ));
}

#[tokio::test]
async fn order_signer_returns_no_signature_from_another_key() {
    assert_no_signature_with(Fault::SignsWithOtherKey(PrivateKeySigner::random())).await;
}

#[tokio::test]
async fn order_signer_returns_no_signature_with_a_flipped_parity_byte() {
    assert_no_signature_with(Fault::FlipsParity).await;
}

#[tokio::test]
async fn order_signer_returns_no_signature_over_other_bytes() {
    assert_no_signature_with(Fault::SignsHashOfDigest).await;
}

/// A signature with r equal to zero recovers no address at all. `OrderSigner` returns an error and
/// no signature, and the error says that no address was recovered.
#[tokio::test]
async fn order_signer_returns_no_signature_that_recovers_no_address() {
    let vectors = Vectors::load();
    let deployment = vectors.deployment();
    let key = TestKey::new(&vectors, Some(Fault::ReturnsUnrecoverable));
    let signer =
        OrderSigner::new(deployment, key.clone()).expect("the backend reports the vector address");
    for name in ORDER_NAMES {
        let terms = vectors.order(name).terms();
        assert!(
            matches!(
                signer.sign_order(terms).await,
                Err(SignOrderError::Sign(SignError::NotSigner { expected, recovered: None }))
                    if expected == deployment.signer
            ),
            "{name}"
        );
        assert!(
            matches!(
                signer.sign_receiver_check(&terms, CheckedAt::from_unix_seconds(terms.deadline.unix_seconds())).await,
                Err(SignError::NotSigner { expected, recovered: None }) if expected == deployment.signer
            ),
            "{name}"
        );
    }
    assert!(matches!(
        signer.sign_retire().await,
        Err(SignError::NotSigner { expected, recovered: None }) if expected == deployment.signer
    ));
    assert_eq!(key.calls.load(Ordering::SeqCst), SIGNING_CALLS);
}

/// An error from the key backend reaches the caller as `SignError::Backend` with the backend's own
/// error. It is not turned into `SignError::NotSigner`, which says the backend answered with a
/// signature of the wrong key.
#[tokio::test]
async fn order_signer_passes_on_an_error_of_the_key_backend() {
    let vectors = Vectors::load();
    let deployment = vectors.deployment();
    let key = TestKey::new(&vectors, Some(Fault::Fails));
    let signer =
        OrderSigner::new(deployment, key.clone()).expect("the backend reports the vector address");
    for name in ORDER_NAMES {
        let terms = vectors.order(name).terms();
        assert!(
            matches!(
                signer.sign_order(terms).await,
                Err(SignOrderError::Sign(SignError::Backend(ref error)))
                    if error.to_string().contains(BACKEND_DOWN)
            ),
            "{name}"
        );
        assert!(
            matches!(
                signer.sign_receiver_check(&terms, CheckedAt::from_unix_seconds(terms.deadline.unix_seconds())).await,
                Err(SignError::Backend(ref error)) if error.to_string().contains(BACKEND_DOWN)
            ),
            "{name}"
        );
    }
    assert!(matches!(
        signer.sign_retire().await,
        Err(SignError::Backend(ref error)) if error.to_string().contains(BACKEND_DOWN)
    ));
    assert_eq!(key.calls.load(Ordering::SeqCst), SIGNING_CALLS);
}

/// `tryRecover` refuses the high-s form of a valid signature, so `OrderSigner` returns the low-s
/// form, which is the vector signature.
#[tokio::test]
async fn order_signer_brings_a_high_s_signature_to_low_s() {
    let vectors = Vectors::load();
    let deployment = vectors.deployment();
    let signer = OrderSigner::new(
        deployment,
        TestKey::new(&vectors, Some(Fault::ReturnsHighS)),
    )
    .expect("the backend reports the vector address");

    for name in ORDER_NAMES {
        let order = vectors.order(name);
        let digest: B256 = parse(&order.digest);
        let vector_signature = signature_bytes(&order.signature);
        let backend_signature =
            high_s(Signature::from_raw_array(&vector_signature).expect("65 bytes"));
        assert_eq!(
            contract_recovers(&backend_signature.as_bytes(), digest),
            None,
            "{name}"
        );

        let signed = signer
            .sign_order(order.terms())
            .await
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(signed.signature(), &vector_signature, "{name}");
    }
    for name in RECEIVER_CHECK_NAMES {
        let check = vectors.receiver_check(name);
        let terms = vectors.order(&check.order).terms();
        let signature = signer
            .sign_receiver_check(&terms, check.checked_at())
            .await
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(signature, signature_bytes(&check.signature), "{name}");
    }
    let retire = signer.sign_retire().await.expect("a valid signature");
    assert_eq!(retire, signature_bytes(&vectors.retire.signature));
}

#[test]
fn zero_amount_and_zero_addresses_are_refused() {
    assert_eq!(Amount::new(U256::ZERO), Err(ZeroAmount));
    assert_eq!(
        Amount::new(U256::from(1)).map(Amount::get),
        Ok(U256::from(1))
    );
    assert_eq!(WalletAddress::new(Address::ZERO), Err(ZeroAddress));
    assert_eq!(TokenAddress::new(Address::ZERO), Err(ZeroAddress));
}

#[test]
fn new_order_ids_are_uuid_version_7() {
    const UUID_V7: usize = 7;
    assert_eq!(OrderId::new_v7().as_uuid().get_version_num(), UUID_V7);
}
