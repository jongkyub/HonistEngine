//! WalletConnect on the checkout page, with a stand-in for WalletConnect's file
//! (`walletconnect_stand_in.js`) that the engine serves in its place, on anvil with the real
//! checkout contract. The stand-in plays the relay and the phone wallet inside the page: the test
//! approves the pairing and ends the session through `window.honistWalletConnect`, and each session
//! request reaches the test wallet as the wallet "walletconnect". Every page passes
//! `walletconnect_checks`: the browser asked no host other than 127.0.0.1, no policy refused
//! anything (Trusted Types included), the page loaded the file once and only after the click, set
//! it up with telemetry off and the engine's origin alone, and asked for the order's chain and the
//! page's methods alone.

use serde_json::{Value, json};

use super::super::browser::WAIT_TIMEOUT;
use super::base_account::{CHECKOUT_MODULE, CHECKOUT_SCRIPT, GUARD_START};
use super::*;

const STAND_IN: &str = include_str!("../walletconnect_stand_in.js");
/// Where the engine serves WalletConnect's file, under the page's files.
pub(super) const WALLETCONNECT_FILE: &str = "vendor/walletconnect.js";
/// The button the page shows for WalletConnect (`button` of `main.mjs`), the last of the wallet
/// list.
const WALLETCONNECT_BUTTON: &str = "Connect WalletConnect";
pub(super) const WALLETCONNECT_CLICK: &str = "#wallets button:last-of-type";
/// The methods the page asks a phone wallet for (`CHECKOUT_METHODS` of `walletconnect.mjs`).
const CHECKOUT_METHODS: [&str; 6] = [
    "wallet_switchEthereumChain",
    "wallet_getCapabilities",
    "wallet_sendCalls",
    "wallet_getCallsStatus",
    "eth_signTypedData_v4",
    "eth_sendTransaction",
];
/// The page's own state while it shows the address the phone scans.
pub(super) const PAIRING: [&str; 1] = ["pairing"];

/// A page with no wallet in the browser, whose engine serves the stand-in file, and whose user
/// picks WalletConnect.
fn picks_walletconnect(behavior: Behavior) -> Setup {
    Setup {
        wallets: &[],
        behavior,
        walletconnect: Some(STAND_IN.as_bytes().to_vec()),
        ..Setup::default()
    }
}

/// The engine's origin, as the page's `location.origin` gives it.
pub(super) fn origin_of(api: &TestApi) -> String {
    api.origin.to_string().trim_end_matches('/').to_owned()
}

/// What `walletconnect_checks` checks of a page with the stand-in file, at `origin`, whose
/// connect asked for `methods` on `CHAIN`, and loaded at `href`.
async fn walletconnect_checks(page: &Page, origin: &str, methods: &[&str], href: &str) {
    assert_eq!(
        page.outside(),
        Vec::<String>::new(),
        "the browser asked another host than 127.0.0.1"
    );
    assert_eq!(
        page.violations(),
        Vec::<Value>::new(),
        "a policy refused something"
    );
    assert_eq!(
        page.exceptions(),
        Vec::<String>::new(),
        "the page's scripts threw"
    );
    assert_eq!(
        page.requests_to(WALLETCONNECT_FILE),
        1,
        "the file loaded more than once"
    );
    let inits = page.eval("honistWalletConnect.inits").await;
    let name = inits[0]["metadata"]["name"].clone();
    assert_eq!(
        inits,
        json!([{
            "projectId": WALLETCONNECT_PROJECT_ID,
            "metadata": {"name": name, "description": name, "url": origin, "icons": []},
            "telemetryEnabled": false,
            "href": href,
        }]),
        "the file's set-up"
    );
    assert_eq!(
        page.eval("honistWalletConnect.connects").await,
        json!([{"optionalNamespaces": {"eip155": {
            "chains": [format!("eip155:{}", CHAIN.get())],
            "methods": methods,
            "events": [],
        }}}]),
        "the namespaces the page asked for"
    );
}

/// Waits until the page has ended its session and dropped what the file stored, and checks that
/// it ended it through `ended`.
async fn session_ended(page: &Page, ended: Value) {
    let shown = page
        .value_within(
            "honistWalletConnect.ended.length > 0 ? honistWalletConnect.ended : null",
            WAIT_TIMEOUT,
        )
        .await;
    assert_eq!(shown, ended, "how the page ended the session");
    let keys = page
        .value_within(
            "honistWalletConnect.keys().then((keys) => keys.length === 0 ? true : null)",
            WAIT_TIMEOUT,
        )
        .await;
    assert_eq!(
        keys,
        json!(true),
        "the file's keys stayed in the page's storage"
    );
}

impl Checkout {
    /// Loads a page with no wallet in the browser and checks it offers Base Account, then
    /// WalletConnect, and the wallet-app links, and has not loaded WalletConnect's file.
    pub(super) async fn ready_with_walletconnect(&self) {
        self.page.report_violations().await;
        let (state, reason) = self.load().await;
        assert_eq!((state.as_str(), reason.as_str()), ("ready", "no_wallet"));
        assert_eq!(
            self.page
                .eval("[...document.querySelectorAll('#wallets button')].map((button) => button.textContent)")
                .await,
            json!([BASE_ACCOUNT_BUTTON, WALLETCONNECT_BUTTON])
        );
        assert_eq!(
            self.page.requests_to(WALLETCONNECT_FILE),
            0,
            "WalletConnect's file was loaded before its click"
        );
    }

    /// Clicks WalletConnect and checks that the page shows the address the phone scans as a QR
    /// code and as a link, and a cancel button, in its wallet list.
    async fn pick_walletconnect(&self) {
        self.page.click(WALLETCONNECT_CLICK).await;
        let (state, _) = self.page.settled(&PAIRING).await;
        assert_eq!(state, "pairing");
        let uri = self.page.eval("honistWalletConnect.uri").await;
        assert_eq!(
            self.page
                .eval(
                    "[...document.getElementById('wallets').children]\
                     .map((child) => [child.localName, child.getAttribute('href') ?? child.textContent])"
                )
                .await,
            json!([["svg", ""], ["a", uri], ["button", "Cancel"]]),
            "the QR code, the link, and the cancel button"
        );
    }

    /// Approves the pairing on the phone with the payer's account, and checks that the page
    /// connects with no request to the wallet: the session answers the account and the chain.
    async fn approve_walletconnect(&self) {
        self.page
            .eval(&format!(
                "honistWalletConnect.approve([{:?}])",
                self.payer()
            ))
            .await;
        let (state, reason) = self.page.settled(&SETTLED).await;
        assert_eq!((state.as_str(), reason.as_str()), ("connected", ""));
        assert_eq!(self.requests(), vec![], "a wallet request at connect");
    }

    /// The session requests the stand-in sent the phone, but the batch's status: each on the
    /// session's topic and the order's chain.
    async fn sent_over_the_session(&self) -> Vec<String> {
        let sent = self.page.eval("honistWalletConnect.sent").await;
        let topic = self.page.eval("honistWalletConnect.topic").await;
        let mut methods = Vec::new();
        for request in sent.as_array().expect("sent") {
            assert_eq!(request["topic"], topic);
            assert_eq!(request["chainId"], json!(format!("eip155:{}", CHAIN.get())));
            let method = request["method"].as_str().expect("a method");
            if method != "wallet_getCallsStatus" {
                methods.push(method.to_owned());
            }
        }
        methods
    }

    async fn walletconnect_checks(&self) {
        let origin = origin_of(&self.api);
        walletconnect_checks(&self.page, &origin, &CHECKOUT_METHODS, &self.url).await;
    }
}

/// A phone wallet through WalletConnect pays by one batch. The page loads the file only at the
/// click, shows the QR code, asks the phone for the capabilities and the batch alone, never asks a
/// node of the file's, and once paid ends the session and drops what the file stored, with no
/// policy violation on the way.
#[tokio::test]
async fn a_phone_wallet_pays_by_one_batch_through_walletconnect() {
    let checkout = Checkout::open(picks_walletconnect(Behavior::default())).await;
    checkout.ready_with_walletconnect().await;
    checkout.pick_walletconnect().await;
    checkout.approve_walletconnect().await;
    let (state, reason) = checkout.click_pay().await;
    assert_eq!((state.as_str(), reason.as_str()), ("sent", ""));
    assert_eq!(
        checkout.requests(),
        vec![checkout.pay_click()[1].clone(), checkout.batch()],
        "the requests that reached the phone wallet"
    );
    assert_eq!(
        checkout.sent_over_the_session().await,
        ["wallet_getCapabilities", "wallet_sendCalls"]
    );
    checkout.paid_on_chain().await;
    checkout.paid_only_once_the_engine_says_so().await;
    let topic = checkout.page.eval("honistWalletConnect.topic").await;
    session_ended(&checkout.page, json!([{"disconnect": topic}])).await;
    checkout.walletconnect_checks().await;
    checkout.close().await;
}

/// The phone wallet's session ends while the batch request waits on the phone, and the phone
/// sends the batch after all. The page never says nothing was paid or that the user rejected the
/// request: it says the payment may have been sent, keeps watching, and shows the payment that
/// landed, then paid.
#[tokio::test]
async fn a_walletconnect_session_lost_while_the_batch_waits_is_watched_until_paid() {
    let checkout = Checkout::open(picks_walletconnect(Behavior::default())).await;
    checkout.ready_with_walletconnect().await;
    checkout.pick_walletconnect().await;
    checkout.approve_walletconnect().await;
    checkout.wallet.hold("wallet_sendCalls");
    checkout.page.click("#pay").await;
    checkout.wallet.requested("wallet_sendCalls", 1).await;
    checkout.page.eval("honistWalletConnect.end()").await;
    let (state, reason) = checkout.page.settled(&SETTLED).await;
    assert_eq!(
        (state.as_str(), reason.as_str()),
        ("maybe_sent", "wallet_error")
    );
    let status = checkout.page.text("#status").await;
    assert!(
        status
            .as_str()
            .is_some_and(|text| text.starts_with(MAYBE_SENT_TEXT)),
        "{status}"
    );
    watches_the_maybe_sent_payment(&checkout).await;
    checkout.wallet.release("wallet_sendCalls");
    the_stop_shows_the_payment_on_the_chain(&checkout).await;
    checkout.paid_on_chain().await;
    checkout.walletconnect_checks().await;
    checkout.close().await;
}

/// The phone wallet changes the account of its session after the page connected with another. At
/// the pay click the page sends the phone nothing, says the wallet ended the connection, and its
/// retry offers the wallets again.
#[tokio::test]
async fn a_phone_wallet_that_changes_its_account_gets_no_request_and_the_wallets_are_offered_again()
{
    let checkout = Checkout::open(picks_walletconnect(Behavior::default())).await;
    checkout.ready_with_walletconnect().await;
    checkout.pick_walletconnect().await;
    checkout.approve_walletconnect().await;
    checkout
        .page
        .eval(&format!(
            "honistWalletConnect.setAccounts([{:?}])",
            format!("{:#x}", unique_address())
        ))
        .await;
    let (state, reason) = checkout.click_pay().await;
    assert_eq!(
        (state.as_str(), reason.as_str()),
        ("refused", "disconnected")
    );
    assert_eq!(
        checkout.page.text("#status").await,
        json!(super::base_account::DISCONNECTED_TEXT)
    );
    assert_eq!(
        checkout.sent_over_the_session().await,
        Vec::<String>::new(),
        "a request reached the phone after it changed its account"
    );
    assert_eq!(checkout.requests(), vec![], "a request reached the wallet");
    checkout.page.click("#retry").await;
    let (state, _) = checkout.page.settled(&SETTLED).await;
    assert_eq!(state, "ready", "the retry did not offer the wallets again");
    checkout.nothing_paid().await;
    checkout.close().await;
}

/// The phone wallet sits behind the page's guard: with the guard's check made to refuse every
/// batch (the page's `checkout.mjs` with one line more), the page stops at its own refusal and no
/// batch reaches the phone.
#[tokio::test]
async fn a_phone_wallet_gets_no_request_the_pages_guard_refuses() {
    assert_eq!(CHECKOUT_SCRIPT.matches(GUARD_START).count(), 1);
    let refusing = CHECKOUT_SCRIPT.replace(
        GUARD_START,
        &format!("{GUARD_START}  if (method === \"wallet_sendCalls\") return false;\n"),
    );
    let checkout = Checkout::open(picks_walletconnect(Behavior::default())).await;
    checkout.page.serve_module(CHECKOUT_MODULE, refusing).await;
    checkout.ready_with_walletconnect().await;
    checkout.pick_walletconnect().await;
    checkout.approve_walletconnect().await;
    let (state, reason) = checkout.click_pay().await;
    assert_eq!(
        checkout.sent_over_the_session().await,
        ["wallet_getCapabilities"],
        "the requests that reached the phone: a batch the page's guard refused"
    );
    assert_eq!((state.as_str(), reason.as_str()), ("refused", "refused"));
    checkout.nothing_paid().await;
    checkout.close().await;
}

/// The page ends the phone wallet's session when its first read of the paid order shows it
/// finalized: the watch shows a finalized order paid, as it shows an `unsafe` one.
#[tokio::test]
async fn the_walletconnect_session_ends_when_the_order_is_first_seen_finalized() {
    let checkout = Checkout::open(picks_walletconnect(Behavior::default())).await;
    checkout.ready_with_walletconnect().await;
    checkout.pick_walletconnect().await;
    checkout.approve_walletconnect().await;
    let (state, reason) = checkout.click_pay().await;
    assert_eq!((state.as_str(), reason.as_str()), ("sent", ""));
    checkout.paid_on_chain().await;
    checkout.still_waits("sent").await;
    checkout
        .api
        .pay_finalized(&checkout.order_id, checkout.chain.payer)
        .await;
    let (state, reason) = checkout
        .page
        .state_within(ENGINE_POLL + ANSWER_TIME_LIMIT + WAIT_SLACK, &ENDED)
        .await;
    assert_eq!(
        (state.as_str(), reason.as_str()),
        ("unsafe", ""),
        "a finalized order"
    );
    let topic = checkout.page.eval("honistWalletConnect.topic").await;
    session_ended(&checkout.page, json!([{"disconnect": topic}])).await;
    checkout.walletconnect_checks().await;
    checkout.close().await;
}

/// A cancel while the page shows the QR code ends the pairing, drops what the file stored, and
/// offers the wallets again with no text of an error; the phone gets no request.
#[tokio::test]
async fn a_cancel_at_the_walletconnect_code_ends_the_pairing_and_offers_the_wallets_again() {
    let checkout = Checkout::open(picks_walletconnect(Behavior::default())).await;
    checkout.ready_with_walletconnect().await;
    checkout.pick_walletconnect().await;
    checkout.page.click("#wallets button").await;
    let (state, reason) = checkout.page.settled(&SETTLED).await;
    assert_eq!((state.as_str(), reason.as_str()), ("ready", "no_wallet"));
    session_ended(
        &checkout.page,
        json!([{"pairings": {"deletePairings": true}}]),
    )
    .await;
    assert_eq!(checkout.requests(), vec![]);
    assert_eq!(
        checkout.page.eval("honistWalletConnect.sent").await,
        json!([])
    );
    checkout.nothing_paid().await;
    checkout.walletconnect_checks().await;
    checkout.close().await;
}
