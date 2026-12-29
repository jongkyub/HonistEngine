//! The checkout page in a real browser, against the real routes, anvil with the real checkout
//! contract, and a real Postgres. Each test records every request the page made to the wallet and
//! compares the list with the exact requests the order allows. A test that changes the engine,
//! the chain, or the wallet while a wallet window is open holds that request in the test wallet,
//! makes the change, and lets the request go.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use alloy_primitives::{Address, Bytes, FixedBytes, U256, hex};
use alloy_sol_types::SolCall;
use honist_api::{PageNode, ProjectId, WalletConnect};
use honist_checkout::CheckoutDeployment;
use honist_keys::{KeySource, Secret, open_order_signer};
use serde_json::{Value, json};
use uuid::Uuid;

use super::browser::{Page, Sent};
use super::chain::{Chain, TOKEN_NAME, TOKEN_VERSION, abi, approveCall, sign_receiver_check};
use super::popup::{BASE_ACCOUNT_WALLET, BaseAccount, Popup};
use super::wallet::{
    ATOMIC_UPGRADE_REJECTED, ATOMICITY_NOT_SUPPORTED, Announced, Approval, Behavior, ONE_WALLET,
    Request, Spend, SpendError, TestWallet, UNSUPPORTED_METHOD, USER_REJECTED, WalletError, atomic,
    chain_id_text,
};
use super::{insert_send_with, link_wallet, order_path, page_url};
use crate::support::{
    CHAIN, CONTRACT, DEPLOYMENT, ORDER_LIFETIME_SECONDS, OTHER_SIGNER, OTHER_SIGNER_KEY,
    PageSettings, SIGNER, SIGNER_KEY, TestApi, TestApp, insert_contract, insert_token,
    set_contract_time, unique_address,
};

/// The project ID the tests give the engine for WalletConnect: 32 hex digits.
const WALLETCONNECT_PROJECT_ID: &str = "0123456789abcdef0123456789abcdef";
/// The id the test wallet records for the phone wallet a page reaches through WalletConnect.
const WALLETCONNECT_WALLET: &str = "walletconnect";

/// WalletConnect as the engine gets it, with `file` and `WALLETCONNECT_PROJECT_ID`.
fn walletconnect(file: Vec<u8>) -> WalletConnect {
    WalletConnect::new(
        file,
        ProjectId::parse(WALLETCONNECT_PROJECT_ID).expect("a project ID"),
    )
}

/// The order's amount: one token of 6 decimals, which the page shows as "1".
const AMOUNT: u64 = 1_000_000;
const AMOUNT_TEXT: &str = "1";
const TOKEN_DECIMALS: u32 = 6;
const SYMBOL: &str = "USDC";
const PAYING_USER: &str = "user-1";
const RECEIVING_USER: &str = "user-2";
/// The states in which the page waits for the user or for the engine, or has stopped.
const SETTLED: [&str; 10] = [
    "ready",
    "connected",
    "refused",
    "sent",
    "maybe_sent",
    "on_chain",
    "unsafe",
    "finalized",
    "expired",
    "unavailable",
];
/// The states that end a payment the page sent or saw on the chain.
const ENDED: [&str; 3] = ["refused", "unsafe", "expired"];
/// The states the page shows once it has sent a payment or seen one on the chain, and those that
/// end a payment: from none of them does the page ask the wallet anything before a click.
const PAST_PAYING: [&str; 6] = [
    "sent",
    "maybe_sent",
    "on_chain",
    "refused",
    "unsafe",
    "expired",
];
/// The page's texts the tests read (`MESSAGES` of `checkout-page/main.mjs`).
const RECEIVER_CHANGED_TEXT: &str =
    "The receiver of this order has changed. Go back to the app for a new order.";
const ENGINE_UNREACHABLE_TEXT: &str = "The receiver of this order could not be confirmed.";
const ON_CHAIN_TEXT: &str =
    "A payment for this order is on the chain. Waiting for the network to confirm it.";
const LOAD_FAILED_TEXT: &str = "The order could not be loaded.";
const NODE_UNREACHABLE_TEXT: &str = "The page could not read the chain.";
const CHAIN_UNANSWERED_TEXT: &str = "Your wallet did not say which network it is on.";
const DEADLINE_TEXT: &str =
    "The time to pay this order has run out. Go back to the app for a new order.";
const REJECTED_TEXT: &str = "You rejected the request in your wallet. Nothing more will be asked.";
const APPROVAL_MISSING_TEXT: &str = "The approval has not reached the chain yet. Nothing was paid.";
const APPROVAL_FAILED_TEXT: &str = "The approval failed on chain. Nothing was paid.";
const RECEIVER_CHECK_WINDOW_TEXT: &str =
    "The receiver of this order could not be confirmed for the chain's current time.";
/// The page's text while a wallet request that carries a receiver check waits, around the seconds
/// left, with "second" for one and "seconds" for more (`timeLeftText` of
/// `checkout-page/checkout.mjs`).
const TIME_LEFT_TEXT: (&str, [&str; 2]) = (
    "Confirm the payment in your wallet within ",
    [" seconds.", " second."],
);
/// The page's text once no time to confirm is left (`TIME_UP_TEXT` of
/// `checkout-page/checkout.mjs`).
const TIME_UP_TEXT: &str = "Do not confirm this payment now. A confirmation may fail on chain and \
                            cost the network fee. Reject the request in your wallet, then reload \
                            this page to pay.";
/// How long before the end of the time to confirm the page shows `TIME_UP_TEXT`
/// (`CONFIRM_MARGIN_SECONDS` of `checkout-page/checkout.mjs`).
const CONFIRM_MARGIN_SECONDS: u64 = 6;
/// The page's text for an order whose checkout contract names another signing key than the
/// engine's, the text of a retired contract (`MESSAGES` of `checkout-page/main.mjs`).
const KEY_ROTATED_TEXT: &str =
    "This checkout no longer takes payments. Go back to the app for a new order.";
/// The state in which the page waits for the user to confirm a wallet request.
const PAYING: &str = "paying";
/// The page's text after a payment transaction failed on chain, or a batch failed on chain or off
/// it, and the chain shows no payment of the order (`MESSAGES.payment_failed` of
/// `checkout-page/main.mjs`).
const PAYMENT_FAILED_TEXT: &str = "The payment failed. Nothing was paid.";
/// The page's text for an order the engine has as expired (`MESSAGES.expired` of
/// `checkout-page/main.mjs`).
const EXPIRED_TEXT: &str = "This order expired. Go back to the app for a new order.";
/// The page's text for a paid order (`MESSAGES.unsafe` of `checkout-page/main.mjs`).
const PAID_TEXT: &str = "Paid.";
/// The page's text after a wallet error at a request that sends, before the wallet's own error
/// text (`MESSAGES.maybe_sent` of `checkout-page/main.mjs`).
const MAYBE_SENT_TEXT: &str = "The page cannot tell what your wallet sent, and keeps checking the \
                               chain for a payment of this order. Your wallet answered with an \
                               error: ";
/// The page's sentence before the text of each stop that follows such an error in the same page
/// load (`MESSAGES.sent_earlier` of `checkout-page/main.mjs`).
const SENT_EARLIER_TEXT: &str = "A payment your wallet may have sent earlier can still arrive, and the page keeps checking for \
     it. ";
/// The states a stop that watches moves the page to: the payment on the chain, or the engine's
/// `unsafe` or expired.
const OUT_OF_A_STOP: [&str; 3] = ["on_chain", "unsafe", "expired"];
/// The states the page may show once it has seen that a request it sent failed on chain or did
/// not land: the payment on the chain, or an end.
const AFTER_A_FAILURE: [&str; 4] = ["on_chain", "refused", "unsafe", "expired"];
/// The first call of the page's read of the order's payment right before a text that says nothing
/// was paid (`paymentCalls` of `checkout-page/checkout.mjs`), and no other read of the page's.
const PAYMENT_READ: &str = "eth_blockNumber";
/// The newest block a node behind a failure answers that read with: anvil's first block, the
/// checkout contract's deployment, older than any transaction of the page.
const BEHIND_BLOCK: u64 = 1;
/// The page's limit on one answer of the engine or the node (`ANSWER_TIME_LIMIT_MILLISECONDS` of
/// `checkout-page/rpc.mjs`), and on the wait for an approval to reach the chain
/// (`APPROVAL_WAIT_MILLISECONDS` of `checkout-page/checkout.mjs`).
const ANSWER_TIME_LIMIT: Duration = Duration::from_secs(10);
const APPROVAL_WAIT: Duration = Duration::from_secs(60);
/// How often the page reads the engine while a payment is on its way (`ENGINE_POLL_MILLISECONDS`
/// of `checkout-page/main.mjs`).
const ENGINE_POLL: Duration = Duration::from_secs(2);
/// How long past a wait's own limit a test lets the page take to show that the wait ended: the
/// page's reads and checks under this machine's load. The page's watch of a sent payment has no
/// limit of its own and gets this time alone.
const WAIT_SLACK: Duration = Duration::from_secs(60);
/// How many more times the page reads the engine while a test checks that it still waits.
const ENGINE_READS_WHILE_WAITING: usize = 2;
/// The longest the page's watch takes from one read of the engine to the next (`watch` of
/// `checkout-page/main.mjs`): the pause of `ENGINE_POLL`, the engine's answer, and the watch's own
/// read after it (the order's payer, or the sent payment's status), each answer within
/// `ANSWER_TIME_LIMIT`.
const ENGINE_READ_GAP: Duration = ENGINE_POLL
    .saturating_add(ANSWER_TIME_LIMIT)
    .saturating_add(ANSWER_TIME_LIMIT);
/// How many pauses of `ENGINE_POLL` a test counts one watch's reads over.
const POLLS_COUNTED: u32 = 6;
/// The time a test counts a watch's reads over. One watch pauses `ENGINE_POLL` before each read of
/// the engine and of the order's payer, so it reads each from once to `POLLS_COUNTED` + 1 times
/// in this time, and two watches about twice as often.
const ONE_WATCH_WINDOW: Duration = ENGINE_POLL.saturating_mul(POLLS_COUNTED);
/// How often a test looks whether the page has sent another read.
const READ_PAUSE: Duration = Duration::from_millis(100);
/// The node batch of each check: the reads of `checkCalls` in `checkout-page/checkout.mjs`.
const CHECK_CALLS: usize = 13;
/// The wallet's method of each request that sends a transaction or a batch.
const SPENDING_METHODS: [&str; 2] = ["eth_sendTransaction", "wallet_sendCalls"];
/// The HTTP method of the CORS preflight Chrome sends before a POST to the node, which is on
/// another origin than the page.
const PREFLIGHT: &str = "OPTIONS";
/// The gas the page's fee estimate counts (`FEE_GAS_UNITS` of `checkout-page/main.mjs`): the
/// measured gas of `payWithPermit`, and the gas the receiver check adds to it.
const FEE_GAS_UNITS: u128 = 170_278 + 7_894;
const ETH_DECIMALS: u32 = 18;
/// The pay cutoff of the cutoff test, and how long before the deadline its newest block is: inside
/// the cutoff, and still before the deadline.
const PAY_CUTOFF_SECONDS: u64 = 60;
const INSIDE_THE_CUTOFF_SECONDS: u64 = 30;
/// An Ethereum signature's recovery id is 27 or 28; a wallet may give 0 or 1.
const RECOVERY_BASE: u8 = 27;
const SIGNATURE_HALF: usize = 32;
const SIGNATURE_BYTES: usize = 65;
/// The bytes a wallet adds after a 65-byte signature in the 67-byte signature test.
const EXTRA_SIGNATURE_BYTES: usize = 2;
/// A name the token's permit domain is built from that differs from what `name()` returns.
const OTHER_DOMAIN_NAME: &str = "USD Coin";
/// The anvil account whose key signs the permit of the smart account test: anvil's second
/// account, neither the payer nor the deployer.
const SMART_ACCOUNT_OWNER: usize = 1;
/// The bits the unlisted revert test flips in the first byte of the order's signature.
const SPOILED_BITS: u8 = 0x01;
/// JSON-RPC 2.0: an internal error, the code of the error text test.
const INTERNAL_ERROR: i64 = -32603;
/// EIP-1193's unauthorized: the wallet has ended its connection, so the page ends the try and offers
/// the wallets again.
const UNAUTHORIZED: i64 = 4100;
/// The errors other than a rejection that the review saw wallets answer a permit signature with,
/// besides `INTERNAL_ERROR` and `UNAUTHORIZED`: JSON-RPC 2.0's invalid params, EIP-1193's
/// disconnected, and a code no standard lists. Each leads to the exact approval.
const INVALID_PARAMS: i64 = -32602;
const DISCONNECTED: i64 = 4900;
const UNLISTED_ERROR: i64 = 5101;
/// EIP-5792's errors at `wallet_sendCalls` that say the wallet did not take the batch, besides
/// 5750, 5760, and `INVALID_PARAMS`: an unsupported capability, an unsupported chain id, and a
/// batch too large.
const UNSUPPORTED_CAPABILITY: i64 = 5700;
const UNSUPPORTED_CHAIN: i64 = 5710;
const BUNDLE_TOO_LARGE: i64 = 5740;
/// A chain the wallet starts on that is not the order's.
const ANOTHER_CHAIN: u64 = 1;
/// The zeros a wallet of the leading zero tests writes before the digits of its chain id.
const LEADING_ZEROS: usize = 1;
/// The two wallets of the wallet picking test.
const TWO_WALLETS: [Announced; 2] = [
    ONE_WALLET[0],
    Announced {
        uuid: "6a7c1c33-8f0e-4b8e-9c55-2c7d3f1f0a02",
        name: "Second wallet",
    },
];
/// The id the test wallet records for requests to the provider at `window.ethereum`.
const FALLBACK_WALLET: &str = "window.ethereum";
/// The name the page gives the provider at `window.ethereum` (`checkout-page/wallets.mjs`).
const FALLBACK_NAME: &str = "Browser wallet";
/// The page's button for Base Account, after each wallet found (`showWallets` of
/// `checkout-page/main.mjs`).
const BASE_ACCOUNT_BUTTON: &str = "Connect Base Account";
/// Markup in an app name, a token symbol, a wallet name, and an error text. Each sets
/// `window.pwned` if the page ever parses it as HTML.
const APP_NAME_HTML: &str = "<img src=x onerror=\"window.pwned=1\">Shop";
const SYMBOL_HTML: &str = "<b onclick=\"window.pwned=2\">USD</b>";
const WALLET_NAME_HTML: &str = "<img src=y onerror=\"window.pwned=3\">Wallet";
const ERROR_HTML: &str = "<img src=z onerror=\"window.pwned=4\">declined";
const HTML_WALLETS: [Announced; 1] = [Announced {
    uuid: "6a7c1c33-8f0e-4b8e-9c55-2c7d3f1f0a03",
    name: WALLET_NAME_HTML,
}];
/// The page's text for a wallet error, before the wallet's own error text
/// (`MESSAGES.wallet_error` of `checkout-page/main.mjs`).
const WALLET_ERROR_TEXT: &str = "Your wallet answered with an error: ";
/// The scheme of an address whose content the address holds itself, such as the images of Base
/// Account's dialog: the browser reads it without the network.
const DATA_SCHEME: &str = "data:";
/// The files the page loads.
const PAGE_FILES: [&str; 9] = [
    "main.mjs",
    "checkout.mjs",
    "abi.mjs",
    "keccak.mjs",
    "amount.mjs",
    "eip712.mjs",
    "rpc.mjs",
    "wallets.mjs",
    "page.css",
];
/// The headers of the page and of each of its files, apart from the content security policy.
const PAGE_HEADERS: [(&str, &str); 4] = [
    ("cache-control", "no-store"),
    ("referrer-policy", "no-referrer"),
    ("x-content-type-options", "nosniff"),
    ("x-frame-options", "DENY"),
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Purchase,
    /// A send to `RECEIVING_USER`'s linked wallet.
    Send,
}

/// What a test changes from the plain case.
struct Setup {
    kind: Kind,
    app_name: Option<&'static str>,
    symbol: &'static str,
    pay_cutoff: Duration,
    /// The payer's token balance.
    balance: u64,
    behavior: Behavior,
    wallets: &'static [Announced],
    fallback: bool,
    /// The wallet the user picks, by its place in the list.
    pick: usize,
    /// Whether the app's payout wallet is the payer's own address when the order is created.
    payout_is_payer: bool,
    /// Whether a send's stored signature is spoiled, so the contract refuses it.
    spoiled_signature: bool,
    /// The seconds from the chain's newest block when the order is created to a send's deadline.
    send_lifetime: u64,
    /// Base Account's window, when the page offers it a test answers (`popup`); the user then
    /// picks Base Account.
    base_account: Option<BaseAccount>,
    /// The file the engine serves as WalletConnect's, with `WALLETCONNECT_PROJECT_ID`, when the
    /// page offers WalletConnect; the user then picks it.
    walletconnect: Option<Vec<u8>>,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            kind: Kind::Purchase,
            app_name: None,
            symbol: SYMBOL,
            pay_cutoff: Duration::ZERO,
            balance: AMOUNT,
            behavior: Behavior::default(),
            wallets: &ONE_WALLET,
            fallback: false,
            pick: 0,
            payout_is_payer: false,
            spoiled_signature: false,
            send_lifetime: ORDER_LIFETIME_SECONDS,
            base_account: None,
            walletconnect: None,
        }
    }
}

/// A wallet with no atomic batch, so the page goes on to the permit.
fn no_batch() -> Behavior {
    Behavior {
        capabilities: Ok(atomic("unsupported")),
        ..Behavior::default()
    }
}

/// How long before the newest stored block's time the engine dates a receiver check
/// (`RECEIVER_CHECK_BACKDATE` of the receiver route).
const RECEIVER_CHECK_BACKDATE_SECONDS: u64 = 10;
/// The chain seconds after its `checkedAt` that the checkout contract takes a receiver check, and
/// one more: a payment in a block this long after `checkedAt` reverts.
const PAST_THE_CHECKS_LIFETIME_SECONDS: u64 = 121;

/// One order on a running engine and chain, with its page open in a browser context of its own.
struct Checkout {
    api: TestApi,
    chain: Chain,
    app: TestApp,
    order_id: String,
    receiver: Address,
    deadline: u64,
    signature: Vec<u8>,
    url: String,
    /// The id the test wallet records for the wallet the user picks.
    wallet_id: String,
    pick: usize,
    wallet: Arc<TestWallet>,
    page: Page,
    /// The receiver check the engine gives now, `checkedAt` and its signature: dated
    /// `RECEIVER_CHECK_BACKDATE_SECONDS` before the newest block the test stored in the engine.
    check: Mutex<(u64, Bytes)>,
}

impl Checkout {
    /// The engine and the chain with one order, and the order's page opened in a new browser
    /// context with the test wallet. The page is not loaded yet.
    async fn open(setup: Setup) -> Self {
        let chain = Chain::start(setup.symbol).await;
        let api = TestApi::with_page(PageSettings {
            node: PageNode::parse(chain.anvil.url.as_str()).expect("node"),
            pay_cutoff: setup.pay_cutoff,
            walletconnect: setup.walletconnect.clone().map(walletconnect),
        })
        .await;
        let token_id = insert_token(&api.db, CHAIN, chain.token).await;
        let now = chain.time().await;
        api.add_block(CHAIN, now).await;
        let app = api.create_app().await;
        if setup.payout_is_payer {
            api.set_payout(app.id, chain.payer).await;
        }
        if let Some(name) = setup.app_name {
            sqlx::query("UPDATE apps SET name = $2 WHERE id = $1")
                .bind(app.id.as_uuid())
                .bind(name)
                .execute(&api.db.superuser)
                .await
                .expect("app name");
        }
        let (order_id, url) = match setup.kind {
            Kind::Purchase => {
                let body = json!({
                    "user_id": PAYING_USER,
                    "token": {"chain_id": CHAIN.get(), "address": chain.token.to_checksum(None)},
                    "amount": AMOUNT.to_string(),
                });
                let order = api
                    .post_order(&app.key, Some(&Uuid::now_v7().to_string()), &body)
                    .await
                    .order();
                let id = order["id"].as_str().expect("id").to_owned();
                (id, page_url(&api, &order))
            }
            Kind::Send => {
                link_wallet(&api, app.id, RECEIVING_USER, unique_address()).await;
                let spoil = |signature: &mut Vec<u8>| {
                    if setup.spoiled_signature {
                        signature[0] ^= SPOILED_BITS;
                    }
                };
                let id = insert_send_with(
                    &api,
                    &app,
                    (PAYING_USER, RECEIVING_USER),
                    (token_id, chain.token),
                    AMOUNT,
                    now + setup.send_lifetime,
                    spoil,
                )
                .await;
                let url = format!("{}/checkout/{}/{id}", api.origin, app.id.as_uuid());
                (id, url)
            }
        };
        let stored = api.stored(&order_id).await;
        if setup.balance > 0 {
            chain.mint(chain.payer, setup.balance).await;
        }
        let wallet_id = match (&setup.base_account, &setup.walletconnect) {
            (Some(_), _) => BASE_ACCOUNT_WALLET,
            (None, Some(_)) => WALLETCONNECT_WALLET,
            (None, None) => setup
                .wallets
                .get(setup.pick)
                .map_or(FALLBACK_WALLET, |wallet| wallet.uuid),
        }
        .to_owned();
        let wallet = Arc::new(TestWallet::new(&chain.anvil, chain.payer, setup.behavior));
        let page = match setup.base_account {
            Some(base_account) => {
                let popup = Popup {
                    setup: base_account,
                    node: chain.anvil.url.clone(),
                };
                Page::open_with_base_account(
                    Arc::clone(&wallet),
                    setup.wallets,
                    setup.fallback,
                    popup,
                )
                .await
            }
            None => Page::open(Arc::clone(&wallet), setup.wallets, setup.fallback).await,
        };
        let checkout = Self {
            api,
            chain,
            app,
            order_id,
            receiver: stored.receiver,
            deadline: stored.deadline.unix_seconds(),
            signature: stored.signature,
            url,
            wallet_id,
            pick: setup.pick,
            wallet,
            page,
            check: Mutex::new((0, Bytes::new())),
        };
        checkout.expect_check_of(now).await;
        checkout
    }

    /// Stores the next block of the order's chain with `time` in the engine, as its chain reader
    /// would, so the engine's next receiver check is dated `RECEIVER_CHECK_BACKDATE_SECONDS`
    /// before `time`.
    async fn store_block(&self, time: u64) {
        self.api.add_block(CHAIN, time).await;
        self.expect_check_of(time).await;
    }

    /// Sets the receiver check the tests expect to the one of a newest stored block at `time`.
    async fn expect_check_of(&self, time: u64) {
        let checked_at = time - RECEIVER_CHECK_BACKDATE_SECONDS;
        let signature = sign_receiver_check(&self.terms(), checked_at).await;
        *self.check.lock().expect("check") = (checked_at, signature);
    }

    /// The receiver check the engine gives now: its `checkedAt` and signature.
    fn receiver_check(&self) -> (u64, Bytes) {
        self.check.lock().expect("check").clone()
    }

    /// The seconds left that the page shows while a wallet request that carries a receiver check
    /// waits, or `None` once it shows the time-up text, from one read of the page's status. The
    /// page's countdown can change that text at any moment, so a caller takes both from this one
    /// read.
    async fn time_left(&self) -> Option<u64> {
        let text = self.page.text("#status").await;
        if text == json!(TIME_UP_TEXT) {
            return None;
        }
        let text = text.as_str().expect("status text");
        let seconds = text
            .strip_prefix(TIME_LEFT_TEXT.0)
            .and_then(|rest| {
                TIME_LEFT_TEXT
                    .1
                    .iter()
                    .find_map(|suffix| rest.strip_suffix(suffix))
            })
            .and_then(|seconds| seconds.parse().ok())
            .unwrap_or_else(|| {
                panic!("the page shows neither the time left nor that it is up: {text}")
            });
        Some(seconds)
    }

    /// Replaces the checkout contract in use after the order was created, as a contract rotation
    /// does: deploys another checkout contract with `signer` on the chain, retires `CONTRACT`'s
    /// row for new orders, puts the new contract's row in use, and serves the page from another
    /// engine on the same database, whose key is `key` and whose signer is for the new contract.
    /// The order stays `CONTRACT`'s, and `CONTRACT` on the chain still takes its payment. Returns
    /// the new contract's address. Call it before the page loads.
    async fn replace_the_contract(&mut self, key: &str, signer: Address) -> Address {
        let next = self.chain.deploy_checkout(signer).await;
        assert_ne!(next, CONTRACT);
        set_contract_time(&self.api.db, self.api.contract_id, "retired_at").await;
        let row = insert_contract(&self.api.db, CHAIN, next, signer).await;
        set_contract_time(&self.api.db, row, "verified_at").await;
        let engine = self
            .api
            .another_engine_with_page(
                key,
                CheckoutDeployment {
                    contract: next,
                    signer,
                    ..DEPLOYMENT
                },
                PageSettings {
                    node: PageNode::parse(self.chain.anvil.url.as_str()).expect("node"),
                    pay_cutoff: Duration::ZERO,
                    walletconnect: None,
                },
            )
            .await;
        self.url = self
            .url
            .replacen(&self.api.origin.to_string(), &engine.origin.to_string(), 1);
        assert!(
            self.url.starts_with(&engine.origin.to_string()),
            "{}",
            self.url
        );
        self.api = engine;
        next
    }

    /// Loads the page and returns the state and reason it stops at.
    async fn load(&self) -> (String, String) {
        self.page.goto(&self.url).await;
        self.page.settled(&SETTLED).await
    }

    /// Loads the page and waits until it offers the wallets.
    async fn ready(&self) {
        let (state, reason) = self.load().await;
        assert_eq!(
            (state.as_str(), reason.as_str()),
            ("ready", ""),
            "the page did not offer a wallet"
        );
    }

    /// Connects the wallet the user picks on a page that offers the wallets.
    async fn connect_loaded(&self) {
        self.page
            .click(&format!("#wallets button:nth-of-type({})", self.pick + 1))
            .await;
        let (state, reason) = self.page.settled(&SETTLED).await;
        assert_eq!(
            (state.as_str(), reason.as_str()),
            ("connected", ""),
            "the wallet did not connect"
        );
    }

    /// Loads the page and connects the wallet the user picks.
    async fn connect(&self) {
        self.ready().await;
        self.connect_loaded().await;
    }

    /// Clicks pay and returns the state and reason the page stops at.
    async fn click_pay(&self) -> (String, String) {
        self.page.click("#pay").await;
        self.page.settled(&SETTLED).await
    }

    /// Loads the page, connects, clicks pay, and returns the state and reason the page stops at.
    async fn pay(&self) -> (String, String) {
        self.connect().await;
        self.click_pay().await
    }

    /// How many wallet-app links the wallet list shows.
    async fn wallet_app_links_shown(&self) -> u64 {
        self.page
            .eval("document.querySelectorAll('#wallets a').length")
            .await
            .as_u64()
            .expect("a count")
    }

    async fn hidden(&self, id: &str) -> bool {
        let hidden = self
            .page
            .eval(&format!("document.getElementById({id:?}).hidden"))
            .await;
        hidden.as_bool().expect("hidden")
    }

    /// Clicks pay on a page the wallet is connected to, and checks that the page refuses for
    /// `reason` with no wallet request after the click but the check's question of the wallet's
    /// chain, which goes out with the node's reads once the engine answered, and offers no pay
    /// button.
    async fn refused_at_the_check(&self, reason: &str) {
        let (state, why) = self.click_pay().await;
        assert_eq!((state.as_str(), why.as_str()), ("refused", reason));
        assert_eq!(
            self.requests(),
            self.connected_and_checked(),
            "a wallet request after the pay click but the check's chain"
        );
        assert!(self.hidden("pay").await, "a pay button after a refusal");
    }

    /// Every request the page made to the wallet, apart from its questions about a sent batch's
    /// status, whose number depends on how long the page waits.
    fn requests(&self) -> Vec<Request> {
        self.wallet
            .requests()
            .into_iter()
            .filter(|request| request.method != "wallet_getCallsStatus")
            .collect()
    }

    /// Waits until the page sends the wallet its first request of `method`, which the wallet holds
    /// as an open window. A page that sends a payment or ends it without that request fails here
    /// at once, with the state it shows.
    async fn window_open(&self, method: &str) {
        tokio::select! {
            () = self.wallet.requested(method, 1) => {}
            (state, reason) = self.page.settled(&PAST_PAYING) => panic!(
                "the page went on to {state} {reason} and never asked the wallet {method}"
            ),
        }
    }

    /// The path of the order's JSON route, which the page reads.
    fn order_path(&self) -> String {
        order_path(self.app.id, &self.order_id)
    }

    /// Checks that the page reads the engine `ENGINE_READS_WHILE_WAITING` more times, each within
    /// `ENGINE_READ_GAP` of the one before and with `WAIT_SLACK` on top, and still shows `state`.
    /// A page that ends the payment instead fails here at once, with the state it shows.
    async fn still_waits(&self, state: &str) {
        let path = self.order_path();
        let reads = self.page.requests_to(&path);
        let limit = ENGINE_READ_GAP
            * u32::try_from(ENGINE_READS_WHILE_WAITING).expect("a small count")
            + WAIT_SLACK;
        tokio::select! {
            () = self.page.requests_reach(&path, reads + ENGINE_READS_WHILE_WAITING, limit) => {}
            (shown, reason) = self.page.settled(&ENDED) => panic!(
                "the page showed the order {shown} {reason} while it should show {state}"
            ),
        }
        let (shown, _) = self.page.settled(&SETTLED).await;
        assert_eq!(
            shown, state,
            "the page showed the order {shown} before the engine did"
        );
    }

    /// Replaces the order's receiver the way its kind allows: the app's payout wallet for a
    /// purchase, the receiving user's link for a send. Returns the new address.
    async fn replace_receiver(&self, kind: Kind) -> Address {
        let replacement = unique_address();
        match kind {
            Kind::Purchase => self.api.set_payout(self.app.id, replacement).await,
            Kind::Send => {
                link_wallet(&self.api, self.app.id, RECEIVING_USER, replacement).await;
            }
        }
        replacement
    }

    /// Checks that nothing of the payer's moved: no `OrderPaid` log, the payer still holds the
    /// amount, and the order's receiver holds nothing.
    async fn nothing_paid(&self) {
        assert_eq!(self.chain.order_paid().await.len(), 0, "an OrderPaid log");
        assert_eq!(
            self.chain.balance(self.chain.payer).await,
            U256::from(AMOUNT),
            "the payer's balance"
        );
        assert_eq!(
            self.chain.balance(self.receiver).await,
            U256::ZERO,
            "the receiver's balance"
        );
    }

    /// How many reads of the order's payment the page sent to the node right before a text that
    /// says nothing was paid.
    fn payment_reads(&self) -> usize {
        let node = self.chain.anvil.url.as_str();
        self.page
            .sent()
            .iter()
            .filter(|sent| {
                matches!(sent, Sent::Network { url, body, .. }
                    if url.starts_with(node) && body[0]["method"] == PAYMENT_READ)
            })
            .count()
    }

    /// Checks that the state and reason the page shows are the payment another account made on
    /// the chain, with no pay button and no retry, after one read of the order's payment, and that
    /// none of the payer's tokens moved.
    async fn shows_the_payment_made_elsewhere(&self, (state, reason): (String, String)) {
        assert_eq!((state.as_str(), reason.as_str()), ("on_chain", ""));
        assert_eq!(self.page.text("#status").await, json!(ON_CHAIN_TEXT));
        assert!(self.hidden("pay").await, "a pay button on a paid order");
        assert!(self.hidden("retry").await, "a retry on a paid order");
        assert_eq!(self.payment_reads(), 1, "the reads of the order's payment");
        let paid = self.chain.order_paid().await;
        assert_eq!(paid.len(), 1, "one OrderPaid log");
        assert_ne!(paid[0].payer, self.chain.payer, "the page's payer paid");
        assert_eq!(
            self.chain.balance(self.chain.payer).await,
            U256::from(AMOUNT),
            "the payer's balance"
        );
    }

    /// Checks that the state and reason the page shows are a chain it could not read, with a
    /// retry, after it sent one read of the order's payment, and that nothing of the payer's
    /// moved.
    async fn shows_the_chain_unread(&self, (state, reason): (String, String)) {
        assert_eq!(
            (state.as_str(), reason.as_str()),
            ("refused", "node_unreachable")
        );
        assert_eq!(
            self.page.text("#status").await,
            json!(NODE_UNREACHABLE_TEXT)
        );
        assert!(!self.hidden("retry").await, "no retry offered");
        assert_eq!(self.payment_reads(), 1, "the reads of the order's payment");
        self.nothing_paid().await;
    }

    /// The labels of what the page sent from the `from`th request on, up to the last request
    /// that sent a transaction or a batch: the engine's receiver check and the order, the node's
    /// batches by what they read, and the wallet's methods. The node's batch and the wallet's
    /// chain of one check are asked at once, once the engine's receiver check answered, so the
    /// three are listed in that order in whatever order Chrome reported the two, and repeated
    /// reads of the approval wait count once.
    fn timeline(&self, from: usize) -> Vec<String> {
        let node = self.chain.anvil.url.as_str();
        let receiver = format!("{}/receiver", self.order_path());
        let mut labels: Vec<String> = self.page.sent()[from..]
            .iter()
            .filter(|sent| !matches!(sent, Sent::Network { method, .. } if method == PREFLIGHT))
            .map(|sent| match sent {
                Sent::Wallet(method) => format!("wallet {method}"),
                Sent::Network { url, body, .. } if url.starts_with(node) => {
                    let calls = body.as_array().cloned().unwrap_or_default();
                    let runs_the_payment = calls
                        .last()
                        .is_some_and(|call| call["params"][0].get("from").is_some());
                    match calls.len() {
                        CHECK_CALLS => "node check".to_owned(),
                        length if length == CHECK_CALLS + 1 && runs_the_payment => {
                            "node check with the payment run from the payer".to_owned()
                        }
                        _ => {
                            let methods: Vec<&str> = calls
                                .iter()
                                .map(|call| call["method"].as_str().unwrap_or_default())
                                .collect();
                            format!("node {}", methods.join(" "))
                        }
                    }
                }
                Sent::Network { url, .. } if url.ends_with(&receiver) => {
                    "engine receiver".to_owned()
                }
                Sent::Network { url, .. } => format!("network {url}"),
            })
            .collect();
        let last_spend = labels
            .iter()
            .rposition(|label| {
                SPENDING_METHODS
                    .iter()
                    .any(|method| label == &format!("wallet {method}"))
            })
            .expect("a request that spends");
        labels.truncate(last_spend + 1);
        let rank = |label: &str| match label {
            "engine receiver" => Some(0),
            "wallet eth_chainId" => Some(2),
            label if label.starts_with("node check") => Some(1),
            _ => None,
        };
        let mut at = 0;
        while at < labels.len() {
            let run = labels[at..]
                .iter()
                .take_while(|label| rank(label).is_some())
                .count();
            labels[at..at + run].sort_by_key(|label| rank(label));
            at += run.max(1);
        }
        labels.dedup();
        labels
    }

    fn payer(&self) -> String {
        format!("{:#x}", self.chain.payer)
    }

    fn terms(&self) -> abi::ICheckout::OrderTerms {
        let id = Uuid::parse_str(&self.order_id).expect("id");
        abi::ICheckout::OrderTerms {
            orderId: FixedBytes::from(*id.as_bytes()),
            token: self.chain.token,
            amount: U256::from(AMOUNT),
            receiver: self.receiver,
            deadline: self.deadline,
        }
    }

    fn request(&self, method: &str, params: Value) -> Request {
        Request {
            wallet: self.wallet_id.clone(),
            method: method.to_owned(),
            params,
        }
    }

    fn transaction(&self, to: Address, data: Vec<u8>) -> Request {
        self.request(
            "eth_sendTransaction",
            json!([{"from": self.payer(), "to": format!("{to:#x}"), "data": hex::encode_prefixed(data)}]),
        )
    }

    fn approve_data(&self) -> Vec<u8> {
        approveCall {
            spender: CONTRACT,
            value: U256::from(AMOUNT),
        }
        .abi_encode()
    }

    /// `pay` with the receiver check the engine gives now.
    fn pay_data(&self) -> Vec<u8> {
        let (checked_at, receiver_check) = self.receiver_check();
        abi::ICheckout::payCall {
            terms: self.terms(),
            signature: Bytes::from(self.signature.clone()),
            checkedAt: checked_at,
            receiverCheck: receiver_check,
        }
        .abi_encode()
    }

    /// The requests of connecting: the account, then the chain.
    fn connected(&self) -> Vec<Request> {
        vec![
            self.request("eth_requestAccounts", json!([])),
            self.request("eth_chainId", json!([])),
        ]
    }

    /// The wallet's chain, which each check asks with the engine and the node.
    fn chain_check(&self) -> Request {
        self.request("eth_chainId", json!([]))
    }

    /// The requests of connecting, then the chain of a check after the pay click that stopped.
    fn connected_and_checked(&self) -> Vec<Request> {
        [self.connected(), vec![self.chain_check()]].concat()
    }

    /// The requests of a pay click up to the method: the chain of the click's check, then the
    /// capabilities.
    fn pay_click(&self) -> Vec<Request> {
        vec![
            self.request("eth_chainId", json!([])),
            self.request(
                "wallet_getCapabilities",
                json!([self.payer(), [format!("{:#x}", CHAIN.get())]]),
            ),
        ]
    }

    /// The `wallet_sendCalls` request: the exact approval of the checkout contract, then `pay`.
    fn batch(&self) -> Request {
        self.request(
            "wallet_sendCalls",
            json!([{
                "version": "2.0.0",
                "chainId": format!("{:#x}", CHAIN.get()),
                "from": self.payer(),
                "atomicRequired": true,
                "calls": [
                    {"to": format!("{:#x}", self.chain.token), "data": hex::encode_prefixed(self.approve_data())},
                    {"to": format!("{CONTRACT:#x}"), "data": hex::encode_prefixed(self.pay_data())},
                ],
            }]),
        )
    }

    /// The `eth_signTypedData_v4` request of the permit for the checkout contract, the amount, and
    /// the order's deadline.
    fn permit_signature(&self) -> Request {
        self.request(
            "eth_signTypedData_v4",
            json!([self.payer(), {
                "types": {
                    "EIP712Domain": [
                        {"name": "name", "type": "string"},
                        {"name": "version", "type": "string"},
                        {"name": "chainId", "type": "uint256"},
                        {"name": "verifyingContract", "type": "address"},
                    ],
                    "Permit": [
                        {"name": "owner", "type": "address"},
                        {"name": "spender", "type": "address"},
                        {"name": "value", "type": "uint256"},
                        {"name": "nonce", "type": "uint256"},
                        {"name": "deadline", "type": "uint256"},
                    ],
                },
                "primaryType": "Permit",
                "domain": {
                    "name": TOKEN_NAME,
                    "version": TOKEN_VERSION,
                    "chainId": CHAIN.get(),
                    "verifyingContract": format!("{:#x}", self.chain.token),
                },
                "message": {
                    "owner": self.payer(),
                    "spender": format!("{CONTRACT:#x}"),
                    "value": AMOUNT.to_string(),
                    "nonce": "0",
                    "deadline": self.deadline.to_string(),
                },
            }]),
        )
    }

    /// `payWithPermit` with the permit signature the wallet gave and the receiver check the
    /// engine gives now.
    fn pay_with_permit(&self) -> Request {
        let signature = self.wallet.signatures().pop().expect("a permit signature");
        assert_eq!(signature.len(), SIGNATURE_BYTES);
        let v = signature[SIGNATURE_BYTES - 1];
        let (checked_at, receiver_check) = self.receiver_check();
        let call = abi::ICheckout::payWithPermitCall {
            terms: self.terms(),
            signature: Bytes::from(self.signature.clone()),
            checkedAt: checked_at,
            receiverCheck: receiver_check,
            v: if v < RECOVERY_BASE {
                v + RECOVERY_BASE
            } else {
                v
            },
            r: FixedBytes::from_slice(&signature[..SIGNATURE_HALF]),
            s: FixedBytes::from_slice(&signature[SIGNATURE_HALF..2 * SIGNATURE_HALF]),
        };
        self.transaction(CONTRACT, call.abi_encode())
    }

    fn approval(&self) -> Request {
        self.transaction(self.chain.token, self.approve_data())
    }

    fn pay_call(&self) -> Request {
        self.transaction(CONTRACT, self.pay_data())
    }

    /// The check's chain, then the batch.
    fn batch_requests(&self) -> Vec<Request> {
        vec![self.chain_check(), self.batch()]
    }

    /// The permit signature, then the check's chain and `payWithPermit`.
    fn permit_requests(&self) -> Vec<Request> {
        vec![
            self.permit_signature(),
            self.chain_check(),
            self.pay_with_permit(),
        ]
    }

    /// The exact approval, then `pay`, each after the check's chain.
    fn approval_then_pay(&self) -> Vec<Request> {
        vec![
            self.chain_check(),
            self.approval(),
            self.chain_check(),
            self.pay_call(),
        ]
    }

    /// `pay` alone, after the check's chain.
    fn pay_alone(&self) -> Vec<Request> {
        vec![self.chain_check(), self.pay_call()]
    }

    /// Checks that the chain holds one `OrderPaid` log, with the order's terms and the payer, and
    /// that the receiver holds the amount.
    async fn paid_on_chain(&self) {
        let paid = self.chain.order_paid().await;
        assert_eq!(paid.len(), 1, "one OrderPaid log");
        let log = &paid[0];
        let terms = self.terms();
        assert_eq!(
            (
                log.orderId,
                log.payer,
                log.receiver,
                log.token,
                log.amount,
                log.deadline
            ),
            (
                terms.orderId,
                self.chain.payer,
                terms.receiver,
                terms.token,
                terms.amount,
                terms.deadline
            ),
            "the OrderPaid log does not carry the order's terms"
        );
        assert_eq!(self.chain.balance(self.receiver).await, U256::from(AMOUNT));
    }

    /// Checks that the page shows the payment as sent, and not as paid, until the engine says the
    /// order is paid: it reads the order twice more and still shows it sent. Then the order
    /// becomes `unsafe` as the chain reader would mark it, and the page shows it paid.
    async fn paid_only_once_the_engine_says_so(&self) {
        self.still_waits("sent").await;
        self.paid_once_the_engine_says_so().await;
    }

    /// Marks the order `unsafe` as the chain reader would, and checks that the page shows it paid
    /// by its next read of the engine.
    async fn paid_once_the_engine_says_so(&self) {
        self.api.pay(&self.order_id, self.chain.payer).await;
        let (state, reason) = self
            .page
            .state_within(ENGINE_POLL + ANSWER_TIME_LIMIT + WAIT_SLACK, &ENDED)
            .await;
        assert_eq!((state.as_str(), reason.as_str()), ("unsafe", ""));
        assert!(self.hidden("pay").await, "a pay button on a paid order");
    }

    /// Checks that every request the page sent to the network went to the engine or to the node,
    /// and that no script of the page threw, then closes the page.
    async fn close(self) {
        let engine = format!("{}/", self.api.origin);
        let node = self.chain.anvil.url.as_str();
        for url in self.page.requests() {
            assert!(
                url.starts_with(DATA_SCHEME) || url.starts_with(&engine) || url.starts_with(node),
                "the page sent a request to {url}"
            );
        }
        assert_eq!(
            self.page.exceptions(),
            Vec::<String>::new(),
            "the page's scripts threw"
        );
        self.page.close().await;
    }
}

/// `value` base units of a token of `decimals` as the page shows them: whole units, then the
/// fraction with no trailing zeros.
fn decimal_text(value: u128, decimals: u32) -> String {
    let unit = 10u128.pow(decimals);
    let (whole, fraction) = (value / unit, value % unit);
    if fraction == 0 {
        return whole.to_string();
    }
    let fraction = format!("{fraction:0width$}", width = decimals as usize);
    format!("{whole}.{}", fraction.trim_end_matches('0'))
}

#[test]
fn decimal_text_matches_the_page() {
    assert_eq!(decimal_text(0, TOKEN_DECIMALS), "0");
    assert_eq!(decimal_text(1, TOKEN_DECIMALS), "0.000001");
    assert_eq!(decimal_text(1_500_000, TOKEN_DECIMALS), "1.5");
    assert_eq!(
        decimal_text(u128::from(AMOUNT), TOKEN_DECIMALS),
        AMOUNT_TEXT
    );
}

// The three ways to pay.

#[tokio::test]
async fn an_order_is_paid_by_one_atomic_batch() {
    let checkout = Checkout::open(Setup::default()).await;
    checkout.ready().await;
    // Before any wallet request, the page shows the app, the exact amount, and the fee.
    assert_eq!(checkout.wallet.requests(), vec![]);
    assert_eq!(checkout.page.text("#app-name").await, json!("app"));
    assert_eq!(checkout.page.text("#amount").await, json!(AMOUNT_TEXT));
    assert_eq!(checkout.page.text("#symbol").await, json!(SYMBOL));
    let gas_price = u128::from(crate::anvil::quantity(
        &checkout.chain.anvil.rpc("eth_gasPrice", json!([])).await,
    ));
    let fee = format!(
        "about {} ETH",
        decimal_text(FEE_GAS_UNITS * gas_price, ETH_DECIMALS)
    );
    assert_eq!(checkout.page.text("#fee").await, json!(fee));
    assert!(
        checkout.hidden("receiver").await,
        "a purchase shows no receiver"
    );

    checkout.connect_loaded().await;
    let click = checkout.page.sent().len();
    let (state, reason) = checkout.click_pay().await;
    assert_eq!((state.as_str(), reason.as_str()), ("sent", ""));
    let expected = [
        checkout.connected(),
        checkout.pay_click(),
        checkout.batch_requests(),
    ]
    .concat();
    assert_eq!(
        checkout.requests(),
        expected,
        "the wallet requests of a batch payment"
    );
    assert_eq!(
        checkout.timeline(click),
        [
            "engine receiver",
            "node check",
            "wallet eth_chainId",
            "wallet wallet_getCapabilities",
            "engine receiver",
            "node check",
            "wallet eth_chainId",
            "wallet wallet_sendCalls",
        ],
        "the requests from the pay click to the batch"
    );
    checkout.paid_on_chain().await;
    assert_eq!(
        checkout.chain.allowance(checkout.chain.payer).await,
        U256::ZERO
    );
    checkout.paid_only_once_the_engine_says_so().await;
    // The page asked for the batch's status only by the id the wallet answered.
    let ids = checkout.wallet.batch_ids();
    let statuses: Vec<Request> = checkout
        .wallet
        .requests()
        .into_iter()
        .filter(|request| request.method == "wallet_getCallsStatus")
        .collect();
    assert!(!statuses.is_empty(), "no wallet_getCallsStatus request");
    for request in statuses {
        assert_eq!(request.params, json!(ids), "a status asked by another id");
    }
    checkout.close().await;
}

#[tokio::test]
async fn an_order_is_paid_by_permit() {
    let checkout = Checkout::open(Setup {
        behavior: no_batch(),
        ..Setup::default()
    })
    .await;
    checkout.connect().await;
    let click = checkout.page.sent().len();
    let (state, reason) = checkout.click_pay().await;
    assert_eq!((state.as_str(), reason.as_str()), ("sent", ""));
    let expected = [
        checkout.connected(),
        checkout.pay_click(),
        checkout.permit_requests(),
    ]
    .concat();
    assert_eq!(
        checkout.requests(),
        expected,
        "the wallet requests of a permit payment"
    );
    assert_eq!(
        checkout.timeline(click),
        [
            "engine receiver",
            "node check",
            "wallet eth_chainId",
            "wallet wallet_getCapabilities",
            "wallet eth_signTypedData_v4",
            "engine receiver",
            "node check with the payment run from the payer",
            "wallet eth_chainId",
            "wallet eth_sendTransaction",
        ],
        "the requests from the pay click to payWithPermit"
    );
    checkout.paid_on_chain().await;
    assert_eq!(
        checkout.chain.allowance(checkout.chain.payer).await,
        U256::ZERO
    );
    assert_eq!(
        checkout.chain.nonce(checkout.chain.payer).await,
        U256::from(1)
    );
    checkout.paid_only_once_the_engine_says_so().await;
    checkout.close().await;
}

#[tokio::test]
async fn an_order_is_paid_by_exact_approval_when_the_permit_domain_differs() {
    let checkout = Checkout::open(Setup {
        behavior: no_batch(),
        ..Setup::default()
    })
    .await;
    checkout.chain.set_domain_name(OTHER_DOMAIN_NAME).await;
    checkout.connect().await;
    let click = checkout.page.sent().len();
    let (state, reason) = checkout.click_pay().await;
    assert_eq!((state.as_str(), reason.as_str()), ("sent", ""));
    let expected = [
        checkout.connected(),
        checkout.pay_click(),
        checkout.approval_then_pay(),
    ]
    .concat();
    assert_eq!(
        checkout.requests(),
        expected,
        "the wallet requests of an exact approval"
    );
    assert_eq!(
        checkout.timeline(click),
        [
            "engine receiver",
            "node check",
            "wallet eth_chainId",
            "wallet wallet_getCapabilities",
            "engine receiver",
            "node check",
            "wallet eth_chainId",
            "wallet eth_sendTransaction",
            "node eth_getTransactionReceipt eth_call",
            "engine receiver",
            "node check with the payment run from the payer",
            "wallet eth_chainId",
            "wallet eth_sendTransaction",
        ],
        "the requests from the pay click to pay"
    );
    checkout.paid_on_chain().await;
    assert_eq!(
        checkout.chain.allowance(checkout.chain.payer).await,
        U256::ZERO
    );
    checkout.paid_only_once_the_engine_says_so().await;
    checkout.close().await;
}

// An order of a checkout contract that was replaced after the order was created: with the same
// key, the order is paid on its own contract; with another key, the page stops for good before
// any wallet request.

/// Pays an order of `CONTRACT` after `replace_the_contract` put another contract with the same
/// signer in use, by the batch, or with `payWithPermit` for a wallet with no batch. The page asks
/// the wallet exactly what it asks for an order of the contract in use, and the payment lands on
/// `CONTRACT`, with the receiver check the engine signed for `CONTRACT`.
async fn paid_on_its_own_contract_after_a_replacement(batch: bool) -> Checkout {
    let mut checkout = Checkout::open(Setup {
        behavior: if batch {
            Behavior::default()
        } else {
            no_batch()
        },
        ..Setup::default()
    })
    .await;
    let next = checkout.replace_the_contract(SIGNER_KEY, SIGNER).await;
    checkout.connect().await;
    let (state, reason) = checkout.click_pay().await;
    assert_eq!((state.as_str(), reason.as_str()), ("sent", ""));
    let expected = [
        checkout.connected(),
        checkout.pay_click(),
        if batch {
            checkout.batch_requests()
        } else {
            checkout.permit_requests()
        },
    ]
    .concat();
    assert_eq!(
        checkout.requests(),
        expected,
        "the wallet requests of a payment of an order of the replaced contract"
    );
    checkout.paid_on_chain().await;
    assert_eq!(
        checkout.chain.balance(next).await,
        U256::ZERO,
        "the new contract holds tokens"
    );
    checkout.paid_only_once_the_engine_says_so().await;
    checkout
}

#[tokio::test]
async fn an_order_of_a_contract_replaced_with_the_same_key_is_paid_on_its_own_contract_by_the_batch()
 {
    let checkout = paid_on_its_own_contract_after_a_replacement(true).await;
    checkout.close().await;
}

#[tokio::test]
async fn an_order_of_a_contract_replaced_with_the_same_key_is_paid_on_its_own_contract_with_pay_with_permit()
 {
    let checkout = paid_on_its_own_contract_after_a_replacement(false).await;
    assert_eq!(
        checkout.chain.nonce(checkout.chain.payer).await,
        U256::from(1)
    );
    checkout.close().await;
}

/// The contract in use is replaced by one whose signer is `OTHER_SIGNER`, and the engine's key is
/// `OTHER_SIGNER`'s. The engine refuses the order's receiver check, so the page stops at the pay
/// click with the final text, no retry and no pay button, and the wallet got no request after the
/// click but the check's chain: no `wallet_getCapabilities`, no `wallet_sendCalls`, no
/// `eth_signTypedData_v4`, and no `eth_sendTransaction`. The wallet has no batch, so a page that
/// went on would ask for the permit.
#[tokio::test]
async fn an_order_of_a_contract_replaced_with_another_key_shows_the_final_text_and_asks_the_wallet_nothing()
 {
    let mut checkout = Checkout::open(Setup {
        behavior: no_batch(),
        ..Setup::default()
    })
    .await;
    checkout
        .replace_the_contract(OTHER_SIGNER_KEY, OTHER_SIGNER)
        .await;
    checkout.connect().await;
    checkout.refused_at_the_check("signing_key_rotated").await;
    assert_eq!(checkout.page.text("#status").await, json!(KEY_ROTATED_TEXT));
    assert!(checkout.hidden("retry").await, "a retry offered");
    for method in [
        "wallet_getCapabilities",
        "wallet_sendCalls",
        "eth_signTypedData_v4",
        "eth_sendTransaction",
    ] {
        assert!(
            checkout
                .wallet
                .requests()
                .iter()
                .all(|request| request.method != method),
            "the wallet got {method}"
        );
    }
    checkout.nothing_paid().await;
    checkout.close().await;
}

// The receiver check each payment carries: the page's window on its age, a confirmation after its
// lifetime, and the checkout contract's own errors in the node's run of a payment.

/// A connected page whose engine stored a block that dates its receiver check `age` seconds
/// before the node's newest block, where `age` below zero dates it after that block.
async fn connected_with_a_check_aged(age: i64) -> Checkout {
    let checkout = Checkout::open(Setup::default()).await;
    checkout.connect().await;
    let newest = checkout.chain.time().await;
    let stored = newest
        .checked_add_signed(i64::try_from(RECEIVER_CHECK_BACKDATE_SECONDS).expect("small") - age)
        .expect("a block time");
    checkout.store_block(stored).await;
    assert_eq!(
        i64::try_from(newest).expect("time")
            - i64::try_from(checkout.receiver_check().0).expect("time"),
        age
    );
    checkout
}

/// Checks that the page refuses the pay click for the receiver check's window with its own text
/// and a retry, and that the retry pays once the engine stored the node's newest block.
async fn stopped_at_the_window_and_the_retry_pays(checkout: &Checkout) {
    checkout.refused_at_the_check("receiver_check_window").await;
    assert_eq!(
        checkout.page.text("#status").await,
        json!(RECEIVER_CHECK_WINDOW_TEXT)
    );
    assert!(!checkout.hidden("retry").await, "no retry offered");
    checkout.nothing_paid().await;
    let refused = checkout.requests();
    checkout.store_block(checkout.chain.time().await).await;
    checkout.page.click("#retry").await;
    let (state, reason) = checkout.page.settled(&SETTLED).await;
    assert_eq!((state.as_str(), reason.as_str()), ("sent", ""));
    let expected = [refused, checkout.pay_click(), checkout.batch_requests()].concat();
    assert_eq!(checkout.requests(), expected);
    checkout.paid_on_chain().await;
}

/// Checks that the page pays by the batch with the receiver check of `connected_with_a_check_aged`.
async fn paid_with_the_aged_check(checkout: &Checkout) {
    let (state, reason) = checkout.click_pay().await;
    assert_eq!((state.as_str(), reason.as_str()), ("sent", ""));
    let expected = [
        checkout.connected(),
        checkout.pay_click(),
        checkout.batch_requests(),
    ]
    .concat();
    assert_eq!(checkout.requests(), expected);
    checkout.paid_on_chain().await;
}

#[tokio::test]
async fn a_receiver_check_41_seconds_old_stops_the_pay_click_and_the_retry_pays() {
    let checkout = connected_with_a_check_aged(41).await;
    stopped_at_the_window_and_the_retry_pays(&checkout).await;
    checkout.close().await;
}

#[tokio::test]
async fn a_receiver_check_40_seconds_old_asks_the_wallet_and_pays() {
    let checkout = connected_with_a_check_aged(40).await;
    paid_with_the_aged_check(&checkout).await;
    checkout.close().await;
}

#[tokio::test]
async fn a_receiver_check_dated_at_the_newest_block_asks_the_wallet_and_pays() {
    let checkout = connected_with_a_check_aged(0).await;
    paid_with_the_aged_check(&checkout).await;
    checkout.close().await;
}

#[tokio::test]
async fn a_receiver_check_dated_one_second_after_the_newest_block_stops_the_pay_click() {
    let checkout = connected_with_a_check_aged(-1).await;
    stopped_at_the_window_and_the_retry_pays(&checkout).await;
    checkout.close().await;
}

/// Holds `guarded`'s request, the batch, `payWithPermit`, or `pay` after an allowance that covers
/// the amount, while the page shows the seconds left, then mines a block
/// `PAST_THE_CHECKS_LIFETIME_SECONDS` after the request's `checkedAt` and lets the request go: the
/// payment reverts on chain, the page says that nothing was paid with a retry, and the retry, once
/// the engine stored the newest block, pays with a new receiver check.
async fn confirmed_after_the_checks_lifetime(guarded: Guarded) {
    let checkout = Checkout::open(Setup {
        behavior: if guarded == Guarded::Batch {
            Behavior::default()
        } else {
            no_batch()
        },
        ..Setup::default()
    })
    .await;
    if guarded == Guarded::Pay {
        checkout.chain.set_domain_name(OTHER_DOMAIN_NAME).await;
        checkout.chain.approve_from_payer(CONTRACT, AMOUNT).await;
    }
    checkout.connect().await;
    let method = if guarded == Guarded::Batch {
        "wallet_sendCalls"
    } else {
        "eth_sendTransaction"
    };
    checkout.wallet.hold(method);
    checkout.page.click("#pay").await;
    checkout.window_open(method).await;
    let first = [
        checkout.connected(),
        checkout.pay_click(),
        match guarded {
            Guarded::Batch => checkout.batch_requests(),
            Guarded::PayWithPermit => checkout.permit_requests(),
            Guarded::Pay | Guarded::Approval => checkout.pay_alone(),
        },
    ]
    .concat();
    assert_eq!(
        checkout.requests(),
        first,
        "the requests up to the held one"
    );
    // At the check, the node's newest block was at least 11 seconds after the check's checkedAt
    // (10 seconds of the engine's backdating and the order's mint), so at most 109 of the
    // contract's 120 seconds are left, and the page shows 6 fewer: at most 103. A slow test run
    // leaves fewer, never none.
    let left = checkout
        .time_left()
        .await
        .expect("the page shows that the time to confirm is up");
    assert!(
        (1..=103).contains(&left),
        "the page shows {left} seconds left"
    );
    let (checked_at, _) = checkout.receiver_check();
    checkout
        .chain
        .mine_at(checked_at + PAST_THE_CHECKS_LIFETIME_SECONDS)
        .await;
    checkout.wallet.release(method);
    let (state, reason) = checkout.page.state_within(WAIT_SLACK, &ENDED).await;
    assert_eq!(
        (state.as_str(), reason.as_str()),
        ("refused", "payment_failed")
    );
    assert_eq!(
        checkout.page.text("#status").await,
        json!(PAYMENT_FAILED_TEXT)
    );
    assert!(!checkout.hidden("retry").await, "no retry offered");
    checkout.nothing_paid().await;
    assert_eq!(checkout.requests(), first);

    checkout.store_block(checkout.chain.time().await).await;
    assert_ne!(checkout.receiver_check().0, checked_at);
    checkout.page.click("#retry").await;
    let (state, reason) = checkout.page.settled(&SETTLED).await;
    assert_eq!((state.as_str(), reason.as_str()), ("sent", ""));
    let retried = match guarded {
        Guarded::Batch => checkout.batch_requests(),
        Guarded::PayWithPermit => checkout.permit_requests(),
        Guarded::Pay | Guarded::Approval => checkout.pay_alone(),
    };
    assert_eq!(
        checkout.requests(),
        [first, checkout.pay_click(), retried].concat(),
        "the retry's payment does not carry the engine's new receiver check"
    );
    checkout.paid_on_chain().await;
    checkout.close().await;
}

/// A send whose deadline comes 37 seconds after the chain's newest block, before the receiver
/// check's end 120 - 11 = 109 seconds after it. While the batch waits in the wallet, the page
/// counts down whole seconds from at most 37 - 6 = 31, never up, and shows the time-up text once
/// less than one whole second of those 31 is left: the chain does not move on here, so not before
/// 30 seconds after the pay click. The test leaves the batch open in the wallet, as a user who
/// reads the text does not confirm it, and nothing is paid.
#[tokio::test]
async fn the_time_left_of_an_order_whose_deadline_comes_first_ends_before_the_deadline() {
    // The order's mint mines one block after the order's newest block.
    const SEND_LIFETIME_SECONDS: u64 = 38;
    const DEADLINE_AFTER_THE_NEWEST_BLOCK: u64 = 37;
    let checkout = Checkout::open(Setup {
        kind: Kind::Send,
        send_lifetime: SEND_LIFETIME_SECONDS,
        ..Setup::default()
    })
    .await;
    checkout.connect().await;
    assert_eq!(
        checkout.deadline - checkout.chain.time().await,
        DEADLINE_AFTER_THE_NEWEST_BLOCK
    );
    checkout.wallet.hold("wallet_sendCalls");
    let clicked = tokio::time::Instant::now();
    checkout.page.click("#pay").await;
    checkout.window_open("wallet_sendCalls").await;
    let most = DEADLINE_AFTER_THE_NEWEST_BLOCK - CONFIRM_MARGIN_SECONDS;
    let mut shown = checkout
        .time_left()
        .await
        .expect("the page shows that the time to confirm is up");
    assert!(
        (1..=most).contains(&shown),
        "the page shows {shown} seconds left, more than the deadline allows"
    );
    while let Some(left) = checkout.time_left().await {
        assert!(
            left <= shown,
            "the time left went up from {shown} to {left}"
        );
        shown = left;
        assert!(
            clicked.elapsed() < Duration::from_secs(most) + WAIT_SLACK,
            "the page still shows {shown} seconds left"
        );
        tokio::time::sleep(READ_PAUSE).await;
    }
    assert!(
        clicked.elapsed() >= Duration::from_secs(most - 1),
        "the time was up after {:?}, before the last whole second of the 31",
        clicked.elapsed()
    );
    assert_eq!(
        checkout.deadline - checkout.chain.time().await,
        DEADLINE_AFTER_THE_NEWEST_BLOCK,
        "the chain moved on"
    );
    checkout.nothing_paid().await;
    checkout.close().await;
}

/// A send whose deadline comes 12 seconds after the chain's newest block, so each check's node read
/// leaves 12 - 6 = 6 seconds to confirm. The wallet answers the chain read of the check right
/// before the batch only once those 6 seconds have passed, as a slow wallet does: the time is the
/// case itself, and the page shows nothing while it waits for that answer. The page reads the time
/// left at the moment it would ask for the batch, finds none, asks the wallet for no batch, and
/// stops with the deadline's final text. Nothing is paid.
#[tokio::test]
async fn a_batch_with_no_time_left_at_its_ask_after_a_slow_chain_read_is_never_asked() {
    // The order's mint mines one block after the order's newest block.
    const SEND_LIFETIME_SECONDS: u64 = 13;
    const DEADLINE_AFTER_THE_NEWEST_BLOCK: u64 = 12;
    /// The chain reads before the batch's: the connect step's, and the pay click's check's.
    const CHAIN_READS_BEFORE_THE_BATCHS: usize = 2;
    let checkout = Checkout::open(Setup {
        kind: Kind::Send,
        send_lifetime: SEND_LIFETIME_SECONDS,
        ..Setup::default()
    })
    .await;
    checkout.connect().await;
    assert_eq!(
        checkout.deadline - checkout.chain.time().await,
        DEADLINE_AFTER_THE_NEWEST_BLOCK
    );
    checkout.wallet.hold("wallet_getCapabilities");
    checkout.page.click("#pay").await;
    checkout.window_open("wallet_getCapabilities").await;
    checkout.wallet.hold("eth_chainId");
    checkout.wallet.release("wallet_getCapabilities");
    checkout
        .wallet
        .requested("eth_chainId", CHAIN_READS_BEFORE_THE_BATCHS + 1)
        .await;
    let left_at_the_read = DEADLINE_AFTER_THE_NEWEST_BLOCK - CONFIRM_MARGIN_SECONDS;
    tokio::time::sleep(Duration::from_secs(left_at_the_read + 1)).await;
    checkout.wallet.release("eth_chainId");
    let (state, reason) = checkout.page.settled(&PAST_PAYING).await;
    assert_eq!((state.as_str(), reason.as_str()), ("refused", "deadline"));
    assert_eq!(checkout.page.text("#status").await, json!(DEADLINE_TEXT));
    assert_eq!(
        checkout.requests(),
        [
            checkout.connected(),
            checkout.pay_click(),
            vec![checkout.chain_check()],
        ]
        .concat(),
        "the wallet requests: no batch with no time left"
    );
    assert_eq!(
        checkout.deadline - checkout.chain.time().await,
        DEADLINE_AFTER_THE_NEWEST_BLOCK,
        "the chain moved on"
    );
    checkout.nothing_paid().await;
    checkout.close().await;
}

#[tokio::test]
async fn a_batch_confirmed_after_its_checks_lifetime_fails_on_chain_and_the_retry_pays() {
    confirmed_after_the_checks_lifetime(Guarded::Batch).await;
}

#[tokio::test]
async fn a_pay_with_permit_confirmed_after_its_checks_lifetime_fails_on_chain_and_the_retry_pays() {
    confirmed_after_the_checks_lifetime(Guarded::PayWithPermit).await;
}

#[tokio::test]
async fn a_pay_confirmed_after_its_checks_lifetime_fails_on_chain_and_the_retry_pays() {
    confirmed_after_the_checks_lifetime(Guarded::Pay).await;
}

#[tokio::test]
async fn a_pay_with_permit_the_node_shows_reverting_with_a_checkout_error_asks_for_no_approval() {
    // The signer's signature of the order is spoiled, so the node's run of payWithPermit reverts
    // with the checkout contract's InvalidSignature, which an approval cannot change.
    let checkout = Checkout::open(Setup {
        kind: Kind::Send,
        behavior: no_batch(),
        spoiled_signature: true,
        ..Setup::default()
    })
    .await;
    let (state, reason) = checkout.pay().await;
    assert_eq!(
        (state.as_str(), reason.as_str()),
        ("refused", "payment_reverts")
    );
    assert_eq!(
        checkout.requests(),
        [
            checkout.connected(),
            checkout.pay_click(),
            vec![checkout.permit_signature(), checkout.chain_check()],
        ]
        .concat(),
        "a wallet request after the node's run of payWithPermit reverted"
    );
    checkout.nothing_paid().await;
    assert_eq!(
        checkout.chain.allowance(checkout.chain.payer).await,
        U256::ZERO
    );
    checkout.close().await;
}

#[tokio::test]
async fn a_pay_with_permit_whose_check_the_node_shows_outside_the_window_asks_for_no_approval() {
    let checkout = Checkout::open(Setup {
        behavior: no_batch(),
        ..Setup::default()
    })
    .await;
    checkout.connect().await;
    checkout.wallet.hold("eth_signTypedData_v4");
    checkout.page.click("#pay").await;
    checkout.window_open("eth_signTypedData_v4").await;
    // While the permit window is open, the engine stores a block 11 seconds after the node's
    // newest, so its next check is dated 1 second after that block: the node's run of
    // payWithPermit reverts with the checkout contract's ReceiverCheckOutsideWindow.
    let newest = checkout.chain.time().await;
    checkout
        .store_block(newest + RECEIVER_CHECK_BACKDATE_SECONDS + 1)
        .await;
    checkout.wallet.release("eth_signTypedData_v4");
    let (state, reason) = checkout.page.settled(&SETTLED).await;
    assert_eq!(
        (state.as_str(), reason.as_str()),
        ("refused", "receiver_check_window")
    );
    let refused = [
        checkout.connected(),
        checkout.pay_click(),
        vec![checkout.permit_signature(), checkout.chain_check()],
    ]
    .concat();
    assert_eq!(
        checkout.requests(),
        refused,
        "a wallet request after the node's run of payWithPermit reverted"
    );
    assert!(!checkout.hidden("retry").await, "no retry offered");
    checkout.nothing_paid().await;
    // Once the engine's newest block is the node's again, the retry pays by permit.
    checkout.store_block(newest).await;
    checkout.page.click("#retry").await;
    let (state, reason) = checkout.page.settled(&SETTLED).await;
    assert_eq!((state.as_str(), reason.as_str()), ("sent", ""));
    assert_eq!(
        checkout.requests(),
        [refused, checkout.pay_click(), checkout.permit_requests()].concat()
    );
    checkout.paid_on_chain().await;
    checkout.close().await;
}

// Refusals with no wallet request after the pay click but the check's question of the wallet's
// chain. Each test connects first and changes the engine or the chain after, so the page learns of
// the change only at the click.

#[tokio::test]
async fn a_purchase_whose_payout_wallet_changed_is_refused() {
    let checkout = Checkout::open(Setup::default()).await;
    checkout.connect().await;
    checkout
        .api
        .set_payout(checkout.app.id, unique_address())
        .await;
    checkout.refused_at_the_check("receiver_changed").await;
    checkout.close().await;
}

#[tokio::test]
async fn a_send_whose_receiving_link_changed_is_refused() {
    let checkout = Checkout::open(Setup {
        kind: Kind::Send,
        ..Setup::default()
    })
    .await;
    checkout.ready().await;
    // A send shows the receiver's full address before any wallet request.
    assert_eq!(checkout.wallet.requests(), vec![]);
    assert_eq!(
        checkout.page.text("#receiver").await,
        json!(checkout.receiver.to_checksum(None))
    );
    assert!(
        !checkout.hidden("receiver").await,
        "a send hides its receiver"
    );
    checkout.connect_loaded().await;
    link_wallet(
        &checkout.api,
        checkout.app.id,
        RECEIVING_USER,
        unique_address(),
    )
    .await;
    checkout.refused_at_the_check("receiver_changed").await;
    checkout.close().await;
}

/// Pays the order from another account after the page connected, replacing the receiver too when
/// `receiver_changed`, and checks that the pay click shows the payment on the chain with no
/// wallet request and no word of a new order, waits while the engine still says waiting, and
/// shows paid once the engine does.
async fn a_payment_on_the_chain_is_shown_until_the_engine_says_paid(receiver_changed: bool) {
    let checkout = Checkout::open(Setup::default()).await;
    checkout.connect().await;
    checkout
        .chain
        .pay_from_another_account(checkout.terms(), Bytes::from(checkout.signature.clone()))
        .await;
    if receiver_changed {
        checkout.replace_receiver(Kind::Purchase).await;
    }
    let (state, reason) = checkout.click_pay().await;
    assert_eq!((state.as_str(), reason.as_str()), ("on_chain", ""));
    assert_eq!(checkout.page.text("#status").await, json!(ON_CHAIN_TEXT));
    assert_eq!(
        checkout.requests(),
        checkout.connected_and_checked(),
        "a wallet request after the pay click but the check's chain"
    );
    assert!(checkout.hidden("pay").await, "a pay button on a paid order");
    assert!(checkout.hidden("retry").await, "a retry on a paid order");
    checkout.still_waits("on_chain").await;
    checkout.paid_once_the_engine_says_so().await;
    checkout.close().await;
}

#[tokio::test]
async fn an_order_paid_on_chain_that_the_engine_has_as_waiting_shows_the_payment_then_paid() {
    a_payment_on_the_chain_is_shown_until_the_engine_says_paid(false).await;
}

#[tokio::test]
async fn an_order_paid_on_chain_shows_the_payment_and_not_the_changed_receiver() {
    a_payment_on_the_chain_is_shown_until_the_engine_says_paid(true).await;
}

#[tokio::test]
async fn an_order_the_engine_has_as_paid_shows_paid_with_no_pay_button() {
    let checkout = Checkout::open(Setup::default()).await;
    checkout.api.pay(&checkout.order_id, unique_address()).await;
    let (state, reason) = checkout.load().await;
    assert_eq!((state.as_str(), reason.as_str()), ("unsafe", ""));
    assert!(checkout.hidden("pay").await, "a pay button on a paid order");
    assert_eq!(
        checkout
            .page
            .eval("document.querySelectorAll('#wallets button').length")
            .await,
        json!(0)
    );
    assert_eq!(checkout.wallet.requests(), vec![]);
    checkout.close().await;
}

#[tokio::test]
async fn a_paused_token_is_refused() {
    let checkout = Checkout::open(Setup::default()).await;
    checkout.connect().await;
    checkout.chain.set_paused().await;
    checkout.refused_at_the_check("paused").await;
    checkout.close().await;
}

#[tokio::test]
async fn a_blacklisted_payer_is_refused() {
    let checkout = Checkout::open(Setup::default()).await;
    checkout.connect().await;
    checkout.chain.blacklist(checkout.chain.payer).await;
    checkout.refused_at_the_check("payer_blacklisted").await;
    checkout.close().await;
}

#[tokio::test]
async fn a_blacklisted_receiver_is_refused() {
    let checkout = Checkout::open(Setup::default()).await;
    checkout.connect().await;
    checkout.chain.blacklist(checkout.receiver).await;
    checkout.refused_at_the_check("receiver_blacklisted").await;
    checkout.close().await;
}

#[tokio::test]
async fn a_blacklisted_checkout_contract_is_refused() {
    let checkout = Checkout::open(Setup::default()).await;
    checkout.connect().await;
    checkout.chain.blacklist(CONTRACT).await;
    checkout.refused_at_the_check("checkout_blacklisted").await;
    checkout.close().await;
}

#[tokio::test]
async fn a_retired_checkout_contract_is_refused() {
    let checkout = Checkout::open(Setup::default()).await;
    checkout.connect().await;
    let signer = open_order_signer(
        KeySource::PlainKey(Secret::new(SIGNER_KEY.to_owned())),
        DEPLOYMENT,
    )
    .await
    .expect("signer");
    let signature = signer.sign_retire().await.expect("retire signature");
    checkout.chain.retire(signature.to_vec()).await;
    checkout.refused_at_the_check("retired").await;
    checkout.close().await;
}

#[tokio::test]
async fn a_balance_one_base_unit_short_is_refused() {
    let checkout = Checkout::open(Setup {
        balance: AMOUNT - 1,
        ..Setup::default()
    })
    .await;
    checkout.connect().await;
    checkout.refused_at_the_check("balance").await;
    checkout.close().await;
}

#[tokio::test]
async fn an_order_past_its_deadline_is_refused() {
    let checkout = Checkout::open(Setup::default()).await;
    checkout.connect().await;
    // A block at the deadline itself: the payment would land in a later block.
    checkout.chain.mine_at(checkout.deadline).await;
    checkout.refused_at_the_check("deadline").await;
    checkout.close().await;
}

#[tokio::test]
async fn an_order_inside_the_pay_cutoff_is_refused() {
    let checkout = Checkout::open(Setup {
        pay_cutoff: Duration::from_secs(PAY_CUTOFF_SECONDS),
        ..Setup::default()
    })
    .await;
    checkout.connect().await;
    checkout
        .chain
        .mine_at(checkout.deadline - INSIDE_THE_CUTOFF_SECONDS)
        .await;
    checkout.refused_at_the_check("deadline").await;
    checkout.close().await;
}

/// Connects a wallet on another chain that does not switch and writes its chain id with `zeros`
/// leading zeros, and checks that the page refuses it with the switch as its last request, no
/// pay button, and a retry.
async fn another_chain_is_refused_at_connect(zeros: usize) -> Checkout {
    let checkout = Checkout::open(Setup {
        behavior: Behavior {
            chain: ANOTHER_CHAIN,
            chain_id_zeros: zeros,
            switches: false,
            ..Behavior::default()
        },
        ..Setup::default()
    })
    .await;
    checkout.ready().await;
    checkout.page.click("#wallets button").await;
    let (state, reason) = checkout.page.settled(&SETTLED).await;
    assert_eq!(
        (state.as_str(), reason.as_str()),
        ("refused", "wrong_chain")
    );
    let mut expected = checkout.connected();
    expected.push(checkout.request(
        "wallet_switchEthereumChain",
        json!([{"chainId": format!("{:#x}", CHAIN.get())}]),
    ));
    assert_eq!(checkout.requests(), expected);
    assert!(
        checkout.hidden("pay").await,
        "a pay button on another chain"
    );
    assert!(!checkout.hidden("retry").await, "no retry offered");
    checkout
}

#[tokio::test]
async fn a_wallet_on_another_chain_is_refused_and_the_retry_after_a_switch_by_hand_pays() {
    let checkout = another_chain_is_refused_at_connect(0).await;
    let refused = checkout.requests();
    // The user moves the wallet to the order's chain in the wallet's own window, and tries again.
    checkout.wallet.set_chain(CHAIN.get());
    checkout.page.click("#retry").await;
    let (state, reason) = checkout.page.settled(&SETTLED).await;
    assert_eq!((state.as_str(), reason.as_str()), ("connected", ""));
    let (state, reason) = checkout.click_pay().await;
    assert_eq!((state.as_str(), reason.as_str()), ("sent", ""));
    let expected = [
        refused,
        checkout.connected(),
        checkout.pay_click(),
        checkout.batch_requests(),
    ]
    .concat();
    assert_eq!(checkout.requests(), expected);
    checkout.paid_on_chain().await;
    checkout.close().await;
}

#[tokio::test]
async fn a_wallet_on_another_chain_that_writes_its_id_with_a_leading_zero_is_refused() {
    assert_eq!(chain_id_text(ANOTHER_CHAIN, LEADING_ZEROS), "0x01");
    let checkout = another_chain_is_refused_at_connect(LEADING_ZEROS).await;
    checkout.nothing_paid().await;
    checkout.close().await;
}

#[tokio::test]
async fn a_wallet_that_writes_the_orders_chain_id_with_a_leading_zero_pays() {
    // The tests' chain, 31337, as 0x07a69.
    assert_eq!(chain_id_text(CHAIN.get(), LEADING_ZEROS), "0x07a69");
    let checkout = Checkout::open(Setup {
        behavior: Behavior {
            chain_id_zeros: LEADING_ZEROS,
            ..Behavior::default()
        },
        ..Setup::default()
    })
    .await;
    let (state, reason) = checkout.pay().await;
    assert_eq!((state.as_str(), reason.as_str()), ("sent", ""));
    // No switch: the wallet is on the order's chain.
    let expected = [
        checkout.connected(),
        checkout.pay_click(),
        checkout.batch_requests(),
    ]
    .concat();
    assert_eq!(checkout.requests(), expected);
    checkout.paid_on_chain().await;
    checkout.close().await;
}

/// Checks that the page shows the receiver as not confirmed, with a retry and no word of a new
/// order, and no wallet request after the pay click; then lets the engine answer, and checks that
/// the retry pays.
async fn unconfirmed_receiver_then_the_retry_pays(
    checkout: &Checkout,
    (state, reason): (String, String),
) {
    assert_eq!(
        (state.as_str(), reason.as_str()),
        ("refused", "engine_unreachable")
    );
    assert_eq!(
        checkout.page.text("#status").await,
        json!(ENGINE_UNREACHABLE_TEXT)
    );
    assert_eq!(
        checkout.requests(),
        checkout.connected_and_checked(),
        "a wallet request after the pay click but the check's chain"
    );
    assert!(!checkout.hidden("retry").await, "no retry offered");
    checkout.page.allow_requests();
    checkout.page.click("#retry").await;
    let (state, reason) = checkout.page.settled(&SETTLED).await;
    assert_eq!((state.as_str(), reason.as_str()), ("sent", ""));
    let expected = [
        checkout.connected_and_checked(),
        checkout.pay_click(),
        checkout.batch_requests(),
    ]
    .concat();
    assert_eq!(checkout.requests(), expected);
    checkout.paid_on_chain().await;
}

#[tokio::test]
async fn an_engine_that_refuses_the_receiver_check_leaves_the_receiver_unconfirmed() {
    let checkout = Checkout::open(Setup::default()).await;
    checkout.connect().await;
    checkout.page.refuse_requests("/receiver").await;
    let shown = checkout.click_pay().await;
    unconfirmed_receiver_then_the_retry_pays(&checkout, shown).await;
    checkout.close().await;
}

#[tokio::test]
async fn an_engine_that_never_answers_the_receiver_check_ends_the_wait_at_the_time_limit() {
    let checkout = Checkout::open(Setup::default()).await;
    checkout.connect().await;
    checkout.page.hold_requests("/receiver").await;
    checkout.page.click("#pay").await;
    let shown = checkout
        .page
        .state_within(ANSWER_TIME_LIMIT + WAIT_SLACK, &SETTLED)
        .await;
    unconfirmed_receiver_then_the_retry_pays(&checkout, shown).await;
    checkout.close().await;
}

#[tokio::test]
async fn a_node_that_never_answers_at_load_ends_the_wait_and_the_retry_loads() {
    let checkout = Checkout::open(Setup::default()).await;
    checkout
        .page
        .hold_requests(checkout.chain.anvil.url.as_str())
        .await;
    checkout.page.goto(&checkout.url).await;
    let (state, reason) = checkout
        .page
        .state_within(ANSWER_TIME_LIMIT + WAIT_SLACK, &SETTLED)
        .await;
    assert_eq!(
        (state.as_str(), reason.as_str()),
        ("refused", "node_unreachable")
    );
    assert!(!checkout.hidden("retry").await, "no retry offered");
    checkout.page.allow_requests();
    checkout.page.click("#retry").await;
    let (state, reason) = checkout.page.settled(&SETTLED).await;
    assert_eq!((state.as_str(), reason.as_str()), ("ready", ""));
    checkout.close().await;
}

#[tokio::test]
async fn an_engine_that_fails_at_load_offers_a_retry_and_no_new_order() {
    let checkout = Checkout::open(Setup::default()).await;
    checkout.page.refuse_requests("/v1/checkout/").await;
    let (state, reason) = checkout.load().await;
    assert_eq!(
        (state.as_str(), reason.as_str()),
        ("refused", "load_failed")
    );
    assert_eq!(checkout.page.text("#status").await, json!(LOAD_FAILED_TEXT));
    assert!(!checkout.hidden("retry").await, "no retry offered");
    checkout.page.allow_requests();
    checkout.page.click("#retry").await;
    let (state, reason) = checkout.page.settled(&SETTLED).await;
    assert_eq!((state.as_str(), reason.as_str()), ("ready", ""));
    checkout.close().await;
}

#[tokio::test]
async fn an_order_the_engine_does_not_know_shows_not_found() {
    let checkout = Checkout::open(Setup::default()).await;
    let unknown = format!(
        "{}/checkout/{}/{}",
        checkout.api.origin,
        checkout.app.id.as_uuid(),
        Uuid::now_v7()
    );
    checkout.page.goto(&unknown).await;
    let (state, reason) = checkout.page.settled(&SETTLED).await;
    assert_eq!((state.as_str(), reason.as_str()), ("unavailable", ""));
    assert!(
        checkout.hidden("retry").await,
        "a retry on an unknown order"
    );
    checkout.close().await;
}

#[tokio::test]
async fn a_node_that_does_not_answer_is_refused_and_the_retry_pays() {
    let checkout = Checkout::open(Setup::default()).await;
    checkout.connect().await;
    checkout
        .page
        .refuse_requests(checkout.chain.anvil.url.as_str())
        .await;
    checkout.refused_at_the_check("node_unreachable").await;
    assert!(!checkout.hidden("retry").await, "no retry offered");

    checkout.page.allow_requests();
    checkout.page.click("#retry").await;
    let (state, reason) = checkout.page.settled(&SETTLED).await;
    assert_eq!((state.as_str(), reason.as_str()), ("sent", ""));
    let expected = [
        checkout.connected_and_checked(),
        checkout.pay_click(),
        checkout.batch_requests(),
    ]
    .concat();
    assert_eq!(checkout.requests(), expected);
    checkout.paid_on_chain().await;
    checkout.close().await;
}

// The checks right before each request that sends a transaction or a batch. Each test holds the
// wallet window that comes right before the request open (the capabilities question before the
// batch and before the approval, for less than its time limit; the permit signature before
// payWithPermit) or, before `pay`,
// keeps the approval off the chain with anvil's automine off; changes the engine, the chain, or
// the wallet meanwhile; and checks that the page sent the wallet nothing after the change.

/// The request a check guards.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Guarded {
    Batch,
    Approval,
    PayWithPermit,
    Pay,
}

/// What changes while the page waits right before the request.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Change {
    /// The order's receiver is replaced: the engine's receiver check sees it.
    Receiver,
    /// A block at the order's deadline: the node's reads see it.
    Deadline,
    /// Someone else pays the order: the node's reads see it.
    PaidElsewhere,
    /// The wallet moves to another chain: the wallet's chain shows it.
    Chain,
}

/// Runs a payment of `kind` up to the check right before `guarded`, makes `change` while the page
/// waits there, and checks that the page stopped for that change, sent the wallet nothing after
/// it, and moved none of the payer's tokens. After a move of the wallet to another chain, the
/// page offers a retry, which pays once the wallet is back on the order's chain.
async fn changed_right_before(guarded: Guarded, change: Change, kind: Kind) {
    let behavior = if guarded == Guarded::Batch {
        Behavior::default()
    } else {
        no_batch()
    };
    let checkout = Checkout::open(Setup {
        kind,
        behavior,
        ..Setup::default()
    })
    .await;
    if matches!(guarded, Guarded::Approval | Guarded::Pay) {
        checkout.chain.set_domain_name(OTHER_DOMAIN_NAME).await;
    }
    checkout.connect().await;
    let window = match guarded {
        Guarded::Batch | Guarded::Approval => Some("wallet_getCapabilities"),
        Guarded::PayWithPermit => Some("eth_signTypedData_v4"),
        Guarded::Pay => None,
    };
    match window {
        Some(method) => checkout.wallet.hold(method),
        None => checkout.chain.set_automine(false).await,
    }
    checkout.page.click("#pay").await;
    match window {
        Some(method) => checkout.window_open(method).await,
        None => {
            let waiting = [&["approving"][..], &SETTLED].concat();
            let (state, reason) = checkout.page.settled(&waiting).await;
            assert_eq!(
                (state.as_str(), reason.as_str()),
                ("approving", ""),
                "the page does not wait for the approval"
            );
        }
    }
    match change {
        Change::Receiver => {
            checkout.replace_receiver(kind).await;
        }
        Change::Deadline => checkout.chain.mine_at(checkout.deadline).await,
        Change::PaidElsewhere => {
            checkout
                .chain
                .send_payment_from_another_account(
                    checkout.terms(),
                    Bytes::from(checkout.signature.clone()),
                )
                .await;
        }
        Change::Chain => checkout.wallet.set_chain(ANOTHER_CHAIN),
    }
    match window {
        Some(method) => checkout.wallet.release(method),
        None => {
            // The approval lands in this block, with what the change sent; a block at the
            // deadline already holds it.
            if change != Change::Deadline {
                checkout.chain.mine().await;
            }
            checkout.chain.set_automine(true).await;
        }
    }

    let (state, reason) = checkout.page.settled(&SETTLED).await;
    let stopped = match change {
        Change::Receiver => ("refused", "receiver_changed"),
        Change::Deadline => ("refused", "deadline"),
        Change::PaidElsewhere => ("on_chain", ""),
        Change::Chain => ("refused", "wrong_chain"),
    };
    assert_eq!((state.as_str(), reason.as_str()), stopped);
    let before = match guarded {
        Guarded::Batch | Guarded::Approval => vec![],
        Guarded::PayWithPermit => vec![checkout.permit_signature()],
        Guarded::Pay => vec![checkout.chain_check(), checkout.approval()],
    };
    // The check asks the wallet's chain with the engine and the node, whatever stops it.
    let expected = [
        checkout.connected(),
        checkout.pay_click(),
        before,
        vec![checkout.chain_check()],
    ]
    .concat();
    assert_eq!(
        checkout.requests(),
        expected,
        "a wallet request after the change"
    );
    match change {
        Change::PaidElsewhere => {
            let paid = checkout.chain.order_paid().await;
            assert_eq!(paid.len(), 1, "one OrderPaid log");
            assert_ne!(paid[0].payer, checkout.chain.payer, "the page's payer paid");
            assert_eq!(
                checkout.chain.balance(checkout.chain.payer).await,
                U256::from(AMOUNT)
            );
            assert_eq!(checkout.page.text("#status").await, json!(ON_CHAIN_TEXT));
            checkout.paid_once_the_engine_says_so().await;
        }
        Change::Receiver => {
            checkout.nothing_paid().await;
            assert_eq!(
                checkout.page.text("#status").await,
                json!(RECEIVER_CHANGED_TEXT)
            );
        }
        Change::Deadline => checkout.nothing_paid().await,
        Change::Chain => {
            checkout.nothing_paid().await;
            assert!(!checkout.hidden("retry").await, "no retry offered");
            // The user moves the wallet back to the order's chain, and tries again.
            checkout.wallet.set_chain(CHAIN.get());
            checkout.page.click("#retry").await;
            let (state, reason) = checkout.page.settled(&SETTLED).await;
            assert_eq!((state.as_str(), reason.as_str()), ("sent", ""));
            checkout.paid_on_chain().await;
        }
    }
    checkout.close().await;
}

#[tokio::test]
async fn a_payout_wallet_replaced_while_the_capabilities_window_is_open_stops_the_batch() {
    changed_right_before(Guarded::Batch, Change::Receiver, Kind::Purchase).await;
}

#[tokio::test]
async fn a_deadline_passed_while_the_capabilities_window_is_open_stops_the_batch() {
    changed_right_before(Guarded::Batch, Change::Deadline, Kind::Purchase).await;
}

#[tokio::test]
async fn a_chain_changed_while_the_capabilities_window_is_open_stops_the_batch() {
    changed_right_before(Guarded::Batch, Change::Chain, Kind::Purchase).await;
}

#[tokio::test]
async fn a_payout_wallet_replaced_while_the_capabilities_window_is_open_stops_the_approval() {
    changed_right_before(Guarded::Approval, Change::Receiver, Kind::Purchase).await;
}

#[tokio::test]
async fn a_deadline_passed_while_the_capabilities_window_is_open_stops_the_approval() {
    changed_right_before(Guarded::Approval, Change::Deadline, Kind::Purchase).await;
}

#[tokio::test]
async fn a_chain_changed_while_the_capabilities_window_is_open_stops_the_approval() {
    changed_right_before(Guarded::Approval, Change::Chain, Kind::Purchase).await;
}

#[tokio::test]
async fn a_payout_wallet_replaced_while_the_permit_window_is_open_stops_pay_with_permit() {
    changed_right_before(Guarded::PayWithPermit, Change::Receiver, Kind::Purchase).await;
}

#[tokio::test]
async fn a_receiving_link_replaced_while_the_permit_window_is_open_stops_pay_with_permit() {
    changed_right_before(Guarded::PayWithPermit, Change::Receiver, Kind::Send).await;
}

#[tokio::test]
async fn a_deadline_passed_while_the_permit_window_is_open_stops_pay_with_permit() {
    changed_right_before(Guarded::PayWithPermit, Change::Deadline, Kind::Purchase).await;
}

#[tokio::test]
async fn a_chain_changed_while_the_permit_window_is_open_stops_pay_with_permit() {
    changed_right_before(Guarded::PayWithPermit, Change::Chain, Kind::Purchase).await;
}

#[tokio::test]
async fn a_payout_wallet_replaced_while_the_approval_waits_stops_pay() {
    changed_right_before(Guarded::Pay, Change::Receiver, Kind::Purchase).await;
}

#[tokio::test]
async fn an_order_paid_by_someone_else_while_the_approval_waits_stops_pay() {
    changed_right_before(Guarded::Pay, Change::PaidElsewhere, Kind::Purchase).await;
}

#[tokio::test]
async fn a_chain_changed_while_the_approval_waits_stops_pay() {
    changed_right_before(Guarded::Pay, Change::Chain, Kind::Purchase).await;
}

#[tokio::test]
async fn the_permit_domain_is_read_right_before_the_payment() {
    let checkout = Checkout::open(Setup {
        behavior: Behavior {
            send_calls: Some(WalletError::new(ATOMICITY_NOT_SUPPORTED)),
            ..Behavior::default()
        },
        ..Setup::default()
    })
    .await;
    checkout.connect().await;
    // The token's domain changes after the pay click's read and before the batch's.
    checkout.wallet.hold("wallet_getCapabilities");
    checkout.page.click("#pay").await;
    checkout.window_open("wallet_getCapabilities").await;
    checkout.chain.set_domain_name(OTHER_DOMAIN_NAME).await;
    checkout.wallet.release("wallet_getCapabilities");
    let (state, reason) = checkout.page.settled(&SETTLED).await;
    assert_eq!((state.as_str(), reason.as_str()), ("sent", ""));
    let expected = [
        checkout.connected(),
        checkout.pay_click(),
        checkout.batch_requests(),
        checkout.approval_then_pay(),
    ]
    .concat();
    assert_eq!(
        checkout.requests(),
        expected,
        "a permit asked over a domain the token no longer has"
    );
    checkout.paid_on_chain().await;
    checkout.close().await;
}

// Every wait ends.

#[tokio::test]
async fn a_replaced_approval_ends_the_wait_by_its_allowance_and_pays() {
    let checkout = Checkout::open(Setup {
        behavior: Behavior {
            approval: Approval::Replace,
            ..no_batch()
        },
        ..Setup::default()
    })
    .await;
    checkout.chain.set_domain_name(OTHER_DOMAIN_NAME).await;
    let (state, reason) = checkout.pay().await;
    assert_eq!((state.as_str(), reason.as_str()), ("sent", ""));
    let expected = [
        checkout.connected(),
        checkout.pay_click(),
        checkout.approval_then_pay(),
    ]
    .concat();
    assert_eq!(checkout.requests(), expected);
    checkout.paid_on_chain().await;
    checkout.close().await;
}

#[tokio::test]
async fn an_approval_that_never_reaches_the_chain_ends_the_wait_and_the_retry_pays_alone() {
    let checkout = Checkout::open(Setup {
        behavior: Behavior {
            approval: Approval::Drop,
            ..no_batch()
        },
        ..Setup::default()
    })
    .await;
    checkout.chain.set_domain_name(OTHER_DOMAIN_NAME).await;
    checkout.connect().await;
    checkout.page.click("#pay").await;
    let (state, reason) = checkout
        .page
        .state_within(APPROVAL_WAIT + WAIT_SLACK, &SETTLED)
        .await;
    assert_eq!(
        (state.as_str(), reason.as_str()),
        ("refused", "approval_missing")
    );
    assert!(!checkout.hidden("retry").await, "no retry offered");
    let approved = [
        checkout.connected(),
        checkout.pay_click(),
        vec![checkout.chain_check(), checkout.approval()],
    ]
    .concat();
    assert_eq!(checkout.requests(), approved);
    checkout.nothing_paid().await;

    // The approval reaches the chain later, and the retry reads the allowance anew.
    checkout.chain.approve_from_payer(CONTRACT, AMOUNT).await;
    checkout.page.click("#retry").await;
    let (state, reason) = checkout.page.settled(&SETTLED).await;
    assert_eq!((state.as_str(), reason.as_str()), ("sent", ""));
    let expected = [approved, checkout.pay_click(), checkout.pay_alone()].concat();
    assert_eq!(checkout.requests(), expected);
    checkout.paid_on_chain().await;
    checkout.close().await;
}

#[tokio::test]
async fn an_approval_that_fails_on_chain_ends_the_wait_with_nothing_paid() {
    let checkout = Checkout::open(Setup {
        behavior: no_batch(),
        ..Setup::default()
    })
    .await;
    checkout.chain.set_domain_name(OTHER_DOMAIN_NAME).await;
    checkout.connect().await;
    // The token is paused while the approval's window is open, so the approval reverts.
    checkout.wallet.hold("eth_sendTransaction");
    checkout.page.click("#pay").await;
    checkout.window_open("eth_sendTransaction").await;
    checkout.chain.set_paused().await;
    checkout.wallet.release("eth_sendTransaction");
    let (state, reason) = checkout.page.settled(&SETTLED).await;
    assert_eq!(
        (state.as_str(), reason.as_str()),
        ("refused", "approval_failed")
    );
    let expected = [
        checkout.connected(),
        checkout.pay_click(),
        vec![checkout.chain_check(), checkout.approval()],
    ]
    .concat();
    assert_eq!(checkout.requests(), expected);
    checkout.nothing_paid().await;
    checkout.close().await;
}

#[tokio::test]
async fn a_payment_that_fails_on_chain_is_shown_failed_and_the_retry_pays() {
    let checkout = Checkout::open(Setup {
        behavior: no_batch(),
        ..Setup::default()
    })
    .await;
    checkout.connect().await;
    // The token is paused while the window of payWithPermit is open, so the payment reverts.
    checkout.wallet.hold("eth_sendTransaction");
    checkout.page.click("#pay").await;
    checkout.window_open("eth_sendTransaction").await;
    checkout.chain.set_paused().await;
    checkout.wallet.release("eth_sendTransaction");
    let (state, reason) = checkout.page.state_within(WAIT_SLACK, &ENDED).await;
    assert_eq!(
        (state.as_str(), reason.as_str()),
        ("refused", "payment_failed")
    );
    assert!(!checkout.hidden("retry").await, "no retry offered");
    checkout.nothing_paid().await;

    checkout.chain.unpause().await;
    checkout.page.click("#retry").await;
    let (state, reason) = checkout.page.settled(&SETTLED).await;
    assert_eq!((state.as_str(), reason.as_str()), ("sent", ""));
    // The reverted payment left the permit nonce at 0, so both permits are the same.
    let attempt = [checkout.pay_click(), checkout.permit_requests()].concat();
    let expected = [checkout.connected(), attempt.clone(), attempt].concat();
    assert_eq!(checkout.requests(), expected);
    checkout.paid_on_chain().await;
    checkout.close().await;
}

/// Runs a batch that reverts in full, with the wallet's `wallet_getCallsStatus` answers carrying
/// one receipt object when `one_status_receipt` and no receipts when not, and checks that the page
/// shows the failed payment with a retry, asked by the batch's own id, with nothing paid.
async fn a_batch_that_fails_on_chain(one_status_receipt: bool) {
    let checkout = Checkout::open(Setup {
        behavior: Behavior {
            one_status_receipt,
            ..Behavior::default()
        },
        ..Setup::default()
    })
    .await;
    checkout.connect().await;
    // The token is paused while the batch's window is open, so the batch reverts in full.
    checkout.wallet.hold("wallet_sendCalls");
    checkout.page.click("#pay").await;
    checkout.window_open("wallet_sendCalls").await;
    checkout.chain.set_paused().await;
    checkout.wallet.release("wallet_sendCalls");
    let (state, reason) = checkout.page.state_within(WAIT_SLACK, &ENDED).await;
    assert_eq!(
        (state.as_str(), reason.as_str()),
        ("refused", "payment_failed"),
        "the page after a failed batch whose status has one receipt object: {one_status_receipt}"
    );
    assert_eq!(
        checkout.page.text("#status").await,
        json!(PAYMENT_FAILED_TEXT)
    );
    assert!(!checkout.hidden("retry").await, "no retry offered");
    let expected = [
        checkout.connected(),
        checkout.pay_click(),
        checkout.batch_requests(),
    ]
    .concat();
    assert_eq!(checkout.requests(), expected);
    let ids = checkout.wallet.batch_ids();
    for request in checkout.wallet.requests() {
        if request.method == "wallet_getCallsStatus" {
            assert_eq!(request.params, json!(ids), "a status asked by another id");
        }
    }
    checkout.nothing_paid().await;
    checkout.close().await;
}

#[tokio::test]
async fn a_batch_that_fails_on_chain_is_shown_failed_with_nothing_paid() {
    a_batch_that_fails_on_chain(false).await;
}

#[tokio::test]
async fn a_batch_that_fails_on_chain_with_one_receipt_object_in_its_status_is_shown_failed() {
    a_batch_that_fails_on_chain(true).await;
}

/// The wallet takes the batch, sends nothing, and reports it failed off chain (EIP-5792 status 400,
/// with no receipt). The page reads the chain, finds no payment, and says the payment failed and
/// nothing was paid, with a retry.
#[tokio::test]
async fn a_batch_that_fails_off_chain_is_shown_failed_with_nothing_paid() {
    let checkout = Checkout::open(Setup {
        behavior: Behavior {
            batch_fails_off_chain: true,
            ..Behavior::default()
        },
        ..Setup::default()
    })
    .await;
    checkout.pay().await;
    let (state, reason) = checkout.page.state_within(WAIT_SLACK, &ENDED).await;
    assert_eq!(
        (state.as_str(), reason.as_str()),
        ("refused", "payment_failed")
    );
    assert_eq!(
        checkout.page.text("#status").await,
        json!(PAYMENT_FAILED_TEXT),
        "the text of a batch that failed off chain"
    );
    assert!(!checkout.hidden("retry").await, "no retry offered");
    assert_eq!(
        checkout.payment_reads(),
        1,
        "the reads of the order's payment"
    );
    checkout.nothing_paid().await;
    checkout.close().await;
}

// While a wallet request that carries a receiver check waits, the page reads the engine and the
// order's payer on the chain, so a wallet that never answers leaves no false text.

/// Opens a page with a wallet that takes the batch, connects, and clicks pay. With `answer_kept`,
/// the wallet sends the batch and keeps its answer; without it, the batch's window stays open and
/// nothing is sent. Returns once the page has asked for the batch.
async fn batch_window_open(answer_kept: bool) -> Checkout {
    let checkout = Checkout::open(Setup::default()).await;
    checkout.connect().await;
    if answer_kept {
        checkout.wallet.hold_answer("wallet_sendCalls");
    } else {
        checkout.wallet.hold("wallet_sendCalls");
    }
    checkout.page.click("#pay").await;
    checkout.window_open("wallet_sendCalls").await;
    checkout
}

/// Checks that the page asked the wallet for nothing after the batch: the requests of connecting,
/// of the pay click, and of the batch, and no `wallet_getCallsStatus`.
fn asked_nothing_after_the_batch(checkout: &Checkout) {
    let expected = [
        checkout.connected(),
        checkout.pay_click(),
        checkout.batch_requests(),
    ]
    .concat();
    assert_eq!(
        checkout.wallet.requests(),
        expected,
        "a wallet request after the batch"
    );
}

/// Checks that the page shows paid, with no pay button and no retry.
async fn shows_paid(checkout: &Checkout) {
    let (state, reason) = checkout.page.settled(&SETTLED).await;
    assert_eq!((state.as_str(), reason.as_str()), ("unsafe", ""));
    assert_eq!(checkout.page.text("#status").await, json!(PAID_TEXT));
    assert!(checkout.hidden("pay").await, "a pay button on a paid order");
    assert!(checkout.hidden("retry").await, "a retry on a paid order");
}

/// The wallet sends the batch and never answers the page. The page shows the payment on the chain
/// by its own read of the order's payer, then paid once the engine says so, and asks the wallet
/// nothing more.
#[tokio::test]
async fn a_batch_the_wallet_sent_and_never_answered_shows_the_payment_then_paid() {
    let checkout = batch_window_open(true).await;
    the_stop_shows_the_payment_on_the_chain(&checkout).await;
    checkout.paid_on_chain().await;
    shows_paid(&checkout).await;
    asked_nothing_after_the_batch(&checkout);
    checkout.close().await;
}

/// The wallet sends the batch and answers only after the page shows paid. The late answer changes
/// nothing on the screen and starts nothing: no wallet request and no read of the engine or the
/// chain.
#[tokio::test]
async fn a_batch_the_wallet_answers_after_the_page_shows_paid_changes_nothing() {
    let checkout = batch_window_open(true).await;
    the_stop_shows_the_payment_on_the_chain(&checkout).await;
    checkout.wallet.release_answer("wallet_sendCalls");
    reads_nothing_more(&checkout, "the wallet's late answer").await;
    shows_paid(&checkout).await;
    asked_nothing_after_the_batch(&checkout);
    checkout.paid_on_chain().await;
    checkout.close().await;
}

/// The batch's window stays open, the wallet sends nothing, and the engine expires the order. The
/// page shows the order expired by its own read of the engine, then reads nothing more and asks
/// the wallet nothing more.
#[tokio::test]
async fn a_batch_never_sent_on_an_order_that_expires_shows_it_expired() {
    let checkout = batch_window_open(false).await;
    checkout.api.expire(&checkout.order_id).await;
    let (state, reason) = checkout
        .page
        .state_within(ENGINE_POLL + ANSWER_TIME_LIMIT + WAIT_SLACK, &ENDED)
        .await;
    assert_eq!((state.as_str(), reason.as_str()), ("expired", ""));
    assert_eq!(checkout.page.text("#status").await, json!(EXPIRED_TEXT));
    reads_nothing_more(&checkout, "the order expired").await;
    asked_nothing_after_the_batch(&checkout);
    checkout.nothing_paid().await;
    checkout.close().await;
}

/// The batch's window stays open while the engine says the order is paid, and the user then
/// rejects the batch. The page shows paid by its own read of the engine, and the late rejection
/// changes nothing on the screen and starts nothing.
#[tokio::test]
async fn a_rejection_after_the_engine_says_paid_changes_nothing() {
    let checkout = batch_window_open(false).await;
    checkout
        .wallet
        .fail_next("wallet_sendCalls", WalletError::new(USER_REJECTED));
    checkout.paid_once_the_engine_says_so().await;
    checkout.wallet.release("wallet_sendCalls");
    reads_nothing_more(&checkout, "the user's late rejection").await;
    shows_paid(&checkout).await;
    asked_nothing_after_the_batch(&checkout);
    assert_eq!(
        checkout.chain.order_paid().await.len(),
        0,
        "an OrderPaid log"
    );
    checkout.close().await;
}

// A wallet request the user does not confirm ends at the time limit, and a wallet error offers a
// retry.

/// Holds the wallet's answer to `eth_chainId` in the check right before `guarded`, the batch of a
/// purchase or a send, or `pay` after the approval, and replaces the receiver while the wallet
/// holds it: the engine has already said that the receiver is current. Checks that the page stops
/// once the time limit has passed, with its own text and a retry, and sends the wallet nothing
/// after the change; then that the retry finds the receiver changed, and that nothing was paid.
async fn receiver_replaced_while_the_wallet_holds_its_chain(guarded: Guarded, kind: Kind) {
    let checkout = Checkout::open(Setup {
        kind,
        behavior: if guarded == Guarded::Batch {
            Behavior::default()
        } else {
            no_batch()
        },
        ..Setup::default()
    })
    .await;
    if guarded == Guarded::Pay {
        checkout.chain.set_domain_name(OTHER_DOMAIN_NAME).await;
    }
    checkout.connect().await;
    // The chain is asked at connect, at the pay click, and in each check before a request that
    // sends: the check before the batch asks it third, the check before `pay` fourth.
    let (held, before) = match guarded {
        Guarded::Batch => {
            checkout.wallet.hold("wallet_getCapabilities");
            checkout.page.click("#pay").await;
            checkout.window_open("wallet_getCapabilities").await;
            checkout.wallet.hold("eth_chainId");
            checkout.wallet.release("wallet_getCapabilities");
            (3, vec![])
        }
        Guarded::Pay => {
            checkout.chain.set_automine(false).await;
            checkout.page.click("#pay").await;
            let waiting = [&["approving"][..], &SETTLED].concat();
            let (state, reason) = checkout.page.settled(&waiting).await;
            assert_eq!(
                (state.as_str(), reason.as_str()),
                ("approving", ""),
                "the page does not wait for the approval"
            );
            checkout.wallet.hold("eth_chainId");
            checkout.chain.mine().await;
            checkout.chain.set_automine(true).await;
            (4, vec![checkout.chain_check(), checkout.approval()])
        }
        Guarded::Approval | Guarded::PayWithPermit => unreachable!("not a case of this test"),
    };
    checkout.wallet.requested("eth_chainId", held).await;
    checkout.replace_receiver(kind).await;
    let (state, reason) = checkout
        .page
        .state_within(ANSWER_TIME_LIMIT + WAIT_SLACK, &SETTLED)
        .await;
    assert_eq!(
        (state.as_str(), reason.as_str()),
        ("refused", "chain_unanswered")
    );
    assert_eq!(
        checkout.page.text("#status").await,
        json!(CHAIN_UNANSWERED_TEXT)
    );
    assert!(!checkout.hidden("retry").await, "no retry offered");
    let stopped = [
        checkout.connected(),
        checkout.pay_click(),
        before,
        vec![checkout.chain_check()],
    ]
    .concat();
    assert_eq!(
        checkout.requests(),
        stopped,
        "a wallet request after the receiver changed"
    );
    checkout.wallet.release("eth_chainId");
    checkout.page.click("#retry").await;
    let (state, reason) = checkout.page.settled(&SETTLED).await;
    assert_eq!(
        (state.as_str(), reason.as_str()),
        ("refused", "receiver_changed")
    );
    assert_eq!(
        checkout.requests(),
        [stopped, vec![checkout.chain_check()]].concat()
    );
    checkout.nothing_paid().await;
    checkout.close().await;
}

#[tokio::test]
async fn a_payout_wallet_replaced_while_the_wallet_holds_its_chain_before_the_batch_sends_nothing()
{
    receiver_replaced_while_the_wallet_holds_its_chain(Guarded::Batch, Kind::Purchase).await;
}

#[tokio::test]
async fn a_receiving_link_replaced_while_the_wallet_holds_its_chain_before_the_batch_sends_nothing()
{
    receiver_replaced_while_the_wallet_holds_its_chain(Guarded::Batch, Kind::Send).await;
}

#[tokio::test]
async fn a_payout_wallet_replaced_while_the_wallet_holds_its_chain_before_pay_sends_nothing() {
    receiver_replaced_while_the_wallet_holds_its_chain(Guarded::Pay, Kind::Purchase).await;
}

#[tokio::test]
async fn a_wallet_that_never_answers_its_chain_at_connect_is_refused_and_the_retry_connects() {
    let checkout = Checkout::open(Setup::default()).await;
    checkout.ready().await;
    checkout.wallet.hold("eth_chainId");
    checkout.page.click("#wallets button").await;
    let (state, reason) = checkout
        .page
        .state_within(ANSWER_TIME_LIMIT + WAIT_SLACK, &SETTLED)
        .await;
    assert_eq!(
        (state.as_str(), reason.as_str()),
        ("refused", "chain_unanswered")
    );
    assert_eq!(
        checkout.page.text("#status").await,
        json!(CHAIN_UNANSWERED_TEXT)
    );
    assert!(!checkout.hidden("retry").await, "no retry offered");
    assert!(
        checkout.hidden("pay").await,
        "a pay button before the chain is known"
    );
    assert_eq!(checkout.requests(), checkout.connected());
    checkout.wallet.release("eth_chainId");
    checkout.page.click("#retry").await;
    let (state, reason) = checkout.page.settled(&SETTLED).await;
    assert_eq!((state.as_str(), reason.as_str()), ("connected", ""));
    let (state, reason) = checkout.click_pay().await;
    assert_eq!((state.as_str(), reason.as_str()), ("sent", ""));
    let expected = [
        checkout.connected(),
        checkout.connected(),
        checkout.pay_click(),
        checkout.batch_requests(),
    ]
    .concat();
    assert_eq!(checkout.requests(), expected);
    checkout.paid_on_chain().await;
    checkout.close().await;
}

#[tokio::test]
async fn a_wallet_that_never_answers_get_capabilities_pays_by_permit_after_the_time_limit() {
    let checkout = Checkout::open(Setup::default()).await;
    checkout.connect().await;
    checkout.wallet.hold("wallet_getCapabilities");
    checkout.page.click("#pay").await;
    let (state, reason) = checkout
        .page
        .state_within(ANSWER_TIME_LIMIT + WAIT_SLACK, &SETTLED)
        .await;
    assert_eq!((state.as_str(), reason.as_str()), ("sent", ""));
    let expected = [
        checkout.connected(),
        checkout.pay_click(),
        checkout.permit_requests(),
    ]
    .concat();
    assert_eq!(checkout.requests(), expected);
    checkout.paid_on_chain().await;
    checkout.wallet.release("wallet_getCapabilities");
    checkout.close().await;
}

#[tokio::test]
async fn a_wallet_error_at_the_checks_chain_offers_a_retry_that_pays() {
    let checkout = Checkout::open(Setup::default()).await;
    checkout.connect().await;
    let error = WalletError::new(INTERNAL_ERROR);
    checkout.wallet.fail_next("eth_chainId", error.clone());
    let (state, reason) = checkout.click_pay().await;
    assert_eq!(
        (state.as_str(), reason.as_str()),
        ("refused", "wallet_error")
    );
    assert_eq!(
        checkout.page.text("#status").await,
        json!(format!("{WALLET_ERROR_TEXT}{}", error.message))
    );
    assert!(!checkout.hidden("retry").await, "no retry offered");
    assert_eq!(checkout.requests(), checkout.connected_and_checked());
    checkout.page.click("#retry").await;
    let (state, reason) = checkout.page.settled(&SETTLED).await;
    assert_eq!((state.as_str(), reason.as_str()), ("sent", ""));
    let expected = [
        checkout.connected_and_checked(),
        checkout.pay_click(),
        checkout.batch_requests(),
    ]
    .concat();
    assert_eq!(checkout.requests(), expected);
    checkout.paid_on_chain().await;
    checkout.close().await;
}

// No text says that nothing was paid while the chain holds a payment of the order.

/// What the node answers the page's read of the order's payment after a failure.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ReadAfterFailure {
    /// The chain as it is.
    Answered,
    /// No answer: the connection is refused.
    Refused,
    /// A newest block older than the failure's, `BEHIND_BLOCK`, and no payer of the order.
    Behind,
}

/// Opens a page with no batch, with the permit domain apart from `name()` when
/// `domain_differs`, and runs a payment until the wallet's window of its first transaction is
/// open: payWithPermit, or the approval when `domain_differs`. Meanwhile another account pays the
/// order when `paid_elsewhere`, the token is paused, so the transaction reverts once the window
/// closes, and the node answers the page's read after the failure as `read` says. Returns the
/// checkout and the state and reason the page shows once it has seen the failure.
async fn reverted_while_the_window_is_open(
    domain_differs: bool,
    paid_elsewhere: bool,
    read: ReadAfterFailure,
) -> (Checkout, (String, String)) {
    let checkout = Checkout::open(Setup {
        behavior: no_batch(),
        ..Setup::default()
    })
    .await;
    if domain_differs {
        checkout.chain.set_domain_name(OTHER_DOMAIN_NAME).await;
    }
    checkout.connect().await;
    checkout.wallet.hold("eth_sendTransaction");
    checkout.page.click("#pay").await;
    checkout.window_open("eth_sendTransaction").await;
    if paid_elsewhere {
        checkout
            .chain
            .pay_from_another_account(checkout.terms(), Bytes::from(checkout.signature.clone()))
            .await;
    }
    checkout.chain.set_paused().await;
    match read {
        ReadAfterFailure::Answered => {}
        ReadAfterFailure::Refused => checkout.page.refuse_calls(PAYMENT_READ).await,
        ReadAfterFailure::Behind => {
            // The page's read is the newest block, then the order's payer.
            let answer = json!([
                {"jsonrpc": "2.0", "id": 0, "result": format!("{BEHIND_BLOCK:#x}")},
                {"jsonrpc": "2.0", "id": 1, "result": Address::ZERO.into_word()},
            ]);
            checkout.page.answer_calls(PAYMENT_READ, answer).await;
        }
    }
    checkout.wallet.release("eth_sendTransaction");
    let shown = checkout
        .page
        .state_within(WAIT_SLACK, &AFTER_A_FAILURE)
        .await;
    if read == ReadAfterFailure::Behind {
        assert!(
            checkout.chain.anvil.head().await > BEHIND_BLOCK,
            "the failed transaction is not in a block newer than the node's answer"
        );
    }
    (checkout, shown)
}

#[tokio::test]
async fn a_second_payment_that_fails_in_the_block_of_the_first_shows_the_payment_on_the_chain() {
    let checkout = Checkout::open(Setup {
        behavior: no_batch(),
        balance: 2 * AMOUNT,
        ..Setup::default()
    })
    .await;
    checkout.connect().await;
    // Both payments wait for the next block.
    checkout.chain.set_automine(false).await;
    let (state, reason) = checkout.click_pay().await;
    assert_eq!((state.as_str(), reason.as_str()), ("sent", ""));
    // The user reloads the page, as a second tab would load it, and pays again: the engine and
    // the newest block still hold the order as waiting.
    checkout.connect().await;
    let (state, reason) = checkout.click_pay().await;
    assert_eq!((state.as_str(), reason.as_str()), ("sent", ""));
    // The first payment's permit nonce is not used yet, so both permits are the same.
    let attempt = [checkout.pay_click(), checkout.permit_requests()].concat();
    let expected = [
        checkout.connected(),
        attempt.clone(),
        checkout.connected(),
        attempt,
    ]
    .concat();
    assert_eq!(checkout.requests(), expected);
    checkout.chain.mine().await;
    checkout.chain.set_automine(true).await;
    assert_eq!(
        checkout.chain.statuses_in_newest_block().await,
        ["0x1", "0x0"],
        "the first payment and the second, in one block"
    );
    let shown = checkout
        .page
        .state_within(WAIT_SLACK, &AFTER_A_FAILURE)
        .await;
    assert_eq!(
        (shown.0.as_str(), shown.1.as_str()),
        ("on_chain", ""),
        "the second page after its payment failed"
    );
    assert_eq!(checkout.page.text("#status").await, json!(ON_CHAIN_TEXT));
    assert_eq!(
        checkout.payment_reads(),
        1,
        "the reads of the order's payment"
    );
    assert!(checkout.hidden("retry").await, "a retry on a paid order");
    checkout.paid_on_chain().await;
    checkout.still_waits("on_chain").await;
    checkout.paid_once_the_engine_says_so().await;
    checkout.close().await;
}

#[tokio::test]
async fn a_node_that_does_not_answer_the_read_after_a_failed_payment_offers_a_retry_that_pays() {
    let (checkout, shown) =
        reverted_while_the_window_is_open(false, false, ReadAfterFailure::Refused).await;
    checkout.shows_the_chain_unread(shown).await;
    checkout.page.allow_requests();
    checkout.chain.unpause().await;
    checkout.page.click("#retry").await;
    let (state, reason) = checkout.page.settled(&SETTLED).await;
    assert_eq!((state.as_str(), reason.as_str()), ("sent", ""));
    checkout.paid_on_chain().await;
    checkout.close().await;
}

#[tokio::test]
async fn a_node_behind_the_block_of_a_failed_payment_never_says_nothing_was_paid() {
    let (checkout, shown) =
        reverted_while_the_window_is_open(false, false, ReadAfterFailure::Behind).await;
    checkout.shows_the_chain_unread(shown).await;
    checkout.close().await;
}

#[tokio::test]
async fn an_approval_that_fails_on_an_order_paid_elsewhere_shows_the_payment() {
    let (checkout, shown) =
        reverted_while_the_window_is_open(true, true, ReadAfterFailure::Answered).await;
    checkout.shows_the_payment_made_elsewhere(shown).await;
    let expected = [
        checkout.connected(),
        checkout.pay_click(),
        vec![checkout.chain_check(), checkout.approval()],
    ]
    .concat();
    assert_eq!(checkout.requests(), expected);
    checkout.paid_once_the_engine_says_so().await;
    checkout.close().await;
}

#[tokio::test]
async fn a_node_behind_the_block_of_a_failed_approval_never_says_nothing_was_paid() {
    let (checkout, shown) =
        reverted_while_the_window_is_open(true, false, ReadAfterFailure::Behind).await;
    checkout.shows_the_chain_unread(shown).await;
    checkout.close().await;
}

#[tokio::test]
async fn an_approval_that_never_lands_on_an_order_paid_elsewhere_shows_the_payment() {
    let checkout = Checkout::open(Setup {
        behavior: Behavior {
            approval: Approval::Drop,
            ..no_batch()
        },
        ..Setup::default()
    })
    .await;
    checkout.chain.set_domain_name(OTHER_DOMAIN_NAME).await;
    checkout.connect().await;
    checkout.page.click("#pay").await;
    let waiting = [&["approving"][..], &SETTLED].concat();
    let (state, reason) = checkout.page.settled(&waiting).await;
    assert_eq!((state.as_str(), reason.as_str()), ("approving", ""));
    checkout
        .chain
        .pay_from_another_account(checkout.terms(), Bytes::from(checkout.signature.clone()))
        .await;
    let shown = checkout
        .page
        .state_within(APPROVAL_WAIT + WAIT_SLACK, &AFTER_A_FAILURE)
        .await;
    checkout.shows_the_payment_made_elsewhere(shown).await;
    let expected = [
        checkout.connected(),
        checkout.pay_click(),
        vec![checkout.chain_check(), checkout.approval()],
    ]
    .concat();
    assert_eq!(checkout.requests(), expected);
    checkout.paid_once_the_engine_says_so().await;
    checkout.close().await;
}

// An error after a request that sends: the request may have been sent, so the page says so,
// offers a retry, and watches the engine and the order's payer on the chain.

/// The errors the review saw wallets answer after a request that sends: EIP-1193's disconnected,
/// JSON-RPC 2.0's internal error, and an error with no code.
fn errors_after_a_send() -> [WalletError; 3] {
    [
        WalletError::new(DISCONNECTED),
        WalletError::new(INTERNAL_ERROR),
        WalletError::without_code(),
    ]
}

/// A page whose wallet answers `guarded`'s request with `error`, after it sent the request and the
/// transaction or the batch landed when `sent`, and having sent nothing when not; with the permit
/// domain apart from `name()` for the approval and `pay`, so the page goes the exact approval way.
async fn open_failing_at(guarded: Guarded, error: WalletError, sent: bool) -> Checkout {
    let at = match guarded {
        Guarded::Batch => Spend::Batch,
        Guarded::Approval => Spend::Approval,
        Guarded::PayWithPermit | Guarded::Pay => Spend::Payment,
    };
    let behavior = Behavior {
        spend_error: Some(SpendError { at, error, sent }),
        ..if guarded == Guarded::Batch {
            Behavior::default()
        } else {
            no_batch()
        }
    };
    let checkout = Checkout::open(Setup {
        behavior,
        ..Setup::default()
    })
    .await;
    if matches!(guarded, Guarded::Approval | Guarded::Pay) {
        checkout.chain.set_domain_name(OTHER_DOMAIN_NAME).await;
    }
    checkout
}

/// The wallet requests of a payment from the pay click's check up to `guarded`'s request.
fn up_to(checkout: &Checkout, guarded: Guarded) -> Vec<Request> {
    let way = match guarded {
        Guarded::Batch => checkout.batch_requests(),
        Guarded::PayWithPermit => checkout.permit_requests(),
        Guarded::Approval => vec![checkout.chain_check(), checkout.approval()],
        Guarded::Pay => checkout.approval_then_pay(),
    };
    [checkout.connected(), checkout.pay_click(), way].concat()
}

/// Checks that the page shows the wallet's `error` after a request that sends, says that the
/// payment may still have been sent, and offers a retry and no pay button.
async fn shows_maybe_sent(
    checkout: &Checkout,
    (state, reason): (String, String),
    error: &WalletError,
) {
    assert_eq!(
        (state.as_str(), reason.as_str()),
        ("maybe_sent", "wallet_error"),
        "the page after {error:?}"
    );
    assert_eq!(
        checkout.page.text("#status").await,
        json!(format!("{MAYBE_SENT_TEXT}{}", error.message))
    );
    assert!(!checkout.hidden("retry").await, "no retry offered");
    assert!(
        checkout.hidden("pay").await,
        "a pay button while the payment may have been sent"
    );
}

/// Checks that the page reads the engine twice more and still says the payment may have been
/// sent, and that it has read the order's payer on the chain.
async fn watches_the_maybe_sent_payment(checkout: &Checkout) {
    checkout.still_waits("maybe_sent").await;
    assert!(
        checkout.payment_reads() > 0,
        "no read of the order's payer while the payment may have been sent"
    );
}

/// Clicks the retry while the page watches a payment that may have been sent, and checks that
/// the retry pays with what `expected` gives once it paid as every wallet request (a permit's
/// `payWithPermit` carries the signature the wallet gave the retry), that the watch it ended reads
/// the chain no more, and that the chain holds one payment, shown paid once the engine says so.
async fn the_retry_pays_and_ends_the_watch(
    checkout: &Checkout,
    expected: impl FnOnce() -> Vec<Request>,
) {
    checkout.page.click("#retry").await;
    let (state, reason) = checkout.page.settled(&SETTLED).await;
    assert_eq!((state.as_str(), reason.as_str()), ("sent", ""));
    assert_eq!(checkout.requests(), expected());
    let reads = checkout.payment_reads();
    checkout.still_waits("sent").await;
    assert_eq!(
        checkout.payment_reads(),
        reads,
        "the watch of the payment that may have been sent still reads the chain"
    );
    checkout.paid_on_chain().await;
    checkout.paid_once_the_engine_says_so().await;
}

/// The wallet sends `guarded`'s request, the transaction or the batch lands, and the wallet answers
/// the page with each error of `errors_after_a_send`. Checks that the page says that the payment
/// may have been sent and watches; that a payment on the chain moves it to the on-chain state by
/// its own read of the order's payer, and to paid once the engine holds the order as paid. After
/// the approval no payment is on the chain: the page keeps watching, and the retry starts at the
/// exact approval, with no capabilities request, and pays with `pay` alone.
async fn an_error_after_the_wallet_sent(guarded: Guarded) {
    for error in errors_after_a_send() {
        let checkout = open_failing_at(guarded, error.clone(), true).await;
        checkout.connect().await;
        // The page's reads of the order's payer get no answer until the test has seen the text.
        checkout.page.refuse_calls(PAYMENT_READ).await;
        let shown = checkout.click_pay().await;
        shows_maybe_sent(&checkout, shown, &error).await;
        let sent = up_to(&checkout, guarded);
        assert_eq!(checkout.requests(), sent, "after {error:?}");
        watches_the_maybe_sent_payment(&checkout).await;
        checkout.page.allow_requests();
        if guarded == Guarded::Approval {
            assert_eq!(checkout.chain.order_paid().await.len(), 0);
            let reads = checkout.payment_reads();
            checkout.still_waits("maybe_sent").await;
            assert!(
                checkout.payment_reads() > reads,
                "no read of the order's payer once the node answers"
            );
            let retried = || [sent, vec![checkout.chain_check()], checkout.pay_alone()].concat();
            the_retry_pays_and_ends_the_watch(&checkout, retried).await;
        } else {
            let (state, reason) = checkout
                .page
                .state_within(
                    ENGINE_POLL + ANSWER_TIME_LIMIT + WAIT_SLACK,
                    &AFTER_A_FAILURE,
                )
                .await;
            assert_eq!(
                (state.as_str(), reason.as_str()),
                ("on_chain", ""),
                "after {error:?}"
            );
            assert_eq!(checkout.page.text("#status").await, json!(ON_CHAIN_TEXT));
            assert!(checkout.hidden("retry").await, "a retry on a paid order");
            checkout.paid_on_chain().await;
            assert_eq!(
                checkout.requests(),
                sent,
                "a wallet request after the error"
            );
            checkout.paid_once_the_engine_says_so().await;
        }
        checkout.close().await;
    }
}

/// The wallet answers `guarded`'s request with each error of `errors_after_a_send` and sends
/// nothing. Checks that the page says that the payment may have been sent and watches, and that a
/// click on the retry while the watch runs pays once and leaves one watch. The retry asks for no
/// capabilities and starts at the way after `guarded`'s: the permit after the batch, and the exact
/// approval after payWithPermit, the approval, or `pay`.
async fn an_error_with_nothing_sent(guarded: Guarded) {
    for error in errors_after_a_send() {
        let checkout = open_failing_at(guarded, error.clone(), false).await;
        let shown = checkout.pay().await;
        shows_maybe_sent(&checkout, shown, &error).await;
        let failed = up_to(&checkout, guarded);
        assert_eq!(checkout.requests(), failed, "after {error:?}");
        checkout.nothing_paid().await;
        watches_the_maybe_sent_payment(&checkout).await;
        let retried = || {
            let way = match guarded {
                Guarded::Batch => checkout.permit_requests(),
                Guarded::PayWithPermit | Guarded::Approval => checkout.approval_then_pay(),
                // The approval landed before `pay` failed.
                Guarded::Pay => checkout.pay_alone(),
            };
            [failed, vec![checkout.chain_check()], way].concat()
        };
        the_retry_pays_and_ends_the_watch(&checkout, retried).await;
        checkout.close().await;
    }
}

#[tokio::test]
async fn an_error_after_a_batch_the_wallet_sent_watches_until_the_payment_shows() {
    an_error_after_the_wallet_sent(Guarded::Batch).await;
}

#[tokio::test]
async fn an_error_after_a_pay_with_permit_the_wallet_sent_watches_until_the_payment_shows() {
    an_error_after_the_wallet_sent(Guarded::PayWithPermit).await;
}

#[tokio::test]
async fn an_error_after_a_pay_the_wallet_sent_watches_until_the_payment_shows() {
    an_error_after_the_wallet_sent(Guarded::Pay).await;
}

#[tokio::test]
async fn an_error_after_an_approval_the_wallet_sent_watches_and_the_retry_pays_alone() {
    an_error_after_the_wallet_sent(Guarded::Approval).await;
}

#[tokio::test]
async fn an_error_at_a_batch_the_wallet_never_sent_offers_a_retry_that_pays_once() {
    an_error_with_nothing_sent(Guarded::Batch).await;
}

#[tokio::test]
async fn an_error_at_a_pay_with_permit_the_wallet_never_sent_offers_a_retry_that_pays_once() {
    an_error_with_nothing_sent(Guarded::PayWithPermit).await;
}

#[tokio::test]
async fn an_error_at_a_pay_the_wallet_never_sent_offers_a_retry_that_pays_once() {
    an_error_with_nothing_sent(Guarded::Pay).await;
}

#[tokio::test]
async fn an_error_at_an_approval_the_wallet_never_sent_offers_a_retry_that_pays_once() {
    an_error_with_nothing_sent(Guarded::Approval).await;
}

// A way whose request that sends ended in an error that may follow a send is not asked again in
// this page load. A batch the wallet declined is asked again, and a reload asks every way again.

/// A wallet that lists the atomic batch and answers every batch with `INTERNAL_ERROR`, having sent
/// nothing: the review's wallet, which no click paid with while each retry asked for the batch.
fn erring_batch() -> Behavior {
    Behavior {
        send_calls: Some(WalletError::new(INTERNAL_ERROR)),
        ..Behavior::default()
    }
}

#[tokio::test]
async fn a_batch_that_always_errs_with_nothing_sent_is_paid_by_permit_on_the_retry() {
    let error = WalletError::new(INTERNAL_ERROR);
    let checkout = Checkout::open(Setup {
        behavior: erring_batch(),
        ..Setup::default()
    })
    .await;
    let shown = checkout.pay().await;
    shows_maybe_sent(&checkout, shown, &error).await;
    let failed = up_to(&checkout, Guarded::Batch);
    assert_eq!(checkout.requests(), failed);
    checkout.nothing_paid().await;
    let retried = || {
        [
            failed,
            vec![checkout.chain_check()],
            checkout.permit_requests(),
        ]
        .concat()
    };
    the_retry_pays_and_ends_the_watch(&checkout, retried).await;
    checkout.close().await;
}

#[tokio::test]
async fn a_batch_sent_before_the_wallet_erred_stops_the_retry_at_the_check() {
    let error = WalletError::new(INTERNAL_ERROR);
    let checkout = open_failing_at(Guarded::Batch, error.clone(), true).await;
    checkout.connect().await;
    // The page's reads of the order's payer get no answer, so its watch does not see the batch
    // before the user clicks the retry.
    checkout.page.refuse_calls(PAYMENT_READ).await;
    let shown = checkout.click_pay().await;
    shows_maybe_sent(&checkout, shown, &error).await;
    let sent = up_to(&checkout, Guarded::Batch);
    assert_eq!(checkout.requests(), sent);
    checkout.page.click("#retry").await;
    let (state, reason) = checkout.page.settled(&SETTLED).await;
    assert_eq!((state.as_str(), reason.as_str()), ("on_chain", ""));
    assert_eq!(checkout.page.text("#status").await, json!(ON_CHAIN_TEXT));
    assert!(checkout.hidden("retry").await, "a retry on a paid order");
    // The retry's check asks the wallet's chain with the engine and the node, and the payment on
    // the chain stops it there.
    assert_eq!(
        checkout.requests(),
        [sent, vec![checkout.chain_check()]].concat(),
        "a wallet request after the retry's check"
    );
    checkout.page.allow_requests();
    checkout.paid_on_chain().await;
    checkout.paid_once_the_engine_says_so().await;
    checkout.close().await;
}

#[tokio::test]
async fn a_pay_with_permit_that_always_errs_is_paid_by_exact_approval_on_the_retry() {
    let error = WalletError::new(INTERNAL_ERROR);
    // The wallet declines the batch, so the first click asks for the batch and then the permit.
    let checkout = Checkout::open(Setup {
        behavior: Behavior {
            send_calls: Some(WalletError::new(ATOMICITY_NOT_SUPPORTED)),
            pay_with_permit: Some(error.clone()),
            ..Behavior::default()
        },
        ..Setup::default()
    })
    .await;
    let shown = checkout.pay().await;
    shows_maybe_sent(&checkout, shown, &error).await;
    let failed = [
        checkout.connected(),
        checkout.pay_click(),
        checkout.batch_requests(),
        checkout.permit_requests(),
    ]
    .concat();
    assert_eq!(checkout.requests(), failed);
    checkout.nothing_paid().await;
    let retried = || {
        [
            failed,
            vec![checkout.chain_check()],
            checkout.approval_then_pay(),
        ]
        .concat()
    };
    the_retry_pays_and_ends_the_watch(&checkout, retried).await;
    checkout.close().await;
}

#[tokio::test]
async fn a_batch_and_pay_with_permit_that_always_err_pay_by_exact_approval_at_the_third_click() {
    let error = WalletError::new(INTERNAL_ERROR);
    let checkout = Checkout::open(Setup {
        behavior: Behavior {
            pay_with_permit: Some(error.clone()),
            ..erring_batch()
        },
        ..Setup::default()
    })
    .await;
    let shown = checkout.pay().await;
    shows_maybe_sent(&checkout, shown, &error).await;
    let batch = up_to(&checkout, Guarded::Batch);
    assert_eq!(checkout.requests(), batch);
    checkout.page.click("#retry").await;
    let shown = checkout.page.settled(&SETTLED).await;
    shows_maybe_sent(&checkout, shown, &error).await;
    let permit = [
        batch,
        vec![checkout.chain_check()],
        checkout.permit_requests(),
    ]
    .concat();
    assert_eq!(checkout.requests(), permit);
    checkout.nothing_paid().await;
    let approval = || {
        [
            permit,
            vec![checkout.chain_check()],
            checkout.approval_then_pay(),
        ]
        .concat()
    };
    the_retry_pays_and_ends_the_watch(&checkout, approval).await;
    checkout.close().await;
}

#[tokio::test]
async fn a_reload_after_a_maybe_sent_batch_asks_for_the_batch_again() {
    let error = WalletError::new(INTERNAL_ERROR);
    let checkout = Checkout::open(Setup {
        behavior: erring_batch(),
        ..Setup::default()
    })
    .await;
    let shown = checkout.pay().await;
    shows_maybe_sent(&checkout, shown, &error).await;
    // The user reloads the page and pays again.
    let shown = checkout.pay().await;
    shows_maybe_sent(&checkout, shown, &error).await;
    let attempt = up_to(&checkout, Guarded::Batch);
    assert_eq!(checkout.requests(), [attempt.clone(), attempt].concat());
    checkout.nothing_paid().await;
    checkout.close().await;
}

#[tokio::test]
async fn a_batch_the_wallet_declined_is_asked_for_again_on_the_retry() {
    let checkout = Checkout::open(Setup {
        behavior: Behavior {
            send_calls: Some(WalletError::new(ATOMICITY_NOT_SUPPORTED)),
            ..Behavior::default()
        },
        ..Setup::default()
    })
    .await;
    checkout.connect().await;
    // The wallet moves to another chain while its permit window is open, so the check before
    // payWithPermit stops the payment with a retry.
    checkout.wallet.hold("eth_signTypedData_v4");
    checkout.page.click("#pay").await;
    checkout.window_open("eth_signTypedData_v4").await;
    checkout.wallet.set_chain(ANOTHER_CHAIN);
    checkout.wallet.release("eth_signTypedData_v4");
    let (state, reason) = checkout.page.settled(&SETTLED).await;
    assert_eq!(
        (state.as_str(), reason.as_str()),
        ("refused", "wrong_chain")
    );
    let stopped = [
        checkout.connected(),
        checkout.pay_click(),
        checkout.batch_requests(),
        vec![checkout.permit_signature(), checkout.chain_check()],
    ]
    .concat();
    assert_eq!(checkout.requests(), stopped);
    checkout.wallet.set_chain(CHAIN.get());
    checkout.page.click("#retry").await;
    let (state, reason) = checkout.page.settled(&SETTLED).await;
    assert_eq!((state.as_str(), reason.as_str()), ("sent", ""));
    let expected = [
        stopped,
        checkout.pay_click(),
        checkout.batch_requests(),
        checkout.permit_requests(),
    ]
    .concat();
    assert_eq!(
        checkout.requests(),
        expected,
        "the retry after a declined batch"
    );
    checkout.paid_on_chain().await;
    checkout.close().await;
}

// After an error at a request that sends, the payment may still arrive, so every later stop in the
// page load keeps its own text and retry, says first that the payment sent earlier may still
// arrive, and watches the engine and the order's payer on the chain as the page does after the
// error.

/// A page with no batch whose wallet sends the first `payWithPermit` and answers it with
/// `INTERNAL_ERROR` at once, with `pay_cutoff` and otherwise as `behavior` says.
async fn open_pending(behavior: Behavior, pay_cutoff: Duration) -> Checkout {
    Checkout::open(Setup {
        pay_cutoff,
        behavior: Behavior {
            pending_payment_error: Some(WalletError::new(INTERNAL_ERROR)),
            ..behavior
        },
        ..Setup::default()
    })
    .await
}

/// Checks that the page says that the payment may have been sent after the wallet's error at
/// `payWithPermit` while the payment is pending, and returns the wallet requests up to it.
async fn shows_the_pending_payment_maybe_sent(checkout: &Checkout) -> Vec<Request> {
    let shown = checkout.page.settled(&SETTLED).await;
    shows_maybe_sent(checkout, shown, &WalletError::new(INTERNAL_ERROR)).await;
    let sent = up_to(checkout, Guarded::PayWithPermit);
    assert_eq!(checkout.requests(), sent);
    assert_eq!(
        checkout.chain.order_paid().await.len(),
        0,
        "the payment is not pending"
    );
    sent
}

/// Opens `open_pending` with no cutoff, connects, turns anvil's automine off, and clicks pay, so
/// the wallet's error leaves `payWithPermit` pending. Returns the checkout and the wallet requests
/// up to `payWithPermit`.
async fn left_pending(behavior: Behavior) -> (Checkout, Vec<Request>) {
    let checkout = open_pending(behavior, Duration::ZERO).await;
    checkout.connect().await;
    checkout.chain.set_automine(false).await;
    checkout.page.click("#pay").await;
    let sent = shows_the_pending_payment_maybe_sent(&checkout).await;
    (checkout, sent)
}

/// Checks that the page stops for `reason` with the sentence that the payment sent earlier may
/// still arrive before `text`, the reason's own text, with a retry only when `retry`, and with no
/// pay button.
async fn stops_and_still_watches(
    checkout: &Checkout,
    (state, shown): (String, String),
    reason: &str,
    text: &str,
    retry: bool,
) {
    assert_eq!((state.as_str(), shown.as_str()), ("refused", reason));
    assert_eq!(
        checkout.page.text("#status").await,
        json!(format!("{SENT_EARLIER_TEXT}{text}")),
        "the text of a stop after a payment that may have been sent"
    );
    assert_eq!(checkout.hidden("retry").await, !retry, "the stop's retry");
    assert!(checkout.hidden("pay").await, "a pay button at a stop");
}

/// Checks that the payment the wallet left pending is on the chain, mined by the test, and that
/// the stop's watch shows it by its own read of the order's payer, with no retry, then shows paid
/// once the engine says so.
async fn the_stop_shows_the_payment_that_landed(checkout: &Checkout) {
    checkout.chain.set_automine(true).await;
    checkout.paid_on_chain().await;
    the_stop_shows_the_payment_on_the_chain(checkout).await;
}

/// Another account pays the order on the chain. Checks that the stop's watch shows the payment
/// by its own read of the order's payer, with no retry, then shows paid once the engine says so.
async fn the_stop_shows_a_payment_from_another_account(checkout: &Checkout) {
    checkout
        .chain
        .pay_from_another_account(checkout.terms(), Bytes::from(checkout.signature.clone()))
        .await;
    the_stop_shows_the_payment_on_the_chain(checkout).await;
}

/// Checks that the stop's watch shows the order's payment, which is on the chain, by its own read
/// of the order's payer, with no retry, then shows paid once the engine says so.
async fn the_stop_shows_the_payment_on_the_chain(checkout: &Checkout) {
    let (state, reason) = checkout
        .page
        .state_within(ENGINE_READ_GAP + WAIT_SLACK, &OUT_OF_A_STOP)
        .await;
    assert_eq!(
        (state.as_str(), reason.as_str()),
        ("on_chain", ""),
        "the stop's watch did not show the payment on the chain"
    );
    assert_eq!(checkout.page.text("#status").await, json!(ON_CHAIN_TEXT));
    assert!(checkout.hidden("retry").await, "a retry on a paid order");
    checkout.paid_once_the_engine_says_so().await;
}

/// Waits until the page has read the order's payer on the chain more than `reads` times, and fails
/// once `ENGINE_READ_GAP` and `WAIT_SLACK` have passed first.
async fn reads_the_payer_again(checkout: &Checkout, reads: usize) {
    let limit = ENGINE_READ_GAP + WAIT_SLACK;
    let started = tokio::time::Instant::now();
    while checkout.payment_reads() <= reads {
        assert!(
            started.elapsed() < limit,
            "the stop read the order's payer no more in {limit:?}"
        );
        tokio::time::sleep(READ_PAUSE).await;
    }
}

/// Checks that one watch runs: in `ONE_WATCH_WINDOW` the page reads the engine's order and the
/// order's payer on the chain each at least once, and each no more often than once per
/// `ENGINE_POLL`, which a second watch beside it would.
async fn one_watch_reads(checkout: &Checkout) {
    let path = checkout.order_path();
    let (orders, payers) = (checkout.page.requests_to(&path), checkout.payment_reads());
    tokio::time::sleep(ONE_WATCH_WINDOW).await;
    let most = usize::try_from(POLLS_COUNTED).expect("a small count") + 1;
    for (what, reads) in [
        (
            "the engine's order",
            checkout.page.requests_to(&path) - orders,
        ),
        ("the order's payer", checkout.payment_reads() - payers),
    ] {
        assert!(
            (1..=most).contains(&reads),
            "the page read {what} {reads} times in {ONE_WATCH_WINDOW:?}; one watch reads it from \
             1 to {most} times"
        );
    }
}

/// Checks that the page reads neither the engine's order nor the order's payer on the chain in
/// `ENGINE_READ_GAP` from now, within which a watch reads both, once `after` happened.
async fn reads_nothing_more(checkout: &Checkout, after: &str) {
    let path = checkout.order_path();
    let (orders, payers) = (checkout.page.requests_to(&path), checkout.payment_reads());
    tokio::time::sleep(ENGINE_READ_GAP).await;
    assert_eq!(
        checkout.page.requests_to(&path),
        orders,
        "a read of the engine's order after {after}"
    );
    assert_eq!(
        checkout.payment_reads(),
        payers,
        "a read of the order's payer after {after}"
    );
}

/// Checks that the page stops for `reason` with `text`, the reason's own text alone, with a retry
/// only when `retry`, and with no pay button, and that it reads nothing more after the stop.
async fn stops_and_reads_nothing_more(
    checkout: &Checkout,
    (state, shown): (String, String),
    reason: &str,
    text: &str,
    retry: bool,
) {
    assert_eq!((state.as_str(), shown.as_str()), ("refused", reason));
    assert_eq!(
        checkout.page.text("#status").await,
        json!(text),
        "the text of a stop with no error after a send before it"
    );
    assert_eq!(checkout.hidden("retry").await, !retry, "the stop's retry");
    assert!(checkout.hidden("pay").await, "a pay button at a stop");
    reads_nothing_more(checkout, &format!("the stop for {reason}")).await;
}

/// A page whose wallet answers `guarded`'s request with `INTERNAL_ERROR` having sent nothing,
/// after a pay click, which checks that the page says that the payment may have been sent after
/// the wallet requests up to that request. The watch of that error runs.
async fn an_error_at(guarded: Guarded) -> Checkout {
    let error = WalletError::new(INTERNAL_ERROR);
    let checkout = open_failing_at(guarded, error.clone(), false).await;
    let shown = checkout.pay().await;
    shows_maybe_sent(&checkout, shown, &error).await;
    assert_eq!(checkout.requests(), up_to(&checkout, guarded));
    checkout
}

/// The page's text for the wallet's `error` that is no error after a send.
fn wallet_error_text(error: &WalletError) -> String {
    format!("{WALLET_ERROR_TEXT}{}", error.message)
}

/// The review's sequence: the wallet sends `payWithPermit` and answers with an error while the
/// payment is pending, the app replaces its payout wallet, and the user clicks the retry, whose
/// check stops at the changed receiver. The pending payment then lands, to the receiver the order
/// was signed for.
#[tokio::test]
async fn a_receiver_replaced_before_the_retry_of_a_pending_payment_is_watched_until_paid() {
    let (checkout, sent) = left_pending(no_batch()).await;
    checkout.replace_receiver(Kind::Purchase).await;
    checkout.page.click("#retry").await;
    let shown = checkout.page.settled(&SETTLED).await;
    stops_and_still_watches(
        &checkout,
        shown,
        "receiver_changed",
        RECEIVER_CHANGED_TEXT,
        false,
    )
    .await;
    assert_eq!(
        checkout.requests(),
        [sent, vec![checkout.chain_check()]].concat(),
        "a wallet request after the retry's check"
    );
    checkout.chain.mine().await;
    the_stop_shows_the_payment_that_landed(&checkout).await;
    checkout.close().await;
}

/// The newest block moves inside the pay cutoff while the window of `payWithPermit` is open, after
/// the check right before it passed; the wallet then sends the payment and answers with an error,
/// and the retry's check stops at the deadline. The pending payment lands in the next block, still
/// before the deadline, and inside its receiver check's lifetime: the checks ran at a block
/// outside the cutoff that leaves 3 seconds to confirm past the page's margin, which the engine
/// stored. The page asks the wallet only with a whole second left at the moment it asks, and the
/// other 2 seconds cover the steps between a check's node read and its request.
#[tokio::test]
async fn a_deadline_inside_the_cutoff_at_the_retry_of_a_pending_payment_is_watched_until_paid() {
    const LEFT_AT_THE_READ_SECONDS: u64 = 3;
    let checkout = open_pending(no_batch(), Duration::from_secs(PAY_CUTOFF_SECONDS)).await;
    let outside =
        checkout.deadline - PAY_CUTOFF_SECONDS - CONFIRM_MARGIN_SECONDS - LEFT_AT_THE_READ_SECONDS;
    checkout.chain.mine_at(outside).await;
    checkout.store_block(outside).await;
    checkout.connect().await;
    checkout.wallet.hold("eth_sendTransaction");
    checkout.page.click("#pay").await;
    checkout.window_open("eth_sendTransaction").await;
    let inside = checkout.deadline - INSIDE_THE_CUTOFF_SECONDS;
    checkout.chain.mine_at(inside).await;
    checkout.chain.set_automine(false).await;
    checkout.wallet.release("eth_sendTransaction");
    let sent = shows_the_pending_payment_maybe_sent(&checkout).await;
    checkout.page.click("#retry").await;
    let shown = checkout.page.settled(&SETTLED).await;
    stops_and_still_watches(&checkout, shown, "deadline", DEADLINE_TEXT, false).await;
    assert_eq!(
        checkout.requests(),
        [sent, vec![checkout.chain_check()]].concat(),
        "a wallet request after the retry's check"
    );
    checkout.chain.mine_at(inside + 1).await;
    the_stop_shows_the_payment_that_landed(&checkout).await;
    checkout.close().await;
}

/// The retry starts at the exact approval, whose request is the first one the user must confirm,
/// and the user rejects it while the payment is pending.
#[tokio::test]
async fn a_rejection_at_the_retry_of_a_pending_payment_is_watched_until_paid() {
    let (checkout, sent) = left_pending(no_batch()).await;
    checkout
        .wallet
        .fail_next("eth_sendTransaction", WalletError::new(USER_REJECTED));
    checkout.page.click("#retry").await;
    let shown = checkout.page.settled(&SETTLED).await;
    stops_and_still_watches(&checkout, shown, "rejected", REJECTED_TEXT, false).await;
    let rejected = vec![
        checkout.chain_check(),
        checkout.chain_check(),
        checkout.approval(),
    ];
    assert_eq!(
        checkout.requests(),
        [sent, rejected].concat(),
        "a wallet request after the rejection"
    );
    checkout.chain.mine().await;
    the_stop_shows_the_payment_that_landed(&checkout).await;
    checkout.close().await;
}

/// The node answers none of the page's requests from before the retry on, so the retry's check
/// stops with a retry while the payment is pending. The payment then lands; when
/// `node_answers_again` the node answers again and the stop's watch shows the payment on the
/// chain, and when not the engine says paid while the node still does not answer.
async fn a_node_down_at_the_retry_of_a_pending_payment(node_answers_again: bool) {
    let (checkout, sent) = left_pending(no_batch()).await;
    checkout
        .page
        .refuse_requests(checkout.chain.anvil.url.as_str())
        .await;
    checkout.page.click("#retry").await;
    let shown = checkout.page.settled(&SETTLED).await;
    stops_and_still_watches(
        &checkout,
        shown,
        "node_unreachable",
        NODE_UNREACHABLE_TEXT,
        true,
    )
    .await;
    assert_eq!(
        checkout.requests(),
        [sent, vec![checkout.chain_check()]].concat(),
        "a wallet request after the retry's check"
    );
    checkout.chain.mine().await;
    if node_answers_again {
        checkout.page.allow_requests();
        the_stop_shows_the_payment_that_landed(&checkout).await;
    } else {
        checkout.chain.set_automine(true).await;
        checkout.paid_on_chain().await;
        checkout
            .api
            .pay(&checkout.order_id, checkout.chain.payer)
            .await;
        let (state, reason) = checkout
            .page
            .state_within(ENGINE_READ_GAP + WAIT_SLACK, &OUT_OF_A_STOP)
            .await;
        assert_eq!(
            (state.as_str(), reason.as_str()),
            ("unsafe", ""),
            "the stop's watch did not show the engine's paid"
        );
        assert!(checkout.hidden("retry").await, "a retry on a paid order");
    }
    checkout.close().await;
}

#[tokio::test]
async fn a_node_down_at_the_retry_of_a_pending_payment_is_watched_until_the_payment_shows() {
    a_node_down_at_the_retry_of_a_pending_payment(true).await;
}

#[tokio::test]
async fn a_node_down_at_the_retry_of_a_pending_payment_is_watched_until_the_engine_says_paid() {
    a_node_down_at_the_retry_of_a_pending_payment(false).await;
}

/// The retry's approval never reaches the chain, so the page says that nothing was paid at the end
/// of its wait, after its read of the order's payer, while the payment is pending.
#[tokio::test]
async fn an_approval_that_never_lands_at_the_retry_of_a_pending_payment_is_watched_until_paid() {
    let (checkout, sent) = left_pending(Behavior {
        approval: Approval::Drop,
        ..no_batch()
    })
    .await;
    checkout.page.click("#retry").await;
    let shown = checkout
        .page
        .state_within(APPROVAL_WAIT + WAIT_SLACK, &SETTLED)
        .await;
    stops_and_still_watches(
        &checkout,
        shown,
        "approval_missing",
        APPROVAL_MISSING_TEXT,
        true,
    )
    .await;
    let approved = vec![
        checkout.chain_check(),
        checkout.chain_check(),
        checkout.approval(),
    ];
    assert_eq!(
        checkout.requests(),
        [sent, approved].concat(),
        "a wallet request after the approval"
    );
    checkout.chain.mine().await;
    the_stop_shows_the_payment_that_landed(&checkout).await;
    checkout.close().await;
}

/// The wallet answers `payWithPermit` with an error, having sent nothing, and the node answers
/// none of the page's requests at the retry, so the retry's check stops with a retry while the
/// stop watches. Once the node answers and the stop's watch reads the order's payer, a click on
/// the retry pays, and the stop's watch reads the chain no more.
#[tokio::test]
async fn a_retry_clicked_at_a_stop_that_watches_ends_the_stops_watch() {
    let error = WalletError::new(INTERNAL_ERROR);
    let checkout = open_failing_at(Guarded::PayWithPermit, error.clone(), false).await;
    let shown = checkout.pay().await;
    shows_maybe_sent(&checkout, shown, &error).await;
    let failed = up_to(&checkout, Guarded::PayWithPermit);
    checkout
        .page
        .refuse_requests(checkout.chain.anvil.url.as_str())
        .await;
    checkout.page.click("#retry").await;
    let shown = checkout.page.settled(&SETTLED).await;
    stops_and_still_watches(
        &checkout,
        shown,
        "node_unreachable",
        NODE_UNREACHABLE_TEXT,
        true,
    )
    .await;
    let stopped = [failed, vec![checkout.chain_check()]].concat();
    assert_eq!(checkout.requests(), stopped);
    checkout.page.allow_requests();
    let reads = checkout.payment_reads();
    reads_the_payer_again(&checkout, reads).await;
    let retried = || {
        [
            stopped,
            vec![checkout.chain_check()],
            checkout.approval_then_pay(),
        ]
        .concat()
    };
    the_retry_pays_and_ends_the_watch(&checkout, retried).await;
    checkout.close().await;
}

/// The wallet answers the batch with an error, having sent nothing, and the retry's check of the
/// wallet's chain with an error that follows no send.
#[tokio::test]
async fn a_wallet_error_at_the_retry_after_an_error_at_the_batch_is_watched_until_paid() {
    let checkout = an_error_at(Guarded::Batch).await;
    let failed = checkout.requests();
    let error = WalletError::new(INTERNAL_ERROR);
    checkout.wallet.fail_next("eth_chainId", error.clone());
    checkout.page.click("#retry").await;
    let shown = checkout.page.settled(&SETTLED).await;
    stops_and_still_watches(
        &checkout,
        shown,
        "wallet_error",
        &wallet_error_text(&error),
        true,
    )
    .await;
    assert_eq!(
        checkout.requests(),
        [failed, vec![checkout.chain_check()]].concat(),
        "a wallet request after the retry's check"
    );
    one_watch_reads(&checkout).await;
    the_stop_shows_a_payment_from_another_account(&checkout).await;
    checkout.close().await;
}

/// The wallet answers the batch with an error, having sent nothing, and the user rejects the
/// permit signature the retry asks for.
#[tokio::test]
async fn a_rejection_at_the_retry_after_an_error_at_the_batch_is_watched_until_paid() {
    let checkout = an_error_at(Guarded::Batch).await;
    let failed = checkout.requests();
    checkout
        .wallet
        .fail_next("eth_signTypedData_v4", WalletError::new(USER_REJECTED));
    checkout.page.click("#retry").await;
    let shown = checkout.page.settled(&SETTLED).await;
    stops_and_still_watches(&checkout, shown, "rejected", REJECTED_TEXT, false).await;
    assert_eq!(
        checkout.requests(),
        [
            failed,
            vec![checkout.chain_check(), checkout.permit_signature()]
        ]
        .concat(),
        "a wallet request after the rejection"
    );
    one_watch_reads(&checkout).await;
    the_stop_shows_a_payment_from_another_account(&checkout).await;
    checkout.close().await;
}

/// The wallet answers `payWithPermit` with an error, having sent nothing, and the exact approval
/// the retry sends fails on chain: the token is paused while the approval's window is open.
#[tokio::test]
async fn a_failed_approval_at_the_retry_after_an_error_at_pay_with_permit_is_watched_until_paid() {
    let checkout = an_error_at(Guarded::PayWithPermit).await;
    let failed = checkout.requests();
    checkout.wallet.hold("eth_sendTransaction");
    checkout.page.click("#retry").await;
    // `payWithPermit` was the first transaction the page asked for, and the retry's approval is
    // the second.
    checkout.wallet.requested("eth_sendTransaction", 2).await;
    checkout.chain.set_paused().await;
    checkout.wallet.release("eth_sendTransaction");
    let shown = checkout.page.settled(&SETTLED).await;
    stops_and_still_watches(
        &checkout,
        shown,
        "approval_failed",
        APPROVAL_FAILED_TEXT,
        false,
    )
    .await;
    assert_eq!(
        checkout.requests(),
        [
            failed,
            vec![
                checkout.chain_check(),
                checkout.chain_check(),
                checkout.approval()
            ]
        ]
        .concat(),
        "a wallet request after the approval"
    );
    one_watch_reads(&checkout).await;
    checkout.chain.unpause().await;
    the_stop_shows_a_payment_from_another_account(&checkout).await;
    checkout.close().await;
}

/// The wallet answers `pay` with an error, having sent nothing, after the approval landed, and the
/// `pay` the retry sends fails on chain: the token is paused while its window is open.
#[tokio::test]
async fn a_failed_payment_at_the_retry_after_an_error_at_pay_is_watched_until_paid() {
    let checkout = an_error_at(Guarded::Pay).await;
    let failed = checkout.requests();
    checkout.wallet.hold("eth_sendTransaction");
    checkout.page.click("#retry").await;
    // The approval and `pay` were the first two transactions the page asked for, and the retry's
    // `pay` is the third.
    checkout.wallet.requested("eth_sendTransaction", 3).await;
    checkout.chain.set_paused().await;
    checkout.wallet.release("eth_sendTransaction");
    let shown = checkout.page.state_within(WAIT_SLACK, &ENDED).await;
    stops_and_still_watches(
        &checkout,
        shown,
        "payment_failed",
        PAYMENT_FAILED_TEXT,
        true,
    )
    .await;
    assert_eq!(
        checkout.requests(),
        [failed, vec![checkout.chain_check()], checkout.pay_alone()].concat(),
        "a wallet request after the payment"
    );
    one_watch_reads(&checkout).await;
    checkout.chain.unpause().await;
    the_stop_shows_a_payment_from_another_account(&checkout).await;
    checkout.close().await;
}

/// The wallet answers the batch with an error, having sent nothing; the node answers none of the
/// page's requests at the retry, which stops with a retry, and that stop's retry stops at the
/// replaced receiver. The second stop's watch reads alone: once per poll, not twice.
#[tokio::test]
async fn two_stops_in_a_row_after_an_error_at_the_batch_leave_one_watch() {
    let checkout = an_error_at(Guarded::Batch).await;
    let failed = checkout.requests();
    checkout
        .page
        .refuse_requests(checkout.chain.anvil.url.as_str())
        .await;
    checkout.page.click("#retry").await;
    let shown = checkout.page.settled(&SETTLED).await;
    stops_and_still_watches(
        &checkout,
        shown,
        "node_unreachable",
        NODE_UNREACHABLE_TEXT,
        true,
    )
    .await;
    checkout.page.allow_requests();
    checkout.replace_receiver(Kind::Purchase).await;
    checkout.page.click("#retry").await;
    let shown = checkout.page.settled(&SETTLED).await;
    stops_and_still_watches(
        &checkout,
        shown,
        "receiver_changed",
        RECEIVER_CHANGED_TEXT,
        false,
    )
    .await;
    assert_eq!(
        checkout.requests(),
        [failed, vec![checkout.chain_check(), checkout.chain_check()]].concat(),
        "a wallet request after the retries' checks"
    );
    one_watch_reads(&checkout).await;
    the_stop_shows_a_payment_from_another_account(&checkout).await;
    checkout.close().await;
}

/// The wallet answers the batch with an error, having sent nothing; the node answers none of the
/// page's requests at the retry, which stops with a retry, and that stop's retry holds the permit
/// signature's window open while the engine says paid. The watches of the error and of the stop
/// are over: the page shows the window's state and reads the engine no more until the user
/// answers, then pays and shows paid.
#[tokio::test]
async fn the_watch_of_an_earlier_stop_does_not_change_a_later_state() {
    let checkout = an_error_at(Guarded::Batch).await;
    checkout
        .page
        .refuse_requests(checkout.chain.anvil.url.as_str())
        .await;
    checkout.page.click("#retry").await;
    let shown = checkout.page.settled(&SETTLED).await;
    stops_and_still_watches(
        &checkout,
        shown,
        "node_unreachable",
        NODE_UNREACHABLE_TEXT,
        true,
    )
    .await;
    checkout.page.allow_requests();
    checkout.wallet.hold("eth_signTypedData_v4");
    checkout.page.click("#retry").await;
    checkout.window_open("eth_signTypedData_v4").await;
    checkout
        .api
        .pay(&checkout.order_id, checkout.chain.payer)
        .await;
    reads_nothing_more(&checkout, "the permit signature's window opened").await;
    let (state, _) = checkout.page.settled(&[PAYING, "unsafe"]).await;
    assert_eq!(
        state, PAYING,
        "a watch of an earlier stop changed the screen"
    );
    checkout.wallet.release("eth_signTypedData_v4");
    let (state, reason) = checkout
        .page
        .state_within(ENGINE_READ_GAP + WAIT_SLACK, &ENDED)
        .await;
    assert_eq!((state.as_str(), reason.as_str()), ("unsafe", ""));
    checkout.paid_on_chain().await;
    checkout.close().await;
}

/// Before any error after a send in the page load, a wallet error at the check, a stop with a
/// retry (the node answers nothing), and the user's rejection of the batch each show their own
/// text and read neither the engine's order nor the order's payer after them.
#[tokio::test]
async fn a_wallet_error_a_node_down_and_a_rejection_with_no_error_after_a_send_before_them_read_nothing_more()
 {
    let checkout = Checkout::open(Setup::default()).await;
    checkout.connect().await;
    let error = WalletError::new(INTERNAL_ERROR);
    checkout.wallet.fail_next("eth_chainId", error.clone());
    let shown = checkout.click_pay().await;
    stops_and_reads_nothing_more(
        &checkout,
        shown,
        "wallet_error",
        &wallet_error_text(&error),
        true,
    )
    .await;
    checkout
        .page
        .refuse_requests(checkout.chain.anvil.url.as_str())
        .await;
    checkout.page.click("#retry").await;
    let shown = checkout.page.settled(&SETTLED).await;
    stops_and_reads_nothing_more(
        &checkout,
        shown,
        "node_unreachable",
        NODE_UNREACHABLE_TEXT,
        true,
    )
    .await;
    checkout.page.allow_requests();
    checkout
        .wallet
        .fail_next("wallet_sendCalls", WalletError::new(USER_REJECTED));
    checkout.page.click("#retry").await;
    let shown = checkout.page.settled(&SETTLED).await;
    stops_and_reads_nothing_more(&checkout, shown, "rejected", REJECTED_TEXT, false).await;
    checkout.nothing_paid().await;
    checkout.close().await;
}

/// The wallet answers the batch with an error, having sent nothing, and the retry's check of the
/// wallet's chain with an error that follows no send; the node then holds every answer. Once the
/// stop's watch has sent a read of the order's payer that the node holds, the engine says paid,
/// and the watch shows paid.
#[tokio::test]
async fn a_stop_after_an_error_at_the_batch_shows_the_engines_paid_while_the_node_holds_its_answers()
 {
    let checkout = an_error_at(Guarded::Batch).await;
    let error = WalletError::new(INTERNAL_ERROR);
    checkout.wallet.fail_next("eth_chainId", error.clone());
    checkout.page.click("#retry").await;
    let shown = checkout.page.settled(&SETTLED).await;
    stops_and_still_watches(
        &checkout,
        shown,
        "wallet_error",
        &wallet_error_text(&error),
        true,
    )
    .await;
    checkout
        .page
        .hold_requests(checkout.chain.anvil.url.as_str())
        .await;
    // The watch reads the engine before the order's payer, so the engine says paid only once the
    // node holds a read of the watch's.
    let reads = checkout.payment_reads();
    reads_the_payer_again(&checkout, reads).await;
    checkout
        .api
        .pay(&checkout.order_id, checkout.chain.payer)
        .await;
    let (state, reason) = checkout
        .page
        .state_within(ENGINE_READ_GAP + WAIT_SLACK, &OUT_OF_A_STOP)
        .await;
    assert_eq!(
        (state.as_str(), reason.as_str()),
        ("unsafe", ""),
        "the stop's watch did not show the engine's paid"
    );
    assert!(checkout.hidden("retry").await, "a retry on a paid order");
    checkout.close().await;
}

/// The wallet answers the batch with an error, having sent nothing, the error's watch reads the
/// order's payer once, the app replaces its payout wallet, and the user reloads the page and pays
/// again: the check stops at the replaced receiver with the reason's own text, and the stop reads
/// nothing more.
#[tokio::test]
async fn a_reload_after_an_error_at_the_batch_starts_without_the_stops_watch() {
    let checkout = an_error_at(Guarded::Batch).await;
    // The reload follows a round of the error's watch, as a user's reload follows the error by
    // seconds, so a page that keeps the error anywhere has kept it before the reload.
    reads_the_payer_again(&checkout, checkout.payment_reads()).await;
    checkout.replace_receiver(Kind::Purchase).await;
    let shown = checkout.pay().await;
    stops_and_reads_nothing_more(
        &checkout,
        shown,
        "receiver_changed",
        RECEIVER_CHANGED_TEXT,
        false,
    )
    .await;
    checkout.close().await;
}

/// A stop with no wallet error at a request that sends before it in the page load: the page reads
/// neither the engine's order nor the order's payer after it, and its text is the reason's own.
#[tokio::test]
async fn a_stop_with_no_error_after_a_send_before_it_reads_nothing_more() {
    let checkout = Checkout::open(Setup::default()).await;
    checkout.connect().await;
    checkout.replace_receiver(Kind::Purchase).await;
    checkout.refused_at_the_check("receiver_changed").await;
    assert_eq!(
        checkout.page.text("#status").await,
        json!(RECEIVER_CHANGED_TEXT)
    );
    reads_nothing_more(&checkout, "the stop").await;
    assert_eq!(
        checkout.page.text("#status").await,
        json!(RECEIVER_CHANGED_TEXT)
    );
    checkout.close().await;
}

// Fallbacks from one method to the next.

/// Pays with a wallet that answers as `behavior`, and checks that the page went on to the permit,
/// after the batch request when `tried_batch`.
async fn falls_back_to_permit(behavior: Behavior, tried_batch: bool) {
    let checkout = Checkout::open(Setup {
        behavior,
        ..Setup::default()
    })
    .await;
    let (state, reason) = checkout.pay().await;
    assert_eq!((state.as_str(), reason.as_str()), ("sent", ""));
    let batch = if tried_batch {
        checkout.batch_requests()
    } else {
        vec![]
    };
    let expected = [
        checkout.connected(),
        checkout.pay_click(),
        batch,
        checkout.permit_requests(),
    ]
    .concat();
    assert_eq!(checkout.requests(), expected);
    checkout.paid_on_chain().await;
    checkout.close().await;
}

#[tokio::test]
async fn a_wallet_with_no_atomic_capability_on_the_chain_falls_back_to_permit() {
    let capabilities = json!({ format!("{:#x}", CHAIN.get()): {} });
    falls_back_to_permit(
        Behavior {
            capabilities: Ok(capabilities),
            ..Behavior::default()
        },
        false,
    )
    .await;
}

#[tokio::test]
async fn a_wallet_that_does_not_know_get_capabilities_falls_back_to_permit() {
    falls_back_to_permit(
        Behavior {
            capabilities: Err(WalletError::new(UNSUPPORTED_METHOD)),
            ..Behavior::default()
        },
        false,
    )
    .await;
}

#[tokio::test]
async fn a_batch_answered_with_5760_falls_back_to_permit() {
    falls_back_to_permit(
        Behavior {
            send_calls: Some(WalletError::new(ATOMICITY_NOT_SUPPORTED)),
            ..Behavior::default()
        },
        true,
    )
    .await;
}

#[tokio::test]
async fn a_batch_answered_with_5750_falls_back_to_permit() {
    falls_back_to_permit(
        Behavior {
            capabilities: Ok(atomic("ready")),
            send_calls: Some(WalletError::new(ATOMIC_UPGRADE_REJECTED)),
            ..Behavior::default()
        },
        true,
    )
    .await;
}

#[tokio::test]
async fn a_batch_answered_with_5700_falls_back_to_permit() {
    falls_back_to_permit(
        Behavior {
            send_calls: Some(WalletError::new(UNSUPPORTED_CAPABILITY)),
            ..Behavior::default()
        },
        true,
    )
    .await;
}

#[tokio::test]
async fn a_batch_answered_with_5710_falls_back_to_permit() {
    falls_back_to_permit(
        Behavior {
            send_calls: Some(WalletError::new(UNSUPPORTED_CHAIN)),
            ..Behavior::default()
        },
        true,
    )
    .await;
}

#[tokio::test]
async fn a_batch_answered_with_5740_falls_back_to_permit() {
    falls_back_to_permit(
        Behavior {
            send_calls: Some(WalletError::new(BUNDLE_TOO_LARGE)),
            ..Behavior::default()
        },
        true,
    )
    .await;
}

#[tokio::test]
async fn a_batch_answered_with_invalid_params_falls_back_to_permit() {
    falls_back_to_permit(
        Behavior {
            send_calls: Some(WalletError::new(INVALID_PARAMS)),
            ..Behavior::default()
        },
        true,
    )
    .await;
}

#[tokio::test]
async fn a_permit_signed_by_a_smart_accounts_owner_key_falls_back_to_exact_approval() {
    let checkout = Checkout::open(Setup {
        behavior: no_batch(),
        ..Setup::default()
    })
    .await;
    // The owner key of a smart account is another key than the account's address: the node's
    // run of payWithPermit reverts with PermitFailed.
    let owner = checkout.chain.anvil.accounts().await[SMART_ACCOUNT_OWNER];
    checkout.wallet.set_sign_as(owner);
    let (state, reason) = checkout.pay().await;
    assert_eq!((state.as_str(), reason.as_str()), ("sent", ""));
    // The check before payWithPermit asks the wallet's chain with the node's run.
    let expected = [
        checkout.connected(),
        checkout.pay_click(),
        vec![checkout.permit_signature(), checkout.chain_check()],
        checkout.approval_then_pay(),
    ]
    .concat();
    assert_eq!(checkout.requests(), expected);
    checkout.paid_on_chain().await;
    checkout.close().await;
}

#[tokio::test]
async fn a_payer_that_is_the_orders_receiver_is_refused_with_no_wallet_request() {
    let checkout = Checkout::open(Setup {
        payout_is_payer: true,
        ..Setup::default()
    })
    .await;
    assert_eq!(checkout.receiver, checkout.chain.payer);
    checkout.connect().await;
    let (state, reason) = checkout.click_pay().await;
    assert_eq!(
        (state.as_str(), reason.as_str()),
        ("refused", "payer_is_receiver")
    );
    assert_eq!(
        checkout.requests(),
        checkout.connected(),
        "a wallet request after the pay click"
    );
    assert!(checkout.hidden("pay").await, "a pay button after a refusal");
    assert_eq!(checkout.chain.order_paid().await.len(), 0);
    checkout.close().await;
}

#[tokio::test]
async fn a_pay_the_node_shows_reverting_for_a_reason_the_page_does_not_list_reaches_no_wallet() {
    // The signer's signature of the order is spoiled, so `pay` reverts with the contract's
    // InvalidSignature, which no read of the page shows. The permit domain differs and the
    // allowance covers the amount, so the page goes on to `pay` alone.
    let checkout = Checkout::open(Setup {
        kind: Kind::Send,
        behavior: no_batch(),
        spoiled_signature: true,
        ..Setup::default()
    })
    .await;
    checkout.chain.set_domain_name(OTHER_DOMAIN_NAME).await;
    checkout.chain.approve_from_payer(CONTRACT, AMOUNT).await;
    let (state, reason) = checkout.pay().await;
    assert_eq!(
        (state.as_str(), reason.as_str()),
        ("refused", "payment_reverts")
    );
    assert_eq!(
        checkout.requests(),
        [
            checkout.connected(),
            checkout.pay_click(),
            vec![checkout.chain_check()]
        ]
        .concat(),
        "a wallet request after the node's run of pay reverted"
    );
    assert!(!checkout.hidden("retry").await, "no retry offered");
    checkout.nothing_paid().await;
    checkout.close().await;
}

#[tokio::test]
async fn a_67_byte_permit_signature_falls_back_to_exact_approval() {
    let checkout = Checkout::open(Setup {
        behavior: Behavior {
            extra_signature_bytes: EXTRA_SIGNATURE_BYTES,
            ..no_batch()
        },
        ..Setup::default()
    })
    .await;
    let (state, reason) = checkout.pay().await;
    assert_eq!((state.as_str(), reason.as_str()), ("sent", ""));
    assert_eq!(
        checkout
            .wallet
            .signatures()
            .pop()
            .map(|signature| signature.len()),
        Some(SIGNATURE_BYTES + EXTRA_SIGNATURE_BYTES)
    );
    let expected = [
        checkout.connected(),
        checkout.pay_click(),
        vec![checkout.permit_signature()],
        checkout.approval_then_pay(),
    ]
    .concat();
    assert_eq!(checkout.requests(), expected);
    checkout.paid_on_chain().await;
    checkout.close().await;
}

/// Pays with a wallet that answers the permit signature with the error `code`, and checks that the
/// page went on to the exact approval and `pay`, and that the order is paid.
async fn a_permit_signature_error_falls_back_to_exact_approval(code: i64) {
    let checkout = Checkout::open(Setup {
        behavior: Behavior {
            sign: Some(WalletError::new(code)),
            ..no_batch()
        },
        ..Setup::default()
    })
    .await;
    let (state, reason) = checkout.pay().await;
    assert_eq!((state.as_str(), reason.as_str()), ("sent", ""));
    let expected = [
        checkout.connected(),
        checkout.pay_click(),
        vec![checkout.permit_signature()],
        checkout.approval_then_pay(),
    ]
    .concat();
    assert_eq!(
        checkout.requests(),
        expected,
        "the wallet requests after the permit signature failed with {code}"
    );
    checkout.paid_on_chain().await;
    checkout.close().await;
}

#[tokio::test]
async fn a_permit_signature_with_invalid_params_falls_back_to_exact_approval() {
    a_permit_signature_error_falls_back_to_exact_approval(INVALID_PARAMS).await;
}

#[tokio::test]
async fn a_permit_signature_with_an_internal_error_falls_back_to_exact_approval() {
    a_permit_signature_error_falls_back_to_exact_approval(INTERNAL_ERROR).await;
}

#[tokio::test]
async fn a_permit_signature_of_a_disconnected_wallet_falls_back_to_exact_approval() {
    a_permit_signature_error_falls_back_to_exact_approval(DISCONNECTED).await;
}

#[tokio::test]
async fn a_permit_signature_with_an_unlisted_error_falls_back_to_exact_approval() {
    a_permit_signature_error_falls_back_to_exact_approval(UNLISTED_ERROR).await;
}

#[tokio::test]
async fn an_allowance_that_covers_the_amount_leads_to_pay_alone() {
    let checkout = Checkout::open(Setup {
        behavior: no_batch(),
        ..Setup::default()
    })
    .await;
    checkout.chain.set_domain_name(OTHER_DOMAIN_NAME).await;
    checkout.chain.approve_from_payer(CONTRACT, AMOUNT).await;
    let (state, reason) = checkout.pay().await;
    assert_eq!((state.as_str(), reason.as_str()), ("sent", ""));
    let expected = [
        checkout.connected(),
        checkout.pay_click(),
        checkout.pay_alone(),
    ]
    .concat();
    assert_eq!(checkout.requests(), expected);
    checkout.paid_on_chain().await;
    checkout.close().await;
}

// A rejection in the wallet ends the payment.

/// Pays with a wallet that answers as `behavior` and rejects one request, with the permit domain
/// set apart from `name()` when `domain_differs`, and checks that the page stops with the
/// requests `requests` gives, the rejected one last.
async fn stops_at_the_rejection(
    behavior: Behavior,
    domain_differs: bool,
    requests: impl Fn(&Checkout) -> Vec<Request>,
) {
    let checkout = Checkout::open(Setup {
        behavior,
        ..Setup::default()
    })
    .await;
    if domain_differs {
        checkout.chain.set_domain_name(OTHER_DOMAIN_NAME).await;
    }
    let (state, reason) = checkout.pay().await;
    assert_eq!((state.as_str(), reason.as_str()), ("refused", "rejected"));
    assert_eq!(checkout.requests(), requests(&checkout));
    assert_eq!(checkout.chain.order_paid().await.len(), 0);
    checkout.close().await;
}

#[tokio::test]
async fn a_rejected_capabilities_request_ends_the_payment() {
    stops_at_the_rejection(
        Behavior {
            capabilities: Err(WalletError::new(USER_REJECTED)),
            ..Behavior::default()
        },
        false,
        |checkout| [checkout.connected(), checkout.pay_click()].concat(),
    )
    .await;
}

#[tokio::test]
async fn a_rejected_batch_ends_the_payment() {
    stops_at_the_rejection(
        Behavior {
            send_calls: Some(WalletError::new(USER_REJECTED)),
            ..Behavior::default()
        },
        false,
        |checkout| {
            [
                checkout.connected(),
                checkout.pay_click(),
                checkout.batch_requests(),
            ]
            .concat()
        },
    )
    .await;
}

#[tokio::test]
async fn a_rejected_permit_signature_ends_the_payment() {
    stops_at_the_rejection(
        Behavior {
            sign: Some(WalletError::new(USER_REJECTED)),
            ..no_batch()
        },
        false,
        |checkout| {
            [
                checkout.connected(),
                checkout.pay_click(),
                vec![checkout.permit_signature()],
            ]
            .concat()
        },
    )
    .await;
}

#[tokio::test]
async fn a_rejected_approval_ends_the_payment() {
    stops_at_the_rejection(
        Behavior {
            transaction: Some(WalletError::new(USER_REJECTED)),
            ..no_batch()
        },
        true,
        |checkout| {
            [
                checkout.connected(),
                checkout.pay_click(),
                vec![checkout.chain_check(), checkout.approval()],
            ]
            .concat()
        },
    )
    .await;
}

// The wallets the page finds.

#[tokio::test]
async fn the_user_picks_one_of_two_wallets() {
    let checkout = Checkout::open(Setup {
        wallets: &TWO_WALLETS,
        pick: 1,
        ..Setup::default()
    })
    .await;
    checkout.ready().await;
    let names = checkout
        .page
        .eval(
            "[...document.querySelectorAll('#wallets button')].map((button) => button.textContent)",
        )
        .await;
    let mut offered = TWO_WALLETS
        .map(|wallet| format!("Connect {}", wallet.name))
        .to_vec();
    offered.push(BASE_ACCOUNT_BUTTON.to_owned());
    assert_eq!(
        names,
        json!(offered),
        "the wallet list: each wallet found, then Base Account"
    );
    assert_eq!(
        checkout.wallet_app_links_shown().await,
        0,
        "wallet-app links in a browser with a wallet"
    );
    checkout.connect_loaded().await;
    let (state, _) = checkout.click_pay().await;
    assert_eq!(state, "sent");
    // `request` names the second wallet, so every request went to it.
    let expected = [
        checkout.connected(),
        checkout.pay_click(),
        checkout.batch_requests(),
    ]
    .concat();
    assert_eq!(checkout.requests(), expected);
    checkout.close().await;
}

#[tokio::test]
async fn a_browser_wallet_with_no_announcement_is_found_at_window_ethereum() {
    let checkout = Checkout::open(Setup {
        wallets: &[],
        fallback: true,
        ..Setup::default()
    })
    .await;
    checkout.ready().await;
    assert_eq!(
        checkout.page.text("#wallets button").await,
        json!(format!("Connect {FALLBACK_NAME}"))
    );
    assert_eq!(
        checkout.wallet_app_links_shown().await,
        0,
        "wallet-app links in a browser with a wallet"
    );
    checkout.connect_loaded().await;
    let (state, _) = checkout.click_pay().await;
    assert_eq!(state, "sent");
    let expected = [
        checkout.connected(),
        checkout.pay_click(),
        checkout.batch_requests(),
    ]
    .concat();
    assert_eq!(checkout.requests(), expected);
    checkout.close().await;
}

// What reaches the screen, and what the page loads.

#[tokio::test]
async fn markup_in_the_app_name_symbol_wallet_name_and_error_text_shows_as_text() {
    let checkout = Checkout::open(Setup {
        app_name: Some(APP_NAME_HTML),
        symbol: SYMBOL_HTML,
        behavior: Behavior {
            transaction: Some(WalletError {
                code: Some(INTERNAL_ERROR),
                message: ERROR_HTML.to_owned(),
            }),
            ..no_batch()
        },
        wallets: &HTML_WALLETS,
        ..Setup::default()
    })
    .await;
    checkout.chain.set_domain_name(OTHER_DOMAIN_NAME).await;
    checkout.ready().await;
    assert_eq!(checkout.page.text("#app-name").await, json!(APP_NAME_HTML));
    assert_eq!(checkout.page.text("#symbol").await, json!(SYMBOL_HTML));
    assert_eq!(
        checkout.page.text("#wallets button").await,
        json!(format!("Connect {WALLET_NAME_HTML}"))
    );
    checkout.connect_loaded().await;
    let (state, reason) = checkout.click_pay().await;
    assert_eq!(
        (state.as_str(), reason.as_str()),
        ("maybe_sent", "wallet_error")
    );
    assert_eq!(
        checkout.page.text("#status").await,
        json!(format!("{MAYBE_SENT_TEXT}{ERROR_HTML}"))
    );
    assert_eq!(
        checkout
            .page
            .eval("document.querySelectorAll('#checkout img, #checkout b').length")
            .await,
        json!(0)
    );
    assert_eq!(
        checkout.page.eval("typeof window.pwned").await,
        json!("undefined")
    );
    checkout.close().await;
}

#[tokio::test]
async fn the_page_carries_its_headers_and_loads_nothing_from_another_origin() {
    let checkout = Checkout::open(Setup::default()).await;
    let (state, _) = checkout.pay().await;
    assert_eq!(state, "sent");
    let node = checkout.chain.anvil.url.as_str();
    let policy = format!(
        "default-src 'none'; script-src 'self'; \
         style-src 'self' 'sha256-AnYKu8C/vACW5JPyxc9C9CqxUGObSSym1Rr2+XWG2FY=' \
         'sha256-V5jbPU7pNQazG6hMJKOsXb9rC5Tj0GlLGy1+yKHBeUk='; font-src data:; img-src data:; \
         connect-src 'self' {}; base-uri 'none'; form-action 'none'; frame-ancestors 'none'; \
         require-trusted-types-for 'script'; trusted-types 'none'",
        node.trim_end_matches('/')
    );
    let engine = format!("{}/", checkout.api.origin);
    let responses = checkout.page.responses();
    let page_files: Vec<&(String, Value)> = responses
        .iter()
        .filter(|(url, _)| url.starts_with(&format!("{engine}checkout/")))
        .collect();
    let urls: Vec<&str> = page_files.iter().map(|(url, _)| url.as_str()).collect();
    for file in PAGE_FILES {
        let url = format!("{engine}checkout/files/{file}");
        assert!(urls.contains(&url.as_str()), "{file} not loaded: {urls:?}");
    }
    assert!(
        urls.contains(&checkout.url.as_str()),
        "the page not loaded: {urls:?}"
    );
    for (url, headers) in page_files {
        assert_eq!(headers["content-security-policy"], json!(policy), "{url}");
        for (name, value) in PAGE_HEADERS {
            assert_eq!(headers[name], json!(value), "{name} of {url}");
        }
    }
    let json_routes: Vec<&(String, Value)> = responses
        .iter()
        .filter(|(url, _)| url.starts_with(&format!("{engine}v1/checkout/")))
        .collect();
    assert!(
        json_routes.len() >= 2,
        "the order and the receiver check: {json_routes:?}"
    );
    for (url, headers) in json_routes {
        assert_eq!(headers["cache-control"], json!("no-store"), "{url}");
    }
    // The policy's trusted types rule stops any string from being written into the page as HTML.
    let written = checkout
        .page
        .eval(
            "(() => { try { document.body.innerHTML = '<b>x</b>'; return true; } \
             catch { return false; } })()",
        )
        .await;
    assert_eq!(written, json!(false));
    checkout.close().await;
}

mod base_account;
mod walletconnect;
mod walletconnect_relay;
