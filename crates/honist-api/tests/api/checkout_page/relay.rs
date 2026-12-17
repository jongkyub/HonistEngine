//! WalletConnect's relay, played by the test, and a page that plays the phone wallet.
//!
//! The relay listens on 127.0.0.1 with TLS, under a certificate for `relay.walletconnect.org` it
//! signs itself at start. The browser reaches it as `wss://relay.walletconnect.org` through its
//! host mapping (`MAP relay.walletconnect.org 127.0.0.1:<port>`) and with certificate errors
//! ignored. It speaks WebSocket itself (the handshake, text frames, ping, close) and the relay's
//! JSON-RPC methods that WalletConnect's `@walletconnect/universal-provider` 2.26.1 sends:
//!
//! - `irn_subscribe`, `irn_batchSubscribe`, `irn_unsubscribe`, `irn_batchUnsubscribe`;
//! - `irn_publish`: the message goes to every other connection subscribed to its topic as
//!   `irn_subscription`, and is kept for a connection that subscribes later;
//! - `irn_batchFetchMessages`: the kept messages of the topics that this connection has not
//!   received yet;
//! - `wc_proposeSession`: the dapp's session proposal. The dapp's pairing does not subscribe to its
//!   own topic (`pairing.create({internal: {skipSubscribe: true}})`), so this subscribes the dapp to
//!   `pairingTopic`, then publishes `sessionProposal` there with tag 1100;
//! - `wc_approveSession`: the wallet's answer. The wallet subscribes to the session topic with
//!   `skipSubscribe`, so this subscribes the wallet to `sessionTopic`, then publishes
//!   `sessionProposalResponse` on `pairingTopic` with tag 1101 and `sessionSettlementRequest` on
//!   `sessionTopic` with tag 1102.
//!
//! Any other method gets JSON-RPC error -32601. The relay records every text frame each way with
//! its connection, and each connection's upgrade path, query, and origin.
//!
//! One relay serves the whole test process, on a thread and a tokio runtime of its own, because
//! the one browser's host mapping names its port when the browser starts.
//!
//! `WALLET_DOCUMENT` is the phone wallet: a page that loads the same file and answers through
//! `window.ethereum` (see its own comment).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Value, json};
use sha1::{Digest, Sha1};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::crypto::aws_lc_rs;
use tokio_rustls::rustls::pki_types::PrivatePkcs8KeyDer;

/// The variable that names WalletConnect's real file. The browser maps `RELAY_HOST` to this relay
/// only when it is set, and the tests with the real file run only then.
pub const WALLETCONNECT_FILE_VAR: &str = "HONIST_TEST_WALLETCONNECT_FILE";
/// The host the file connects to by default (`RELAY_URL` of the universal provider).
pub const RELAY_HOST: &str = "relay.walletconnect.org";
const LOCAL_HOST: &str = "127.0.0.1";

/// The fixed GUID RFC 6455 appends to `Sec-WebSocket-Key` for `Sec-WebSocket-Accept`.
const WEBSOCKET_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const HEADER_END: &[u8] = b"\r\n\r\n";
/// Far above the upgrade request the browser sends.
const MAX_HEADER: usize = 64 * 1024;
/// Far above any message the file sends.
const MAX_MESSAGE: u64 = 16 * 1024 * 1024;

const FIN: u8 = 0x80;
const OPCODE_MASK: u8 = 0x0f;
const MASKED: u8 = 0x80;
const LENGTH_MASK: u8 = 0x7f;
/// A 7-bit length of 126 says a 16-bit length follows, of 127 a 64-bit one.
const LENGTH_16: u8 = 126;
const LENGTH_64: u8 = 127;
const OPCODE_CONTINUATION: u8 = 0x0;
const OPCODE_TEXT: u8 = 0x1;
const OPCODE_BINARY: u8 = 0x2;
const OPCODE_CLOSE: u8 = 0x8;
const OPCODE_PING: u8 = 0x9;
const OPCODE_PONG: u8 = 0xa;

/// The tags the sign client gives its messages (`wc_sessionPropose` request and response,
/// `wc_sessionSettle` request), which `wc_proposeSession` and `wc_approveSession` publish with.
const PROPOSE_TAG: u64 = 1100;
const PROPOSE_RESPONSE_TAG: u64 = 1101;
const SETTLE_TAG: u64 = 1102;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

/// One text frame, with the connection it went over.
#[derive(Clone, Debug)]
pub struct Frame {
    pub connection: u64,
    pub text: String,
}

/// One WebSocket connection, numbered from 1 in the order the upgrades arrived.
#[derive(Clone, Debug)]
pub struct Connection {
    pub id: u64,
    pub path: String,
    pub query: String,
    pub origin: Option<String>,
    /// False once the connection closed.
    pub open: bool,
}

/// A published message, kept for the connections that subscribe to its topic later.
struct Kept {
    topic: String,
    message: String,
    published_at: u64,
    tag: Value,
    attestation: Value,
    from: u64,
    delivered: HashSet<u64>,
}

/// What a connection's writer sends.
enum Outgoing {
    Text(String),
    Pong(Vec<u8>),
    Close(Vec<u8>),
}

#[derive(Default)]
struct State {
    connections: Vec<Connection>,
    frames: Vec<Frame>,
    outboxes: HashMap<u64, mpsc::UnboundedSender<Outgoing>>,
    subscriptions: HashMap<u64, HashSet<String>>,
    kept: Vec<Kept>,
    next_request: u64,
    /// The `irn_subscription` requests a request made due, sent after its answer.
    due: Vec<(u64, Value)>,
}

pub struct Relay {
    port: u16,
    state: Arc<Mutex<State>>,
}

static RELAY: OnceLock<Relay> = OnceLock::new();

/// The process's relay, started on first use.
pub fn relay() -> &'static Relay {
    RELAY.get_or_init(|| {
        let listener = std::net::TcpListener::bind((LOCAL_HOST, 0)).expect("bind the relay");
        listener
            .set_nonblocking(true)
            .expect("non-blocking listener");
        let port = listener.local_addr().expect("relay address").port();
        let state = Arc::new(Mutex::new(State::default()));
        let acceptor = tls_acceptor();
        let served = Arc::clone(&state);
        std::thread::Builder::new()
            .name("walletconnect-relay".to_owned())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
                    .expect("relay runtime");
                runtime.block_on(serve(listener, acceptor, served));
            })
            .expect("relay thread");
        Relay { port, state }
    })
}

impl Relay {
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Every text frame so far, each way, in the order the relay read or queued them.
    pub fn frames(&self) -> Vec<Frame> {
        self.state.lock().expect("relay state").frames.clone()
    }

    pub fn connections(&self) -> Vec<Connection> {
        self.state.lock().expect("relay state").connections.clone()
    }
}

fn tls_acceptor() -> TlsAcceptor {
    let certified = rcgen::generate_simple_self_signed(vec![RELAY_HOST.to_owned()])
        .expect("self-signed certificate");
    let key = PrivatePkcs8KeyDer::from(certified.signing_key.serialize_der());
    let config = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .expect("protocol versions")
        .with_no_client_auth()
        .with_single_cert(vec![certified.cert.der().clone()], key.into())
        .expect("server config");
    TlsAcceptor::from(Arc::new(config))
}

async fn serve(listener: std::net::TcpListener, acceptor: TlsAcceptor, state: Arc<Mutex<State>>) {
    let listener = TcpListener::from_std(listener).expect("tokio listener");
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            continue;
        };
        let (acceptor, state) = (acceptor.clone(), Arc::clone(&state));
        tokio::spawn(async move {
            if let Ok(stream) = acceptor.accept(stream).await {
                connection(stream, state).await;
            }
        });
    }
}

/// The upgrade request's path, query, origin, and `Sec-WebSocket-Key`.
struct Upgrade {
    path: String,
    query: String,
    origin: Option<String>,
    key: String,
}

async fn read_upgrade(stream: &mut (impl AsyncRead + Unpin)) -> Option<Upgrade> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(HEADER_END) {
        if head.len() >= MAX_HEADER || stream.read_exact(&mut byte).await.is_err() {
            return None;
        }
        head.push(byte[0]);
    }
    let head = String::from_utf8(head).ok()?;
    let mut lines = head.split("\r\n");
    let target = lines.next()?.split(' ').nth(1)?.to_owned();
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path.to_owned(), query.to_owned()),
        None => (target, String::new()),
    };
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    Some(Upgrade {
        path,
        query,
        origin: headers.get("origin").cloned(),
        key: headers.get("sec-websocket-key")?.clone(),
    })
}

async fn connection<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    mut stream: S,
    state: Arc<Mutex<State>>,
) {
    let Some(upgrade) = read_upgrade(&mut stream).await else {
        return;
    };
    let accept = BASE64.encode(Sha1::digest(format!("{}{WEBSOCKET_GUID}", upgrade.key)));
    let answer = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    if stream.write_all(answer.as_bytes()).await.is_err() {
        return;
    }
    let (outbox, mut queued) = mpsc::unbounded_channel();
    let id = {
        let mut state = state.lock().expect("relay state");
        let id = state.connections.len() as u64 + 1;
        state.connections.push(Connection {
            id,
            path: upgrade.path,
            query: upgrade.query,
            origin: upgrade.origin,
            open: true,
        });
        state.outboxes.insert(id, outbox.clone());
        id
    };
    let (mut reader, mut writer) = tokio::io::split(stream);
    let writing = tokio::spawn(async move {
        while let Some(outgoing) = queued.recv().await {
            let (opcode, payload, last) = match outgoing {
                Outgoing::Text(text) => (OPCODE_TEXT, text.into_bytes(), false),
                Outgoing::Pong(payload) => (OPCODE_PONG, payload, false),
                Outgoing::Close(payload) => (OPCODE_CLOSE, payload, true),
            };
            if writer
                .write_all(&frame_bytes(opcode, &payload))
                .await
                .is_err()
                || last
            {
                break;
            }
        }
        let _ = writer.shutdown().await;
    });
    let mut message: Option<(u8, Vec<u8>)> = None;
    while let Some((fin, opcode, payload)) = read_frame(&mut reader).await {
        match opcode {
            OPCODE_PING => {
                let _ = outbox.send(Outgoing::Pong(payload));
            }
            OPCODE_PONG => {}
            OPCODE_CLOSE => {
                let _ = outbox.send(Outgoing::Close(payload));
                break;
            }
            OPCODE_TEXT | OPCODE_BINARY | OPCODE_CONTINUATION => {
                let (first, mut whole) = match (opcode, message.take()) {
                    (OPCODE_CONTINUATION, Some(started)) => started,
                    (OPCODE_CONTINUATION, None) => break,
                    (_, _) => (opcode, Vec::new()),
                };
                whole.extend_from_slice(&payload);
                if !fin {
                    message = Some((first, whole));
                } else if first == OPCODE_TEXT {
                    let text = String::from_utf8_lossy(&whole).into_owned();
                    received(&state, id, text);
                }
            }
            _ => break,
        }
    }
    {
        let mut state = state.lock().expect("relay state");
        state.outboxes.remove(&id);
        state.subscriptions.remove(&id);
        if let Some(closed) = state.connections.iter_mut().find(|c| c.id == id) {
            closed.open = false;
        }
    }
    drop(outbox);
    let _ = writing.await;
}

/// One frame from the browser, unmasked: its FIN bit, opcode, and payload. None when the stream
/// ends or the frame is over `MAX_MESSAGE`.
async fn read_frame(stream: &mut (impl AsyncRead + Unpin)) -> Option<(bool, u8, Vec<u8>)> {
    let mut head = [0u8; 2];
    stream.read_exact(&mut head).await.ok()?;
    let length = match head[1] & LENGTH_MASK {
        LENGTH_16 => u64::from(stream.read_u16().await.ok()?),
        LENGTH_64 => stream.read_u64().await.ok()?,
        short => u64::from(short),
    };
    if length > MAX_MESSAGE {
        return None;
    }
    let mut mask = [0u8; 4];
    let masked = head[1] & MASKED != 0;
    if masked {
        stream.read_exact(&mut mask).await.ok()?;
    }
    let mut payload = vec![0u8; usize::try_from(length).ok()?];
    stream.read_exact(&mut payload).await.ok()?;
    if masked {
        for (index, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[index % mask.len()];
        }
    }
    Some((head[0] & FIN != 0, head[0] & OPCODE_MASK, payload))
}

/// A whole, unmasked frame from the relay.
fn frame_bytes(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mut bytes = vec![FIN | opcode];
    match payload.len() {
        short if short < usize::from(LENGTH_16) => bytes.push(short as u8),
        medium if medium <= usize::from(u16::MAX) => {
            bytes.push(LENGTH_16);
            bytes.extend_from_slice(&(medium as u16).to_be_bytes());
        }
        long => {
            bytes.push(LENGTH_64);
            bytes.extend_from_slice(&(long as u64).to_be_bytes());
        }
    }
    bytes.extend_from_slice(payload);
    bytes
}

/// Records a text frame from connection `from` and answers it when it is a request. A frame with
/// no `method` is the browser's answer to an `irn_subscription`, which needs nothing back.
fn received(state: &Mutex<State>, from: u64, text: String) {
    let mut state = state.lock().expect("relay state");
    let request: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    state.frames.push(Frame {
        connection: from,
        text,
    });
    let Some(method) = request["method"].as_str() else {
        return;
    };
    let answer = match handle(&mut state, from, method, &request["params"]) {
        Ok(result) => json!({"id": request["id"], "jsonrpc": "2.0", "result": result}),
        Err((code, message)) => json!({
            "id": request["id"],
            "jsonrpc": "2.0",
            "error": {"code": code, "message": message},
        }),
    };
    send(&mut state, from, answer);
    for (connection, request) in std::mem::take(&mut state.due) {
        send(&mut state, connection, request);
    }
}

fn handle(
    state: &mut State,
    from: u64,
    method: &str,
    params: &Value,
) -> Result<Value, (i64, String)> {
    let text = |name: &str| {
        params[name]
            .as_str()
            .map(str::to_owned)
            .ok_or((INVALID_PARAMS, format!("missing {name}")))
    };
    let topics = || -> Result<Vec<String>, (i64, String)> {
        params["topics"]
            .as_array()
            .map(|topics| {
                topics
                    .iter()
                    .filter_map(|t| t.as_str().map(str::to_owned))
                    .collect()
            })
            .ok_or((INVALID_PARAMS, "missing topics".to_owned()))
    };
    match method {
        "irn_subscribe" => Ok(json!(subscribe(state, from, &text("topic")?))),
        "irn_batchSubscribe" => Ok(json!(
            topics()?
                .iter()
                .map(|topic| subscribe(state, from, topic))
                .collect::<Vec<_>>()
        )),
        "irn_unsubscribe" => {
            unsubscribe(state, from, &text("topic")?);
            Ok(json!(true))
        }
        "irn_batchUnsubscribe" => {
            let subscriptions = params["subscriptions"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            for subscription in subscriptions {
                if let Some(topic) = subscription["topic"].as_str() {
                    unsubscribe(state, from, topic);
                }
            }
            Ok(json!(true))
        }
        "irn_publish" => {
            let (topic, message) = (text("topic")?, text("message")?);
            publish(
                state,
                from,
                topic,
                message,
                params["tag"].clone(),
                params["attestation"].clone(),
            );
            Ok(json!(true))
        }
        "irn_batchFetchMessages" => {
            let topics = topics()?;
            let mut messages = Vec::new();
            for kept in &mut state.kept {
                if topics.contains(&kept.topic) && kept.from != from && kept.delivered.insert(from)
                {
                    messages.push(kept_data(kept));
                }
            }
            Ok(json!({"messages": messages, "hasMore": false}))
        }
        "wc_proposeSession" => {
            let pairing = text("pairingTopic")?;
            subscribe(state, from, &pairing);
            let proposal = text("sessionProposal")?;
            publish(
                state,
                from,
                pairing,
                proposal,
                json!(PROPOSE_TAG),
                params["attestation"].clone(),
            );
            Ok(json!(true))
        }
        "wc_approveSession" => {
            let (session, pairing) = (text("sessionTopic")?, text("pairingTopic")?);
            let (response, settlement) = (
                text("sessionProposalResponse")?,
                text("sessionSettlementRequest")?,
            );
            subscribe(state, from, &session);
            publish(
                state,
                from,
                pairing,
                response,
                json!(PROPOSE_RESPONSE_TAG),
                Value::Null,
            );
            publish(
                state,
                from,
                session,
                settlement,
                json!(SETTLE_TAG),
                Value::Null,
            );
            Ok(json!(true))
        }
        _ => Err((
            METHOD_NOT_FOUND,
            format!("the relay stand-in has no {method}"),
        )),
    }
}

/// The subscription's id: the SHA-1 of the connection and the topic, in hex.
fn subscription_id(connection: u64, topic: &str) -> String {
    Sha1::digest(format!("{connection}/{topic}"))
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Subscribes `connection` to `topic` and sends it the kept messages of the topic it has not
/// received. Returns the subscription's id.
fn subscribe(state: &mut State, connection: u64, topic: &str) -> String {
    state
        .subscriptions
        .entry(connection)
        .or_default()
        .insert(topic.to_owned());
    let mut due = Vec::new();
    for kept in &mut state.kept {
        if kept.topic == topic && kept.from != connection && kept.delivered.insert(connection) {
            due.push(kept_data(kept));
        }
    }
    for data in due {
        deliver(state, connection, data);
    }
    subscription_id(connection, topic)
}

fn unsubscribe(state: &mut State, connection: u64, topic: &str) {
    if let Some(topics) = state.subscriptions.get_mut(&connection) {
        topics.remove(topic);
    }
}

/// Keeps the message and sends it to every other connection subscribed to `topic`.
fn publish(
    state: &mut State,
    from: u64,
    topic: String,
    message: String,
    tag: Value,
    attestation: Value,
) {
    let published_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after 1970")
        .as_millis() as u64;
    let subscribed: Vec<u64> = state
        .subscriptions
        .iter()
        .filter(|(connection, topics)| **connection != from && topics.contains(&topic))
        .map(|(connection, _)| *connection)
        .collect();
    let kept = Kept {
        topic,
        message,
        published_at,
        tag,
        attestation,
        from,
        delivered: subscribed.iter().copied().collect(),
    };
    let data = kept_data(&kept);
    state.kept.push(kept);
    for connection in subscribed {
        deliver(state, connection, data.clone());
    }
}

/// The `data` of an `irn_subscription` for a kept message, as the core reads it
/// (`{topic, message, publishedAt, attestation}`), with its tag.
fn kept_data(kept: &Kept) -> Value {
    let mut data = json!({
        "topic": kept.topic,
        "message": kept.message,
        "publishedAt": kept.published_at,
        "tag": kept.tag,
    });
    if !kept.attestation.is_null() {
        data["attestation"] = kept.attestation.clone();
    }
    data
}

/// Makes an `irn_subscription` of `data` due to `connection`, after the answer to the request at
/// hand, as the relay acknowledges a subscribe or a publish before it delivers.
fn deliver(state: &mut State, connection: u64, data: Value) {
    state.next_request += 1;
    let topic = data["topic"].as_str().unwrap_or_default().to_owned();
    let request = json!({
        "id": state.next_request,
        "jsonrpc": "2.0",
        "method": "irn_subscription",
        "params": {"id": subscription_id(connection, &topic), "data": data},
    });
    state.due.push((connection, request));
}

fn send(state: &mut State, connection: u64, message: Value) {
    let text = message.to_string();
    if let Some(outbox) = state.outboxes.get(&connection) {
        let _ = outbox.send(Outgoing::Text(text.clone()));
    }
    state.frames.push(Frame { connection, text });
}

/// The phone wallet. A test serves it from a server on 127.0.0.1, with the file at an address the
/// page can `import()`. A page the test answers in the browser (`Fetch.fulfillRequest`) does not
/// do: Chrome closes such a page's WebSocket to the relay right after the TLS handshake. Once the
/// page's `main#phone` is there, the test drives `window.honistWalletConnect`:
///
/// - `start(file, projectId)` loads the file, creates `UniversalProvider` with
///   `telemetryEnabled: false` and storage in memory, and takes its sign client;
/// - `pair(uri)` pairs with a `wc:` address. The page approves the proposal that arrives with the
///   accounts `window.ethereum` gives for `eth_requestAccounts`, and the chains, methods, and
///   events of the proposal's required and optional namespaces together;
/// - each `session_request` goes to `window.ethereum.request({method, params})`, and the page
///   answers with its result, or its error as `{code, message}`;
/// - `end()` ends the session (`client.disconnect`, reason 6000); `drop()` closes the relay
///   connection with no word to the dapp.
///
/// Each step is a report `{kind, ...}`, kept in `honistWalletConnect.reports`: `started`,
/// `paired`, `proposal` (`id`, `metadata`, `requiredNamespaces`, `optionalNamespaces`), `approved`
/// (`topic`, `namespaces`), `request` (`id`, `topic`, `chainId`, `method`, `params`), `response`
/// (`id`, `result` or `error`), `session_delete` (`topic`), `ended`, `dropped`, and `error`
/// (`step`, `message`).
pub const WALLET_DOCUMENT: &str = r#"<!doctype html>
<html><head><meta charset="utf-8"><title>Test phone wallet</title></head><body>
<main id="phone"></main>
<script type="module">
const reports = [];
function report(kind, detail) {
  reports.push({ kind, ...detail });
}
function memoryStorage() {
  const items = new Map();
  return {
    async getKeys() { return [...items.keys()]; },
    async getEntries() { return [...items.entries()]; },
    async getItem(key) { return items.get(key); },
    async setItem(key, value) { items.set(key, value); },
    async removeItem(key) { items.delete(key); },
  };
}
function union(...lists) { return [...new Set(lists.flat().filter((item) => item !== undefined))]; }
function errorOf(error) {
  return { code: error?.code, message: String(error?.message ?? error) };
}
let client;
let topic;
async function approve(proposal) {
  const { id, params } = proposal;
  report("proposal", {
    id,
    metadata: params.proposer?.metadata,
    requiredNamespaces: params.requiredNamespaces,
    optionalNamespaces: params.optionalNamespaces,
  });
  const accounts = await window.ethereum.request({ method: "eth_requestAccounts" });
  const asked = {};
  for (const set of [params.requiredNamespaces ?? {}, params.optionalNamespaces ?? {}]) {
    for (const [key, namespace] of Object.entries(set)) {
      const had = asked[key] ?? {};
      asked[key] = {
        chains: union(had.chains ?? [], namespace.chains ?? []),
        methods: union(had.methods ?? [], namespace.methods ?? []),
        events: union(had.events ?? [], namespace.events ?? []),
      };
    }
  }
  const namespaces = {};
  for (const [key, namespace] of Object.entries(asked)) {
    namespaces[key] = {
      ...namespace,
      accounts: namespace.chains.flatMap((chain) => accounts.map((account) => `${chain}:${account}`)),
    };
  }
  const session = await client.approve({ id, namespaces });
  topic = session.topic;
  report("approved", { topic, namespaces });
}
async function answer(event) {
  const { id, topic: requestTopic, params } = event;
  const { method, params: requestParams } = params.request;
  report("request", { id, topic: requestTopic, chainId: params.chainId, method, params: requestParams });
  let response;
  try {
    const result = await window.ethereum.request({ method, params: requestParams });
    response = { id, jsonrpc: "2.0", result };
  } catch (error) {
    response = { id, jsonrpc: "2.0", error: errorOf(error) };
  }
  await client.respond({ topic: requestTopic, response });
  report("response", response);
}
function step(name, run) {
  return (...args) => run(...args).catch((error) => {
    report("error", { step: name, message: String(error?.message ?? error) });
    throw error;
  });
}
window.honistWalletConnect = {
  reports,
  start: step("start", async (file, projectId) => {
    await import(file);
    const { UniversalProvider } = globalThis["@walletconnect/universal-provider"];
    const provider = await UniversalProvider.init({
      projectId,
      telemetryEnabled: false,
      storage: memoryStorage(),
      metadata: { name: "Test phone wallet", description: "Test phone wallet", url: location.origin, icons: [] },
    });
    client = provider.client;
    client.on("session_proposal", (proposal) => approve(proposal).catch((error) =>
      report("error", { step: "approve", message: String(error?.message ?? error) })));
    client.on("session_request", (event) => answer(event).catch((error) =>
      report("error", { step: "respond", message: String(error?.message ?? error) })));
    client.on("session_delete", (event) => report("session_delete", { topic: event.topic }));
    report("started", {});
    return true;
  }),
  pair: step("pair", async (uri) => {
    await client.pair({ uri });
    report("paired", {});
    return true;
  }),
  end: step("end", async () => {
    await client.disconnect({ topic, reason: { code: 6000, message: "User disconnected." } });
    report("ended", { topic });
    return true;
  }),
  drop: step("drop", async () => {
    await client.core.relayer.transportClose();
    report("dropped", {});
    return true;
  }),
};
</script>
</body></html>
"#;
