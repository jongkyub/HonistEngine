//! A JSON-RPC proxy in front of anvil, one per provider, so the engine under test reaches its
//! providers over HTTP as in production while a test changes, drops, delays, or fails their
//! answers.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use alloy_sol_types::SolCall;
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use url::Url;

use super::checkout::abi::{Erc20, ICheckout};

/// Changes one answer object of a call: the method, its params, and the answer object.
pub type Rewrite = Arc<dyn Fn(&str, &Value, &mut Value) + Send + Sync>;

/// Picks the fault of a call from its method and params, or none for a call the proxy forwards.
pub type Chooser = Arc<dyn Fn(&str, &Value) -> Option<Fault> + Send + Sync>;

/// The code of the JSON-RPC error answer a faulty provider gives: a server error.
const ERROR_ANSWER_CODE: i64 = -32000;

#[derive(Clone)]
pub enum Behavior {
    /// Forwards every request and answer unchanged.
    Pass,
    /// Forwards every request and changes each answer object of the answer.
    Rewrite(Rewrite),
    /// Gives the fault the chooser picks for a call, and forwards every other call.
    Faulty(Chooser),
}

/// What a faulty provider does instead of forwarding a call.
#[derive(Clone, Copy, Debug)]
pub enum Fault {
    /// Closes the connection without an answer.
    Drop,
    /// Answers with this HTTP status and a body that is not JSON-RPC.
    Status(StatusCode),
    /// Answers with a JSON-RPC error object.
    ErrorAnswer,
    /// Waits this long before it forwards.
    Delay(Duration),
}

/// One read the start checks make through a provider, as a test picks it out of the calls a proxy
/// forwards.
#[derive(Clone, Copy, Debug)]
pub enum Read {
    ChainId,
    BlockNumber,
    Decimals,
    Retired,
    Signer,
    Digest,
    ReceiverCheckLifetime,
    ReceiverCheckDigest,
    Code,
    /// The `eth_getLogs` request over a block range of the start check `log_window`.
    LogWindow,
}

impl Read {
    /// The check a start refuses with when a provider fails this read or answers it wrong.
    pub fn check(self) -> &'static str {
        match self {
            Self::ChainId => "chain_id",
            Self::BlockNumber => "contract_deployed_block",
            Self::Decimals => "token_decimals",
            Self::Retired => "contract_retired",
            Self::Signer => "contract_signer",
            Self::Digest => "contract_terms_digest",
            Self::ReceiverCheckLifetime => "contract_receiver_check_lifetime",
            Self::ReceiverCheckDigest => "contract_receiver_check_digest",
            Self::Code => "contract_code_hash",
            Self::LogWindow => "log_window",
        }
    }

    /// The selector of an `eth_call` read.
    pub fn selector(self) -> Option<[u8; 4]> {
        match self {
            Self::Decimals => Some(Erc20::decimalsCall::SELECTOR),
            Self::Retired => Some(ICheckout::retiredCall::SELECTOR),
            Self::Signer => Some(ICheckout::SIGNERCall::SELECTOR),
            Self::Digest => Some(ICheckout::hashOrderTermsCall::SELECTOR),
            Self::ReceiverCheckLifetime => Some(ICheckout::RECEIVER_CHECK_LIFETIMECall::SELECTOR),
            Self::ReceiverCheckDigest => Some(ICheckout::hashReceiverCheckCall::SELECTOR),
            Self::ChainId | Self::BlockNumber | Self::Code | Self::LogWindow => None,
        }
    }

    /// Whether a call of `method` with `params` is this read.
    pub fn is(self, method: &str, params: &Value) -> bool {
        match self {
            Self::ChainId => method == "eth_chainId",
            Self::BlockNumber => method == "eth_blockNumber",
            Self::Code => method == "eth_getCode",
            Self::LogWindow => method == "eth_getLogs" && params[0].get("fromBlock").is_some(),
            Self::Decimals
            | Self::Retired
            | Self::Signer
            | Self::Digest
            | Self::ReceiverCheckLifetime
            | Self::ReceiverCheckDigest => {
                method == "eth_call"
                    && self
                        .selector()
                        .is_some_and(|selector| calls(params, selector))
            }
        }
    }
}

/// Whether the call data of an `eth_call`'s params starts with `selector`.
fn calls(params: &Value, selector: [u8; 4]) -> bool {
    let prefix = format!("0x{}", alloy_primitives::hex::encode(selector));
    params[0]["data"]
        .as_str()
        .or_else(|| params[0]["input"].as_str())
        .unwrap_or_default()
        .starts_with(&prefix)
}

pub struct Proxy {
    pub port: u16,
    behavior: Arc<Mutex<Behavior>>,
}

#[derive(Debug, thiserror::Error)]
#[error("the proxy dropped the answer")]
struct Dropped;

#[derive(Clone)]
struct Shared {
    behavior: Arc<Mutex<Behavior>>,
    client: reqwest::Client,
    upstream: Url,
}

impl Proxy {
    pub async fn start(upstream: Url) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("address").port();
        let shared = Shared {
            behavior: Arc::new(Mutex::new(Behavior::Pass)),
            client: reqwest::Client::new(),
            upstream,
        };
        let proxy = Self {
            port,
            behavior: Arc::clone(&shared.behavior),
        };
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let shared = shared.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |request| forward(request, shared.clone()));
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        proxy
    }

    pub fn set(&self, behavior: Behavior) {
        *self.behavior.lock().expect("behavior") = behavior;
    }

    /// Changes the `result` of each answer to a call of `method` that has one.
    pub fn rewrite(
        &self,
        method: &'static str,
        rewrite: impl Fn(&Value, &mut Value) + Send + Sync + 'static,
    ) {
        self.set(Behavior::Rewrite(Arc::new(
            move |called, params, answer| {
                if called == method
                    && let Some(result) = answer.get_mut("result")
                {
                    rewrite(params, result);
                }
            },
        )));
    }

    /// Changes the result of each `eth_call` whose call data starts with `selector`.
    pub fn rewrite_call(
        &self,
        selector: [u8; 4],
        rewrite: impl Fn(&mut Value) + Send + Sync + 'static,
    ) {
        self.rewrite("eth_call", move |params, result| {
            if calls(params, selector) {
                rewrite(result);
            }
        });
    }

    /// Changes the result of each answer to `read`.
    pub fn rewrite_read(&self, read: Read, rewrite: impl Fn(&mut Value) + Send + Sync + 'static) {
        self.set(Behavior::Rewrite(Arc::new(
            move |method, params, answer| {
                if read.is(method, params)
                    && let Some(result) = answer.get_mut("result")
                {
                    rewrite(result);
                }
            },
        )));
    }

    /// Gives `fault` to each call of `read`, and forwards every other call.
    pub fn fail(&self, read: Read, fault: Fault) {
        self.set(Behavior::Faulty(Arc::new(move |method, params| {
            read.is(method, params).then_some(fault)
        })));
    }
}

async fn forward(
    request: Request<Incoming>,
    shared: Shared,
) -> Result<Response<Full<Bytes>>, Dropped> {
    let body = request
        .into_body()
        .collect()
        .await
        .map_err(|_| Dropped)?
        .to_bytes();
    let mut sent: Value = serde_json::from_slice(&body).expect("request json");
    let behavior = shared.behavior.lock().expect("behavior").clone();
    match &behavior {
        Behavior::Faulty(choose) => {
            let method = sent["method"].as_str().unwrap_or_default();
            match choose(method, &sent["params"]) {
                Some(Fault::Drop) => return Err(Dropped),
                Some(Fault::Status(status)) => {
                    return Ok(Response::builder()
                        .status(status)
                        .body(Full::new(Bytes::from_static(b"fault")))
                        .expect("response"));
                }
                Some(Fault::ErrorAnswer) => {
                    let answer = json!({
                        "jsonrpc": "2.0",
                        "id": sent["id"],
                        "error": {"code": ERROR_ANSWER_CODE, "message": "fault"},
                    });
                    return Ok(json_response(Bytes::from(answer.to_string())));
                }
                Some(Fault::Delay(delay)) => tokio::time::sleep(delay).await,
                None => {}
            }
        }
        Behavior::Pass | Behavior::Rewrite(_) => {}
    }
    let answer = shared
        .client
        .post(shared.upstream)
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await
        .map_err(|_| Dropped)?
        .bytes()
        .await
        .map_err(|_| Dropped)?;
    let answer = match &behavior {
        Behavior::Rewrite(rewrite) => {
            let mut answer: Value = serde_json::from_slice(&answer).expect("answer json");
            rewrite_answer(&mut sent, &mut answer, rewrite);
            Bytes::from(answer.to_string())
        }
        Behavior::Pass | Behavior::Faulty(_) => answer,
    };
    Ok(json_response(answer))
}

fn json_response(body: Bytes) -> Response<Full<Bytes>> {
    Response::builder()
        .header("content-type", "application/json")
        .body(Full::new(body))
        .expect("response")
}

/// Each call of a single request or a batch request.
fn calls_of(request: &mut Value) -> Vec<&mut Value> {
    if request.is_array() {
        request.as_array_mut().expect("batch").iter_mut().collect()
    } else {
        vec![request]
    }
}

/// Applies `rewrite` to each answer object of a single answer or a batch answer, matched to its
/// call by id.
fn rewrite_answer(request: &mut Value, answer: &mut Value, rewrite: &Rewrite) {
    let calls = calls_of(request);
    for answer in calls_of(answer) {
        let Some(call) = calls.iter().find(|call| call["id"] == answer["id"]) else {
            continue;
        };
        let method = call["method"].as_str().unwrap_or_default();
        rewrite(method, &call["params"], answer);
    }
}
