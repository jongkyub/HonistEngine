//! The wallet proof: whether the wallet at an address signed one exact EIP-4361 message the
//! engine built. An address proves itself in one of three ways, tried in this order:
//!
//! 1. The signature ends with ERC-6492's magic suffix: the wallet may not be deployed yet, and
//!    ERC-6492's `ValidateSigOffchain`, run as the init code of an `eth_call` with no target,
//!    answers 1 for the address.
//! 2. The signature is 65 bytes and recovers to the address: the wallet's own key signed. No chain
//!    read is needed.
//! 3. The wallet contract at the address answers EIP-1271's `isValidSignature` through `eth_call`
//!    with its magic value, in the exact 32-byte word the ABI encodes it as.
//!
//! ERC-6492 asks the contract at the address before it tries key recovery; the engine tries the
//! key first. The two orders differ only for an address that holds code and whose own key signed,
//! such as an EIP-7702 account. That key controls the address, so its signature proves the
//! address, and a key's proof needs no chain read.
//!
//! Each chain read goes to both node providers, which must each be on the message's chain and give
//! the same answer. A provider that gives no answer refuses the proof.

mod erc6492;
mod message;
mod providers;

use alloy_primitives::{Bytes, FixedBytes, Signature, b256, eip191_hash_message};
use alloy_sol_types::{SolCall, SolValue, sol};

pub use erc6492::VALIDATOR_INIT_CODE;
pub use message::{MIN_NONCE_LEN, Nonce, SignInMessage, SignInTime, Statement};
pub use providers::{PROVIDER_CALL_TIMEOUT, ProviderName, Providers, SameEndpoint};

use providers::CallAnswer;

/// The 32 bytes that end a signature wrapped by ERC-6492.
pub const ERC6492_SUFFIX: FixedBytes<32> =
    b256!("6492649264926492649264926492649264926492649264926492649264926492");
/// EIP-1271's magic value, `isValidSignature`'s selector, as the 32-byte word the ABI returns it
/// in: the 4 bytes, then 28 zero bytes.
const ERC1271_MAGIC_WORD: FixedBytes<32> =
    b256!("1626ba7e00000000000000000000000000000000000000000000000000000000");
/// `ValidateSigOffchain`'s answer for a valid signature: one byte.
const VALIDATOR_VALID: [u8; 1] = [1];
/// A signature of a key: r, s, and v.
const KEY_SIGNATURE_LEN: usize = 65;

sol! {
    function isValidSignature(bytes32 hash, bytes signature) external view returns (bytes4);
}

/// How the address proved itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Proof {
    /// The address's own key signed.
    Key,
    /// The wallet contract at the address accepted the signature (EIP-1271).
    Contract,
    /// ERC-6492's validator accepted the signature for a wallet that may not be deployed yet.
    Undeployed,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ProofError {
    #[error("the signature does not prove the address signed the message")]
    NotProven,
    #[error("the node providers gave two answers")]
    ProvidersDisagree,
    #[error("the {0} node provider gave no answer")]
    ProviderUnavailable(ProviderName),
}

/// Whether the wallet at `message.address` signed `message`'s text with `signature`.
pub async fn prove(
    providers: &Providers,
    message: &SignInMessage,
    signature: &[u8],
) -> Result<Proof, ProofError> {
    let hash = eip191_hash_message(message.text());
    let address = message.address;
    if signature.ends_with(ERC6492_SUFFIX.as_slice()) {
        let arguments = (address, hash, Bytes::copy_from_slice(signature)).abi_encode_params();
        let init = [VALIDATOR_INIT_CODE, &arguments].concat();
        let answer = providers.call(message.chain_id, None, init.into()).await?;
        return match answer {
            CallAnswer::Returned(bytes) if bytes[..] == VALIDATOR_VALID => Ok(Proof::Undeployed),
            CallAnswer::Returned(_) | CallAnswer::Reverted => Err(ProofError::NotProven),
        };
    }
    if signature.len() == KEY_SIGNATURE_LEN {
        let recovered = Signature::from_raw(signature)
            .ok()
            .and_then(|signature| signature.recover_address_from_prehash(&hash).ok());
        if recovered == Some(address) {
            return Ok(Proof::Key);
        }
    }
    let call = isValidSignatureCall {
        hash,
        signature: Bytes::copy_from_slice(signature),
    };
    let answer = providers
        .call(message.chain_id, Some(address), call.abi_encode().into())
        .await?;
    match answer {
        CallAnswer::Returned(bytes) if bytes[..] == ERC1271_MAGIC_WORD[..] => Ok(Proof::Contract),
        CallAnswer::Returned(_) | CallAnswer::Reverted => Err(ProofError::NotProven),
    }
}
