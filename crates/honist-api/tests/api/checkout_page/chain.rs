//! anvil with the real checkout contract (`contracts/src/Checkout.sol`, signer `SIGNER`, at
//! `CONTRACT`) and the test token (`tests/contracts/TestUsdc.sol`), both compiled by forge once
//! per test process into a folder of that process's own. Each mined block is one second after the
//! one before, whatever the host's clock says, so a receiver check's age on the chain depends only
//! on the blocks a test mines.

use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;

use alloy_primitives::{Address, B256, Bytes, U256, hex};
use alloy_sol_types::{SolCall, SolEvent, SolValue, sol};
use honist_checkout::{
    Amount, CheckedAt, Deadline, OrderId, OrderTerms, TokenAddress, WalletAddress,
};
use honist_keys::{KeySource, Secret, open_order_signer};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::anvil::{Anvil, quantity};
use crate::chain::forge_build;
use crate::support::{CHAIN, CONTRACT, DEPLOYMENT, SIGNER, SIGNER_KEY};

pub mod abi {
    // The path is relative to this crate's manifest directory.
    alloy_sol_types::sol!("../../contracts/src/ICheckout.sol");
}

sol! {
    function mint(address to, uint256 value) external;
    function setPaused(bool value) external;
    function setBlacklisted(address account, bool value) external;
    function setDomainName(string value) external;
    function approve(address spender, uint256 value) external returns (bool);
    function allowance(address owner, address spender) external view returns (uint256);
    function balanceOf(address account) external view returns (uint256);
    function nonces(address owner) external view returns (uint256);
}

const CHECKOUT_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../contracts");
const CHECKOUT_SOURCE: &str = "src/Checkout.sol";
const CHECKOUT_ARTIFACT: &str = "Checkout.sol/Checkout.json";
const TOKEN_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/contracts");
const TOKEN_ARTIFACT: &str = "TestUsdc.sol/TestUsdc.json";
/// anvil's finalized block plays no part in a checkout page test.
const SLOTS_IN_AN_EPOCH: u64 = 32;
/// anvil's accounts by role: the first deploys the contracts (and is `SIGNER`), the fourth pays.
const DEPLOYER: usize = 0;
const PAYER: usize = 3;
/// USDC's name and version on Base Sepolia (docs/checkout-contract.md, appendix).
pub const TOKEN_NAME: &str = "USDC";
pub const TOKEN_VERSION: &str = "2";
/// The gas limit of a transaction sent with no estimate: about three times the 170,278 gas of
/// the costliest pay call (docs/checkout-contract.md, appendix).
const GAS_LIMIT: u64 = 500_000;
/// The seconds between two mined blocks' times: Base's block time is 2 seconds, and one keeps
/// the chain time a test spends small.
const BLOCK_INTERVAL_SECONDS: u64 = 1;

/// The receiver check of `terms` dated `checked_at`, signed with `SIGNER_KEY` for `DEPLOYMENT` as
/// the engine signs it.
pub async fn sign_receiver_check(terms: &abi::ICheckout::OrderTerms, checked_at: u64) -> Bytes {
    let signer = open_order_signer(
        KeySource::PlainKey(Secret::new(SIGNER_KEY.to_owned())),
        DEPLOYMENT,
    )
    .await
    .expect("open the test signer");
    let terms = OrderTerms {
        order_id: OrderId::from_uuid(Uuid::from_bytes(terms.orderId.0)),
        token: TokenAddress::new(terms.token).expect("token"),
        amount: Amount::new(terms.amount).expect("amount"),
        receiver: WalletAddress::new(terms.receiver).expect("receiver"),
        deadline: Deadline::from_unix_seconds(terms.deadline),
    };
    let signature = signer
        .sign_receiver_check(&terms, CheckedAt::from_unix_seconds(checked_at))
        .await
        .expect("receiver check");
    Bytes::from(signature.to_vec())
}

struct InitCode {
    checkout: Vec<u8>,
    token: Vec<u8>,
}

static INIT_CODE: OnceLock<InitCode> = OnceLock::new();

fn init_code() -> &'static InitCode {
    INIT_CODE.get_or_init(|| {
        let build = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("honist-api-checkout-{}", std::process::id()));
        let output = Command::new("forge")
            .current_dir(CHECKOUT_DIR)
            .args(["build", "--no-lint", "--out"])
            .arg(build.join("out"))
            .arg("--cache-path")
            .arg(build.join("cache"))
            .arg(CHECKOUT_SOURCE)
            .output()
            .expect("run forge (Foundry 1.10.1 on PATH)");
        assert!(
            output.status.success(),
            "forge build failed (run `just setup` when contracts/dependencies is missing):\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let json: Value = serde_json::from_slice(
            &std::fs::read(build.join("out").join(CHECKOUT_ARTIFACT)).expect("artifact"),
        )
        .expect("artifact json");
        let checkout = hex::decode(json["bytecode"]["object"].as_str().expect("bytecode"))
            .expect("bytecode hex");
        std::fs::remove_dir_all(&build).expect("remove the build folder");
        let token = forge_build(TOKEN_DIR, "checkout-token", &[TOKEN_ARTIFACT])
            .pop()
            .expect("token");
        InitCode { checkout, token }
    })
}

/// anvil on `CHAIN` with the checkout contract at `CONTRACT` and a test token.
pub struct Chain {
    pub anvil: Anvil,
    pub token: Address,
    pub payer: Address,
}

impl Chain {
    /// Starts anvil and deploys the checkout contract first, so anvil's first account deploys it
    /// at nonce 0, the address `CONTRACT`, and then the token with `symbol`.
    pub async fn start(symbol: &str) -> Self {
        let anvil = Anvil::start(CHAIN.get(), SLOTS_IN_AN_EPOCH).await;
        let accounts = anvil.accounts().await;
        assert_eq!(
            accounts[DEPLOYER], SIGNER,
            "anvil's first account is not SIGNER"
        );
        let code = init_code();
        let checkout = [code.checkout.as_slice(), &SIGNER.abi_encode()].concat();
        let (address, _) = anvil.deploy(&checkout).await;
        assert_eq!(
            address, CONTRACT,
            "the checkout contract is not at CONTRACT"
        );
        let token_init = [
            code.token.as_slice(),
            &(TOKEN_NAME, symbol, TOKEN_VERSION).abi_encode_params(),
        ]
        .concat();
        let (token, _) = anvil.deploy(&token_init).await;
        anvil
            .rpc(
                "anvil_setBlockTimestampInterval",
                json!([BLOCK_INTERVAL_SECONDS]),
            )
            .await;
        Self {
            anvil,
            token,
            payer: accounts[PAYER],
        }
    }

    /// Deploys another checkout contract, whose signer is `signer`, from anvil's first account,
    /// and returns its address.
    pub async fn deploy_checkout(&self, signer: Address) -> Address {
        let init = [init_code().checkout.as_slice(), &signer.abi_encode()].concat();
        self.anvil.deploy(&init).await.0
    }

    /// Sends `data` to `to` from anvil's first account and waits until it is mined.
    pub async fn transact(&self, to: Address, data: Vec<u8>) {
        self.anvil
            .send(json!({"to": to.to_string(), "data": hex::encode_prefixed(data)}))
            .await;
    }

    pub async fn mint(&self, to: Address, value: u64) {
        let call = mintCall {
            to,
            value: U256::from(value),
        };
        self.transact(self.token, call.abi_encode()).await;
    }

    pub async fn set_paused(&self) {
        self.transact(self.token, setPausedCall { value: true }.abi_encode())
            .await;
    }

    pub async fn unpause(&self) {
        self.transact(self.token, setPausedCall { value: false }.abi_encode())
            .await;
    }

    /// Turns anvil's mining of each transaction as it arrives off or on. While it is off, a sent
    /// transaction waits for the next mined block.
    pub async fn set_automine(&self, on: bool) {
        self.anvil.rpc("evm_setAutomine", json!([on])).await;
    }

    /// Mines one block.
    pub async fn mine(&self) {
        self.anvil.mine(1).await;
    }

    pub async fn blacklist(&self, account: Address) {
        let call = setBlacklistedCall {
            account,
            value: true,
        };
        self.transact(self.token, call.abi_encode()).await;
    }

    /// Builds the token's permit domain from another name than the one `name()` returns.
    pub async fn set_domain_name(&self, value: &str) {
        let call = setDomainNameCall {
            value: value.to_owned(),
        };
        self.transact(self.token, call.abi_encode()).await;
    }

    /// Approves `spender` for `value` from the payer.
    pub async fn approve_from_payer(&self, spender: Address, value: u64) {
        let call = approveCall {
            spender,
            value: U256::from(value),
        };
        self.anvil
            .send(json!({
                "from": self.payer.to_string(),
                "to": self.token.to_string(),
                "data": hex::encode_prefixed(call.abi_encode()),
            }))
            .await;
    }

    /// Retires the checkout contract with the signer's retire signature.
    pub async fn retire(&self, signature: Vec<u8>) {
        let call = abi::ICheckout::retireCall {
            signature: Bytes::from(signature),
        };
        self.transact(CONTRACT, call.abi_encode()).await;
    }

    async fn call(&self, to: Address, data: Vec<u8>) -> Bytes {
        let answer = self
            .anvil
            .rpc(
                "eth_call",
                json!([{"to": to.to_string(), "data": hex::encode_prefixed(data)}, "latest"]),
            )
            .await;
        serde_json::from_value(answer).expect("bytes")
    }

    pub async fn allowance(&self, owner: Address) -> U256 {
        let call = allowanceCall {
            owner,
            spender: CONTRACT,
        };
        U256::abi_decode(&self.call(self.token, call.abi_encode()).await).expect("uint")
    }

    pub async fn balance(&self, account: Address) -> U256 {
        let call = balanceOfCall { account };
        U256::abi_decode(&self.call(self.token, call.abi_encode()).await).expect("uint")
    }

    pub async fn nonce(&self, owner: Address) -> U256 {
        U256::abi_decode(&self.call(self.token, nonces_call(owner)).await).expect("uint")
    }

    /// The newest block's time.
    pub async fn time(&self) -> u64 {
        let block = self
            .anvil
            .rpc("eth_getBlockByNumber", json!(["latest", false]))
            .await;
        quantity(&block["timestamp"])
    }

    /// Mines one block with the time `time`.
    pub async fn mine_at(&self, time: u64) {
        self.anvil
            .rpc("evm_setNextBlockTimestamp", json!([time]))
            .await;
        self.anvil.mine(1).await;
    }

    /// Pays the order of `terms` and `signature` from anvil's first account, which is not the
    /// page's payer: it mints the amount to that account, approves it, and calls `pay` with a
    /// receiver check dated at the newest block's time.
    pub async fn pay_from_another_account(
        &self,
        terms: abi::ICheckout::OrderTerms,
        signature: Bytes,
    ) {
        for (to, data) in self.payment_from_another_account(terms, signature).await {
            self.transact(to, data).await;
        }
    }

    /// Sends the transactions of `pay_from_another_account` with no wait, for a chain whose
    /// automine is off: they land in the next mined block. Each carries its gas limit, because
    /// anvil would estimate the gas of `pay` against the newest block, which holds no approval
    /// yet.
    pub async fn send_payment_from_another_account(
        &self,
        terms: abi::ICheckout::OrderTerms,
        signature: Bytes,
    ) {
        let from = self.anvil.accounts().await[DEPLOYER];
        for (to, data) in self.payment_from_another_account(terms, signature).await {
            self.anvil
                .rpc(
                    "eth_sendTransaction",
                    json!([{
                        "from": from.to_string(),
                        "to": to.to_string(),
                        "data": hex::encode_prefixed(data),
                        "gas": format!("{GAS_LIMIT:#x}"),
                    }]),
                )
                .await;
        }
    }

    /// The mint, the approval, and the `pay` call of a payment from anvil's first account.
    async fn payment_from_another_account(
        &self,
        terms: abi::ICheckout::OrderTerms,
        signature: Bytes,
    ) -> [(Address, Vec<u8>); 3] {
        let checked_at = self.time().await;
        let receiver_check = sign_receiver_check(&terms, checked_at).await;
        let accounts = self.anvil.accounts().await;
        let amount = terms.amount;
        let mint = mintCall {
            to: accounts[DEPLOYER],
            value: amount,
        };
        let approve = approveCall {
            spender: CONTRACT,
            value: amount,
        };
        [
            (self.token, mint.abi_encode()),
            (self.token, approve.abi_encode()),
            (
                CONTRACT,
                abi::ICheckout::payCall {
                    terms,
                    signature,
                    checkedAt: checked_at,
                    receiverCheck: receiver_check,
                }
                .abi_encode(),
            ),
        ]
    }

    /// The status of each transaction of the newest block, in the block's order.
    pub async fn statuses_in_newest_block(&self) -> Vec<String> {
        let block = self
            .anvil
            .rpc("eth_getBlockByNumber", json!(["latest", false]))
            .await;
        let mut statuses = Vec::new();
        for hash in block["transactions"].as_array().expect("transactions") {
            let receipt = self
                .anvil
                .rpc("eth_getTransactionReceipt", json!([hash]))
                .await;
            statuses.push(receipt["status"].as_str().expect("status").to_owned());
        }
        statuses
    }

    /// Every `OrderPaid` log of the checkout contract.
    pub async fn order_paid(&self) -> Vec<abi::ICheckout::OrderPaid> {
        let logs = self
            .anvil
            .rpc(
                "eth_getLogs",
                json!([{
                    "address": CONTRACT.to_string(),
                    "fromBlock": "0x0",
                    "topics": [abi::ICheckout::OrderPaid::SIGNATURE_HASH],
                }]),
            )
            .await;
        logs.as_array()
            .expect("logs")
            .iter()
            .map(|log| {
                let topics: Vec<B256> =
                    serde_json::from_value(log["topics"].clone()).expect("topics");
                let data: Bytes = serde_json::from_value(log["data"].clone()).expect("data");
                abi::ICheckout::OrderPaid::decode_raw_log(topics, &data).expect("OrderPaid")
            })
            .collect()
    }
}

fn nonces_call(owner: Address) -> Vec<u8> {
    noncesCall { owner }.abi_encode()
}
