use std::sync::Arc;

use alloy_primitives::{Address, B256};
use alloy_signer::Signer;

use crate::{CheckoutDeployment, OrderTerms};

/// Length of a signature the contract accepts: r, then s, then v as 27 or 28.
pub const SIGNATURE_LEN: usize = 65;

/// The signing key for one checkout contract. It signs only the two things the contract checks:
/// order terms and the retire data. The key sits behind `alloy_signer::Signer`, so a cloud key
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
