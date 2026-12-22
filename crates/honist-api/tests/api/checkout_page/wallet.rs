//! The test wallet: the EIP-1193 provider a test puts into the page, and the Rust side that
//! answers it. The page's provider hands every request to a DevTools binding; `TestWallet`
//! records it, answers as the test told it to, and forwards what moves money to anvil's unlocked
//! account of the payer, as a real wallet would sign and send it. A test can hold a method's
//! requests, as a wallet popup the user leaves open, and change the world before it lets them go.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use alloy_primitives::{Address, hex};
use alloy_sol_types::SolCall;
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use url::Url;

use super::chain::abi::ICheckout::payWithPermitCall;
use crate::anvil::Anvil;
use crate::support::{CHAIN, CONTRACT};

/// The binding the page's provider calls with each request.
pub const BINDING: &str = "honistWallet";
/// The function of the provider script that makes a provider answered by the test wallet, for a
/// wallet id: WalletConnect's stand-in file sends its session requests through it.
pub const TEST_PROVIDER: &str = "honistTestProvider";

/// EIP-1193: the user rejected the request.
pub const USER_REJECTED: i64 = 4001;
/// EIP-1193: the provider does not support the method.
pub const UNSUPPORTED_METHOD: i64 = 4200;
/// EIP-5792: the wallet cannot run the calls atomically.
pub const ATOMICITY_NOT_SUPPORTED: i64 = 5760;
/// EIP-5792: the wallet could run the calls atomically after an account upgrade, and the user
/// declined the upgrade.
pub const ATOMIC_UPGRADE_REJECTED: i64 = 5750;
/// EIP-5792: `wallet_getCallsStatus` was asked about an id the wallet never gave.
const UNKNOWN_BUNDLE: i64 = 5730;
/// EIP-5792: the status of a batch confirmed on chain, and of one that reverted in full.
const CALLS_CONFIRMED: u64 = 200;
const CALLS_REVERTED: u64 = 500;
/// EIP-5792: the status of a batch that failed off chain, which the wallet never sent.
const CALLS_FAILED_OFF_CHAIN: u64 = 400;
/// The id the wallet answers for a batch it fails off chain: no transaction has it.
const OFF_CHAIN_BATCH: &str = "0x00000000000000000000000000000000000000000000000000000000000ff0ff";
/// EIP-5792: the version of the answers to `wallet_getCallsStatus`.
const SEND_CALLS_VERSION: &str = "2.0.0";
/// The hash the wallet answers for an approval it replaced or dropped: no transaction has it.
const UNKNOWN_HASH: &str = "0x00000000000000000000000000000000000000000000000000000000000a11ce";
/// EIP-3326 as wallets answer it: the chain is not one the wallet has.
const UNRECOGNIZED_CHAIN: i64 = 4902;
/// JSON-RPC 2.0: an internal error, which a wallet gives when anvil refused a transaction.
const INTERNAL_ERROR: i64 = -32603;
/// anvil mines a sent transaction a moment after it answers, so the receipt is asked for again.
const RECEIPT_PAUSE: Duration = Duration::from_millis(10);
/// How often a test looks whether the page's request has reached the wallet, and how long it
/// waits for it: as long as it waits for one of the page's states.
const REQUEST_PAUSE: Duration = Duration::from_millis(50);
const REQUEST_TIMEOUT: Duration = super::browser::WAIT_TIMEOUT;

/// One wallet in the page: its EIP-6963 id and name.
#[derive(Clone, Copy, Debug)]
pub struct Announced {
    pub uuid: &'static str,
    pub name: &'static str,
}

/// The wallets a page test announces by default: one.
pub const ONE_WALLET: [Announced; 1] = [Announced {
    uuid: "6a7c1c33-8f0e-4b8e-9c55-2c7d3f1f0a01",
    name: "Test wallet",
}];

/// The provider the page gets: each wallet announced through EIP-6963 and, when `fallback` is
/// set, a provider at `window.ethereum`. It runs before the page's own scripts.
pub fn provider_script(wallets: &[Announced], fallback: bool) -> String {
    let wallets: Vec<Value> = wallets
        .iter()
        .map(|wallet| json!({"uuid": wallet.uuid, "name": wallet.name}))
        .collect();
    format!(
        r#"(() => {{
  const pending = new Map();
  let next = 0;
  window.honistWalletAnswer = (id, result, error) => {{
    const waiting = pending.get(id);
    pending.delete(id);
    if (error) waiting.reject(Object.assign(new Error(error.message), {{ code: error.code }}));
    else waiting.resolve(result);
  }};
  const provider = (wallet) => Object.freeze({{
    request: ({{ method, params }}) => new Promise((resolve, reject) => {{
      const id = ++next;
      pending.set(id, {{ resolve, reject }});
      window.{BINDING}(JSON.stringify({{ id, wallet, method, params: params ?? [] }}));
    }}),
    on() {{}},
    removeListener() {{}},
  }});
  const details = {wallets}.map((info) => Object.freeze({{
    info: Object.freeze({{ ...info, icon: "data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg'/%3E", rdns: "test.honist" }}),
    provider: provider(info.uuid),
  }}));
  const announce = () => details.forEach((detail) =>
    window.dispatchEvent(new CustomEvent("eip6963:announceProvider", {{ detail }})));
  window.addEventListener("eip6963:requestProvider", announce);
  announce();
  if ({fallback}) window.ethereum = provider("window.ethereum");
  // WalletConnect's stand-in file hands its session requests to the test wallet through this.
  window.{TEST_PROVIDER} = provider;
}})();"#,
        wallets = Value::Array(wallets),
    )
}

/// An error a wallet answers with; some wallets give one with no code.
#[derive(Clone, Debug)]
pub struct WalletError {
    pub code: Option<i64>,
    pub message: String,
}

impl WalletError {
    pub fn new(code: i64) -> Self {
        Self {
            code: Some(code),
            message: format!("test wallet error {code}"),
        }
    }

    pub fn without_code() -> Self {
        Self {
            code: None,
            message: "test wallet error with no code".to_owned(),
        }
    }

    /// The error as the provider rejects the page's request with it: no `code` field when it has
    /// none.
    pub fn json(&self) -> Value {
        let mut error = json!({"message": self.message});
        if let Some(code) = self.code {
            error["code"] = json!(code);
        }
        error
    }
}

/// A request that sends a transaction or a batch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Spend {
    Batch,
    /// The exact approval: a transaction to the token.
    Approval,
    /// `payWithPermit` or `pay`: a transaction to the checkout contract.
    Payment,
}

/// The wallet answers its first request of `at` with `error`: after it sent the request and the
/// transaction or the batch landed when `sent`, and having sent nothing when not.
#[derive(Clone, Debug)]
pub struct SpendError {
    pub at: Spend,
    pub error: WalletError,
    pub sent: bool,
}

/// What the wallet does with an approval the page asks it to send.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Approval {
    /// Sends it and answers its hash.
    Send,
    /// Sends it and answers another hash, which no transaction has: the user sped the first
    /// transaction up, and the wallet sent a replacement under a new hash.
    Replace,
    /// Answers a hash and sends nothing: the approval never reaches the chain.
    Drop,
}

/// How the wallet answers. Each `Option<WalletError>` answers that method with the error when
/// set, and does what the method asks when not.
#[derive(Clone, Debug)]
pub struct Behavior {
    /// The chain the wallet is on.
    pub chain: u64,
    /// The zeros the wallet writes between `0x` and the digits of its chain id when it answers
    /// `eth_chainId`.
    pub chain_id_zeros: usize,
    /// Whether `wallet_switchEthereumChain` switches, or answers 4902.
    pub switches: bool,
    pub capabilities: Result<Value, WalletError>,
    pub send_calls: Option<WalletError>,
    pub sign: Option<WalletError>,
    /// Bytes added after the 65 bytes of each permit signature.
    pub extra_signature_bytes: usize,
    /// The anvil account whose key signs the permit, when not the payer's: a smart account whose
    /// owner key signs, so the signature recovers to the owner and not to the account.
    pub sign_as: Option<Address>,
    pub transaction: Option<WalletError>,
    /// Answers every `payWithPermit` with the error, having sent nothing, and `pay` as usual.
    pub pay_with_permit: Option<WalletError>,
    pub approval: Approval,
    /// Taken by the first request it names, so a retry is answered as usual.
    pub spend_error: Option<SpendError>,
    /// Taken by the first transaction to the checkout contract: the wallet sends it with no wait
    /// for its receipt and answers with this error. While anvil's automine is off, the payment
    /// stays pending.
    pub pending_payment_error: Option<WalletError>,
    /// Whether `wallet_getCallsStatus` answers carry `receipts` as one receipt object, which
    /// EIP-5792 allows for an atomic batch, and not no `receipts` at all.
    pub one_status_receipt: bool,
    /// Whether the wallet takes each batch, sends nothing, and reports it failed off chain.
    pub batch_fails_off_chain: bool,
}

impl Default for Behavior {
    fn default() -> Self {
        Self {
            chain: CHAIN.get(),
            chain_id_zeros: 0,
            switches: true,
            capabilities: Ok(atomic("supported")),
            send_calls: None,
            sign: None,
            extra_signature_bytes: 0,
            sign_as: None,
            transaction: None,
            pay_with_permit: None,
            approval: Approval::Send,
            spend_error: None,
            pending_payment_error: None,
            one_status_receipt: false,
            batch_fails_off_chain: false,
        }
    }
}

/// The chain id `chain` as a wallet writes it in answer to `eth_chainId`, with `zeros` zeros
/// between `0x` and its digits.
pub fn chain_id_text(chain: u64, zeros: usize) -> String {
    format!("0x{}{chain:x}", "0".repeat(zeros))
}

/// A `wallet_getCapabilities` answer with the `atomic` capability's `status` on `CHAIN`.
pub fn atomic(status: &str) -> Value {
    json!({ format!("{:#x}", CHAIN.get()): {"atomic": {"status": status}} })
}

/// Whether the `eth_sendTransaction` params send `payWithPermit`.
fn pays_with_permit(params: &Value) -> bool {
    params[0]["data"]
        .as_str()
        .is_some_and(|data| data.starts_with(&hex::encode_prefixed(payWithPermitCall::SELECTOR)))
}

/// One request the page made: the wallet it went to, its method, and its params, with the typed
/// data of `eth_signTypedData_v4` parsed from its JSON text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub wallet: String,
    pub method: String,
    pub params: Value,
}

pub struct TestWallet {
    payer: Address,
    node: Url,
    http: reqwest::Client,
    behavior: Mutex<Behavior>,
    requests: Mutex<Vec<Request>>,
    /// Each permit signature the wallet gave, in order.
    signatures: Mutex<Vec<Vec<u8>>>,
    /// The methods whose requests wait until the test releases them.
    holds: Mutex<HashMap<String, Arc<Semaphore>>>,
    /// The methods whose answers wait, after the wallet did what the request asks, until the test
    /// releases them.
    answer_holds: Mutex<HashMap<String, Arc<Semaphore>>>,
    /// The error each method's next request is answered with, once.
    next_errors: Mutex<HashMap<String, WalletError>>,
    /// The EIP-5792 status of each batch, by the id the wallet answered.
    batches: Mutex<HashMap<String, u64>>,
}

impl TestWallet {
    pub fn new(anvil: &Anvil, payer: Address, behavior: Behavior) -> Self {
        Self {
            payer,
            node: anvil.url.clone(),
            http: reqwest::Client::new(),
            behavior: Mutex::new(behavior),
            requests: Mutex::new(Vec::new()),
            signatures: Mutex::new(Vec::new()),
            holds: Mutex::new(HashMap::new()),
            answer_holds: Mutex::new(HashMap::new()),
            next_errors: Mutex::new(HashMap::new()),
            batches: Mutex::new(HashMap::new()),
        }
    }

    /// Answers the next request of `method` with `error`, and the ones after it as usual.
    pub fn fail_next(&self, method: &str, error: WalletError) {
        self.next_errors
            .lock()
            .expect("next errors")
            .insert(method.to_owned(), error);
    }

    /// Takes the behavior's `SpendError` when it names `at`.
    fn spend_error(&self, at: Spend) -> Option<SpendError> {
        let mut behavior = self.behavior.lock().expect("behavior");
        if behavior
            .spend_error
            .as_ref()
            .is_some_and(|failure| failure.at == at)
        {
            behavior.spend_error.take()
        } else {
            None
        }
    }

    /// Takes the behavior's `pending_payment_error`.
    fn pending_payment_error(&self) -> Option<WalletError> {
        self.behavior
            .lock()
            .expect("behavior")
            .pending_payment_error
            .take()
    }

    /// From now on, each request of `method` waits after the wallet recorded it, as a popup the
    /// user leaves open, until `release`.
    pub fn hold(&self, method: &str) {
        self.holds
            .lock()
            .expect("holds")
            .insert(method.to_owned(), Arc::new(Semaphore::new(0)));
    }

    /// Lets every held request of `method` go on, and stops holding it.
    pub fn release(&self, method: &str) {
        if let Some(gate) = self.holds.lock().expect("holds").remove(method) {
            gate.close();
        }
    }

    /// From now on, the wallet does what each request of `method` asks, sends the transaction or
    /// the batch included, and then keeps its answer, as a wallet that never answers the page,
    /// until `release_answer`.
    pub fn hold_answer(&self, method: &str) {
        self.answer_holds
            .lock()
            .expect("answer holds")
            .insert(method.to_owned(), Arc::new(Semaphore::new(0)));
    }

    /// Gives the page every kept answer of `method`, and stops keeping them.
    pub fn release_answer(&self, method: &str) {
        if let Some(gate) = self
            .answer_holds
            .lock()
            .expect("answer holds")
            .remove(method)
        {
            gate.close();
        }
    }

    /// Waits until the page has sent `count` requests of `method`.
    pub async fn requested(&self, method: &str, count: usize) {
        let started = tokio::time::Instant::now();
        loop {
            let sent = self
                .requests()
                .iter()
                .filter(|request| request.method == method)
                .count();
            if sent >= count {
                return;
            }
            assert!(
                started.elapsed() < REQUEST_TIMEOUT,
                "the page sent the wallet {sent} {method} requests, not {count}, in \
                 {REQUEST_TIMEOUT:?}"
            );
            tokio::time::sleep(REQUEST_PAUSE).await;
        }
    }

    /// Moves the wallet to `chain`, as a user does in the wallet's own window.
    pub fn set_chain(&self, chain: u64) {
        self.behavior.lock().expect("behavior").chain = chain;
    }

    /// Has the key of `account` sign each permit from now on.
    pub fn set_sign_as(&self, account: Address) {
        self.behavior.lock().expect("behavior").sign_as = Some(account);
    }

    /// The id the wallet answered for each batch it ran.
    pub fn batch_ids(&self) -> Vec<String> {
        self.batches
            .lock()
            .expect("batches")
            .keys()
            .cloned()
            .collect()
    }

    pub fn requests(&self) -> Vec<Request> {
        self.requests.lock().expect("requests").clone()
    }

    pub fn signatures(&self) -> Vec<Vec<u8>> {
        self.signatures.lock().expect("signatures").clone()
    }

    /// Answers one request of the page: its result, or the error to reject it with.
    pub async fn answer(
        &self,
        wallet: &str,
        method: &str,
        params: Value,
    ) -> Result<Value, WalletError> {
        let mut recorded = params.clone();
        if method == "eth_signTypedData_v4"
            && let Some(text) = params.get(1).and_then(Value::as_str)
        {
            recorded[1] = serde_json::from_str(text).unwrap_or(Value::Null);
        }
        self.requests.lock().expect("requests").push(Request {
            wallet: wallet.to_owned(),
            method: method.to_owned(),
            params: recorded,
        });
        let hold = self.holds.lock().expect("holds").get(method).cloned();
        if let Some(gate) = hold {
            // `release` closes the gate, which ends the wait.
            let _ = gate.acquire().await;
        }
        let answer = self.act(method, params).await;
        let held = self
            .answer_holds
            .lock()
            .expect("answer holds")
            .get(method)
            .cloned();
        if let Some(gate) = held {
            // `release_answer` closes the gate, which ends the wait.
            let _ = gate.acquire().await;
        }
        answer
    }

    /// Does what one request of the page asks, and gives its result or its error.
    async fn act(&self, method: &str, params: Value) -> Result<Value, WalletError> {
        let next_error = self.next_errors.lock().expect("next errors").remove(method);
        if let Some(error) = next_error {
            return Err(error);
        }
        let behavior = self.behavior.lock().expect("behavior").clone();
        let payer = format!("{:#x}", self.payer);
        match method {
            "eth_requestAccounts" | "eth_accounts" => Ok(json!([payer])),
            // Base Account's connect request, which its window answers with the account.
            "wallet_connect" => Ok(json!({"accounts": [{"address": payer, "capabilities": {}}]})),
            "personal_sign" => self.node("personal_sign", params).await,
            "eth_chainId" => Ok(json!(chain_id_text(
                behavior.chain,
                behavior.chain_id_zeros
            ))),
            "wallet_switchEthereumChain" => {
                if !behavior.switches {
                    return Err(WalletError::new(UNRECOGNIZED_CHAIN));
                }
                let chain = params[0]["chainId"].as_str().unwrap_or_default();
                let chain = u64::from_str_radix(chain.trim_start_matches("0x"), 16)
                    .map_err(|_| WalletError::new(INTERNAL_ERROR))?;
                self.behavior.lock().expect("behavior").chain = chain;
                Ok(Value::Null)
            }
            "wallet_getCapabilities" => behavior.capabilities,
            "wallet_sendCalls" => match behavior.send_calls {
                Some(error) => Err(error),
                None if behavior.batch_fails_off_chain => {
                    self.batches
                        .lock()
                        .expect("batches")
                        .insert(OFF_CHAIN_BATCH.to_owned(), CALLS_FAILED_OFF_CHAIN);
                    Ok(json!({"id": OFF_CHAIN_BATCH}))
                }
                None => {
                    let failure = self.spend_error(Spend::Batch);
                    match failure {
                        Some(SpendError {
                            sent: false, error, ..
                        }) => Err(error),
                        // `send_calls` answers once each call is in a block.
                        Some(SpendError { error, .. }) => {
                            self.send_calls(&params[0]).await.and(Err(error))
                        }
                        None => self.send_calls(&params[0]).await,
                    }
                }
            },
            "wallet_getCallsStatus" => {
                let id = params[0].as_str().unwrap_or_default();
                let status = self.batches.lock().expect("batches").get(id).copied();
                let Some(status) = status else {
                    return Err(WalletError::new(UNKNOWN_BUNDLE));
                };
                let mut answer = json!({
                    "version": SEND_CALLS_VERSION,
                    "id": id,
                    "chainId": format!("{:#x}", behavior.chain),
                    "atomic": true,
                    "status": status,
                });
                if behavior.one_status_receipt {
                    // The batch's one transaction, in the newest block: `send_calls` undoes a
                    // batch that reverted, so its own block is no longer on the chain.
                    let block = self
                        .node("eth_getBlockByNumber", json!(["latest", false]))
                        .await?;
                    answer["receipts"] = json!({
                        "logs": [],
                        "status": if status == CALLS_CONFIRMED { "0x1" } else { "0x0" },
                        "blockHash": block["hash"],
                        "blockNumber": block["number"],
                        "gasUsed": "0x1",
                        "transactionHash": id,
                    });
                }
                Ok(answer)
            }
            "eth_signTypedData_v4" => match behavior.sign {
                Some(error) => Err(error),
                None => {
                    let mut params = params;
                    if let Some(account) = behavior.sign_as {
                        params[0] = json!(format!("{account:#x}"));
                    }
                    let signature: String =
                        serde_json::from_value(self.node("eth_signTypedData_v4", params).await?)
                            .map_err(|_| WalletError::new(INTERNAL_ERROR))?;
                    let mut bytes =
                        hex::decode(signature).map_err(|_| WalletError::new(INTERNAL_ERROR))?;
                    bytes.extend(std::iter::repeat_n(0, behavior.extra_signature_bytes));
                    self.signatures
                        .lock()
                        .expect("signatures")
                        .push(bytes.clone());
                    Ok(json!(hex::encode_prefixed(bytes)))
                }
            },
            "eth_sendTransaction" => match behavior.transaction {
                Some(error) => Err(error),
                None => {
                    if let Some(error) = behavior.pay_with_permit
                        && pays_with_permit(&params)
                    {
                        return Err(error);
                    }
                    let approval = params[0]["to"] != json!(format!("{CONTRACT:#x}"));
                    if !approval && let Some(error) = self.pending_payment_error() {
                        self.node("eth_sendTransaction", params).await?;
                        return Err(error);
                    }
                    let failure = self.spend_error(if approval {
                        Spend::Approval
                    } else {
                        Spend::Payment
                    });
                    if let Some(SpendError {
                        sent: false, error, ..
                    }) = failure
                    {
                        return Err(error);
                    }
                    let sent = match (approval, behavior.approval) {
                        (true, Approval::Replace) => {
                            self.node("eth_sendTransaction", params).await?;
                            Ok(json!(UNKNOWN_HASH))
                        }
                        (true, Approval::Drop) => Ok(json!(UNKNOWN_HASH)),
                        (false, _) | (true, Approval::Send) => {
                            self.node("eth_sendTransaction", params).await
                        }
                    };
                    match failure {
                        Some(SpendError { error, .. }) => {
                            self.mined_with_success(&sent?).await?;
                            Err(error)
                        }
                        None => sent,
                    }
                }
            },
            _ => Err(WalletError::new(UNSUPPORTED_METHOD)),
        }
    }

    /// Runs the calls one after another as the payer, and undoes all of them when one reverts,
    /// so the batch is atomic. Answers the batch's id, the hash of the last transaction it sent,
    /// and keeps the batch's status for `wallet_getCallsStatus`: confirmed, or reverted in full.
    async fn send_calls(&self, request: &Value) -> Result<Value, WalletError> {
        let snapshot = self.node("evm_snapshot", json!([])).await?;
        let mut id = String::new();
        let mut status = CALLS_CONFIRMED;
        for call in request["calls"].as_array().cloned().unwrap_or_default() {
            let mut transaction = call.clone();
            transaction["from"] = request["from"].clone();
            let hash = match self.node("eth_sendTransaction", json!([transaction])).await {
                Ok(hash) => hash,
                Err(error) => {
                    self.node("evm_revert", json!([snapshot])).await?;
                    return Err(error);
                }
            };
            hash.as_str().unwrap_or_default().clone_into(&mut id);
            if !self.mined_with_success(&hash).await? {
                self.node("evm_revert", json!([snapshot])).await?;
                status = CALLS_REVERTED;
                break;
            }
        }
        self.batches
            .lock()
            .expect("batches")
            .insert(id.clone(), status);
        Ok(json!({"id": id}))
    }

    async fn mined_with_success(&self, hash: &Value) -> Result<bool, WalletError> {
        loop {
            let receipt = self
                .node("eth_getTransactionReceipt", json!([hash]))
                .await?;
            if !receipt.is_null() {
                return Ok(receipt["status"] == json!("0x1"));
            }
            tokio::time::sleep(RECEIPT_PAUSE).await;
        }
    }

    /// One call to anvil: its result, or its error as the wallet's error.
    async fn node(&self, method: &str, params: Value) -> Result<Value, WalletError> {
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let bytes = self
            .http
            .post(self.node.clone())
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_err(|_| WalletError::new(INTERNAL_ERROR))?
            .bytes()
            .await
            .map_err(|_| WalletError::new(INTERNAL_ERROR))?;
        let answer: Value =
            serde_json::from_slice(&bytes).map_err(|_| WalletError::new(INTERNAL_ERROR))?;
        match answer.get("error") {
            Some(error) => Err(WalletError {
                code: Some(INTERNAL_ERROR),
                message: error["message"].as_str().unwrap_or_default().to_owned(),
            }),
            None => Ok(answer["result"].clone()),
        }
    }
}
