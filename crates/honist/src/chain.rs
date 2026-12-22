//! The reads the start checks and `honist contract add` make through both node providers: the
//! chain id, the newest block number, a contract's code, and read-only calls to the token and the
//! checkout contract; and the chain id read through the checkout page's node. Every call ends
//! within `PROVIDER_CALL_TIMEOUT`. A provider URL carries the provider's API key, so no error here
//! keeps any text of the transport or of the answer, only its kind.

use std::fmt;
use std::future::Future;

use alloy_json_rpc::RpcRecv;
use alloy_primitives::{Address, B256, Bytes, U64, keccak256};
use alloy_rpc_client::RpcClient;
use alloy_sol_types::SolCall;
use alloy_transport::TransportError;
use honist_chain::{PROVIDER_CALL_TIMEOUT, ProviderName, REFETCH_WINDOW_BLOCKS};
use honist_checkout::{CheckedAt, CheckoutDeployment, ORDER_PAID_TOPIC0, OrderTerms};
use serde_json::json;
use url::Url;

mod abi {
    // The path is relative to this crate's manifest directory, the file `honist-checkout` reads.
    alloy_sol_types::sol!("../../contracts/src/ICheckout.sol");

    alloy_sol_types::sol! {
        interface Erc20 {
            function decimals() external view returns (uint8);
        }
    }
}

/// The block every read is made at.
const LATEST: &str = "latest";

/// The length of the answer to every `eth_call` the checks make: `decimals()`, `retired()`,
/// `SIGNER()`, `hashOrderTerms`, `RECEIVER_CHECK_LIFETIME()`, and `hashReceiverCheck` each return
/// one static value, which the ABI encodes as one 32-byte word.
const ANSWER_LEN: usize = 32;

/// One read a check makes, named in the refusal when a provider fails it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Read {
    ChainId,
    BlockNumber,
    Decimals,
    Retired,
    Signer,
    HashOrderTerms,
    ReceiverCheckLifetime,
    HashReceiverCheck,
    Code,
    LogWindow,
}

impl Read {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ChainId => "eth_chainId",
            Self::BlockNumber => "eth_blockNumber",
            Self::Decimals => "decimals()",
            Self::Retired => "retired()",
            Self::Signer => "SIGNER()",
            Self::HashOrderTerms => "hashOrderTerms(probe)",
            Self::ReceiverCheckLifetime => "RECEIVER_CHECK_LIFETIME()",
            Self::HashReceiverCheck => "hashReceiverCheck(probe)",
            Self::Code => "eth_getCode",
            Self::LogWindow => "eth_getLogs",
        }
    }
}

impl fmt::Display for Read {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Why a provider gave no usable answer, by kind only.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CallFailure {
    #[error("no answer within {PROVIDER_CALL_TIMEOUT:?}")]
    TimedOut,
    #[error("an answer with HTTP status {0}")]
    HttpStatus(u16),
    #[error("a JSON-RPC error answer with code {0}")]
    ErrorAnswer(i64),
    #[error("an answer that does not answer the call")]
    BadAnswer,
    #[error("no connection or no complete answer")]
    Transport,
}

impl CallFailure {
    fn of(error: &TransportError) -> Self {
        if let Some(payload) = error.as_error_resp() {
            return Self::ErrorAnswer(payload.code);
        }
        if let Some(http) = error
            .as_transport_err()
            .and_then(|kind| kind.as_http_error())
        {
            return Self::HttpStatus(http.status);
        }
        if error.is_deser_error() || error.is_null_resp() {
            return Self::BadAnswer;
        }
        Self::Transport
    }
}

/// A provider that failed one read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the {provider} provider gave {failure} to {read}")]
pub struct ProviderFailed {
    pub provider: ProviderName,
    pub read: Read,
    pub failure: CallFailure,
}

/// One answer from each provider.
#[derive(Clone, Copy, Debug)]
pub struct Both<T> {
    pub primary: T,
    pub secondary: T,
}

impl<T> Both<T> {
    /// Each provider's answer with its name.
    pub fn named(self) -> [(ProviderName, T); 2] {
        [
            (ProviderName::Primary, self.primary),
            (ProviderName::Secondary, self.secondary),
        ]
    }
}

struct Provider {
    name: ProviderName,
    client: RpcClient,
}

impl Provider {
    async fn request<T: RpcRecv>(
        &self,
        read: Read,
        method: &'static str,
        params: serde_json::Value,
    ) -> Result<T, ProviderFailed> {
        let failed = |failure| ProviderFailed {
            provider: self.name,
            read,
            failure,
        };
        tokio::time::timeout(PROVIDER_CALL_TIMEOUT, self.client.request(method, params))
            .await
            .map_err(|_| failed(CallFailure::TimedOut))?
            .map_err(|error| failed(CallFailure::of(&error)))
    }

    async fn chain_id(&self) -> Result<u64, ProviderFailed> {
        let id: U64 = self
            .request(Read::ChainId, "eth_chainId", json!([]))
            .await?;
        Ok(id.to())
    }

    async fn block_number(&self) -> Result<u64, ProviderFailed> {
        let number: U64 = self
            .request(Read::BlockNumber, "eth_blockNumber", json!([]))
            .await?;
        Ok(number.to())
    }

    async fn call(&self, read: Read, to: Address, data: Vec<u8>) -> Result<Bytes, ProviderFailed> {
        let call = json!({ "to": to, "data": Bytes::from(data) });
        self.request(read, "eth_call", json!([call, LATEST])).await
    }

    async fn code(&self, address: Address) -> Result<Bytes, ProviderFailed> {
        self.request(Read::Code, "eth_getCode", json!([address, LATEST]))
            .await
    }

    /// Asks for the `OrderPaid` logs of the `REFETCH_WINDOW_BLOCKS` blocks up to the provider's
    /// newest block in one `eth_getLogs` request, as the chain reader's second fetch asks for one
    /// window. Only whether the provider answers counts: the logs are not read.
    async fn log_window(&self) -> Result<(), ProviderFailed> {
        let newest = self.block_number().await?;
        let from = newest.saturating_sub(REFETCH_WINDOW_BLOCKS - 1);
        let filter = json!({
            "fromBlock": U64::from(from),
            "toBlock": U64::from(newest),
            "topics": [ORDER_PAID_TOPIC0],
        });
        let _: Vec<serde_json::Value> = self
            .request(Read::LogWindow, "eth_getLogs", json!([filter]))
            .await?;
        Ok(())
    }
}

/// The two providers of the chain, `RPC_URL_PRIMARY` and `RPC_URL_SECONDARY`.
pub struct Providers {
    primary: Provider,
    secondary: Provider,
}

impl Providers {
    pub fn connect(primary: Url, secondary: Url) -> Self {
        Self {
            primary: Provider {
                name: ProviderName::Primary,
                client: RpcClient::new_http(primary),
            },
            secondary: Provider {
                name: ProviderName::Secondary,
                client: RpcClient::new_http(secondary),
            },
        }
    }

    /// Runs `read` on both providers at once. A provider that fails is an error, never a pass,
    /// and the primary's failure is named when both fail.
    async fn both<'a, T, F>(
        &'a self,
        read: impl Fn(&'a Provider) -> F,
    ) -> Result<Both<T>, ProviderFailed>
    where
        F: Future<Output = Result<T, ProviderFailed>>,
    {
        let (primary, secondary) = tokio::join!(read(&self.primary), read(&self.secondary));
        Ok(Both {
            primary: primary?,
            secondary: secondary?,
        })
    }

    pub async fn chain_ids(&self) -> Result<Both<u64>, ProviderFailed> {
        self.both(Provider::chain_id).await
    }

    /// The newest block number each provider has.
    pub async fn block_numbers(&self) -> Result<Both<u64>, ProviderFailed> {
        self.both(Provider::block_number).await
    }

    /// Whether each provider answers one `eth_getLogs` request over `REFETCH_WINDOW_BLOCKS`
    /// blocks up to its newest block.
    pub async fn log_windows(&self) -> Result<(), ProviderFailed> {
        self.both(Provider::log_window).await?;
        Ok(())
    }

    /// `decimals()` of the ERC-20 at `token`.
    pub async fn decimals(&self, token: Address) -> Result<Both<u8>, ProviderFailed> {
        let data = abi::Erc20::decimalsCall {}.abi_encode();
        let answers = self
            .both(|provider| provider.call(Read::Decimals, token, data.clone()))
            .await?;
        decode(answers, Read::Decimals, |bytes| {
            abi::Erc20::decimalsCall::abi_decode_returns_validate(bytes)
        })
    }

    /// `retired()` of the checkout contract at `contract`.
    pub async fn retired(&self, contract: Address) -> Result<Both<bool>, ProviderFailed> {
        let data = abi::ICheckout::retiredCall {}.abi_encode();
        let answers = self
            .both(|provider| provider.call(Read::Retired, contract, data.clone()))
            .await?;
        decode(answers, Read::Retired, |bytes| {
            abi::ICheckout::retiredCall::abi_decode_returns_validate(bytes)
        })
    }

    /// `SIGNER()` of the checkout contract at `contract`.
    pub async fn signer(&self, contract: Address) -> Result<Both<Address>, ProviderFailed> {
        let data = abi::ICheckout::SIGNERCall {}.abi_encode();
        let answers = self
            .both(|provider| provider.call(Read::Signer, contract, data.clone()))
            .await?;
        decode(answers, Read::Signer, |bytes| {
            abi::ICheckout::SIGNERCall::abi_decode_returns_validate(bytes)
        })
    }

    /// `hashOrderTerms(terms)` of the deployment's checkout contract.
    pub async fn hash_order_terms(
        &self,
        deployment: &CheckoutDeployment,
        terms: &OrderTerms,
    ) -> Result<Both<B256>, ProviderFailed> {
        let call = abi::ICheckout::hashOrderTermsCall {
            terms: abi::ICheckout::OrderTerms {
                orderId: terms.order_id.to_bytes16(),
                token: terms.token.get(),
                amount: terms.amount.get(),
                receiver: terms.receiver.get(),
                deadline: terms.deadline.unix_seconds(),
            },
        };
        let data = call.abi_encode();
        let contract = deployment.contract;
        let answers = self
            .both(|provider| provider.call(Read::HashOrderTerms, contract, data.clone()))
            .await?;
        decode(answers, Read::HashOrderTerms, |bytes| {
            abi::ICheckout::hashOrderTermsCall::abi_decode_returns_validate(bytes)
        })
    }

    /// `RECEIVER_CHECK_LIFETIME()` of the checkout contract at `contract`.
    pub async fn receiver_check_lifetime(
        &self,
        contract: Address,
    ) -> Result<Both<u64>, ProviderFailed> {
        let data = abi::ICheckout::RECEIVER_CHECK_LIFETIMECall {}.abi_encode();
        let answers = self
            .both(|provider| provider.call(Read::ReceiverCheckLifetime, contract, data.clone()))
            .await?;
        decode(answers, Read::ReceiverCheckLifetime, |bytes| {
            abi::ICheckout::RECEIVER_CHECK_LIFETIMECall::abi_decode_returns_validate(bytes)
        })
    }

    /// `hashReceiverCheck(orderId, receiver, checkedAt)` of the deployment's checkout contract, for
    /// the order id and the receiver of `terms`, as the contract takes them from the terms it pays.
    pub async fn hash_receiver_check(
        &self,
        deployment: &CheckoutDeployment,
        terms: &OrderTerms,
        checked_at: CheckedAt,
    ) -> Result<Both<B256>, ProviderFailed> {
        let call = abi::ICheckout::hashReceiverCheckCall {
            orderId: terms.order_id.to_bytes16(),
            receiver: terms.receiver.get(),
            checkedAt: checked_at.unix_seconds(),
        };
        let data = call.abi_encode();
        let contract = deployment.contract;
        let answers = self
            .both(|provider| provider.call(Read::HashReceiverCheck, contract, data.clone()))
            .await?;
        decode(answers, Read::HashReceiverCheck, |bytes| {
            abi::ICheckout::hashReceiverCheckCall::abi_decode_returns_validate(bytes)
        })
    }

    /// `keccak256` of the code at `address`.
    pub async fn code_hash(&self, address: Address) -> Result<Both<B256>, ProviderFailed> {
        let code = self.both(|provider| provider.code(address)).await?;
        Ok(Both {
            primary: keccak256(&code.primary),
            secondary: keccak256(&code.secondary),
        })
    }
}

/// The chain id that the checkout page's node at `node` reports, within `PROVIDER_CALL_TIMEOUT`.
pub async fn page_node_chain_id(node: Url) -> Result<u64, CallFailure> {
    let client = RpcClient::new_http(node);
    let id: U64 = tokio::time::timeout(
        PROVIDER_CALL_TIMEOUT,
        client.request("eth_chainId", json!([])),
    )
    .await
    .map_err(|_| CallFailure::TimedOut)?
    .map_err(|error| CallFailure::of(&error))?;
    Ok(id.to())
}

/// Decodes each provider's answer. An answer that is not exactly one 32-byte word, such as the
/// empty answer of an address without code or the right word with bytes after it, or that does
/// not decode as the function's return value, fails that provider.
fn decode<T>(
    answers: Both<Bytes>,
    read: Read,
    decode: impl Fn(&[u8]) -> Result<T, alloy_sol_types::Error>,
) -> Result<Both<T>, ProviderFailed> {
    let one = |provider, bytes: &Bytes| {
        let failed = ProviderFailed {
            provider,
            read,
            failure: CallFailure::BadAnswer,
        };
        if bytes.len() != ANSWER_LEN {
            return Err(failed);
        }
        decode(bytes).map_err(|_| failed)
    };
    Ok(Both {
        primary: one(ProviderName::Primary, &answers.primary)?,
        secondary: one(ProviderName::Secondary, &answers.secondary)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bytes each short answer of the test is made of.
    const FILLS: [u8; 3] = [0x00, 0x01, 0xff];

    /// Whether a read's decoder takes an answer.
    type Decodes = fn(&[u8]) -> bool;

    /// Each read's decoder fails on every answer shorter than one word: the ABI decoder takes a
    /// whole word before it reads any byte of it. For a short answer the length check in `decode`
    /// gives the provider the same failure, `BadAnswer`, that the decoder would.
    #[test]
    fn every_answer_shorter_than_one_word_fails_to_decode() {
        // The decoders each read of `Providers` calls.
        let decoders: [(&str, Decodes); 6] = [
            ("decimals()", |bytes| {
                <abi::Erc20::decimalsCall as SolCall>::abi_decode_returns_validate(bytes).is_ok()
            }),
            ("retired()", |bytes| {
                <abi::ICheckout::retiredCall as SolCall>::abi_decode_returns_validate(bytes).is_ok()
            }),
            ("SIGNER()", |bytes| {
                <abi::ICheckout::SIGNERCall as SolCall>::abi_decode_returns_validate(bytes).is_ok()
            }),
            ("hashOrderTerms(probe)", |bytes| {
                <abi::ICheckout::hashOrderTermsCall as SolCall>::abi_decode_returns_validate(bytes)
                    .is_ok()
            }),
            ("RECEIVER_CHECK_LIFETIME()", |bytes| {
                <abi::ICheckout::RECEIVER_CHECK_LIFETIMECall as SolCall>::abi_decode_returns_validate(
                    bytes,
                )
                .is_ok()
            }),
            ("hashReceiverCheck(probe)", |bytes| {
                <abi::ICheckout::hashReceiverCheckCall as SolCall>::abi_decode_returns_validate(
                    bytes,
                )
                .is_ok()
            }),
        ];
        for (read, decodes) in decoders {
            for len in 0..ANSWER_LEN {
                for fill in FILLS {
                    assert!(
                        !decodes(&vec![fill; len]),
                        "{read} decodes {len} bytes of {fill:#04x}"
                    );
                }
            }
        }
    }
}
