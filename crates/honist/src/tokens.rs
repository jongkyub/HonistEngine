//! The token of each chain the engine's code knows (`docs/requirements.md`, item 3): its address
//! and decimal count are fixed here, so the operator never types them. `honist migrate` writes
//! the token rows from this list, and `honist run` refuses to start unless the database and both
//! providers agree with it.

use alloy_primitives::{Address, address};
use honist_checkout::ChainId;

/// One accepted token on one chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KnownToken {
    pub chain: ChainId,
    pub address: Address,
    pub decimals: u8,
}

/// V1 accepts USDC on Base Sepolia only: Circle's USDC contract address list, checked on chain on
/// 2026-11-26 (`docs/checkout-contract.md`, appendix), where `decimals()` returns 6.
pub const KNOWN_TOKENS: [KnownToken; 1] = [KnownToken {
    chain: ChainId::new(84532),
    address: address!("036CbD53842c5426634e7929541eC2318f3dCF7e"),
    decimals: 6,
}];

pub fn known_token(chain: ChainId) -> Option<KnownToken> {
    KNOWN_TOKENS.into_iter().find(|token| token.chain == chain)
}
