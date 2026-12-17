//! Chrome driven over the DevTools protocol, with no crate of its own: Chrome's
//! `--remote-debugging-pipe` reads commands from file descriptor 3 and writes answers and events
//! to file descriptor 4, each message JSON text ended by a NUL byte. bash hands the child's stdin
//! and stdout to Chrome as those two descriptors.
//!
//! One Chrome serves every test of the process, each page in a browser context of its own, so
//! no two tests share cookies, storage, or a cache. Chrome ends when the pipe closes, which the
//! end of the test process does, and its profile folder goes with it.
//!
//! Chrome attaches to each new target itself and holds it before it runs, so a page gets its
//! scripts, and a popup gets its interception, before either sends a request. A page's popups are
//! routed to the page's own events only for a page with Base Account's window (`popup`).

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use url::Url;

use super::popup::{PAGE_BINDING, POPUP_ADDRESS, POPUP_BINDING, Popup, popup_document};
use super::relay::{RELAY_HOST, WALLETCONNECT_FILE_VAR, relay};
use super::wallet::{Announced, BINDING, TestWallet, provider_script};

/// The browser to run, when set. Otherwise the newest Playwright headless shell in Playwright's
/// cache folder.
const CHROME_VAR: &str = "HONIST_TEST_CHROME";
const PLAYWRIGHT_CACHES: [&str; 2] = ["Library/Caches/ms-playwright", ".cache/ms-playwright"];
const HEADLESS_SHELL_PREFIX: &str = "chromium_headless_shell-";
const HEADLESS_SHELL: &str = "chrome-headless-shell";
/// Moves the child's stdin and stdout to descriptors 3 and 4, closes the originals, runs Chrome
/// with the arguments after the script, and deletes Chrome's profile folder, named by
/// `PROFILE_VAR`, once Chrome ends.
const PIPE_SCRIPT: &str = "exec 3<&0 4>&1 </dev/null >/dev/null; \"$0\" \"$@\"; \
                           rm -rf -- \"$HONIST_TEST_CHROME_PROFILE\"";
const PROFILE_VAR: &str = "HONIST_TEST_CHROME_PROFILE";
/// No network traffic of Chrome's own: only the page's requests leave the browser. Every host name
/// but 127.0.0.1 resolves to nothing, so no request of a page reaches another machine whatever a
/// test intercepts. When `WALLETCONNECT_FILE_VAR` is set, `chrome_flags` replaces the host rule.
const CHROME_FLAGS: [&str; 16] = [
    "--remote-debugging-pipe",
    "--headless",
    "--no-first-run",
    "--no-default-browser-check",
    "--disable-background-networking",
    "--disable-component-update",
    "--disable-sync",
    "--disable-default-apps",
    "--disable-domain-reliability",
    "--disable-client-side-phishing-detection",
    "--disable-breakpad",
    "--no-pings",
    "--metrics-recording-only",
    "--disable-features=Translate,OptimizationHints,MediaRouter,AutofillServerCommunication",
    HOST_RULE,
    "about:blank",
];
const HOST_RULE: &str = "--host-resolver-rules=MAP * ~NOTFOUND , EXCLUDE 127.0.0.1";
/// The one host the tests' engines and nodes listen on.
const LOCAL_HOST: &str = "127.0.0.1";
const MESSAGE_END: u8 = 0;
/// The id of each command whose answer no one waits for; `command` numbers its own from 1.
const UNANSWERED_ID: u64 = 0;
const FIRST_COMMAND_ID: u64 = 1;
/// Longer than any command takes under load.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(120);
/// How long a test waits for the page to reach a state: long enough that a wait never runs out
/// under this machine's load, so a failed wait points at the page.
pub const WAIT_TIMEOUT: Duration = Duration::from_secs(300);
const WAIT_PAUSE: Duration = Duration::from_millis(100);

type Answer = Result<Value, Value>;

/// A page target Chrome attached to, by the session it gave, or the `Page::open` that waits for it.
enum Slot {
    Attached(String),
    Waiting(oneshot::Sender<String>),
}

type Events = mpsc::UnboundedSender<Value>;

struct Browser {
    input: Arc<Mutex<ChildStdin>>,
    next_id: AtomicU64,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Answer>>>>,
    /// Where each session's events go.
    sessions: Arc<Mutex<HashMap<String, Events>>>,
    /// Each page target with no opener that Chrome attached, by its target id.
    attached: Arc<Mutex<HashMap<String, Slot>>>,
    /// Where the popups of each target go, by the target's id: the events of the page it belongs
    /// to.
    openers: Arc<Mutex<HashMap<String, Events>>>,
    _process: Mutex<Child>,
}

static BROWSER: OnceLock<Browser> = OnceLock::new();

fn chrome() -> PathBuf {
    if let Ok(path) = std::env::var(CHROME_VAR) {
        return path.into();
    }
    let home = PathBuf::from(std::env::var("HOME").expect("HOME"));
    let mut shells: Vec<(u64, PathBuf)> = Vec::new();
    for cache in PLAYWRIGHT_CACHES {
        let Ok(entries) = std::fs::read_dir(home.join(cache)) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(revision) = name
                .strip_prefix(HEADLESS_SHELL_PREFIX)
                .and_then(|revision| revision.parse().ok())
            else {
                continue;
            };
            let Ok(platforms) = std::fs::read_dir(entry.path()) else {
                continue;
            };
            for platform in platforms.flatten() {
                let binary = platform.path().join(HEADLESS_SHELL);
                if binary.is_file() {
                    shells.push((revision, binary));
                }
            }
        }
    }
    shells.sort();
    shells.pop().map(|(_, path)| path).unwrap_or_else(|| {
        panic!("no browser: set {CHROME_VAR}, or install Playwright's chromium-headless-shell")
    })
}

/// Chrome's flags: `CHROME_FLAGS`, and when `WALLETCONNECT_FILE_VAR` is set, a host rule that
/// also sends `RELAY_HOST` to the relay stand-in (`relay`) on 127.0.0.1, so WalletConnect's real
/// file reaches the stand-in as it would the relay. `browser` then has Chrome take the stand-in's
/// self-signed certificate.
fn chrome_flags() -> Vec<String> {
    let mut flags: Vec<String> = CHROME_FLAGS.iter().map(|flag| (*flag).to_owned()).collect();
    if std::env::var_os(WALLETCONNECT_FILE_VAR).is_some() {
        let port = relay().port();
        for flag in &mut flags {
            if flag == HOST_RULE {
                *flag = format!(
                    "--host-resolver-rules=MAP {RELAY_HOST} {LOCAL_HOST}:{port} , \
                     MAP * ~NOTFOUND , EXCLUDE {LOCAL_HOST}"
                );
            }
        }
    }
    flags
}

fn browser() -> &'static Browser {
    BROWSER.get_or_init(|| {
        let profile = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("honist-api-chrome-{}", std::process::id()));
        let mut process = Command::new("bash")
            .args(["-c", PIPE_SCRIPT])
            .arg(chrome())
            .args(chrome_flags())
            .arg(format!("--user-data-dir={}", profile.display()))
            .env(PROFILE_VAR, &profile)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("start Chrome");
        let output = process.stdout.take().expect("stdout");
        let input = Arc::new(Mutex::new(process.stdin.take().expect("stdin")));
        write(
            &input,
            &json!({
                "id": UNANSWERED_ID,
                "method": "Target.setAutoAttach",
                "params": {"autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true},
            }),
        );
        if std::env::var_os(WALLETCONNECT_FILE_VAR).is_some() {
            // Every context takes the relay stand-in's self-signed certificate. A document the
            // test answers itself (`Fetch.fulfillRequest`) is left out: Chrome closes its
            // WebSocket to the stand-in right after the TLS handshake.
            write(
                &input,
                &json!({
                    "id": UNANSWERED_ID,
                    "method": "Security.setIgnoreCertificateErrors",
                    "params": {"ignore": true},
                }),
            );
        }
        let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Answer>>>> = Arc::default();
        let sessions: Arc<Mutex<HashMap<String, Events>>> = Arc::default();
        let attached: Arc<Mutex<HashMap<String, Slot>>> = Arc::default();
        let openers: Arc<Mutex<HashMap<String, Events>>> = Arc::default();
        let (reader_pending, reader_sessions) = (Arc::clone(&pending), Arc::clone(&sessions));
        let (reader_input, reader_attached, reader_openers) = (
            Arc::clone(&input),
            Arc::clone(&attached),
            Arc::clone(&openers),
        );
        std::thread::spawn(move || {
            let mut output = BufReader::new(output);
            let mut message = Vec::new();
            while output.read_until(MESSAGE_END, &mut message).unwrap_or(0) > 0 {
                message.pop();
                let Ok(value) = serde_json::from_slice::<Value>(&message) else {
                    message.clear();
                    continue;
                };
                message.clear();
                if let Some(id) = value["id"].as_u64() {
                    let waiting = reader_pending.lock().expect("pending").remove(&id);
                    if let Some(waiting) = waiting {
                        let answer = match value.get("error") {
                            Some(error) => Err(error.clone()),
                            None => Ok(value["result"].clone()),
                        };
                        let _ = waiting.send(answer);
                    }
                } else if let Some(session) = value["sessionId"].as_str() {
                    if let Some(events) = reader_sessions.lock().expect("sessions").get(session) {
                        let _ = events.send(value);
                    }
                } else if value["method"] == "Target.attachedToTarget" {
                    attach(&value, &reader_input, &reader_attached, &reader_openers);
                }
            }
        });
        Browser {
            input,
            next_id: AtomicU64::new(FIRST_COMMAND_ID),
            pending,
            sessions,
            attached,
            openers,
            _process: Mutex::new(process),
        }
    })
}

/// Writes one command to Chrome.
fn write(input: &Mutex<ChildStdin>, message: &Value) {
    let mut bytes = message.to_string().into_bytes();
    bytes.push(MESSAGE_END);
    let mut input = input.lock().expect("input");
    input.write_all(&bytes).expect("write to Chrome");
    input.flush().expect("flush to Chrome");
}

/// Takes a target Chrome attached to and holds: a popup of a target in `openers` goes to that
/// page's events, a page with no opener to `Page::open` through `attached`, and any other target
/// runs at once.
fn attach(
    event: &Value,
    input: &Mutex<ChildStdin>,
    attached: &Mutex<HashMap<String, Slot>>,
    openers: &Mutex<HashMap<String, Events>>,
) {
    let params = &event["params"];
    let info = &params["targetInfo"];
    let session = params["sessionId"].as_str().unwrap_or_default().to_owned();
    if let Some(opener) = info["openerId"].as_str() {
        if let Some(events) = openers.lock().expect("openers").get(opener) {
            let _ = events.send(event.clone());
            return;
        }
    } else if info["type"] == "page" {
        let target = info["targetId"].as_str().unwrap_or_default().to_owned();
        let mut attached = attached.lock().expect("attached");
        match attached.remove(&target) {
            Some(Slot::Waiting(waiting)) => {
                let _ = waiting.send(session);
            }
            _ => {
                attached.insert(target, Slot::Attached(session));
            }
        }
        return;
    }
    if params["waitingForDebugger"] == json!(true) {
        write(
            input,
            &json!({
                "id": UNANSWERED_ID,
                "sessionId": session,
                "method": "Runtime.runIfWaitingForDebugger",
                "params": {},
            }),
        );
    }
}

/// The session of the page target `target`, once Chrome has attached to it.
async fn attached_session(target: &str) -> String {
    let waiting = {
        let mut attached = browser().attached.lock().expect("attached");
        match attached.remove(target) {
            Some(Slot::Attached(session)) => return session,
            _ => {
                let (sender, receiver) = oneshot::channel();
                attached.insert(target.to_owned(), Slot::Waiting(sender));
                receiver
            }
        }
    };
    match tokio::time::timeout(COMMAND_TIMEOUT, waiting).await {
        Ok(Ok(session)) => session,
        _ => panic!("Chrome did not attach to the page {target} in {COMMAND_TIMEOUT:?}"),
    }
}

/// Sends one command, to the browser or to a page's session, and waits for its answer.
async fn command(session: Option<&str>, method: &str, params: Value) -> Value {
    let browser = browser();
    let id = browser.next_id.fetch_add(1, Ordering::SeqCst);
    let (sender, receiver) = oneshot::channel();
    browser.pending.lock().expect("pending").insert(id, sender);
    let mut message = json!({"id": id, "method": method, "params": params});
    if let Some(session) = session {
        message["sessionId"] = json!(session);
    }
    write(&browser.input, &message);
    match tokio::time::timeout(COMMAND_TIMEOUT, receiver).await {
        Ok(Ok(Ok(result))) => result,
        Ok(Ok(Err(error))) => panic!("Chrome refused {method}: {error}"),
        Ok(Err(_)) => panic!("Chrome ended before it answered {method}"),
        Err(_) => panic!("Chrome gave no answer to {method} in {COMMAND_TIMEOUT:?}"),
    }
}

/// One request the page sent: to the network, with its HTTP method, its URL, and its JSON body
/// (null when it has none), or to the wallet, with its method. The network's requests include
/// the CORS preflights Chrome sends before a POST to the node, with the method OPTIONS.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Sent {
    Network {
        method: String,
        url: String,
        body: Value,
    },
    Wallet(String),
}

/// What a page saw: every request it sent, every response with its headers, every exception its
/// scripts threw, and its requests to the network and to the wallet in the order Chrome reported
/// them. While the page's requests are paused (`pause_requests`), and for each popup of a page
/// with Base Account's window: every address the page or a popup asked for at a host other than
/// 127.0.0.1. The address of each WebSocket the page opened. For a page with Base Account's window:
/// each policy violation and each `window.open` its script reported, and each report of Base
/// Account's window.
#[derive(Default)]
struct Seen {
    requests: Vec<String>,
    responses: Vec<(String, Value)>,
    exceptions: Vec<String>,
    sent: Vec<Sent>,
    outside: Vec<String>,
    sockets: Vec<String>,
    violations: Vec<Value>,
    opens: Vec<String>,
    popup: Vec<Value>,
}

/// URL parts whose requests the page's network refuses, and URL parts whose requests it holds
/// with no answer, as a server that took the connection and never answers. Then JSON-RPC methods:
/// a request whose body holds a call of one is refused, or answered by the network itself with
/// the answer next to the method. Then the page's own modules the network answers itself: each
/// address that ends with the first part gets the second as its body.
#[derive(Default)]
struct Rules {
    refused: Vec<String>,
    held: Vec<String>,
    refused_calls: Vec<String>,
    answered_calls: Vec<(String, Value)>,
    served_modules: Vec<(String, String)>,
}

/// The headers of an answer the page's network gives itself: JSON, from a node on another origin
/// that lets any origin read it, as anvil does.
const ANSWER_HEADERS: [(&str, &str); 2] = [
    ("content-type", "application/json"),
    ("access-control-allow-origin", "*"),
];
const HTTP_OK: u16 = 200;
/// Reports each `securitypolicyviolation` of a document as `{violation}` through `PAGE_BINDING`.
const VIOLATION_SCRIPT: &str = r#"document.addEventListener("securitypolicyviolation", (event) =>
  window.PAGE_BINDING(JSON.stringify({ violation: {
    directive: event.effectiveDirective,
    blocked: event.blockedURI,
    sample: event.sample,
    source: event.sourceFile,
    line: event.lineNumber,
  } })), true);"#;
/// The header of a module the page's network answers itself.
const MODULE_CONTENT_TYPE: (&str, &str) = ("content-type", "text/javascript; charset=utf-8");

/// What a page's events task shares with the page: the page's session, the wallet that answers
/// the page's provider, Base Account's window when the page has one, and what the page saw.
struct Shared {
    session: String,
    wallet: Arc<TestWallet>,
    popup: Option<Popup>,
    seen: Arc<Mutex<Seen>>,
    rules: Arc<Mutex<Rules>>,
    events: Events,
    /// The session and target id of each popup of the page.
    popups: Mutex<Vec<(String, String)>>,
}

/// One page in a browser context of its own, with the test wallet in it.
pub struct Page {
    context: String,
    target: String,
    shared: Arc<Shared>,
    seen: Arc<Mutex<Seen>>,
    rules: Arc<Mutex<Rules>>,
    events: tokio::task::JoinHandle<()>,
}

impl Page {
    /// A blank page whose provider script announces `wallets` (and sets `window.ethereum` when
    /// `fallback`), all answered by `wallet`.
    pub async fn open(wallet: Arc<TestWallet>, wallets: &[Announced], fallback: bool) -> Self {
        Self::open_with(wallet, wallets, fallback, None).await
    }

    /// `open`, with Base Account's window `popup`: the page's popups are answered and watched as
    /// `popup` says, its requests are paused from the start, and its script (`page_script`) runs
    /// before the page's own.
    pub async fn open_with_base_account(
        wallet: Arc<TestWallet>,
        wallets: &[Announced],
        fallback: bool,
        popup: Popup,
    ) -> Self {
        Self::open_with(wallet, wallets, fallback, Some(popup)).await
    }

    async fn open_with(
        wallet: Arc<TestWallet>,
        wallets: &[Announced],
        fallback: bool,
        popup: Option<Popup>,
    ) -> Self {
        let context =
            command(None, "Target.createBrowserContext", json!({})).await["browserContextId"]
                .as_str()
                .expect("context")
                .to_owned();
        let target = command(
            None,
            "Target.createTarget",
            json!({"url": "about:blank", "browserContextId": context}),
        )
        .await["targetId"]
            .as_str()
            .expect("target")
            .to_owned();
        let session = attached_session(&target).await;
        let (sender, mut receiver) = mpsc::unbounded_channel();
        browser()
            .sessions
            .lock()
            .expect("sessions")
            .insert(session.clone(), sender.clone());
        let page_script = popup.as_ref().map(Popup::page_script);
        if page_script.is_some() {
            browser()
                .openers
                .lock()
                .expect("openers")
                .insert(target.clone(), sender.clone());
        }
        let seen: Arc<Mutex<Seen>> = Arc::default();
        let rules: Arc<Mutex<Rules>> = Arc::default();
        let shared = Arc::new(Shared {
            session: session.clone(),
            wallet,
            popup,
            seen: Arc::clone(&seen),
            rules: Arc::clone(&rules),
            events: sender,
            popups: Mutex::default(),
        });
        let event_shared = Arc::clone(&shared);
        let events = tokio::spawn(async move {
            while let Some(event) = receiver.recv().await {
                handle_event(&event_shared, &event);
            }
        });
        let s = Some(session.as_str());
        command(s, "Runtime.enable", json!({})).await;
        command(s, "Page.enable", json!({})).await;
        command(s, "Network.enable", json!({})).await;
        command(s, "Runtime.addBinding", json!({"name": BINDING})).await;
        command(
            s,
            "Page.addScriptToEvaluateOnNewDocument",
            json!({"source": provider_script(wallets, fallback)}),
        )
        .await;
        let page = Self {
            context,
            target,
            shared,
            seen,
            rules,
            events,
        };
        if let Some(script) = page_script {
            command(s, "Runtime.addBinding", json!({"name": PAGE_BINDING})).await;
            command(
                s,
                "Page.addScriptToEvaluateOnNewDocument",
                json!({"source": script}),
            )
            .await;
            page.pause_requests().await;
        }
        command(s, "Runtime.runIfWaitingForDebugger", json!({})).await;
        page
    }

    fn session(&self) -> Option<&str> {
        Some(self.shared.session.as_str())
    }

    /// Opens `url` and waits until its document has loaded. A document without the page's
    /// `main#checkout`, such as the engine's refusal of an address it does not serve, fails the
    /// wait at once.
    pub async fn goto(&self, url: &str) {
        self.goto_page(url, "checkout").await;
    }

    /// Opens `url` and waits until its document has loaded, and fails at once when the document
    /// has no element `main` with the id `main`.
    pub async fn goto_page(&self, url: &str, main: &str) {
        let navigated = command(self.session(), "Page.navigate", json!({"url": url})).await;
        assert!(
            navigated.get("errorText").is_none(),
            "{url} did not load: {navigated}"
        );
        let selector = format!("main#{main}");
        let expression = format!(
            "document.readyState === 'complete' && location.href !== 'about:blank' \
             ? document.querySelector({selector:?}) !== null : null"
        );
        let started = tokio::time::Instant::now();
        loop {
            match self.eval(&expression).await.as_bool() {
                Some(true) => return,
                Some(false) => {
                    let shown = self.eval("document.body?.innerText ?? null").await;
                    panic!("{url} is not a page with main#{main}; it shows {shown}");
                }
                None => {}
            }
            assert!(
                started.elapsed() < WAIT_TIMEOUT,
                "{url} did not finish loading in {WAIT_TIMEOUT:?}"
            );
            tokio::time::sleep(WAIT_PAUSE).await;
        }
    }

    /// The value of `expression`, awaited when it is a promise.
    pub async fn eval(&self, expression: &str) -> Value {
        let answer = command(
            self.session(),
            "Runtime.evaluate",
            json!({"expression": expression, "awaitPromise": true, "returnByValue": true}),
        )
        .await;
        if let Some(exception) = answer.get("exceptionDetails") {
            panic!("{expression} threw: {exception}");
        }
        answer["result"]["value"].clone()
    }

    /// The page's state and reason, `main[data-state]` and `main[data-reason]`, once the state is
    /// one of `states`. The page's states are the same under any load, so the wait runs out only
    /// when the page never reaches one of them. An exception in the page's scripts fails the wait
    /// at once.
    pub async fn settled(&self, states: &[&str]) -> (String, String) {
        let (state, reason) = self.state_within(WAIT_TIMEOUT, states).await;
        assert!(
            states.contains(&state.as_str()),
            "the page reached none of {states:?} in {WAIT_TIMEOUT:?}; it shows {state} {reason}"
        );
        (state, reason)
    }

    /// The page's state and reason once the state is one of `states`, or the state and reason it
    /// shows when `limit` has passed first. For a wait the page must end on its own: the test
    /// asserts the state that comes back, so a page that never ends the wait fails on the state
    /// it still shows, and not on a time-out. An exception in the page's scripts fails at once.
    pub async fn state_within(&self, limit: Duration, states: &[&str]) -> (String, String) {
        let expression = "(() => { const main = document.getElementById('checkout'); \
                          return main ? [main.dataset.state, main.dataset.reason] : null; })()";
        let started = tokio::time::Instant::now();
        loop {
            let exceptions = self.exceptions();
            assert!(
                exceptions.is_empty(),
                "the page's scripts threw: {exceptions:?}"
            );
            let answer = self.eval(expression).await;
            let (state, reason) = match answer.as_array().map(Vec::as_slice) {
                Some([state, reason]) => (
                    state.as_str().unwrap_or_default().to_owned(),
                    reason.as_str().unwrap_or_default().to_owned(),
                ),
                _ => (String::new(), String::new()),
            };
            if states.contains(&state.as_str()) || started.elapsed() >= limit {
                return (state, reason);
            }
            tokio::time::sleep(WAIT_PAUSE).await;
        }
    }

    /// Waits until `count` requests to URLs that end with `suffix` have left the page, and fails
    /// once `limit` has passed first.
    pub async fn requests_reach(&self, suffix: &str, count: usize, limit: Duration) {
        let started = tokio::time::Instant::now();
        while self.requests_to(suffix) < count {
            assert!(
                started.elapsed() < limit,
                "the page sent fewer than {count} requests to …{suffix} in {limit:?}"
            );
            tokio::time::sleep(WAIT_PAUSE).await;
        }
    }

    pub fn requests_to(&self, suffix: &str) -> usize {
        self.requests()
            .iter()
            .filter(|url| url.ends_with(suffix))
            .count()
    }

    pub async fn click(&self, selector: &str) {
        let clicked = self
            .eval(&format!(
                "(() => {{ const target = document.querySelector({selector:?}); \
                 if (!target || target.hidden) return false; target.click(); return true; }})()"
            ))
            .await;
        assert_eq!(clicked, json!(true), "no visible {selector} to click");
    }

    /// The text of the element `selector`, or null when there is none.
    pub async fn text(&self, selector: &str) -> Value {
        self.eval(&format!(
            "document.querySelector({selector:?})?.textContent ?? null"
        ))
        .await
    }

    /// From now on, the page's network refuses every request whose URL holds `part`.
    pub async fn refuse_requests(&self, part: &str) {
        self.rules
            .lock()
            .expect("rules")
            .refused
            .push(part.to_owned());
        self.pause_requests().await;
    }

    /// From now on, the page's network holds every request whose URL holds `part` with no
    /// answer, as a server that took the connection and never answers.
    pub async fn hold_requests(&self, part: &str) {
        self.rules.lock().expect("rules").held.push(part.to_owned());
        self.pause_requests().await;
    }

    /// From now on, the page's network refuses every request whose JSON-RPC body holds a call of
    /// `method`.
    pub async fn refuse_calls(&self, method: &str) {
        self.rules
            .lock()
            .expect("rules")
            .refused_calls
            .push(method.to_owned());
        self.pause_requests().await;
    }

    /// From now on, the page's network answers every request whose JSON-RPC body holds a call of
    /// `method` with `answer` itself, with `ANSWER_HEADERS`, and sends the request no further.
    pub async fn answer_calls(&self, method: &str, answer: Value) {
        self.rules
            .lock()
            .expect("rules")
            .answered_calls
            .push((method.to_owned(), answer));
        self.pause_requests().await;
    }

    /// From now on, the page's network answers every request for an address that ends with
    /// `suffix` with the JavaScript module `body` itself, and sends the request no further.
    pub async fn serve_module(&self, suffix: &str, body: String) {
        self.rules
            .lock()
            .expect("rules")
            .served_modules
            .push((suffix.to_owned(), body));
        self.pause_requests().await;
    }

    /// From now on, the page's network refuses every request for a host other than 127.0.0.1 and
    /// records its address (`outside`). A WebSocket is no request of the network's: `sockets`
    /// records each.
    pub async fn refuse_outside(&self) {
        self.pause_requests().await;
    }

    async fn pause_requests(&self) {
        command(
            self.session(),
            "Fetch.enable",
            json!({"patterns": [{"urlPattern": "*"}]}),
        )
        .await;
    }

    /// From now on, the page's network lets every new request through again.
    pub fn allow_requests(&self) {
        *self.rules.lock().expect("rules") = Rules::default();
    }

    /// From the page's next load on, reports each policy violation of its documents, Trusted
    /// Types' included, to `violations`.
    pub async fn report_violations(&self) {
        let s = self.session();
        command(s, "Runtime.addBinding", json!({"name": PAGE_BINDING})).await;
        command(
            s,
            "Page.addScriptToEvaluateOnNewDocument",
            json!({"source": VIOLATION_SCRIPT.replace("PAGE_BINDING", PAGE_BINDING)}),
        )
        .await;
    }

    /// Every URL the page sent a request to, in order.
    pub fn requests(&self) -> Vec<String> {
        self.seen.lock().expect("seen").requests.clone()
    }

    /// Every request the page sent to the network or to the wallet, in order.
    pub fn sent(&self) -> Vec<Sent> {
        self.seen.lock().expect("seen").sent.clone()
    }

    /// Every response the page received: its URL and its headers by name, as Chrome reports them.
    pub fn responses(&self) -> Vec<(String, Value)> {
        self.seen.lock().expect("seen").responses.clone()
    }

    pub fn exceptions(&self) -> Vec<String> {
        self.seen.lock().expect("seen").exceptions.clone()
    }

    /// Every address at a host other than 127.0.0.1 that the page or one of its popups asked for
    /// while their requests were paused, in order. The network refused each, but Base Account's
    /// window, which the test answered.
    pub fn outside(&self) -> Vec<String> {
        self.seen.lock().expect("seen").outside.clone()
    }

    /// The address of each WebSocket the page opened, in order.
    pub fn sockets(&self) -> Vec<String> {
        self.seen.lock().expect("seen").sockets.clone()
    }

    /// Each policy violation the page's script reported.
    pub fn violations(&self) -> Vec<Value> {
        self.seen.lock().expect("seen").violations.clone()
    }

    /// The address of each `window.open` call the page's script reported.
    pub fn opens(&self) -> Vec<String> {
        self.seen.lock().expect("seen").opens.clone()
    }

    /// Each report of Base Account's window (`popup`), in order.
    pub fn popup_reports(&self) -> Vec<Value> {
        self.seen.lock().expect("seen").popup.clone()
    }

    /// The first value of `expression` that is not null, or null once `limit` has passed first.
    /// An exception in the page's scripts fails at once.
    pub async fn value_within(&self, expression: &str, limit: Duration) -> Value {
        let started = tokio::time::Instant::now();
        loop {
            let exceptions = self.exceptions();
            assert!(
                exceptions.is_empty(),
                "the page's scripts threw: {exceptions:?}"
            );
            let value = self.eval(expression).await;
            if !value.is_null() || started.elapsed() >= limit {
                return value;
            }
            tokio::time::sleep(WAIT_PAUSE).await;
        }
    }

    /// Closes each window the page opened, as the user closes it.
    pub async fn close_popups(&self) {
        let popups = self.shared.popups.lock().expect("popups").clone();
        for (session, _) in popups {
            command(
                Some(&session),
                "Runtime.evaluate",
                json!({"expression": "window.close()"}),
            )
            .await;
        }
    }

    /// Closes the page's browser context, its popups with it.
    pub async fn close(self) {
        {
            let mut sessions = browser().sessions.lock().expect("sessions");
            let mut openers = browser().openers.lock().expect("openers");
            sessions.remove(&self.shared.session);
            openers.remove(&self.target);
            for (session, target) in self.shared.popups.lock().expect("popups").iter() {
                sessions.remove(session);
                openers.remove(target);
            }
        }
        command(
            None,
            "Target.disposeBrowserContext",
            json!({"browserContextId": self.context}),
        )
        .await;
        self.events.abort();
    }
}

fn handle_event(shared: &Arc<Shared>, event: &Value) {
    if event["sessionId"].as_str() != Some(shared.session.as_str()) {
        popup_event(shared, event);
        return;
    }
    let (session, seen, rules) = (shared.session.as_str(), &shared.seen, &shared.rules);
    let params = &event["params"];
    match event["method"].as_str().unwrap_or_default() {
        "Runtime.bindingCalled" if params["name"] == BINDING => {
            let request: Value =
                serde_json::from_str(params["payload"].as_str().unwrap_or_default())
                    .expect("wallet request");
            seen.lock().expect("seen").sent.push(Sent::Wallet(
                request["method"].as_str().unwrap_or_default().to_owned(),
            ));
            let (wallet, session) = (Arc::clone(&shared.wallet), session.to_owned());
            tokio::spawn(async move {
                let answer = wallet
                    .answer(
                        request["wallet"].as_str().unwrap_or_default(),
                        request["method"].as_str().unwrap_or_default(),
                        request["params"].clone(),
                    )
                    .await;
                let (result, error) = match answer {
                    Ok(result) => (result, Value::Null),
                    Err(error) => (Value::Null, error.json()),
                };
                command(
                    Some(&session),
                    "Runtime.evaluate",
                    json!({"expression": format!(
                        "window.honistWalletAnswer({}, {result}, {error})",
                        request["id"]
                    )}),
                )
                .await;
            });
        }
        "Runtime.bindingCalled" if params["name"] == PAGE_BINDING => {
            let report: Value =
                serde_json::from_str(params["payload"].as_str().unwrap_or_default())
                    .expect("page report");
            let mut seen = seen.lock().expect("seen");
            if let Some(violation) = report.get("violation") {
                seen.violations.push(violation.clone());
            } else if let Some(open) = report["open"].as_str() {
                seen.opens.push(open.to_owned());
            }
        }
        "Network.requestWillBeSent" => {
            if let Some(url) = params["request"]["url"].as_str() {
                let body = params["request"]["postData"]
                    .as_str()
                    .and_then(|text| serde_json::from_str(text).ok())
                    .unwrap_or(Value::Null);
                let mut seen = seen.lock().expect("seen");
                seen.requests.push(url.to_owned());
                seen.sent.push(Sent::Network {
                    method: params["request"]["method"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                    url: url.to_owned(),
                    body,
                });
            }
        }
        "Network.webSocketCreated" => {
            if let Some(url) = params["url"].as_str() {
                seen.lock().expect("seen").sockets.push(url.to_owned());
            }
        }
        "Network.responseReceived" => {
            let response = &params["response"];
            if let Some(url) = response["url"].as_str() {
                seen.lock()
                    .expect("seen")
                    .responses
                    .push((url.to_owned(), response["headers"].clone()));
            }
        }
        "Runtime.exceptionThrown" => {
            seen.lock()
                .expect("seen")
                .exceptions
                .push(params["exceptionDetails"].to_string());
        }
        "Fetch.requestPaused" => {
            let url = params["request"]["url"].as_str().unwrap_or_default();
            if leaves_the_machine(url) {
                seen.lock().expect("seen").outside.push(url.to_owned());
                fail_request(session, &params["requestId"]);
                return;
            }
            let methods = methods_in(&params["request"]["postData"]);
            let (refuse, hold, answer, module) = {
                let rules = rules.lock().expect("rules");
                let matches =
                    |parts: &[String]| parts.iter().any(|part| url.contains(part.as_str()));
                let calls = rules
                    .refused_calls
                    .iter()
                    .any(|call| methods.contains(call));
                let answer = rules
                    .answered_calls
                    .iter()
                    .find(|(method, _)| methods.contains(method))
                    .map(|(_, answer)| answer.clone());
                let module = rules
                    .served_modules
                    .iter()
                    .find(|(suffix, _)| url.ends_with(suffix.as_str()))
                    .map(|(_, body)| body.clone());
                (
                    matches(&rules.refused) || calls,
                    matches(&rules.held),
                    answer,
                    module,
                )
            };
            if hold {
                // Neither continued nor failed: the request waits for an answer that never comes.
                return;
            }
            let id = params["requestId"].clone();
            let session = session.to_owned();
            tokio::spawn(async move {
                if let Some(module) = module {
                    let (name, value) = MODULE_CONTENT_TYPE;
                    command(
                        Some(&session),
                        "Fetch.fulfillRequest",
                        json!({
                            "requestId": id,
                            "responseCode": HTTP_OK,
                            "responseHeaders": [{"name": name, "value": value}],
                            "body": base64(module.as_bytes()),
                        }),
                    )
                    .await;
                } else if let Some(answer) = answer {
                    let headers: Vec<Value> = ANSWER_HEADERS
                        .iter()
                        .map(|(name, value)| json!({"name": name, "value": value}))
                        .collect();
                    command(
                        Some(&session),
                        "Fetch.fulfillRequest",
                        json!({
                            "requestId": id,
                            "responseCode": HTTP_OK,
                            "responseHeaders": headers,
                            "body": base64(answer.to_string().as_bytes()),
                        }),
                    )
                    .await;
                } else if refuse {
                    command(
                        Some(&session),
                        "Fetch.failRequest",
                        json!({"requestId": id, "errorReason": "ConnectionRefused"}),
                    )
                    .await;
                } else {
                    command(
                        Some(&session),
                        "Fetch.continueRequest",
                        json!({"requestId": id}),
                    )
                    .await;
                }
            });
        }
        _ => {}
    }
}

/// An event of one of the page's popups, or Chrome's attach to a new one. A new popup is held
/// until its requests are paused and its binding is in place, then runs. Base Account's window
/// address is answered with `popup_document`, and every other request to a host other than
/// 127.0.0.1 is refused; both are recorded. Each report of the window is recorded, and each
/// request it reports goes to `Popup::answer`, whose reply goes back to the window.
fn popup_event(shared: &Arc<Shared>, event: &Value) {
    if shared.popup.is_none() {
        return;
    }
    let params = &event["params"];
    let method = event["method"].as_str().unwrap_or_default();
    if method == "Target.attachedToTarget" {
        let session = params["sessionId"].as_str().unwrap_or_default().to_owned();
        let target = params["targetInfo"]["targetId"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        browser()
            .sessions
            .lock()
            .expect("sessions")
            .insert(session.clone(), shared.events.clone());
        browser()
            .openers
            .lock()
            .expect("openers")
            .insert(target.clone(), shared.events.clone());
        shared
            .popups
            .lock()
            .expect("popups")
            .push((session.clone(), target));
        tokio::spawn(async move {
            let s = Some(session.as_str());
            command(
                s,
                "Fetch.enable",
                json!({"patterns": [{"urlPattern": "*"}]}),
            )
            .await;
            command(s, "Runtime.enable", json!({})).await;
            command(s, "Runtime.addBinding", json!({"name": POPUP_BINDING})).await;
            command(s, "Runtime.runIfWaitingForDebugger", json!({})).await;
        });
        return;
    }
    let session = event["sessionId"].as_str().unwrap_or_default().to_owned();
    match method {
        "Fetch.requestPaused" => {
            let url = params["request"]["url"].as_str().unwrap_or_default();
            let id = params["requestId"].clone();
            if !leaves_the_machine(url) {
                tokio::spawn(async move {
                    command(
                        Some(&session),
                        "Fetch.continueRequest",
                        json!({"requestId": id}),
                    )
                    .await;
                });
                return;
            }
            shared
                .seen
                .lock()
                .expect("seen")
                .outside
                .push(url.to_owned());
            if !(url.starts_with(POPUP_ADDRESS) && params["resourceType"] == "Document") {
                fail_request(&session, &id);
                return;
            }
            tokio::spawn(async move {
                command(
                    Some(&session),
                    "Fetch.fulfillRequest",
                    json!({
                        "requestId": id,
                        "responseCode": HTTP_OK,
                        "responseHeaders": [{"name": "content-type", "value": "text/html; charset=utf-8"}],
                        "body": base64(popup_document().as_bytes()),
                    }),
                )
                .await;
            });
        }
        "Runtime.bindingCalled" if params["name"] == POPUP_BINDING => {
            let report: Value =
                serde_json::from_str(params["payload"].as_str().unwrap_or_default())
                    .expect("popup report");
            shared.seen.lock().expect("seen").popup.push(report.clone());
            if report.get("request").is_none() {
                return;
            }
            let shared = Arc::clone(shared);
            tokio::spawn(async move {
                let request = &report["request"];
                let Some(popup) = shared.popup.as_ref() else {
                    return;
                };
                let content = popup.answer(&shared.wallet, &request["action"]).await;
                command(
                    Some(&session),
                    "Runtime.evaluate",
                    json!({"expression": format!(
                        "window.honistPopupAnswer({}, {content})",
                        request["id"]
                    )}),
                )
                .await;
            });
        }
        "Runtime.exceptionThrown" => {
            shared.seen.lock().expect("seen").exceptions.push(format!(
                "Base Account's window: {}",
                params["exceptionDetails"]
            ));
        }
        _ => {}
    }
}

/// Whether `url` asks the network for a host other than 127.0.0.1.
fn leaves_the_machine(url: &str) -> bool {
    Url::parse(url).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https" | "ws" | "wss")
            && url.host_str() != Some(LOCAL_HOST)
    })
}

/// Refuses the paused request `id` of `session`, as a network that blocks it.
fn fail_request(session: &str, id: &Value) {
    let (session, id) = (session.to_owned(), id.clone());
    tokio::spawn(async move {
        command(
            Some(&session),
            "Fetch.failRequest",
            json!({"requestId": id, "errorReason": "BlockedByClient"}),
        )
        .await;
    });
}

/// The JSON-RPC methods of a request's body, one call or a batch; none for a body that is not
/// JSON-RPC, or for a request with no body.
fn methods_in(body: &Value) -> Vec<String> {
    let Some(json) = body
        .as_str()
        .and_then(|text| serde_json::from_str::<Value>(text).ok())
    else {
        return Vec::new();
    };
    let calls = json.as_array().cloned().unwrap_or_else(|| vec![json]);
    calls
        .iter()
        .filter_map(|call| call["method"].as_str().map(str::to_owned))
        .collect()
}

const BASE64_LETTERS: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const BASE64_GROUP_BYTES: usize = 3;
const BASE64_GROUP_LETTERS: usize = 4;
const BASE64_LETTER_BITS: usize = 6;
const BASE64_LETTER_MASK: u32 = 0x3f;
const BITS_IN_A_BYTE: usize = 8;

/// `bytes` in RFC 4648 base64, the form `Fetch.fulfillRequest` takes an answer's body in: each
/// group of 3 bytes as 4 letters of 6 bits each, the last group padded with `=`.
fn base64(bytes: &[u8]) -> String {
    let group_bits = BASE64_GROUP_BYTES * BITS_IN_A_BYTE;
    let mut text = String::new();
    for chunk in bytes.chunks(BASE64_GROUP_BYTES) {
        let group = chunk.iter().enumerate().fold(0u32, |group, (at, byte)| {
            group | u32::from(*byte) << (group_bits - BITS_IN_A_BYTE * (at + 1))
        });
        for at in 0..BASE64_GROUP_LETTERS {
            // A chunk of n bytes fills n + 1 letters.
            if at <= chunk.len() {
                let shift = group_bits - BASE64_LETTER_BITS * (at + 1);
                let letter = (group >> shift) & BASE64_LETTER_MASK;
                text.push(char::from(BASE64_LETTERS[letter as usize]));
            } else {
                text.push('=');
            }
        }
    }
    text
}

#[test]
fn base64_gives_the_test_vectors_of_rfc_4648() {
    for (bytes, text) in [
        ("", ""),
        ("f", "Zg=="),
        ("fo", "Zm8="),
        ("foo", "Zm9v"),
        ("foob", "Zm9vYg=="),
        ("fooba", "Zm9vYmE="),
        ("foobar", "Zm9vYmFy"),
    ] {
        assert_eq!(base64(bytes.as_bytes()), text, "{bytes}");
    }
}
