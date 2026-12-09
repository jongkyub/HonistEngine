//! The real checkout contract, `contracts/src/Checkout.sol`, and the token the Foundry tests pay
//! with, `MockERC20Permit` in `contracts/test/utils/Tokens.sol`, deployed on a test's anvil.
//! `forge build` compiles both once per test process, into a folder of that process's own, so
//! test processes that run side by side never share a build folder.

use std::path::Path;
use std::process::Command;
use std::sync::{Arc, OnceLock};

use alloy_primitives::{Address, B256, U256};
use alloy_signer_local::PrivateKeySigner;
use alloy_sol_types::{SolCall, SolValue};
use honist_checkout::{
    Amount, ChainId, CheckoutDeployment, Deadline, OrderId, OrderSigner, OrderTerms, TokenAddress,
    WalletAddress,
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
}

const CONTRACTS_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../contracts");
const CHECKOUT_SOURCE: &str = "src/Checkout.sol";
const TOKEN_SOURCE: &str = "test/utils/Tokens.sol";
const CHECKOUT_ARTIFACT: &str = "Checkout.sol/Checkout.json";
const TOKEN_ARTIFACT: &str = "Tokens.sol/MockERC20Permit.json";

/// anvil's accounts by role: the first deploys, the second pays, the third receives.
const DEPLOYER: usize = 0;
const PAYER: usize = 1;
const RECEIVER: usize = 2;

/// The payer's token balance, enough for every payment of a test: a million tokens of 6 decimals.
const PAYER_BALANCE: u64 = 1_000_000_000_000;
/// Each payment's amount in base units: one token of 6 decimals.
const AMOUNT: u64 = 1_000_000;
/// How long after the newest block's time an order's deadline lies: an hour, far beyond the
/// blocks a test mines.
const DEADLINE_AFTER_SECONDS: u64 = 3_600;

/// The init code of the two contracts.
struct InitCode {
    checkout: Vec<u8>,
    token: Vec<u8>,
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
            .args([CHECKOUT_SOURCE, TOKEN_SOURCE])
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
    payer: Address,
    receiver: Address,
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
    /// checkout contract to spend it. That mines four blocks: two deploys without a log, then a
    /// mint and an approval, each with a log of the token alone.
    pub async fn deploy(anvil: &Anvil, chain: ChainId) -> Self {
        let code = init_code();
        let key = PrivateKeySigner::random();
        let accounts = anvil.accounts().await;
        let mut checkout_init = code.checkout.clone();
        checkout_init.extend(key.address().abi_encode());
        let (address, deployed) = anvil.deploy(&checkout_init).await;
        let (token, _) = anvil.deploy(&code.token).await;
        let payer = accounts[PAYER];
        let mint = abi::TestToken::mintCall {
            to: payer,
            amount: U256::from(PAYER_BALANCE),
        };
        call(anvil, accounts[DEPLOYER], token, &mint.abi_encode()).await;
        let approve = abi::TestToken::approveCall {
            spender: address,
            value: U256::MAX,
        };
        call(anvil, payer, token, &approve.abi_encode()).await;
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
            receiver: accounts[RECEIVER],
        }
    }

    /// Pays a new order through `pay`, which mines one block. The block's logs are the checkout
    /// contract's `OrderPaid` and then the token's `Transfer`.
    pub async fn pay(&self, anvil: &Anvil) -> Payment {
        let newest = anvil.block(anvil.head().await).await;
        let order_id = OrderId::new_v7();
        let terms = OrderTerms {
            order_id,
            token: TokenAddress::new(self.token).expect("token"),
            amount: Amount::new(U256::from(AMOUNT)).expect("amount"),
            receiver: WalletAddress::new(self.receiver).expect("receiver"),
            deadline: Deadline::from_unix_seconds(newest.time + DEADLINE_AFTER_SECONDS),
        };
        let signed = self.signer.sign_order(terms).await.expect("sign");
        let pay = abi::ICheckout::payCall {
            terms: abi::ICheckout::OrderTerms {
                orderId: order_id.to_bytes16(),
                token: self.token,
                amount: U256::from(AMOUNT),
                receiver: self.receiver,
                deadline: terms.deadline.unix_seconds(),
            },
            signature: signed.signature().to_vec().into(),
        };
        let receipt = call(anvil, self.payer, self.address, &pay.abi_encode()).await;
        Payment {
            block: quantity(&receipt["blockNumber"]),
            transaction: hash(&receipt["transactionHash"]),
            order_id,
        }
    }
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
