//! The parts of `test-vectors/checkout.json` these tests sign: the signer, the domain, the orders,
//! and the retire data. `honist-checkout`'s own tests assert the rest of the file.

use std::str::FromStr;

use alloy_primitives::{Address, B256, Bytes, Signature, U256, uint};
use honist_checkout::{
    Amount, ChainId, CheckoutDeployment, Deadline, OrderId, OrderSigner, OrderTerms, SIGNATURE_LEN,
    TokenAddress, WalletAddress,
};
use serde::Deserialize;
use uuid::Uuid;

const VECTORS_PATH: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../test-vectors/checkout.json"
);

/// The largest s OpenZeppelin 5.7.0 `ECDSA.tryRecover` accepts, half the secp256k1 group order.
const TRY_RECOVER_MAX_S: U256 =
    uint!(0x7FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF5D576E7357A4501DDFE92F46681B20A0_U256);

#[derive(Deserialize)]
pub struct Vectors {
    pub signer: SignerVector,
    domain: DomainVector,
    pub orders: Vec<OrderVector>,
    pub retire: RetireVector,
}

#[derive(Deserialize)]
pub struct SignerVector {
    pub private_key: String,
    address: String,
}

#[derive(Deserialize)]
struct DomainVector {
    chain_id: String,
    verifying_contract: String,
}

#[derive(Deserialize)]
pub struct OrderVector {
    uuid: String,
    token: String,
    amount: String,
    receiver: String,
    deadline: String,
    digest: String,
    signature: String,
}

#[derive(Deserialize)]
pub struct RetireVector {
    digest: String,
    signature: String,
}

impl Vectors {
    pub fn load() -> Self {
        let text = std::fs::read_to_string(VECTORS_PATH)
            .unwrap_or_else(|e| panic!("read {VECTORS_PATH}: {e}"));
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("parse {VECTORS_PATH}: {e}"))
    }

    pub fn signer_address(&self) -> Address {
        parse(&self.signer.address)
    }

    /// The private key's 32 bytes, as a key file stores them.
    pub fn private_key_bytes(&self) -> B256 {
        parse(&self.signer.private_key)
    }

    pub fn chain_id(&self) -> ChainId {
        ChainId::new(parse(&self.domain.chain_id))
    }

    /// The vector deployment with `signer` as its signing address. The digests do not depend on
    /// the signing address, so a key other than the vector key signs the same digests.
    pub fn deployment(&self, signer: Address) -> CheckoutDeployment {
        CheckoutDeployment {
            chain_id: self.chain_id(),
            contract: parse(&self.domain.verifying_contract),
            signer,
        }
    }

    /// Signs every vector order and then the retire data through `signer`, checks each digest
    /// against the vectors, and returns each digest with the signature `signer` gave for it.
    pub async fn sign_all(&self, signer: &OrderSigner) -> Vec<(B256, [u8; SIGNATURE_LEN])> {
        let mut signed = Vec::new();
        for order in &self.orders {
            let signed_order = signer
                .sign_order(order.terms())
                .await
                .expect("order signed");
            assert_eq!(signed_order.terms_digest(), order.digest());
            signed.push((order.digest(), *signed_order.signature()));
        }
        let retire = signer.sign_retire().await.expect("retire signed");
        assert_eq!(signer.deployment().retire_digest(), self.retire.digest());
        signed.push((self.retire.digest(), retire));
        signed
    }

    /// The signatures `test-vectors/generate.sh` made with the vector key, in `sign_all` order.
    pub fn expected_signatures(&self) -> Vec<(B256, [u8; SIGNATURE_LEN])> {
        let orders = self
            .orders
            .iter()
            .map(|order| (order.digest(), signature_bytes(&order.signature)));
        orders
            .chain([(
                self.retire.digest(),
                signature_bytes(&self.retire.signature),
            )])
            .collect()
    }
}

impl OrderVector {
    pub fn terms(&self) -> OrderTerms {
        OrderTerms {
            order_id: OrderId::from_uuid(parse::<Uuid>(&self.uuid)),
            token: TokenAddress::new(parse(&self.token)).expect("vector token is not zero"),
            amount: Amount::new(parse(&self.amount)).expect("vector amount is not zero"),
            receiver: WalletAddress::new(parse(&self.receiver))
                .expect("vector receiver is not zero"),
            deadline: Deadline::from_unix_seconds(parse(&self.deadline)),
        }
    }

    pub fn digest(&self) -> B256 {
        parse(&self.digest)
    }
}

impl RetireVector {
    pub fn digest(&self) -> B256 {
        parse(&self.digest)
    }
}

/// The address OpenZeppelin 5.7.0 `ECDSA.tryRecover`, the contract's only signature rule, returns
/// for `signature` over `digest`. `None` where it returns an error: s above `TRY_RECOVER_MAX_S`,
/// v other than 27 or 28, or no key recovered.
pub fn contract_recovers(signature: &[u8; SIGNATURE_LEN], digest: B256) -> Option<Address> {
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

fn signature_bytes(hex: &str) -> [u8; SIGNATURE_LEN] {
    let raw: Bytes = parse(hex);
    raw.as_ref()
        .try_into()
        .unwrap_or_else(|_| panic!("{hex} is not {SIGNATURE_LEN} bytes"))
}

fn parse<T>(text: &str) -> T
where
    T: FromStr,
    T::Err: std::fmt::Debug,
{
    text.parse()
        .unwrap_or_else(|e| panic!("cannot parse {text:?}: {e:?}"))
}
