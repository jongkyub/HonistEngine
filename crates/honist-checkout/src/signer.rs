use std::sync::Arc;

use alloy_primitives::{Address, B256};
use alloy_signer::Signer;

use crate::{CheckedAt, CheckoutDeployment, OrderTerms};

/// Length of a signature the contract accepts: r, then s, then v as 27 or 28.
pub const SIGNATURE_LEN: usize = 65;

/// The signing key for one checkout contract. It signs only the three things the contract checks:
/// order terms, receiver checks, and the retire data. The key sits behind `alloy_signer::Signer`, so a cloud key
/// service or a key file backend plugs in without changing this type.
pub struct OrderSigner {
    deployment: CheckoutDeployment,
    key: Arc<dyn Signer + Send + Sync>,
}

impl OrderSigner {
    /// Refuses a key whose address is not the contract's signing address, since the contract
    /// would refuse every order that key signs.
    pub fn new(
        deployment: CheckoutDeployment,
        key: Arc<dyn Signer + Send + Sync>,
    ) -> Result<Self, SignerMismatch> {
        let key_address = key.address();
        if key_address != deployment.signer {
            return Err(SignerMismatch {
                deployment_signer: deployment.signer,
                key_address,
            });
        }
        Ok(Self { deployment, key })
    }

    pub const fn deployment(&self) -> &CheckoutDeployment {
        &self.deployment
    }

    /// The signer for `deployment` with this signer's key: the key of a checkout contract that was
    /// replaced while the key was kept, whose orders still settle on it. Refuses, as `new` does, a
    /// deployment whose signing address is not the key's.
    pub fn for_deployment(&self, deployment: CheckoutDeployment) -> Result<Self, SignerMismatch> {
        Self::new(deployment, Arc::clone(&self.key))
    }

    /// Signs the terms digest of `terms`, the same value `CheckoutDeployment::terms_digest`
    /// gives the order row. Refuses, before the key is asked, terms whose receiver is the checkout
    /// contract or the order's token contract: a payment to either succeeds and the tokens can
    /// never leave.
    pub async fn sign_order(&self, terms: OrderTerms) -> Result<SignedOrder, SignOrderError> {
        let receiver = terms.receiver.get();
        if receiver == self.deployment.contract {
            return Err(SignOrderError::ReceiverIsCheckout(receiver));
        }
        if receiver == terms.token.get() {
            return Err(SignOrderError::ReceiverIsToken(receiver));
        }
        let terms_digest = self.deployment.terms_digest(&terms);
        let signature = self.sign(terms_digest).await?;
        Ok(SignedOrder {
            deployment: self.deployment,
            terms,
            terms_digest,
            signature,
        })
    }

    /// The receiver check that `pay` and `payWithPermit` take beside `terms`: the engine's signature
    /// that the order's receiver was current at `checked_at`, over the value
    /// `CheckoutDeployment::receiver_check_digest` gives. The contract takes it only in a block from
    /// `checked_at` to `RECEIVER_CHECK_LIFETIME_SECONDS` after it.
    pub async fn sign_receiver_check(
        &self,
        terms: &OrderTerms,
        checked_at: CheckedAt,
    ) -> Result<[u8; SIGNATURE_LEN], SignError> {
        self.sign(self.deployment.receiver_check_digest(terms, checked_at))
            .await
    }

    /// The signature the contract's `retire` call takes.
    pub async fn sign_retire(&self) -> Result<[u8; SIGNATURE_LEN], SignError> {
        self.sign(self.deployment.retire_digest()).await
    }

    /// Returns only a signature the contract's `ECDSA.tryRecover` accepts for the deployment's
    /// signer: low s, v as 27 or 28, recovering to `deployment.signer` over `digest`. The backend is
    /// not trusted for any of these, since a cloud key service may return the high-s form of a valid
    /// signature, sign with another key, or sign other bytes.
    async fn sign(&self, digest: B256) -> Result<[u8; SIGNATURE_LEN], SignError> {
        let signature = self.key.sign_hash(&digest).await?.normalized_s();
        let recovered = signature.recover_address_from_prehash(&digest).ok();
        if recovered != Some(self.deployment.signer) {
            return Err(SignError::NotSigner {
                expected: self.deployment.signer,
                recovered,
            });
        }
        // `as_bytes` writes v as 27 or 28.
        Ok(signature.as_bytes())
    }
}

/// What the checkout page needs to call `pay` or `payWithPermit`: the chain and contract, the
/// terms, and the engine's signature. Only `OrderSigner` makes one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SignedOrder {
    deployment: CheckoutDeployment,
    terms: OrderTerms,
    terms_digest: B256,
    signature: [u8; SIGNATURE_LEN],
}

impl SignedOrder {
    pub const fn deployment(&self) -> &CheckoutDeployment {
        &self.deployment
    }

    pub const fn terms(&self) -> &OrderTerms {
        &self.terms
    }

    pub const fn terms_digest(&self) -> B256 {
        self.terms_digest
    }

    pub const fn signature(&self) -> &[u8; SIGNATURE_LEN] {
        &self.signature
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error(
    "signing key address {key_address} is not the checkout contract's signer {deployment_signer}"
)]
pub struct SignerMismatch {
    pub deployment_signer: Address,
    pub key_address: Address,
}

/// Why `OrderSigner::sign_order` returned no signature.
#[derive(Debug, thiserror::Error)]
pub enum SignOrderError {
    #[error("receiver {0} is the checkout contract, so the paid tokens could never leave it")]
    ReceiverIsCheckout(Address),
    #[error("receiver {0} is the order's token contract, so the paid tokens could never leave it")]
    ReceiverIsToken(Address),
    #[error(transparent)]
    Sign(#[from] SignError),
}

/// Why the key gave no signature the contract accepts.
#[derive(Debug, thiserror::Error)]
pub enum SignError {
    #[error("signing key backend failed: {0}")]
    Backend(#[from] alloy_signer::Error),
    #[error(
        "the backend's signature recovers to {recovered:?}, not the checkout contract's signer {expected}"
    )]
    NotSigner {
        expected: Address,
        recovered: Option<Address>,
    },
}

#[cfg(test)]
mod tests {
    use alloy_primitives::{Signature, U256, address};
    use alloy_signer_local::PrivateKeySigner;
    use uuid::Uuid;

    use super::*;
    use crate::{Amount, ChainId, Deadline, OrderId, TokenAddress, WalletAddress};

    /// Anvil's first development key, whose address is `KEY_ADDRESS`.
    const KEY: &str = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
    const KEY_ADDRESS: Address = address!("f39Fd6e51aad88F6F4ce6aB8827279cffFb92266");
    /// Anvil's second development address, a signer the key is not.
    const OTHER_SIGNER: Address = address!("70997970C51812dc3A010C7d01b50e0d17dc79C8");
    const BASE_SEPOLIA: ChainId = ChainId::new(84_532);
    const OLD_CONTRACT: Address = address!("00000000000000000000000000000000000c0de1");
    const NEW_CONTRACT: Address = address!("00000000000000000000000000000000000c0de2");

    fn deployment(contract: Address, signer: Address) -> CheckoutDeployment {
        CheckoutDeployment {
            chain_id: BASE_SEPOLIA,
            contract,
            signer,
        }
    }

    /// A signer for the old contract made from the new contract's signer signs receiver checks
    /// the old contract takes: over the old contract's digest, and not over the new one's.
    #[tokio::test]
    async fn a_signer_for_another_deployment_of_the_same_key_signs_for_that_deployment() {
        let key: PrivateKeySigner = KEY.parse().expect("the test key");
        assert_eq!(key.address(), KEY_ADDRESS);
        let new = OrderSigner::new(deployment(NEW_CONTRACT, KEY_ADDRESS), Arc::new(key))
            .expect("the key is the new contract's signer");
        let old = new
            .for_deployment(deployment(OLD_CONTRACT, KEY_ADDRESS))
            .expect("the key is the old contract's signer too");
        assert_eq!(*old.deployment(), deployment(OLD_CONTRACT, KEY_ADDRESS));
        assert_eq!(*new.deployment(), deployment(NEW_CONTRACT, KEY_ADDRESS));

        let terms = OrderTerms {
            order_id: OrderId::from_uuid(Uuid::from_u128(
                0x0193_0000_0000_7000_8000_0000_0000_0001,
            )),
            token: TokenAddress::new(address!("036CbD53842c5426634e7929541eC2318f3dCF7e"))
                .expect("not zero"),
            amount: Amount::new(U256::from(1_000_000_u64)).expect("not zero"),
            receiver: WalletAddress::new(address!("00000000000000000000000000000000000000b0"))
                .expect("not zero"),
            deadline: Deadline::from_unix_seconds(1_700_000_900),
        };
        let checked_at = CheckedAt::from_unix_seconds(1_700_000_000);
        let signature = old
            .sign_receiver_check(&terms, checked_at)
            .await
            .expect("a receiver check");
        let signature = Signature::from_raw(&signature).expect("65 bytes");
        let recovered = |contract: Address| {
            let digest =
                deployment(contract, KEY_ADDRESS).receiver_check_digest(&terms, checked_at);
            signature.recover_address_from_prehash(&digest).ok()
        };
        assert_eq!(recovered(OLD_CONTRACT), Some(KEY_ADDRESS));
        assert_ne!(recovered(NEW_CONTRACT), Some(KEY_ADDRESS));
    }

    #[test]
    fn a_signer_for_a_deployment_of_another_signer_is_refused() {
        let key: PrivateKeySigner = KEY.parse().expect("the test key");
        let signer = OrderSigner::new(deployment(NEW_CONTRACT, KEY_ADDRESS), Arc::new(key))
            .expect("the key is the new contract's signer");
        assert_eq!(
            signer
                .for_deployment(deployment(OLD_CONTRACT, OTHER_SIGNER))
                .err(),
            Some(SignerMismatch {
                deployment_signer: OTHER_SIGNER,
                key_address: KEY_ADDRESS,
            })
        );
    }
}
