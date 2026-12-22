//! The runtime code this engine release expects at a checkout contract's address, and its hash.
//!
//! `contracts/src/Checkout.runtime.json` holds the runtime bytecode of `contracts/src/Checkout.sol`
//! from one forced build, with a 32-byte zero word at every place solc reads an immutable, and the
//! byte offsets of each immutable by name. `contracts/script/runtime-code.sh` writes it, and
//! `just check-runtime-code` fails when the file differs from a fresh build. The constructor writes
//! each immutable's value into those words at deployment, so the code of a deployment is the file's
//! code with this deployment's values written in, as `contracts/script/expected-codehash.sh` builds
//! it.

use std::collections::BTreeMap;

use alloy_primitives::{B256, U256, keccak256};
use serde::Deserialize;

use crate::{CheckoutDeployment, DOMAIN_NAME, DOMAIN_VERSION};

const RUNTIME_CODE: &str = include_str!("../../../contracts/src/Checkout.runtime.json");

/// solc writes every immutable as one full EVM word.
const WORD_BYTES: usize = 32;
/// OpenZeppelin's `ShortString` keeps a string of at most 31 bytes left-aligned in one word, with
/// its length in the last byte.
const SHORT_STRING_MAX_BYTES: usize = WORD_BYTES - 1;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuntimeCode {
    code: String,
    immutables: BTreeMap<String, Vec<usize>>,
}

/// Why the engine cannot build the expected runtime code from `Checkout.runtime.json`.
#[derive(Debug, thiserror::Error)]
pub enum RuntimeCodeError {
    #[error("Checkout.runtime.json is not the file runtime-code.sh writes: {0}")]
    Malformed(String),
    #[error("Checkout.runtime.json names the immutable {0}, which the engine has no value for")]
    UnknownImmutable(String),
    #[error(
        "Checkout.runtime.json places {name} at byte {offset}, where the code holds no zero word"
    )]
    NotAPlaceholder { name: String, offset: usize },
}

impl CheckoutDeployment {
    /// The `keccak256` of the runtime code this deployment of `Checkout.sol` holds: the code of
    /// `Checkout.runtime.json` with each immutable's value for this chain, contract address, and
    /// signer written into each of its places.
    pub fn expected_code_hash(&self) -> Result<B256, RuntimeCodeError> {
        let runtime: RuntimeCode = serde_json::from_str(RUNTIME_CODE)
            .map_err(|error| RuntimeCodeError::Malformed(error.to_string()))?;
        let mut code = alloy_primitives::hex::decode(&runtime.code)
            .map_err(|error| RuntimeCodeError::Malformed(error.to_string()))?;
        for (name, offsets) in runtime.immutables {
            let value = self
                .immutable(&name)
                .ok_or_else(|| RuntimeCodeError::UnknownImmutable(name.clone()))?;
            for offset in offsets {
                let word = offset
                    .checked_add(WORD_BYTES)
                    .and_then(|end| code.get_mut(offset..end))
                    .filter(|word| word.iter().all(|byte| *byte == 0))
                    .ok_or_else(|| RuntimeCodeError::NotAPlaceholder {
                        name: name.clone(),
                        offset,
                    })?;
                word.copy_from_slice(value.as_slice());
            }
        }
        Ok(keccak256(&code))
    }

    /// The value the constructor of `Checkout.sol` gives the immutable `name` in this deployment:
    /// its own `SIGNER`, and the cached domain of OpenZeppelin's `EIP712`.
    fn immutable(&self, name: &str) -> Option<B256> {
        match name {
            "SIGNER" => Some(self.signer.into_word()),
            "_cachedDomainSeparator" => Some(self.domain().separator()),
            "_cachedChainId" => Some(U256::from(self.chain_id.get()).into()),
            "_cachedThis" => Some(self.contract.into_word()),
            "_hashedName" => Some(keccak256(DOMAIN_NAME)),
            "_hashedVersion" => Some(keccak256(DOMAIN_VERSION)),
            "_name" => short_string(DOMAIN_NAME),
            "_version" => short_string(DOMAIN_VERSION),
            _ => None,
        }
    }
}

/// `text` as OpenZeppelin's `ShortStrings.toShortString` stores it.
fn short_string(text: &str) -> Option<B256> {
    let bytes = text.as_bytes();
    if bytes.len() > SHORT_STRING_MAX_BYTES {
        return None;
    }
    let mut word = B256::ZERO;
    word[..bytes.len()].copy_from_slice(bytes);
    word[SHORT_STRING_MAX_BYTES] = u8::try_from(bytes.len()).ok()?;
    Some(word)
}

#[cfg(test)]
mod tests {
    use alloy_primitives::address;

    use super::*;
    use crate::ChainId;

    /// The file's code takes a value at every immutable's place, and the hash depends on the
    /// signer and the address.
    #[test]
    fn the_runtime_file_gives_a_hash_per_deployment() {
        let deployment = CheckoutDeployment {
            chain_id: ChainId::new(84532),
            contract: address!("5FbDB2315678afecb367f032d93F642f64180aa3"),
            signer: address!("f39Fd6e51aad88F6F4ce6aB8827279cffFb92266"),
        };
        let hash = deployment.expected_code_hash().expect("hash");
        let other_signer = CheckoutDeployment {
            signer: address!("70997970C51812dc3A010C7d01b50e0d17dc79C8"),
            ..deployment
        };
        let other_address = CheckoutDeployment {
            contract: address!("e7f1725E7734CE288F8367e1Bb143E90bb3F0512"),
            ..deployment
        };
        assert_ne!(other_signer.expected_code_hash().expect("hash"), hash);
        assert_ne!(other_address.expected_code_hash().expect("hash"), hash);
    }

    #[test]
    fn a_short_string_holds_its_bytes_and_its_length() {
        let word = short_string("1").expect("short string");
        assert_eq!(word[0], b'1');
        assert_eq!(word[SHORT_STRING_MAX_BYTES], 1);
        assert!(
            word[1..SHORT_STRING_MAX_BYTES]
                .iter()
                .all(|byte| *byte == 0)
        );
        assert_eq!(short_string(&"a".repeat(WORD_BYTES)), None);
    }
}
