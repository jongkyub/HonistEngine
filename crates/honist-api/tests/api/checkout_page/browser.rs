//! Chrome driven over the DevTools protocol, with no crate of its own: Chrome's
//! `--remote-debugging-pipe` reads commands from file descriptor 3 and writes answers and events
//! to file descriptor 4, each message JSON text ended by a NUL byte. bash hands the child's stdin
//! and stdout to Chrome as those two descriptors.
//!
//! One Chrome serves every test of the process, each page in a browser context of its own, so
//! no two tests share cookies, storage, or a cache. Chrome ends when the pipe closes, which the
//! end of the test process does, and its profile folder goes with it.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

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
/// No network traffic of Chrome's own: only the page's requests leave the browser.
const CHROME_FLAGS: [&str; 15] = [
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
    "about:blank",
];
const MESSAGE_END: u8 = 0;
/// Longer than any command takes under load.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(120);
/// How long a test waits for the page to reach a state: long enough that a wait never runs out
/// under this machine's load, so a failed wait points at the page.
pub const WAIT_TIMEOUT: Duration = Duration::from_secs(300);
const WAIT_PAUSE: Duration = Duration::from_millis(100);

type Answer = Result<Value, Value>;

struct Browser {
    input: Mutex<ChildStdin>,
    next_id: AtomicU64,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Answer>>>>,
    sessions: Arc<Mutex<HashMap<String, mpsc::UnboundedSender<Value>>>>,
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

fn browser() -> &'static Browser {
    BROWSER.get_or_init(|| {
        let profile = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("honist-api-chrome-{}", std::process::id()));
        let mut process = Command::new("bash")
            .args(["-c", PIPE_SCRIPT])
            .arg(chrome())
            .args(CHROME_FLAGS)
            .arg(format!("--user-data-dir={}", profile.display()))
            .env(PROFILE_VAR, &profile)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("start Chrome");
        let output = process.stdout.take().expect("stdout");
        let input = process.stdin.take().expect("stdin");
        let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Answer>>>> = Arc::default();
        let sessions: Arc<Mutex<HashMap<String, mpsc::UnboundedSender<Value>>>> = Arc::default();
        let (reader_pending, reader_sessions) = (Arc::clone(&pending), Arc::clone(&sessions));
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
                } else if let Some(session) = value["sessionId"].as_str()
                    && let Some(events) = reader_sessions.lock().expect("sessions").get(session)
                {
                    let _ = events.send(value);
                }
            }
        });
        Browser {
            input: Mutex::new(input),
            next_id: AtomicU64::new(1),
            pending,
            sessions,
            _process: Mutex::new(process),
        }
    })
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
    let mut bytes = message.to_string().into_bytes();
    bytes.push(MESSAGE_END);
    {
        let mut input = browser.input.lock().expect("input");
        input.write_all(&bytes).expect("write to Chrome");
        input.flush().expect("flush to Chrome");
    }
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
/// them.
#[derive(Default)]
struct Seen {
    requests: Vec<String>,
    responses: Vec<(String, Value)>,
    exceptions: Vec<String>,
    sent: Vec<Sent>,
}

/// URL parts whose requests the page's network refuses, and URL parts whose requests it holds
/// with no answer, as a server that took the connection and never answers. Then JSON-RPC methods:
/// a request whose body holds a call of one is refused, or answered by the network itself with
/// the answer next to the method.
#[derive(Default)]
struct Rules {
    refused: Vec<String>,
    held: Vec<String>,
    refused_calls: Vec<String>,
    answered_calls: Vec<(String, Value)>,
}

/// The headers of an answer the page's network gives itself: JSON, from a node on another origin
/// that lets any origin read it, as anvil does.
const ANSWER_HEADERS: [(&str, &str); 2] = [
    ("content-type", "application/json"),
    ("access-control-allow-origin", "*"),
];
const HTTP_OK: u16 = 200;

/// One page in a browser context of its own, with the test wallet in it.
pub struct Page {
    context: String,
    session: String,
    seen: Arc<Mutex<Seen>>,
    rules: Arc<Mutex<Rules>>,
    events: tokio::task::JoinHandle<()>,
}

impl Page {
    /// A blank page whose provider script announces `wallets` (and sets `window.ethereum` when
    /// `fallback`), all answered by `wallet`.
    pub async fn open(wallet: Arc<TestWallet>, wallets: &[Announced], fallback: bool) -> Self {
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
        let session = command(
            None,
            "Target.attachToTarget",
            json!({"targetId": target, "flatten": true}),
        )
        .await["sessionId"]
            .as_str()
            .expect("session")
            .to_owned();
        let (sender, mut events) = mpsc::unbounded_channel();
        browser()
            .sessions
            .lock()
            .expect("sessions")
            .insert(session.clone(), sender);
        let seen: Arc<Mutex<Seen>> = Arc::default();
        let rules: Arc<Mutex<Rules>> = Arc::default();
        let (event_session, event_seen, event_rules) =
            (session.clone(), Arc::clone(&seen), Arc::clone(&rules));
        let events = tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                handle_event(&event_session, &event, &wallet, &event_seen, &event_rules);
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
        Self {
            context,
            session,
            seen,
            rules,
            events,
        }
    }

    fn session(&self) -> Option<&str> {
        Some(self.session.as_str())
    }

    /// Opens `url` and waits until its document has loaded. A document without the page's
    /// `main#checkout`, such as the engine's refusal of an address it does not serve, fails the
    /// wait at once.
    pub async fn goto(&self, url: &str) {
        let navigated = command(self.session(), "Page.navigate", json!({"url": url})).await;
        assert!(
            navigated.get("errorText").is_none(),
            "{url} did not load: {navigated}"
        );
        let expression = "document.readyState === 'complete' && location.href !== 'about:blank' \
                          ? document.getElementById('checkout') !== null : null";
        let started = tokio::time::Instant::now();
        loop {
            match self.eval(expression).await.as_bool() {
                Some(true) => return,
                Some(false) => {
                    let shown = self.eval("document.body?.innerText ?? null").await;
                    panic!("{url} is not the checkout page; it shows {shown}");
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

    /// Closes the page's browser context.
    pub async fn close(self) {
        browser()
            .sessions
            .lock()
            .expect("sessions")
            .remove(&self.session);
        command(
            None,
            "Target.disposeBrowserContext",
            json!({"browserContextId": self.context}),
        )
        .await;
        self.events.abort();
    }
}

fn handle_event(
    session: &str,
    event: &Value,
    wallet: &Arc<TestWallet>,
    seen: &Arc<Mutex<Seen>>,
    rules: &Arc<Mutex<Rules>>,
) {
    let params = &event["params"];
    match event["method"].as_str().unwrap_or_default() {
        "Runtime.bindingCalled" if params["name"] == BINDING => {
            let request: Value =
                serde_json::from_str(params["payload"].as_str().unwrap_or_default())
                    .expect("wallet request");
            seen.lock().expect("seen").sent.push(Sent::Wallet(
                request["method"].as_str().unwrap_or_default().to_owned(),
            ));
            let (wallet, session) = (Arc::clone(wallet), session.to_owned());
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
            let methods = methods_in(&params["request"]["postData"]);
            let (refuse, hold, answer) = {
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
                (
                    matches(&rules.refused) || calls,
                    matches(&rules.held),
                    answer,
                )
            };
            if hold {
                // Neither continued nor failed: the request waits for an answer that never comes.
                return;
            }
            let id = params["requestId"].clone();
            let session = session.to_owned();
            tokio::spawn(async move {
                if let Some(answer) = answer {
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
