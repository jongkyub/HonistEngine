//! The two node providers a wallet proof reads the chain through. Each read goes to both, and the
//! proof takes an answer only when both give it. A provider URL carries the provider's API key in
//! its path or query, so no error, reply, or `Debug` output of this module holds any part of a
//! URL, and no event this crate emits does: a failed read is logged by the provider's name and
//! the kind of failure only.
//!
//! The HTTP transport, `alloy-transport-http`, opens a span at debug level that carries the URL,
//! and a subscriber that takes that target at debug level writes the URL beside every event inside
//! the span. This module cannot change that span. Its guard is the engine binary's subscriber,
//! which must cap the targets `alloy_transport_http` and `hyper_util` at info level.

use std::fmt;
use std::time::Duration;

use alloy_primitives::{Address, Bytes, U64, hex};
use alloy_rpc_client::RpcClient;
use alloy_transport::TransportError;
use serde::Serialize;
use url::{Host, Url};

use super::ProofError;

/// How long a provider has to answer one read.
pub const PROVIDER_CALL_TIMEOUT: Duration = Duration::from_secs(2);
/// The JSON-RPC error code of a call that reverted (EIP-1474 and geth).
const REVERTED_CODE: i64 = 3;
/// The message nodes give a revert under another code.
const REVERTED_MESSAGE: &str = "execution reverted";
/// The block a call runs on.
const LATEST: &str = "latest";
/// How many of an answer's first bytes a log line shows. A wallet contract may return any number
/// of bytes, and a valid answer is one 32-byte word, so this shows every valid answer whole.
const LOGGED_ANSWER_BYTES: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderName {
    Primary,
    Secondary,
}

impl fmt::Display for ProviderName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Primary => "primary",
            Self::Secondary => "secondary",
        })
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("the primary and the secondary provider have one scheme, host, and port")]
pub struct SameOrigin;

/// The scheme, the host, and the port of `url`, with the scheme's default port when the URL names
/// none. Two providers differ in these. A path, a query, a fragment, or a user name does not make
/// another provider: one provider reached with two API keys on one host is still one provider.
fn origin(url: &Url) -> (&str, Option<Host<&str>>, Option<u16>) {
    (url.scheme(), url.host(), url.port_or_known_default())
}

/// The JSON-RPC endpoints of the two node providers, `RPC_URL_PRIMARY` and `RPC_URL_SECONDARY` in
/// the deployment settings. Its `Debug` output shows neither URL.
#[derive(Clone)]
pub struct Providers {
    primary: Node,
    secondary: Node,
}

impl fmt::Debug for Providers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Providers").finish_non_exhaustive()
    }
}

/// What a call's run gave: the bytes it returned, or a revert.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum CallAnswer {
    Returned(Bytes),
    Reverted,
}

impl CallAnswer {
    /// The answer as a log line shows it: its length and at most `LOGGED_ANSWER_BYTES` of its
    /// first bytes, as hex.
    fn logged(&self) -> String {
        match self {
            Self::Returned(bytes) => {
                let shown = &bytes[..bytes.len().min(LOGGED_ANSWER_BYTES)];
                format!("{} bytes, {}", bytes.len(), hex::encode_prefixed(shown))
            }
            Self::Reverted => "reverted".to_owned(),
        }
    }
}

impl Providers {
    /// Refuses two endpoints of one origin: one provider read twice is not two providers that
    /// agree.
    pub fn new(primary: Url, secondary: Url) -> Result<Self, SameOrigin> {
        if origin(&primary) == origin(&secondary) {
            return Err(SameOrigin);
        }
        Ok(Self {
            primary: Node::new(ProviderName::Primary, primary),
            secondary: Node::new(ProviderName::Secondary, secondary),
        })
    }

    /// Runs one `eth_call` on the newest block of chain `chain_id` through both providers at
    /// once: to `to`, or, with no `to`, as the init code of a contract that is never deployed.
    /// Each provider must be on chain `chain_id` and answer within `PROVIDER_CALL_TIMEOUT`, and
    /// both must give the same answer.
    pub(super) async fn call(
        &self,
        chain_id: u64,
        to: Option<Address>,
        data: Bytes,
    ) -> Result<CallAnswer, ProofError> {
        let request = CallRequest { to, data };
        let (primary, secondary) = tokio::join!(
            self.primary.call(chain_id, &request),
            self.secondary.call(chain_id, &request)
        );
        let (primary, secondary) = (primary?, secondary?);
        if primary != secondary {
            tracing::warn!(
                primary = %primary.logged(),
                secondary = %secondary.logged(),
                "the node providers gave two answers to one wallet proof call"
            );
            return Err(ProofError::ProvidersDisagree);
        }
        Ok(primary)
    }
}

#[derive(Clone, Debug, Serialize)]
struct CallRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    to: Option<Address>,
    data: Bytes,
}

#[derive(Clone)]
struct Node {
    name: ProviderName,
    client: RpcClient,
}

/// Why a provider gave no answer, without any text of the provider's.
#[derive(Debug)]
enum Failure {
    TimedOut,
    /// No answer reached the engine, the answer did not parse, or the provider answered the read
    /// with an error that is not a revert.
    NoAnswer,
}

impl Node {
    fn new(name: ProviderName, url: Url) -> Self {
        Self {
            name,
            client: RpcClient::new_http(url),
        }
    }

    async fn call(&self, chain_id: u64, request: &CallRequest) -> Result<CallAnswer, ProofError> {
        let read = tokio::time::timeout(PROVIDER_CALL_TIMEOUT, self.read(request))
            .await
            .unwrap_or(Err(Failure::TimedOut));
        match read {
            Ok((id, answer)) if id == chain_id => return Ok(answer),
            Ok((id, _)) => tracing::error!(
                provider = %self.name,
                provider_chain_id = id,
                chain_id,
                "a node provider is on another chain than the wallet proof's message"
            ),
            Err(failure) => tracing::warn!(
                provider = %self.name,
                ?failure,
                "a node provider gave no answer to a wallet proof call"
            ),
        }
        Err(ProofError::ProviderUnavailable(self.name))
    }

    /// The provider's chain id and the call's answer, read in one batch.
    async fn read(&self, request: &CallRequest) -> Result<(u64, CallAnswer), Failure> {
        let mut batch = self.client.new_batch();
        let chain_id = batch
            .add_call::<_, U64>("eth_chainId", &[(); 0])
            .map_err(|_| Failure::NoAnswer)?;
        let answer = batch
            .add_call::<_, Bytes>("eth_call", &(request, LATEST))
            .map_err(|_| Failure::NoAnswer)?;
        batch.send().await.map_err(|_| Failure::NoAnswer)?;
        let chain_id = chain_id.await.map_err(|_| Failure::NoAnswer)?;
        let answer = match answer.await {
            Ok(bytes) => CallAnswer::Returned(bytes),
            Err(error) if reverted(&error) => CallAnswer::Reverted,
            Err(_) => return Err(Failure::NoAnswer),
        };
        Ok((chain_id.to(), answer))
    }
}

/// Whether the provider answered that the call reverted.
fn reverted(error: &TransportError) -> bool {
    error.as_error_resp().is_some_and(|payload| {
        payload.code == REVERTED_CODE || payload.message.starts_with(REVERTED_MESSAGE)
    })
}
