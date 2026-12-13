//! The real checkout contract, `contracts/src/Checkout.sol`, the token the Foundry tests pay
//! with, `MockERC20Permit` in `contracts/test/utils/Tokens.sol`, and the test stand-in
//! `FakeCheckout.sol` beside this file, deployed on a test's anvil. `forge build` compiles all
//! three once per test process, into a folder of that process's own, so test processes that run
//! side by side never share a build folder.

use std::path::Path;
use std::process::Command;
use std::sync::{Arc, OnceLock};

use alloy_primitives::{Address, B256, U256};
use alloy_signer_local::PrivateKeySigner;
use alloy_sol_types::{SolCall, SolValue};
use honist_checkout::{
    Amount, ChainId, CheckedAt, CheckoutDeployment, Deadline, OrderId, OrderSigner, OrderTerms,
    TokenAddress, WalletAddress,
};
use serde_json::{Value, json};

use super::anvil::{Anvil, hash, quantity};

pub mod abi {
    // The path is relative to this crate's manifest directory.
    alloy_sol_types::sol!("../../contracts/src/ICheckout.sol");

    alloy_sol_types::sol! {
        /// The calls and the event of `MockERC20Permit` that the tests use.
        interface TestToken {
            event Transfer(address indexed from, address indexed to, uint256 value);
            function mint(address to, uint256 amount) external;
            function approve(address spender, uint256 value) external returns (bool);
        }
    }

    alloy_sol_types::sol! {
        /// `FakeCheckout.sol`'s one call.
        interface FakeCheckout {
            enum Kind {
                OrderPaid,
                Transfer,
                RawLog,
                SetPayer
            }

            struct Step {
                Kind kind;
                bytes16 orderId;
                address payer;
                address receiver;
                address token;
                uint256 amount;
                uint64 deadline;
                bytes32 topic;
                bytes data;
            }

            function run(Step[] calldata steps) external;
        }
    }
}

const CONTRACTS_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../contracts");
const CHECKOUT_SOURCE: &str = "src/Checkout.sol";
const TOKEN_SOURCE: &str = "test/utils/Tokens.sol";
const FAKE_SOURCE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/chain/support/FakeCheckout.sol"
);
const CHECKOUT_ARTIFACT: &str = "Checkout.sol/Checkout.json";
const TOKEN_ARTIFACT: &str = "Tokens.sol/MockERC20Permit.json";
const FAKE_ARTIFACT: &str = "FakeCheckout.sol/FakeCheckout.json";

/// anvil's accounts by role: the first deploys, the second pays, the third receives, and the
/// fourth pays where a test needs a payer other than the second.
const DEPLOYER: usize = 0;
const PAYER: usize = 1;
const RECEIVER: usize = 2;
const OTHER_PAYER: usize = 3;

/// Each payer's token balance, enough for every payment of a test: a million tokens of 6
/// decimals.
const PAYER_BALANCE: u64 = 1_000_000_000_000;
/// Each payment's amount in base units: one token of 6 decimals.
pub const AMOUNT: u64 = 1_000_000;
/// How long after the newest block's time an order's deadline lies: an hour, far beyond the
/// blocks a test mines.
const DEADLINE_AFTER_SECONDS: u64 = 3_600;
/// The gas limit of a `pay` transaction, which anvil's `anvil_reorg` does not estimate, well
/// above what `pay` uses.
const PAY_GAS: u64 = 500_000;
/// The signer address of the fake's contract rows. The fake checks no signature.
const FAKE_SIGNER: Address = Address::repeat_byte(0x51);

/// The init code of the three contracts.
struct InitCode {
    checkout: Vec<u8>,
    token: Vec<u8>,
    fake: Vec<u8>,
}

static INIT_CODE: OnceLock<InitCode> = OnceLock::new();

fn init_code() -> &'static InitCode {
    INIT_CODE.get_or_init(|| {
        let build = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("honist-chain-contracts-{}", std::process::id()));
        let output = Command::new("forge")
            .current_dir(CONTRACTS_DIR)
            .args(["build", "--no-lint", "--out"])
            .arg(build.join("out"))
            .arg("--cache-path")
            .arg(build.join("cache"))
            .args([CHECKOUT_SOURCE, TOKEN_SOURCE, FAKE_SOURCE])
            .output()
            .expect("run forge (Foundry 1.10.1 on PATH)");
        assert!(
            output.status.success(),
            "forge build failed (run `just setup` when contracts/dependencies is missing):\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let read = |artifact: &str| {
            let json: Value = serde_json::from_slice(
                &std::fs::read(build.join("out").join(artifact)).expect("artifact"),
            )
            .expect("artifact json");
            let object = json["bytecode"]["object"].as_str().expect("bytecode");
            alloy_primitives::hex::decode(object).expect("bytecode hex")
        };
        let init_code = InitCode {
            checkout: read(CHECKOUT_ARTIFACT),
            token: read(TOKEN_ARTIFACT),
            fake: read(FAKE_ARTIFACT),
        };
        std::fs::remove_dir_all(&build).expect("remove the build folder");
        init_code
    })
}

/// A checkout contract and its token on one anvil, with a payer that holds tokens and has
/// approved the checkout contract to spend them.
pub struct Checkout {
    pub address: Address,
    /// The block the checkout contract was deployed in.
    pub deployed: u64,
    pub token: Address,
    signer: OrderSigner,
    pub payer: Address,
    /// A second payer with tokens of its own, which has approved nothing yet.
    pub other_payer: Address,
    /// The app's payout wallet, which every purchase pays.
    pub receiver: Address,
}

/// One payment through `pay`.
#[derive(Clone, Copy, Debug)]
pub struct Payment {
    /// The block that holds it, which holds no other transaction.
    pub block: u64,
    pub transaction: B256,
    pub order_id: OrderId,
}

impl Checkout {
    /// Deploys the checkout contract and the token, mints the payer's balance, and approves the
    /// checkout contract to spend it, then mints the other payer's balance. That mines five
    /// blocks: two deploys without a log, then a mint, an approval, and a mint, each with a log of
    /// the token alone.
    pub async fn deploy(anvil: &Anvil, chain: ChainId) -> Self {
        let code = init_code();
        let key = PrivateKeySigner::random();
        let accounts = anvil.accounts().await;
        let mut checkout_init = code.checkout.clone();
        checkout_init.extend(key.address().abi_encode());
        let (address, deployed) = anvil.deploy(&checkout_init).await;
        let token = deploy_token(anvil).await;
        let payer = accounts[PAYER];
        mint(anvil, token, payer).await;
        approve(anvil, token, payer, address).await;
        mint(anvil, token, accounts[OTHER_PAYER]).await;
        let deployment = CheckoutDeployment {
            chain_id: chain,
            contract: address,
            signer: key.address(),
        };
        Self {
            address,
            deployed,
            token,
            signer: OrderSigner::new(deployment, Arc::new(key)).expect("signer"),
            payer,
            other_payer: accounts[OTHER_PAYER],
            receiver: accounts[RECEIVER],
        }
    }

    pub fn deployment(&self) -> CheckoutDeployment {
        *self.signer.deployment()
    }

    /// The terms of a new order of `AMOUNT` of the token to the receiver, with a deadline an hour
    /// after the newest block's time.
    pub async fn terms(&self, anvil: &Anvil) -> OrderTerms {
        let newest = anvil.block(anvil.head().await).await;
        OrderTerms {
            order_id: OrderId::new_v7(),
            token: TokenAddress::new(self.token).expect("token"),
            amount: Amount::new(U256::from(AMOUNT)).expect("amount"),
            receiver: WalletAddress::new(self.receiver).expect("receiver"),
            deadline: Deadline::from_unix_seconds(newest.time + DEADLINE_AFTER_SECONDS),
        }
    }

    /// Pays a new order through `pay`, which mines one block. The block's logs are the checkout
    /// contract's `OrderPaid` and then the token's `Transfer`.
    pub async fn pay(&self, anvil: &Anvil) -> Payment {
        let terms = self.terms(anvil).await;
        self.pay_terms(anvil, &terms).await
    }

    /// The time of the newest block, which the engine signs into a receiver check just before a
    /// payment.
    pub async fn checked_at(anvil: &Anvil) -> CheckedAt {
        CheckedAt::from_unix_seconds(anvil.block(anvil.head().await).await.time)
    }

    /// The transaction that pays `terms` through `pay` from the payer, unsent, with a receiver
    /// check signed at the time of the newest block. anvil mines the payment's block at least one
    /// second later, and within the check's window while the test sends it at once.
    pub async fn pay_transaction(&self, anvil: &Anvil, terms: &OrderTerms) -> Value {
        self.pay_transaction_checked_at(terms, Self::checked_at(anvil).await)
            .await
    }

    /// The transaction that pays `terms` through `pay` from the payer, unsent, with a receiver
    /// check signed at `checked_at`.
    pub async fn pay_transaction_checked_at(
        &self,
        terms: &OrderTerms,
        checked_at: CheckedAt,
    ) -> Value {
        let signed = self.signer.sign_order(*terms).await.expect("sign");
        let receiver_check = self
            .signer
            .sign_receiver_check(terms, checked_at)
            .await
            .expect("sign the receiver check");
        let pay = abi::ICheckout::payCall {
            terms: abi::ICheckout::OrderTerms {
                orderId: terms.order_id.to_bytes16(),
                token: terms.token.get(),
                amount: terms.amount.get(),
                receiver: terms.receiver.get(),
                deadline: terms.deadline.unix_seconds(),
            },
            signature: signed.signature().to_vec().into(),
            checkedAt: checked_at.unix_seconds(),
            receiverCheck: receiver_check.to_vec().into(),
        };
        json!({
            "from": self.payer,
            "to": self.address,
            "gas": format!("{PAY_GAS:#x}"),
            "data": format!("0x{}", alloy_primitives::hex::encode(pay.abi_encode())),
        })
    }

    /// Pays `terms` through `pay` from the payer, which mines one block.
    pub async fn pay_terms(&self, anvil: &Anvil, terms: &OrderTerms) -> Payment {
        let transaction = self.pay_transaction(anvil, terms).await;
        Self::send_payment(anvil, terms, transaction).await
    }

    /// Sends `transaction`, which pays `terms`, and waits for its block.
    pub async fn send_payment(anvil: &Anvil, terms: &OrderTerms, transaction: Value) -> Payment {
        let receipt = anvil.send(transaction).await;
        Payment {
            block: quantity(&receipt["blockNumber"]),
            transaction: hash(&receipt["transactionHash"]),
            order_id: terms.order_id,
        }
    }

    /// Retires the checkout contract through `retire` with the signer's signature, sent from the
    /// deployer, which mines one block. Returns that block.
    pub async fn retire(&self, anvil: &Anvil) -> u64 {
        let signature = self.signer.sign_retire().await.expect("sign the retire");
        let retire = abi::ICheckout::retireCall {
            signature: signature.to_vec().into(),
        };
        let accounts = anvil.accounts().await;
        let receipt = call(
            anvil,
            accounts[DEPLOYER],
            self.address,
            &retire.abi_encode(),
        )
        .await;
        quantity(&receipt["blockNumber"])
    }

    /// Deploys another token and mints both payers a balance of it.
    pub async fn other_token(&self, anvil: &Anvil) -> Address {
        let token = deploy_token(anvil).await;
        for payer in [self.payer, self.other_payer] {
            mint(anvil, token, payer).await;
        }
        token
    }
}

/// A `FakeCheckout` that both payers of a `Checkout` have approved to spend their tokens of every
/// token passed to `deploy`.
pub struct Fake {
    pub address: Address,
    pub deployed: u64,
    /// The account that sends every `run`.
    sender: Address,
}

/// What `Fake::run` mined.
#[derive(Clone, Copy, Debug)]
pub struct Run {
    pub block: u64,
    pub transaction: B256,
}

impl Fake {
    pub async fn deploy(anvil: &Anvil, checkout: &Checkout, tokens: &[Address]) -> Self {
        let (address, deployed) = anvil.deploy(&init_code().fake).await;
        for payer in [checkout.payer, checkout.other_payer] {
            for token in tokens {
                approve(anvil, *token, payer, address).await;
            }
        }
        Self {
            address,
            deployed,
            sender: anvil.accounts().await[DEPLOYER],
        }
    }

    /// The fake as a checkout deployment, as its contract row describes it.
    pub fn deployment(&self, chain: ChainId) -> CheckoutDeployment {
        CheckoutDeployment {
            chain_id: chain,
            contract: self.address,
            signer: FAKE_SIGNER,
        }
    }

    /// Runs `steps` in one transaction, which mines one block.
    pub async fn run(&self, anvil: &Anvil, steps: Vec<abi::FakeCheckout::Step>) -> Run {
        let receipt = call(anvil, self.sender, self.address, &run_data(steps)).await;
        Run {
            block: quantity(&receipt["blockNumber"]),
            transaction: hash(&receipt["transactionHash"]),
        }
    }

    /// Runs each list of `runs` in a transaction of its own, all in one block. Returns the
    /// transactions in order.
    pub async fn run_in_one_block(
        &self,
        anvil: &Anvil,
        runs: Vec<Vec<abi::FakeCheckout::Step>>,
    ) -> Vec<Run> {
        let transactions = runs
            .into_iter()
            .map(|steps| {
                json!({
                    "from": self.sender,
                    "to": self.address,
                    "data": format!("0x{}", alloy_primitives::hex::encode(run_data(steps))),
                })
            })
            .collect();
        anvil
            .send_in_one_block(transactions)
            .await
            .iter()
            .map(|receipt| Run {
                block: quantity(&receipt["blockNumber"]),
                transaction: hash(&receipt["transactionHash"]),
            })
            .collect()
    }
}

fn run_data(steps: Vec<abi::FakeCheckout::Step>) -> Vec<u8> {
    abi::FakeCheckout::runCall { steps }.abi_encode()
}

/// The `OrderPaid` log of `terms`, paid by `payer`.
pub fn order_paid(terms: &OrderTerms, payer: Address) -> abi::FakeCheckout::Step {
    abi::FakeCheckout::Step {
        kind: abi::FakeCheckout::Kind::OrderPaid,
        orderId: terms.order_id.to_bytes16(),
        payer,
        receiver: terms.receiver.get(),
        token: terms.token.get(),
        amount: terms.amount.get(),
        deadline: terms.deadline.unix_seconds(),
        topic: B256::ZERO,
        data: Default::default(),
    }
}

/// A transfer of `amount` of `token` from `from` to `to`.
pub fn transfer(
    token: Address,
    from: Address,
    to: Address,
    amount: U256,
) -> abi::FakeCheckout::Step {
    abi::FakeCheckout::Step {
        kind: abi::FakeCheckout::Kind::Transfer,
        orderId: Default::default(),
        payer: from,
        receiver: to,
        token,
        amount,
        deadline: 0,
        topic: B256::ZERO,
        data: Default::default(),
    }
}

/// The transfer that pays `terms` from `payer`.
pub fn paying_transfer(terms: &OrderTerms, payer: Address) -> abi::FakeCheckout::Step {
    transfer(
        terms.token.get(),
        payer,
        terms.receiver.get(),
        terms.amount.get(),
    )
}

/// Sets the fake's `paidBy` of `order` to `payer` with no log: a payer without a payment event.
pub fn set_payer(order: OrderId, payer: Address) -> abi::FakeCheckout::Step {
    abi::FakeCheckout::Step {
        kind: abi::FakeCheckout::Kind::SetPayer,
        orderId: order.to_bytes16(),
        payer,
        receiver: Address::ZERO,
        token: Address::ZERO,
        amount: U256::ZERO,
        deadline: 0,
        topic: B256::ZERO,
        data: Default::default(),
    }
}

/// A log of the fake with the one topic `topic` and the data `data`.
pub fn raw_log(topic: B256, data: Vec<u8>) -> abi::FakeCheckout::Step {
    abi::FakeCheckout::Step {
        kind: abi::FakeCheckout::Kind::RawLog,
        orderId: Default::default(),
        payer: Address::ZERO,
        receiver: Address::ZERO,
        token: Address::ZERO,
        amount: U256::ZERO,
        deadline: 0,
        topic,
        data: data.into(),
    }
}

/// Whether a call is an `eth_call` of `paidBy`.
pub fn is_paid_by(method: &str, params: &Value) -> bool {
    calls_function(method, params, abi::ICheckout::paidByCall::SELECTOR)
}

/// Whether a call is an `eth_call` of `retired()`.
pub fn is_retired_read(method: &str, params: &Value) -> bool {
    calls_function(method, params, abi::ICheckout::retiredCall::SELECTOR)
}

/// The params of each `eth_call` of `retired()` of `contract` in `calls`, the params of every
/// `eth_call` a proxy received.
pub fn retired_reads(calls: Vec<Value>, contract: Address) -> Vec<Value> {
    calls
        .into_iter()
        .filter(|params| is_retired_read("eth_call", params) && params[0]["to"] == json!(contract))
        .collect()
}

/// The params of each `eth_call` of `paidBy` in `calls`, the params of every `eth_call` a proxy
/// received.
pub fn paid_by_reads(calls: Vec<Value>) -> Vec<Value> {
    calls
        .into_iter()
        .filter(|params| is_paid_by("eth_call", params))
        .collect()
}

fn calls_function(method: &str, params: &Value, selector: [u8; 4]) -> bool {
    let prefix = format!("0x{}", alloy_primitives::hex::encode(selector));
    method == "eth_call"
        && params[0]["data"]
            .as_str()
            .is_some_and(|data| data.starts_with(&prefix))
}

async fn deploy_token(anvil: &Anvil) -> Address {
    anvil.deploy(&init_code().token).await.0
}

async fn mint(anvil: &Anvil, token: Address, to: Address) {
    let accounts = anvil.accounts().await;
    let mint = abi::TestToken::mintCall {
        to,
        amount: U256::from(PAYER_BALANCE),
    };
    call(anvil, accounts[DEPLOYER], token, &mint.abi_encode()).await;
}

pub async fn approve(anvil: &Anvil, token: Address, owner: Address, spender: Address) {
    let approve = abi::TestToken::approveCall {
        spender,
        value: U256::MAX,
    };
    call(anvil, owner, token, &approve.abi_encode()).await;
}

async fn call(anvil: &Anvil, from: Address, to: Address, data: &[u8]) -> Value {
    anvil
        .send(json!({
            "from": from,
            "to": to,
            "data": format!("0x{}", alloy_primitives::hex::encode(data)),
        }))
        .await
}
