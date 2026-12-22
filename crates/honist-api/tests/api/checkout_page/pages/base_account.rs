//! Base Account on the checkout page and the link page, through the pinned SDK file the engine
//! serves and a test window at Base Account's address (`popup`), on anvil with the real checkout
//! contract. Each test compares the requests that reached Base Account's window with the exact list
//! the order allows, and every page passes `base_account_checks`: the browser asked no other host
//! than 127.0.0.1 for anything but Base Account's window, no policy refused anything, the page
//! loaded the pinned file once and only after the click, and the SDK's configuration names the app,
//! the chain alone, and no telemetry.

use std::sync::Arc;

use alloy_primitives::{Address, hex};
use serde_json::{Value, json};
use url::Url;

use super::super::browser::WAIT_TIMEOUT;
use super::super::popup::{POPUP_ADDRESS, SDK_STORE};
use super::super::routes::BASE_ACCOUNT_FILE;
use super::*;
use crate::anvil::Anvil;
use crate::chain::SLOTS_IN_AN_EPOCH;
use crate::link_pages::{USER, open as open_link_page, wallet_link};

/// The SDK's name and version, as its window's address and its configuration carry them.
const SDK_NAME: &str = "@base-org/account";
const SDK_VERSION: &str = "2.6.0";
/// The values the SDK writes as `coop` into its window's address for a page with no opener
/// policy: "undefined" before its HEAD request of the page has answered, "null" after.
const NO_OPENER_POLICY: [&str; 2] = ["undefined", "null"];
/// The link page's button for Base Account (`offer` of `checkout-page/link.mjs`).
const LINK_BASE_ACCOUNT_BUTTON: &str = "Connect Base Account and sign";
/// The Base Account button: the last button of the wallet list, after each wallet found.
const BASE_ACCOUNT_CLICK: &str = "#wallets button:last-of-type";
/// The name the link page gives Base Account's window (`APP_NAME` of `checkout-page/link.mjs`).
const LINK_APP_NAME: &str = "Link your wallet";
/// The page's texts the tests read (`MESSAGES` of `checkout-page/main.mjs`).
pub(super) const DISCONNECTED_TEXT: &str =
    "Your wallet ended the connection. Pick the wallet to pay with again.";
const WRONG_CHAIN_TEXT: &str = "Your wallet is on another network, and did not switch.";
/// The button of the SDK's dialog when its window did not open.
const DIALOG_BUTTON: &str = ".-base-acc-sdk-dialog-instance-button-primary";
/// How long the SDK may take to end its connection once the page shows paid: its cleanup of
/// IndexedDB and localStorage, under this machine's load.
const DISCONNECT_LIMIT: Duration = Duration::from_secs(60);
/// SLIP-44's coin type of Ethereum, which Trust Wallet's link takes as `coin_id`
/// (`ETHEREUM_COIN_TYPE` of `checkout-page/checkout.mjs`).
const ETHEREUM_COIN_TYPE: u32 = 60;
/// anvil's account whose key signs on the link page: the fourth, as the checkout page's payer.
const LINK_SIGNER: usize = 3;
/// How often a test looks whether Base Account's window has loaded.
const WINDOW_PAUSE: Duration = Duration::from_millis(100);

/// Base Account on `CHAIN` alone with `capabilities`.
fn base_account(capabilities: Value) -> BaseAccount {
    BaseAccount {
        chains: vec![CHAIN.get()],
        capabilities,
        blocked_opens: 0,
        stored_chain: None,
    }
}

/// `data.capabilities` with `atomic` of `CHAIN` as `atomic`.
fn atomic_on_the_chain(atomic: Value) -> Value {
    json!({ format!("{:#x}", CHAIN.get()): {"atomic": atomic} })
}

/// A page with no wallet in the browser, whose user picks Base Account.
fn picks_base_account(base_account: BaseAccount) -> Setup {
    Setup {
        wallets: &[],
        base_account: Some(base_account),
        ..Setup::default()
    }
}

/// `text` as JavaScript's `encodeURIComponent` writes it: every byte of its UTF-8 but letters,
/// digits, and `-_.!~*'()` as `%` and two upper-case hex digits.
fn encode_uri_component(text: &str) -> String {
    text.bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
                char::from(byte).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

#[test]
fn encode_uri_component_matches_javascript() {
    assert_eq!(
        encode_uri_component("http://127.0.0.1:8080/a b?c=d&e"),
        "http%3A%2F%2F127.0.0.1%3A8080%2Fa%20b%3Fc%3Dd%26e"
    );
    assert_eq!(
        encode_uri_component("@base-org/account"),
        "%40base-org%2Faccount"
    );
    assert_eq!(encode_uri_component("Az09-_.!~*'()"), "Az09-_.!~*'()");
}

/// The addresses the SDK opens its window at for a page at `origin` with no opener policy.
fn window_addresses(origin: &str) -> Vec<String> {
    NO_OPENER_POLICY
        .map(|coop| {
            format!(
                "{POPUP_ADDRESS}sdkName={}&sdkVersion={SDK_VERSION}&origin={}&coop={coop}",
                encode_uri_component(SDK_NAME),
                encode_uri_component(origin)
            )
        })
        .to_vec()
}

/// The configuration the SDK posts to its window for an app `app_name` on `CHAIN`, from a page at
/// `location`, with telemetry off.
fn configuration(app_name: &str, location: &str) -> Value {
    json!({
        "version": SDK_VERSION,
        "sdkName": SDK_NAME,
        "metadata": {"appName": app_name, "appLogoUrl": "", "appChainIds": [CHAIN.get()]},
        "preference": {"telemetry": false},
        "location": location,
    })
}

/// The `wallet_connect` request the SDK sends for the page's `eth_requestAccounts`.
fn connect_request() -> Request {
    Request {
        wallet: BASE_ACCOUNT_WALLET.to_owned(),
        method: "wallet_connect".to_owned(),
        params: json!([{"version": "1", "capabilities": {}}]),
    }
}

/// The reports of Base Account's window that carry `field`, each as that field's value.
fn popup_field(page: &Page, field: &str) -> Vec<Value> {
    page.popup_reports()
        .into_iter()
        .filter_map(|report| report.get(field).cloned())
        .collect()
}

/// Waits until Base Account's window has loaded `count` times, and checks that each has a
/// `window.opener` and the SDK's address for a page at `origin`. Then waits until the SDK has
/// posted its configuration to each window, and checks that each is `configuration`: the app's
/// name, the order's chain alone, and telemetry off.
async fn windows_loaded(page: &Page, origin: &str, count: usize, configuration: &Value) {
    let started = tokio::time::Instant::now();
    while popup_field(page, "loaded").len() < count {
        assert!(
            started.elapsed() < WAIT_TIMEOUT,
            "Base Account's window loaded {} times, not {count}, in {WAIT_TIMEOUT:?}",
            popup_field(page, "loaded").len()
        );
        tokio::time::sleep(WINDOW_PAUSE).await;
    }
    let addresses = window_addresses(origin);
    for window in popup_field(page, "loaded") {
        assert_eq!(
            window["opener"],
            json!(true),
            "Base Account's window has no window.opener, so it cannot answer the page"
        );
        let href = window["href"].as_str().unwrap_or_default().to_owned();
        assert!(addresses.contains(&href), "Base Account's window at {href}");
    }
    let started = tokio::time::Instant::now();
    while popup_field(page, "config").len() < count {
        assert!(
            started.elapsed() < WAIT_TIMEOUT,
            "the SDK posted its configuration to {} of {count} windows in {WAIT_TIMEOUT:?}",
            popup_field(page, "config").len()
        );
        tokio::time::sleep(WINDOW_PAUSE).await;
    }
    assert_eq!(
        popup_field(page, "config"),
        vec![configuration.clone(); count],
        "the SDK's configuration in Base Account's window: the app, the order's chain alone, \
         and telemetry off"
    );
}

/// What every page with Base Account passes. Every address the page or its windows asked for at
/// another host than 127.0.0.1 is Base Account's window address for `origin`, one for each
/// `window.open` that was not blocked. No policy violation, in the page or the SDK's dialog. The
/// pinned file was loaded once. The SDK posted `configuration` to its window, once per window.
fn base_account_checks(page: &Page, origin: &str, blocked_opens: usize, configuration: &Value) {
    let addresses = window_addresses(origin);
    let outside = page.outside();
    for url in &outside {
        assert!(
            addresses.contains(url),
            "the browser asked another host than 127.0.0.1 for {url}"
        );
    }
    let opens = page.opens();
    for url in &opens {
        assert!(addresses.contains(url), "window.open of {url}");
    }
    assert_eq!(
        outside.len(),
        opens.len() - blocked_opens,
        "the outside addresses {outside:?} against the windows the SDK opened {opens:?}"
    );
    assert_eq!(page.violations(), Vec::<Value>::new(), "policy violations");
    assert_eq!(
        page.requests_to(BASE_ACCOUNT_FILE),
        1,
        "the requests for Base Account's file"
    );
    let configurations: Vec<Value> = page
        .popup_reports()
        .into_iter()
        .filter_map(|report| report.get("config").cloned())
        .collect();
    assert_eq!(
        configurations,
        vec![configuration.clone(); outside.len()],
        "the SDK's configuration in each window"
    );
}

/// Waits until the SDK's dialog shows its button on screen, after the browser blocked Base
/// Account's window, and checks that no policy refused anything of the dialog, that nothing left
/// the machine, and that the page called `window.open` once.
async fn dialog_shown(page: &Page) {
    let shown = page
        .value_within(
            &format!(
                "(() => {{ const button = document.querySelector({DIALOG_BUTTON:?}); \
                 if (button === null) return null; const box = button.getBoundingClientRect(); \
                 const style = getComputedStyle(button); \
                 const onScreen = box.width > 0 && box.height > 0 && box.top >= 0 && box.left >= 0 \
                 && box.bottom <= innerHeight && box.right <= innerWidth \
                 && style.visibility === 'visible' && style.display !== 'none'; \
                 return onScreen ? button.textContent : null; }})()"
            ),
            WAIT_TIMEOUT,
        )
        .await;
    assert!(shown.is_string(), "no dialog button on screen: {shown}");
    assert_eq!(
        page.violations(),
        Vec::<Value>::new(),
        "policy violations with the SDK's dialog on screen"
    );
    assert_eq!(page.outside(), Vec::<String>::new());
    assert_eq!(page.opens().len(), 1, "the blocked window.open");
}

/// The chain id each request that reached Base Account's window was sent for (the SDK's own
/// field next to the request).
fn window_chains(page: &Page) -> Vec<Value> {
    page.popup_reports()
        .into_iter()
        .filter_map(|report| {
            report
                .get("request")
                .map(|request| request["chainId"].clone())
        })
        .collect()
}

impl Checkout {
    /// The engine's origin, as the page's scripts see `location.origin`.
    fn origin(&self) -> String {
        self.api.origin.to_string().trim_end_matches('/').to_owned()
    }

    /// The text of each button of the wallet list, and the text and `href` of each link.
    async fn offered(&self) -> (Value, Value) {
        let buttons = self
            .page
            .eval("[...document.querySelectorAll('#wallets button')].map((button) => button.textContent)")
            .await;
        let links = self
            .page
            .eval(
                "[...document.querySelectorAll('#wallets a')]\
                 .map((link) => [link.textContent, link.getAttribute('href')])",
            )
            .await;
        (buttons, links)
    }

    /// The links of `walletAppLinks` (`checkout-page/checkout.mjs`) for this page's address: each
    /// wallet app's text and its link, which carries the page's origin and path.
    fn wallet_app_links(&self) -> Value {
        let page = Url::parse(&self.url).expect("page address");
        let origin = self.origin();
        let address = format!("{origin}{}", page.path());
        let host = format!(
            "{}:{}",
            page.host_str().expect("host"),
            page.port().expect("port")
        );
        json!([
            [
                "Open in MetaMask",
                format!("https://link.metamask.io/dapp/{host}{}", page.path())
            ],
            [
                "Open in Trust Wallet",
                format!(
                    "https://link.trustwallet.com/open_url?coin_id={ETHEREUM_COIN_TYPE}&url={}",
                    encode_uri_component(&address)
                )
            ],
            [
                "Open in Phantom",
                format!(
                    "https://phantom.com/ul/browse/{}?ref={}",
                    encode_uri_component(&address),
                    encode_uri_component(&origin)
                )
            ],
        ])
    }

    /// Loads the page in a browser with no wallet and checks what it offers: the Base Account
    /// button alone, and the three wallet-app links for its address. The page has not asked for
    /// Base Account's file.
    async fn ready_with_no_wallet(&self) {
        let (state, reason) = self.load().await;
        assert_eq!((state.as_str(), reason.as_str()), ("ready", "no_wallet"));
        assert_eq!(
            self.offered().await,
            (json!([BASE_ACCOUNT_BUTTON]), self.wallet_app_links()),
            "the wallets and the wallet-app links of a browser with no wallet"
        );
        assert_eq!(
            self.page.requests_to(BASE_ACCOUNT_FILE),
            0,
            "Base Account's file was loaded before its click"
        );
    }

    /// Clicks Base Account, waits until its window has loaded with a `window.opener`, and returns
    /// the state the page stops at.
    async fn pick_base_account(&self) -> (String, String) {
        assert_eq!(
            self.page.requests_to(BASE_ACCOUNT_FILE),
            0,
            "Base Account's file was loaded before its click"
        );
        self.page.click(BASE_ACCOUNT_CLICK).await;
        windows_loaded(&self.page, &self.origin(), 1, &self.configuration()).await;
        self.page.settled(&SETTLED).await
    }

    /// The accounts of the SDK's stored connection, `[]` when it holds none.
    async fn sdk_accounts(&self) -> Value {
        self.page
            .eval(&format!(
                "JSON.parse(localStorage.getItem({SDK_STORE:?}) ?? 'null')?.state?.account?.accounts ?? []"
            ))
            .await
    }

    /// Checks that the SDK's stored connection ends once the page shows paid.
    async fn connection_ended(&self) {
        let ended = self
            .page
            .value_within(
                &format!(
                    "(JSON.parse(localStorage.getItem({SDK_STORE:?}) ?? 'null')?.state?.account\
                     ?.accounts ?? []).length === 0 ? true : null"
                ),
                DISCONNECT_LIMIT,
            )
            .await;
        assert_eq!(
            ended,
            json!(true),
            "the SDK still holds the accounts {} after paid",
            self.sdk_accounts().await
        );
    }

    /// The configuration the SDK posts to its window for this page.
    fn configuration(&self) -> Value {
        configuration("app", &self.url)
    }

    /// `base_account_checks` for this page.
    fn base_account_checks(&self, blocked_opens: usize) {
        base_account_checks(
            &self.page,
            &self.origin(),
            blocked_opens,
            &self.configuration(),
        );
    }
}

/// Pays the order through Base Account whose window reports `capabilities`, by one atomic batch,
/// and checks the page's whole way there.
async fn paid_by_one_batch(capabilities: Value) {
    let checkout = Checkout::open(picks_base_account(base_account(capabilities))).await;
    checkout.ready_with_no_wallet().await;
    let (state, reason) = checkout.pick_base_account().await;
    assert_eq!((state.as_str(), reason.as_str()), ("connected", ""));
    assert_eq!(
        checkout.sdk_accounts().await,
        json!([checkout.payer()]),
        "the SDK's stored connection"
    );
    let (state, reason) = checkout.click_pay().await;
    assert_eq!((state.as_str(), reason.as_str()), ("sent", ""));
    assert_eq!(
        checkout.requests(),
        vec![connect_request(), checkout.batch()],
        "the requests that reached Base Account's window"
    );
    assert_eq!(window_chains(&checkout.page), vec![json!(CHAIN.get()); 2]);
    checkout.paid_on_chain().await;
    assert_eq!(
        checkout.chain.allowance(checkout.chain.payer).await,
        U256::ZERO
    );
    checkout.paid_only_once_the_engine_says_so().await;
    checkout.connection_ended().await;
    checkout.base_account_checks(0);
    checkout.close().await;
}

/// A browser with no wallet offers Base Account and the wallet-app links. Base Account's window
/// reports the batch in EIP-5792's form, and the order is paid by one batch, which only the engine
/// marks paid; the SDK's connection ends then.
#[tokio::test]
async fn base_account_pays_by_one_batch_reported_as_atomic_status_supported() {
    paid_by_one_batch(atomic_on_the_chain(json!({"status": "supported"}))).await;
}

/// Base Account's own form of the batch, `atomic.supported: true`, pays by one batch too.
#[tokio::test]
async fn base_account_pays_by_one_batch_reported_as_atomic_supported_true() {
    paid_by_one_batch(atomic_on_the_chain(json!({"supported": true}))).await;
}

/// A smart wallet with no batch on the order's chain (its window reports a batch on every chain,
/// 0x0, but not on this one), whose permit signature is longer than 65 bytes, pays by the exact
/// approval and `pay`, and is never asked for `payWithPermit`.
#[tokio::test]
async fn base_account_with_no_batch_and_a_long_permit_signature_pays_by_the_exact_approval() {
    let capabilities = json!({
        "0x0": {"atomic": {"supported": true}},
        format!("{:#x}", CHAIN.get()): {"atomic": {"supported": false}},
    });
    let checkout = Checkout::open(Setup {
        behavior: Behavior {
            extra_signature_bytes: EXTRA_SIGNATURE_BYTES,
            ..Behavior::default()
        },
        ..picks_base_account(base_account(capabilities))
    })
    .await;
    checkout.ready_with_no_wallet().await;
    let (state, reason) = checkout.pick_base_account().await;
    assert_eq!((state.as_str(), reason.as_str()), ("connected", ""));
    let (state, reason) = checkout.click_pay().await;
    assert_eq!((state.as_str(), reason.as_str()), ("sent", ""));
    assert_eq!(
        checkout.requests(),
        vec![
            connect_request(),
            checkout.permit_signature(),
            checkout.approval(),
            checkout.pay_call(),
        ],
        "the requests that reached Base Account's window: no payWithPermit"
    );
    assert_eq!(
        checkout
            .wallet
            .signatures()
            .iter()
            .map(Vec::len)
            .collect::<Vec<_>>(),
        [SIGNATURE_BYTES + EXTRA_SIGNATURE_BYTES],
        "the lengths of the permit signatures the wallet made"
    );
    assert_eq!(window_chains(&checkout.page), vec![json!(CHAIN.get()); 4]);
    checkout.paid_on_chain().await;
    checkout.paid_only_once_the_engine_says_so().await;
    checkout.connection_ended().await;
    checkout.base_account_checks(0);
    checkout.close().await;
}

/// The page's own modules, as the engine serves them.
pub(super) const CHECKOUT_MODULE: &str = "/files/checkout.mjs";
pub(super) const CHECKOUT_SCRIPT: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../checkout-page/checkout.mjs"
));
/// The first line of the page's guard (`allowedRequest` of `checkout-page/checkout.mjs`).
pub(super) const GUARD_START: &str = "export function allowedRequest(method, params, order, { payer, batchId = null, check = null }) {\n";

/// Base Account's provider sits behind the page's guard: with the guard's check made to refuse
/// every batch (the page's `checkout.mjs` with one line more), the page stops at its own refusal
/// and no batch reaches Base Account's window.
#[tokio::test]
async fn base_account_gets_no_request_the_pages_guard_refuses() {
    assert_eq!(CHECKOUT_SCRIPT.matches(GUARD_START).count(), 1);
    let refusing = CHECKOUT_SCRIPT.replace(
        GUARD_START,
        &format!("{GUARD_START}  if (method === \"wallet_sendCalls\") return false;\n"),
    );
    let checkout = Checkout::open(picks_base_account(base_account(atomic_on_the_chain(
        json!({"status": "supported"}),
    ))))
    .await;
    checkout.page.serve_module(CHECKOUT_MODULE, refusing).await;
    checkout.ready_with_no_wallet().await;
    let (state, reason) = checkout.pick_base_account().await;
    assert_eq!((state.as_str(), reason.as_str()), ("connected", ""));
    let (state, reason) = checkout.click_pay().await;
    assert_eq!(
        checkout.requests(),
        vec![connect_request()],
        "the requests that reached Base Account's window: a batch the page's guard refused"
    );
    assert_eq!((state.as_str(), reason.as_str()), ("refused", "refused"));
    checkout.nothing_paid().await;
    checkout.base_account_checks(0);
    checkout.close().await;
}

/// When the browser blocks Base Account's window, the SDK shows its dialog on the page, inside the
/// page's policy; its button opens the window and the connection goes on.
#[tokio::test]
async fn a_blocked_base_account_window_opens_from_the_sdks_dialog() {
    let checkout = Checkout::open(picks_base_account(BaseAccount {
        blocked_opens: 1,
        ..base_account(atomic_on_the_chain(json!({"status": "supported"})))
    }))
    .await;
    checkout.ready_with_no_wallet().await;
    checkout.page.click(BASE_ACCOUNT_CLICK).await;
    dialog_shown(&checkout.page).await;
    assert_eq!(checkout.wallet.requests(), vec![]);

    checkout.page.click(DIALOG_BUTTON).await;
    windows_loaded(
        &checkout.page,
        &checkout.origin(),
        1,
        &checkout.configuration(),
    )
    .await;
    let (state, reason) = checkout.page.settled(&SETTLED).await;
    assert_eq!((state.as_str(), reason.as_str()), ("connected", ""));
    assert_eq!(checkout.requests(), vec![connect_request()]);
    checkout.base_account_checks(1);
    checkout.close().await;
}

/// A 4100 from Base Account's window at its connect request ends the connection: the page says
/// so, its retry offers the wallets again, and nothing more reaches the window.
#[tokio::test]
async fn a_4100_at_base_accounts_connect_offers_the_wallets_again() {
    let checkout = Checkout::open(picks_base_account(base_account(atomic_on_the_chain(
        json!({"status": "supported"}),
    ))))
    .await;
    checkout
        .wallet
        .fail_next("wallet_connect", WalletError::new(UNAUTHORIZED));
    checkout.ready_with_no_wallet().await;
    let (state, reason) = checkout.pick_base_account().await;
    assert_eq!(
        (state.as_str(), reason.as_str()),
        ("refused", "disconnected")
    );
    assert_eq!(
        checkout.page.text("#status").await,
        json!(DISCONNECTED_TEXT)
    );
    checkout.page.click("#retry").await;
    let (state, reason) = checkout.page.settled(&SETTLED).await;
    assert_eq!((state.as_str(), reason.as_str()), ("ready", "no_wallet"));
    assert_eq!(
        checkout.offered().await,
        (json!([BASE_ACCOUNT_BUTTON]), checkout.wallet_app_links())
    );
    assert_eq!(checkout.requests(), vec![connect_request()]);
    checkout.nothing_paid().await;
    checkout.base_account_checks(0);
    checkout.close().await;
}

/// A 4100 from Base Account's window at the batch: the page says the payment may have been sent
/// and keeps watching, its retry offers the wallets again, and nothing more reaches the window.
#[tokio::test]
async fn a_4100_at_base_accounts_batch_offers_the_wallets_again() {
    let checkout = Checkout::open(picks_base_account(base_account(atomic_on_the_chain(
        json!({"status": "supported"}),
    ))))
    .await;
    checkout
        .wallet
        .fail_next("wallet_sendCalls", WalletError::new(UNAUTHORIZED));
    checkout.ready_with_no_wallet().await;
    let (state, reason) = checkout.pick_base_account().await;
    assert_eq!((state.as_str(), reason.as_str()), ("connected", ""));
    let (state, reason) = checkout.click_pay().await;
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
    checkout.page.click("#retry").await;
    let (state, reason) = checkout.page.settled(&SETTLED).await;
    assert_eq!((state.as_str(), reason.as_str()), ("ready", "no_wallet"));
    assert_eq!(
        checkout.offered().await,
        (json!([BASE_ACCOUNT_BUTTON]), checkout.wallet_app_links())
    );
    assert_eq!(
        checkout.requests(),
        vec![connect_request(), checkout.batch()]
    );
    checkout.nothing_paid().await;
    checkout.base_account_checks(0);
    checkout.close().await;
}

/// The user closes Base Account's window while the batch waits there, and the wallet sends the
/// batch after all. The SDK rejects the request with 4001 "Request rejected" then, which is no
/// clear rejection: the page never says the user rejected it, says the payment may have been sent,
/// keeps watching, and shows the payment that landed, then paid.
#[tokio::test]
async fn base_accounts_window_closed_while_the_batch_waits_is_watched_until_paid() {
    let checkout = Checkout::open(picks_base_account(base_account(atomic_on_the_chain(
        json!({"status": "supported"}),
    ))))
    .await;
    checkout.ready_with_no_wallet().await;
    let (state, reason) = checkout.pick_base_account().await;
    assert_eq!((state.as_str(), reason.as_str()), ("connected", ""));
    checkout.wallet.hold("wallet_sendCalls");
    checkout.page.click("#pay").await;
    checkout.wallet.requested("wallet_sendCalls", 1).await;
    checkout.page.close_popups().await;
    let (state, reason) = checkout.page.settled(&SETTLED).await;
    assert_eq!(
        (state.as_str(), reason.as_str()),
        ("maybe_sent", "wallet_error"),
        "the page after Base Account's window closed"
    );
    let status = checkout.page.text("#status").await;
    assert!(
        status
            .as_str()
            .is_some_and(|text| text.starts_with(MAYBE_SENT_TEXT) && !text.contains(REJECTED_TEXT)),
        "{status}"
    );
    watches_the_maybe_sent_payment(&checkout).await;
    checkout.wallet.release("wallet_sendCalls");
    the_stop_shows_the_payment_on_the_chain(&checkout).await;
    checkout.paid_on_chain().await;
    checkout.base_account_checks(0);
    checkout.close().await;
}

/// A 4100 from Base Account's window at the permit signature of a wallet with no batch ends that
/// try: the page says the connection ended and offers the wallets again. The user picks Base
/// Account again in the same page load, the window connects it again, and the order is paid once,
/// with the permit.
#[tokio::test]
async fn a_4100_at_base_accounts_permit_signature_offers_the_wallets_and_the_next_pick_pays() {
    let checkout = Checkout::open(picks_base_account(base_account(atomic_on_the_chain(
        json!({"status": "unsupported"}),
    ))))
    .await;
    checkout
        .wallet
        .fail_next("eth_signTypedData_v4", WalletError::new(UNAUTHORIZED));
    checkout.ready_with_no_wallet().await;
    let (state, reason) = checkout.pick_base_account().await;
    assert_eq!((state.as_str(), reason.as_str()), ("connected", ""));
    let (state, reason) = checkout.click_pay().await;
    assert_eq!(
        (state.as_str(), reason.as_str()),
        ("refused", "disconnected")
    );
    assert_eq!(
        checkout.page.text("#status").await,
        json!(DISCONNECTED_TEXT)
    );
    checkout.page.click("#retry").await;
    let (state, reason) = checkout.page.settled(&SETTLED).await;
    assert_eq!((state.as_str(), reason.as_str()), ("ready", "no_wallet"));
    assert_eq!(
        checkout.offered().await,
        (json!([BASE_ACCOUNT_BUTTON]), checkout.wallet_app_links())
    );

    checkout.page.click(BASE_ACCOUNT_CLICK).await;
    let (state, reason) = checkout.page.settled(&SETTLED).await;
    assert_eq!((state.as_str(), reason.as_str()), ("connected", ""));
    let (state, reason) = checkout.click_pay().await;
    assert_eq!((state.as_str(), reason.as_str()), ("sent", ""));
    assert_eq!(
        checkout.requests(),
        vec![
            connect_request(),
            checkout.permit_signature(),
            connect_request(),
            checkout.permit_signature(),
            checkout.pay_with_permit(),
        ],
        "the requests that reached Base Account's window"
    );
    checkout.paid_on_chain().await;
    checkout.paid_only_once_the_engine_says_so().await;
    checkout.connection_ended().await;
    checkout.base_account_checks(0);
    checkout.close().await;
}

/// Base Account on another chain, whose window names no node for the order's chain and refuses
/// the switch, gets no payment request, and the page says it is on another network. The SDK
/// answers `eth_chainId` with the chain of its stored state, which a page load sets only by
/// seeding it here: with nothing stored, the SDK names the page's own chain.
#[tokio::test]
async fn base_account_on_another_chain_that_refuses_the_switch_gets_no_payment_request() {
    let checkout = Checkout::open(Setup {
        behavior: Behavior {
            switches: false,
            ..Behavior::default()
        },
        ..picks_base_account(BaseAccount {
            chains: vec![ANOTHER_CHAIN],
            stored_chain: Some(ANOTHER_CHAIN),
            ..base_account(json!({}))
        })
    })
    .await;
    checkout.ready_with_no_wallet().await;
    let (state, reason) = checkout.pick_base_account().await;
    assert_eq!(
        (state.as_str(), reason.as_str()),
        ("refused", "wrong_chain")
    );
    assert_eq!(checkout.page.text("#status").await, json!(WRONG_CHAIN_TEXT));
    assert!(
        checkout.hidden("pay").await,
        "a pay button on another chain"
    );
    assert_eq!(
        checkout.requests(),
        vec![
            connect_request(),
            checkout.request(
                "wallet_switchEthereumChain",
                json!([{"chainId": format!("{:#x}", CHAIN.get())}])
            ),
        ]
    );
    assert_eq!(window_chains(&checkout.page), vec![json!(ANOTHER_CHAIN); 2]);
    checkout.nothing_paid().await;
    checkout.base_account_checks(0);
    checkout.close().await;
}

/// The link page links the wallet Base Account signs with: the window gets the page's address
/// with no fragment and no token, signs the engine's message with the payer's key, and the
/// engine's proof route links it.
#[tokio::test]
async fn the_link_page_links_the_wallet_base_account_signs_with() {
    links_through_base_account(0).await;
}

/// When the browser blocks Base Account's window on the link page, the SDK shows its dialog inside
/// the link page's policy, its button opens the window, and the link goes on.
#[tokio::test]
async fn a_blocked_base_account_window_on_the_link_page_opens_from_the_sdks_dialog() {
    links_through_base_account(1).await;
}

/// Opens a link page whose browser blocks the first `blocked_opens` calls of `window.open`, links
/// through Base Account, and checks what each test of the link page with Base Account checks.
async fn links_through_base_account(blocked_opens: usize) {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let link = open_link_page(&api, &app, USER).await;
    let anvil = Anvil::start(CHAIN.get(), SLOTS_IN_AN_EPOCH).await;
    let signer: Address = anvil.accounts().await[LINK_SIGNER];
    let wallet = Arc::new(TestWallet::new(&anvil, signer, Behavior::default()));
    let page = Page::open_with_base_account(
        Arc::clone(&wallet),
        &[],
        false,
        Popup {
            setup: BaseAccount {
                blocked_opens,
                ..base_account(json!({}))
            },
            node: anvil.url.clone(),
        },
    )
    .await;
    page.goto_page(&link.url, "link").await;
    let (address, token) = link.url.split_once('#').expect("a fragment");
    let buttons = page
        .value_within(
            "document.querySelector('#wallets button') === null ? null \
             : [...document.querySelectorAll('#wallets button')].map((button) => button.textContent)",
            WAIT_TIMEOUT,
        )
        .await;
    assert_eq!(buttons, json!([LINK_BASE_ACCOUNT_BUTTON]));
    assert_eq!(
        page.eval("location.href").await,
        json!(address),
        "the link page's address still holds its fragment"
    );
    assert_eq!(
        page.requests_to(BASE_ACCOUNT_FILE),
        0,
        "Base Account's file was loaded before its click"
    );

    page.click(BASE_ACCOUNT_CLICK).await;
    if blocked_opens > 0 {
        dialog_shown(&page).await;
        assert_eq!(wallet.requests(), vec![]);
        page.click(DIALOG_BUTTON).await;
    }
    let origin = api.origin.to_string().trim_end_matches('/').to_owned();
    windows_loaded(&page, &origin, 1, &configuration(LINK_APP_NAME, address)).await;
    let status = page
        .value_within(
            "(() => { const text = document.getElementById('status').textContent; \
             return text.startsWith('Done: ') || text.startsWith('Not done: ') ? text : null; })()",
            WAIT_TIMEOUT,
        )
        .await;
    assert_eq!(
        status,
        json!(format!(
            "Done: {} is linked to your account. You can close this page.",
            signer.to_checksum(None)
        ))
    );
    assert_eq!(
        wallet_link(&api, app.id, USER)
            .await
            .map(|(linked, _)| linked),
        Some(signer)
    );
    let message = page.text("#message").await;
    let message = message.as_str().expect("the message shown");
    let requests = wallet.requests();
    assert_eq!(
        requests,
        vec![
            connect_request(),
            Request {
                wallet: BASE_ACCOUNT_WALLET.to_owned(),
                method: "personal_sign".to_owned(),
                params: json!([hex::encode_prefixed(message), format!("{signer:#x}")]),
            },
        ]
    );
    for report in page.popup_reports() {
        if let Some(location) = report["config"]["location"].as_str() {
            assert!(
                !location.contains('#') && !location.contains(token),
                "Base Account's window got the page's address {location}"
            );
        }
    }
    base_account_checks(
        &page,
        &origin,
        blocked_opens,
        &configuration(LINK_APP_NAME, address),
    );
    assert_eq!(page.exceptions(), Vec::<String>::new());
    page.close().await;
}
