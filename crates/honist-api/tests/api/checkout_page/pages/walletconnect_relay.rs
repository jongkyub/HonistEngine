//! WalletConnect on the checkout page and the link page with WalletConnect's real file, on anvil
//! with the real checkout contract. The browser reaches `wss://relay.walletconnect.org` at the
//! relay stand-in on 127.0.0.1 (`relay`), and a second page plays the phone wallet
//! (`WALLET_DOCUMENT`), with the test wallet at its `window.ethereum`. A server of the test's own on
//! 127.0.0.1 serves the phone's page and the same file: Chrome takes the stand-in's certificate
//! only for a page from a real server, not for one the test answers in the browser. The phone
//! pairs with the `wc:` address the page shows, approves, and hands each session request to the
//! test wallet.
//!
//! The tests run only when `HONIST_TEST_WALLETCONNECT_FILE` names the file (`just walletconnect`),
//! since the repository holds no byte of it. Each page passes `real_file_checks`: no policy
//! refused anything (Trusted Types included), no script threw, the page asked for no address
//! outside 127.0.0.1 but the relay and the verify frame, and the relay saw the test's project ID.

use std::collections::BTreeSet;
use std::sync::Arc;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

use alloy_primitives::{Address, hex};
use serde_json::{Value, json};
use url::Url;

use super::super::browser::WAIT_TIMEOUT;
use super::super::relay::{Connection, WALLET_DOCUMENT, WALLETCONNECT_FILE_VAR, relay};
use super::walletconnect::{
    LINK_BASE_ACCOUNT_BUTTON, LINK_SIGNER, LINK_STATUS, LINK_WALLETCONNECT_BUTTON, PAIRING,
    WALLETCONNECT_CLICK, WALLETCONNECT_FILE, confirm_phone_address, origin_of,
};
use super::*;
use crate::anvil::Anvil;
use crate::chain::SLOTS_IN_AN_EPOCH;
use crate::link_pages::{USER, open as open_link_page, wallet_link};

/// Where the phone's server serves the phone's page and the file.
const PHONE_PATH: &str = "/phone";
const PHONE_FILE_PATH: &str = "/walletconnect.js";
/// The one host the tests' engines, nodes, and servers listen on.
const LOCAL_HOST: &str = "127.0.0.1";
const HEADER_END: &[u8] = b"\r\n\r\n";
const HTML: &str = "text/html; charset=utf-8";
const JAVASCRIPT: &str = "text/javascript; charset=utf-8";
/// The addresses outside 127.0.0.1 a page with the real file asks for, query left out: the relay,
/// through one WebSocket, and the verify server, in the hidden frame the file adds at each
/// proposal and each session request. The browser refuses the frame.
const RELAY_ADDRESS: &str = "wss://relay.walletconnect.org/";
const VERIFY_ADDRESS: &str = "https://verify.walletconnect.org/v3/attestation";
/// WalletConnect's hosts a page must never ask: the file's node and its telemetry.
const NEVER_ASKED: [&str; 2] = ["rpc.walletconnect.org", "pulse.walletconnect.org"];
/// The names WalletConnect's file gives what it stores by default: its IndexedDB database and its
/// localStorage keys.
const FILE_DATABASE: &str = "WALLET_CONNECT";
const FILE_KEY_PREFIX: &str = "wc@2";

/// The real file's bytes, from the path `WALLETCONNECT_FILE_VAR` names.
fn real_file() -> Vec<u8> {
    let path = std::env::var(WALLETCONNECT_FILE_VAR).unwrap_or_else(|_| {
        panic!(
            "{WALLETCONNECT_FILE_VAR} must name WalletConnect's file, dist/index.umd.js of \
             @walletconnect/universal-provider 2.26.1 (run `just walletconnect`)"
        )
    });
    std::fs::read(&path).unwrap_or_else(|error| panic!("{WALLETCONNECT_FILE_VAR}={path}: {error}"))
}

/// `url` as scheme, host, and path, with no query.
fn address_of(url: &str) -> String {
    let parsed = Url::parse(url).expect("an address");
    format!(
        "{}://{}{}",
        parsed.scheme(),
        parsed.host_str().unwrap_or_default(),
        parsed.path()
    )
}

/// The relay's connections from pages at `origin`.
fn connections_from(origin: &str) -> Vec<Connection> {
    relay()
        .connections()
        .into_iter()
        .filter(|connection| connection.origin.as_deref() == Some(origin))
        .collect()
}

/// The text of every frame the relay read or sent over `connections`.
fn frames_over(connections: &[Connection]) -> Vec<String> {
    let ids: Vec<u64> = connections.iter().map(|connection| connection.id).collect();
    relay()
        .frames()
        .into_iter()
        .filter(|frame| ids.contains(&frame.connection))
        .map(|frame| frame.text)
        .collect()
}

/// A plain HTTP server on 127.0.0.1, on the test's runtime: each path of `files` answers its
/// content type and body, and any other path 404. Returns its origin.
async fn serve(files: Vec<(&'static str, &'static str, Vec<u8>)>) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind((LOCAL_HOST, 0)).await.expect("bind");
    let origin = format!("http://{}", listener.local_addr().expect("address"));
    let files = Arc::new(files);
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                continue;
            };
            let files = Arc::clone(&files);
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(HEADER_END) {
                    if stream.read_exact(&mut byte).await.is_err() {
                        return;
                    }
                    head.push(byte[0]);
                }
                let head = String::from_utf8_lossy(&head).into_owned();
                let path = head.split(' ').nth(1).unwrap_or_default();
                let answer = match files.iter().find(|(served, _, _)| *served == path) {
                    Some((_, content_type, body)) => [
                        format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\n\
                             content-length: {}\r\nconnection: close\r\n\r\n",
                            body.len()
                        )
                        .into_bytes(),
                        body.clone(),
                    ]
                    .concat(),
                    None => {
                        b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                            .to_vec()
                    }
                };
                let _ = stream.write_all(&answer).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (origin, task)
}

/// The phone wallet: `WALLET_DOCUMENT` from a server of its own, in a browser context of its own,
/// whose `window.ethereum` is the test wallet's provider for `WALLETCONNECT_WALLET`.
struct Phone {
    page: Page,
    origin: String,
    server: JoinHandle<()>,
}

impl Phone {
    /// Opens the phone's page and sets up the real file, which its server serves too.
    async fn open(wallet: Arc<TestWallet>) -> Self {
        let provider = format!(
            "<head><script>window.ethereum = window.honistTestProvider({WALLETCONNECT_WALLET:?});\
             </script>"
        );
        let document = WALLET_DOCUMENT.replacen("<head>", &provider, 1);
        let (origin, server) = serve(vec![
            (PHONE_PATH, HTML, document.into_bytes()),
            (PHONE_FILE_PATH, JAVASCRIPT, real_file()),
        ])
        .await;
        let page = Page::open(wallet, &[], false).await;
        page.goto_page(&format!("{origin}{PHONE_PATH}"), "phone")
            .await;
        page.eval(&format!(
            "honistWalletConnect.start({:?}, {WALLETCONNECT_PROJECT_ID:?})",
            format!("{origin}{PHONE_FILE_PATH}")
        ))
        .await;
        Self {
            page,
            origin,
            server,
        }
    }

    /// Pairs with `uri`; the phone approves the proposal that arrives.
    async fn pair(&self, uri: &str) {
        self.page
            .eval(&format!("honistWalletConnect.pair({uri:?})"))
            .await;
    }

    /// The relay's connections from the phone.
    fn connections(&self) -> Vec<Connection> {
        connections_from(&self.origin)
    }

    async fn close(self) {
        self.page.close().await;
        self.server.abort();
    }

    /// The phone's first report of `kind`, once there is one. A report of an error fails at once.
    async fn report(&self, kind: &str) -> Value {
        let report = self
            .page
            .value_within(
                &format!(
                    "honistWalletConnect.reports.find((report) => report.kind === {kind:?} \
                     || report.kind === 'error') ?? null"
                ),
                WAIT_TIMEOUT,
            )
            .await;
        assert_eq!(report["kind"], json!(kind), "the phone reported {report}");
        report
    }

    /// The methods of the session requests the phone received, but the batch's status: each on
    /// the session's topic and the order's chain.
    async fn requested(&self) -> Vec<String> {
        let topic = self.report("approved").await["topic"].clone();
        let reports = self.page.eval("honistWalletConnect.reports").await;
        let mut methods = Vec::new();
        for report in reports.as_array().expect("reports") {
            if report["kind"] != "request" {
                continue;
            }
            assert_eq!(report["topic"], topic);
            assert_eq!(report["chainId"], json!(format!("eip155:{}", CHAIN.get())));
            let method = report["method"].as_str().expect("a method");
            if method != "wallet_getCallsStatus" {
                methods.push(method.to_owned());
            }
        }
        methods
    }

    /// Waits until the page that paired has ended the session, as the phone sees it.
    async fn session_ended(&self) {
        let topic = self.report("approved").await["topic"].clone();
        assert_eq!(self.report("session_delete").await["topic"], topic);
    }

    /// Checks that the phone's page asked for no address outside 127.0.0.1 but the relay, and
    /// that the relay saw the test's project ID from it.
    fn checks(&self) {
        for url in self.page.requests() {
            assert!(url.starts_with(&self.origin), "the phone asked {url}");
        }
        project_id_checks(&self.connections());
        let sockets: BTreeSet<String> = self
            .page
            .sockets()
            .iter()
            .map(|url| address_of(url))
            .collect();
        assert_eq!(sockets, BTreeSet::from([RELAY_ADDRESS.to_owned()]));
        assert_eq!(
            self.page.exceptions(),
            Vec::<String>::new(),
            "the phone's scripts threw"
        );
    }
}

/// What every page with the real file passes, at `origin`, where the phone paired with it.
fn real_file_checks(page: &Page, origin: &str, phone: &Phone) {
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
    let mut outside: Vec<String> = page.outside();
    outside.extend(page.sockets());
    outside.extend(page.requests().into_iter().filter(|url| {
        Url::parse(url).is_ok_and(|url| url.host_str().is_some_and(|host| host != LOCAL_HOST))
    }));
    for url in &outside {
        for host in NEVER_ASKED {
            assert!(!url.contains(host), "the page asked {url}");
        }
    }
    let addresses: BTreeSet<String> = outside.iter().map(|url| address_of(url)).collect();
    assert_eq!(
        addresses,
        BTreeSet::from([RELAY_ADDRESS.to_owned(), VERIFY_ADDRESS.to_owned()]),
        "the addresses outside 127.0.0.1 the page asked for"
    );
    assert!(
        page.outside()
            .iter()
            .all(|url| url.starts_with(VERIFY_ADDRESS)),
        "the browser let through or refused another address: {:?}",
        page.outside()
    );
    project_id_checks(&connections_from(origin));
    phone.checks();
}

/// Checks that the relay saw `connections`, each at its path with the test's project ID.
fn project_id_checks(connections: &[Connection]) {
    assert!(!connections.is_empty(), "the relay saw no connection");
    for connection in connections {
        assert_eq!(connection.path, "/");
        let project: Vec<String> = url::form_urlencoded::parse(connection.query.as_bytes())
            .filter(|(name, _)| name == "projectId")
            .map(|(_, value)| value.into_owned())
            .collect();
        assert_eq!(project, [WALLETCONNECT_PROJECT_ID], "the relay's projectId");
    }
}

/// A phone wallet pays by one batch through WalletConnect's real file and the relay: the page
/// shows the `wc:` address, the phone pairs and approves, the page asks the phone for the
/// capabilities and the batch alone, the order is paid on chain and then by the engine's word,
/// and the page ends the session and keeps nothing of the file's in the browser's storage.
#[tokio::test]
#[ignore = "needs the real file: HONIST_TEST_WALLETCONNECT_FILE (run `just walletconnect`)"]
async fn a_phone_wallet_pays_by_one_batch_with_the_real_file() {
    let checkout = Checkout::open(Setup {
        wallets: &[],
        walletconnect: Some(real_file()),
        ..Setup::default()
    })
    .await;
    checkout.page.refuse_outside().await;
    checkout.ready_with_walletconnect().await;
    checkout.page.click(WALLETCONNECT_CLICK).await;
    let (state, _) = checkout.page.settled(&PAIRING).await;
    assert_eq!(state, "pairing");
    let uri = checkout
        .page
        .value_within(
            "document.querySelector('#wallets a')?.getAttribute('href') ?? null",
            WAIT_TIMEOUT,
        )
        .await;
    let uri = uri.as_str().expect("the wc: address");
    assert!(uri.starts_with("wc:"), "{uri}");
    let origin = origin_of(&checkout.api);
    let phone = Phone::open(Arc::clone(&checkout.wallet)).await;
    phone.pair(uri).await;
    let proposal = phone.report("proposal").await;
    assert_eq!(proposal["metadata"]["url"], json!(origin));
    assert_eq!(
        proposal["optionalNamespaces"],
        json!({"eip155": {
            "chains": [format!("eip155:{}", CHAIN.get())],
            "methods": [
                "wallet_switchEthereumChain",
                "wallet_getCapabilities",
                "wallet_sendCalls",
                "wallet_getCallsStatus",
                "eth_signTypedData_v4",
                "eth_sendTransaction",
            ],
            "events": [],
        }}),
        "the namespaces the page asked for"
    );
    let (state, reason) = checkout.page.settled(&SETTLED).await;
    assert_eq!((state.as_str(), reason.as_str()), ("connected", ""));
    let accounts = checkout.request("eth_requestAccounts", json!([]));
    assert_eq!(
        checkout.requests(),
        vec![accounts.clone()],
        "the phone's approval alone"
    );
    let (state, reason) = checkout.click_pay().await;
    assert_eq!((state.as_str(), reason.as_str()), ("sent", ""));
    assert_eq!(
        checkout.requests(),
        vec![accounts, checkout.pay_click()[1].clone(), checkout.batch()],
        "the requests that reached the phone wallet"
    );
    assert_eq!(
        phone.requested().await,
        ["wallet_getCapabilities", "wallet_sendCalls"]
    );
    checkout.paid_on_chain().await;
    checkout.paid_only_once_the_engine_says_so().await;
    phone.session_ended().await;
    let databases = checkout
        .page
        .eval("indexedDB.databases().then((all) => all.map((database) => database.name))")
        .await;
    assert!(
        databases
            .as_array()
            .expect("names")
            .iter()
            .all(|name| !name.as_str().unwrap_or_default().contains(FILE_DATABASE)),
        "the file's database is in IndexedDB: {databases}"
    );
    let keys = checkout.page.eval("Object.keys(localStorage)").await;
    assert!(
        keys.as_array().expect("keys").iter().all(|key| !key
            .as_str()
            .unwrap_or_default()
            .starts_with(FILE_KEY_PREFIX)),
        "the file's keys are in localStorage: {keys}"
    );
    real_file_checks(&checkout.page, &origin, &phone);
    phone.close().await;
    let Checkout { page, .. } = checkout;
    page.close().await;
}

/// The link page links the wallet a phone signs with through WalletConnect's real file and the
/// relay. No address the page or its frame asked for, no relay connection's query, and no frame
/// over the relay carries the page token; the session ends once the proof is done.
#[tokio::test]
#[ignore = "needs the real file: HONIST_TEST_WALLETCONNECT_FILE (run `just walletconnect`)"]
async fn the_link_page_links_the_wallet_a_phone_signs_with_the_real_file() {
    let api = TestApi::with_page(PageSettings {
        walletconnect: Some(walletconnect(real_file())),
        ..PageSettings::default()
    })
    .await;
    let app = api.create_app().await;
    let link = open_link_page(&api, &app, USER).await;
    let anvil = Anvil::start(CHAIN.get(), SLOTS_IN_AN_EPOCH).await;
    let signer: Address = anvil.accounts().await[LINK_SIGNER];
    let wallet = Arc::new(TestWallet::new(&anvil, signer, Behavior::default()));
    let page = Page::open(Arc::clone(&wallet), &[], false).await;
    page.refuse_outside().await;
    page.report_violations().await;
    page.goto_page(&link.url, "link").await;
    let (address, token) = link.url.split_once('#').expect("a fragment");
    let buttons = page
        .value_within(
            "document.querySelector('#wallets button') === null ? null \
             : [...document.querySelectorAll('#wallets button')].map((button) => button.textContent)",
            WAIT_TIMEOUT,
        )
        .await;
    assert_eq!(
        buttons,
        json!([LINK_BASE_ACCOUNT_BUTTON, LINK_WALLETCONNECT_BUTTON])
    );
    assert_eq!(
        page.eval("location.href").await,
        json!(address),
        "the token left the address"
    );
    assert_eq!(page.requests_to(WALLETCONNECT_FILE), 0);

    page.click(WALLETCONNECT_CLICK).await;
    let uri = page
        .value_within(
            "document.querySelector('#pairing a')?.getAttribute('href') ?? null",
            WAIT_TIMEOUT,
        )
        .await;
    let uri = uri.as_str().expect("the wc: address");
    assert!(uri.starts_with("wc:"), "{uri}");
    let origin = origin_of(&api);
    let phone = Phone::open(Arc::clone(&wallet)).await;
    phone.pair(uri).await;
    confirm_phone_address(&page, signer).await;
    let status = page.value_within(LINK_STATUS, WAIT_TIMEOUT).await;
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
    let request = |method: &str, params: Value| Request {
        wallet: WALLETCONNECT_WALLET.to_owned(),
        method: method.to_owned(),
        params,
    };
    assert_eq!(
        wallet.requests(),
        vec![
            request("eth_requestAccounts", json!([])),
            request(
                "personal_sign",
                json!([hex::encode_prefixed(message), format!("{signer:#x}")])
            ),
        ]
    );
    assert_eq!(phone.requested().await, ["personal_sign"]);
    phone.session_ended().await;
    let mut connections = connections_from(&origin);
    connections.extend(phone.connections());
    let mut carried: Vec<String> = page.requests();
    carried.extend(page.outside());
    carried.extend(page.sockets());
    carried.extend(
        connections
            .iter()
            .map(|connection| connection.query.clone()),
    );
    carried.extend(frames_over(&connections));
    for text in carried {
        assert!(!text.contains(token), "the page token went out: {text}");
    }
    real_file_checks(&page, &origin, &phone);
    phone.close().await;
    page.close().await;
}
