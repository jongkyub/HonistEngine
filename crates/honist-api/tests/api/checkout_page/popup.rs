//! Base Account's window, played by the test. The pinned SDK file opens
//! `https://keys.coinbase.com/connect?...` with `window.open` and takes messages only from that
//! origin, so the browser answers that address itself (`browser`) with `POPUP_DOCUMENT`, a page
//! that speaks the SDK's popup protocol: it posts `PopupLoaded` to `window.opener`, answers the
//! handshake, and decrypts each request (ECDH P-256 to AES-GCM 256). It hands every message it
//! receives to the test through a DevTools binding, and every request on to the Rust side, which
//! asks `TestWallet` (`answer`) and gives the reply the window encrypts and posts back.
//!
//! `PAGE_SCRIPT` runs in the page before its own scripts: it reports each policy violation and each
//! `window.open`, can make the first calls of `window.open` return null as a popup blocker does,
//! and can leave a chain in the SDK's stored state before the SDK loads.

use serde_json::{Value, json};
use url::Url;

use super::wallet::TestWallet;

/// The address the SDK opens its window at, up to its query.
pub const POPUP_ADDRESS: &str = "https://keys.coinbase.com/connect?";
/// The binding the window reports through, and the one the page's script reports through.
pub const POPUP_BINDING: &str = "honistPopup";
pub const PAGE_BINDING: &str = "honistPage";
/// The id `TestWallet` records for the requests that reach Base Account's window.
pub const BASE_ACCOUNT_WALLET: &str = "base-account";
/// Where the SDK keeps its connection, in the page origin's localStorage.
pub const SDK_STORE: &str = "base-acc-sdk.store";

/// What Base Account's window answers, and what the page's script does.
#[derive(Clone, Debug)]
pub struct BaseAccount {
    /// The chains the window names in its answer to `wallet_connect` (`data.chains`), each with
    /// the test's anvil as its node.
    pub chains: Vec<u64>,
    /// `data.capabilities` of the window's answer to `wallet_connect`, which the SDK answers
    /// `wallet_getCapabilities` from.
    pub capabilities: Value,
    /// How many of the page's first `window.open` calls return null.
    pub blocked_opens: usize,
    /// The chain the SDK's stored state names when the page loads, when set.
    pub stored_chain: Option<u64>,
}

/// One page's Base Account: the setup and the node the window names for each chain.
pub struct Popup {
    pub setup: BaseAccount,
    pub node: Url,
}

impl Popup {
    /// The window's reply to a decrypted request `action`, `{method, params}`, as the SDK reads
    /// it: the wallet's answer as `result.value`, or its error as `result.error`, and, for
    /// `wallet_connect`, the chains and capabilities as `data`.
    pub async fn answer(&self, wallet: &TestWallet, action: &Value) -> Value {
        let method = action["method"].as_str().unwrap_or_default();
        let params = action.get("params").cloned().unwrap_or_else(|| json!([]));
        match wallet.answer(BASE_ACCOUNT_WALLET, method, params).await {
            Ok(value) if method == "wallet_connect" => {
                let chains: serde_json::Map<String, Value> = self
                    .setup
                    .chains
                    .iter()
                    .map(|chain| (chain.to_string(), json!(self.node.as_str())))
                    .collect();
                json!({
                    "result": {"value": value},
                    "data": {"chains": chains, "capabilities": self.setup.capabilities},
                })
            }
            Ok(value) => json!({"result": {"value": value}}),
            Err(error) => json!({"result": {"error": error.json()}}),
        }
    }

    /// The script the page runs before its own: `PAGE_SCRIPT` with this setup.
    pub fn page_script(&self) -> String {
        let store = self.setup.stored_chain.map_or(
            Value::Null,
            |chain| json!({"state": {"account": {"chain": {"id": chain}}}, "version": 0}),
        );
        PAGE_SCRIPT
            .replace("PAGE_BINDING", PAGE_BINDING)
            .replace("BLOCKED_OPENS", &self.setup.blocked_opens.to_string())
            .replace("SDK_STORE", &json!(SDK_STORE).to_string())
            .replace("STORED_STATE", &store.to_string())
    }
}

/// Reports to the test: each `securitypolicyviolation` in the document, the dialog of Base
/// Account's file included, as `{violation}`; each `window.open` as `{open}`, its address. The
/// first `BLOCKED_OPENS` calls of `window.open` return null. A stored state, when not null, goes
/// into the SDK's store before any script of the page runs.
const PAGE_SCRIPT: &str = r#"(() => {
  const report = (record) => window.PAGE_BINDING(JSON.stringify(record));
  document.addEventListener("securitypolicyviolation", (event) => report({ violation: {
    directive: event.effectiveDirective,
    blocked: event.blockedURI,
    sample: event.sample,
    source: event.sourceFile,
    line: event.lineNumber,
  } }), true);
  let blocked = BLOCKED_OPENS;
  const open = window.open;
  window.open = function (...args) {
    report({ open: String(args[0]) });
    if (blocked > 0) {
      blocked -= 1;
      return null;
    }
    return open.apply(this, args);
  };
  const stored = STORED_STATE;
  if (stored !== null) localStorage.setItem(SDK_STORE, JSON.stringify(stored));
})();"#;

/// The document the browser answers Base Account's window address with: `POPUP_DOCUMENT`.
pub fn popup_document() -> String {
    POPUP_DOCUMENT.replace("POPUP_BINDING", POPUP_BINDING)
}

/// Base Account's window. It reports `{loaded}` with whether it has a `window.opener` and its
/// address, then posts `PopupLoaded`, and `PopupUnload` when it closes; then each message from its opener: the SDK's configuration
/// as `{config}`, a handshake as `{handshake}`, which it answers with an empty result, and each
/// encrypted request, decrypted, as `{request}`, which waits for `honistPopupAnswer` and posts
/// that reply encrypted. Its key pair lives in its origin's localStorage, so a second window of
/// the same browser context reads what the SDK encrypted for the first. The icon link keeps the
/// browser from asking keys.coinbase.com for one.
const POPUP_DOCUMENT: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<link rel="icon" href="data:,">
<title>Test Base Account window</title>
</head>
<body>
<script>
(() => {
  const say = (record) => window.POPUP_BINDING(JSON.stringify(record));
  const hex = (bytes) => [...new Uint8Array(bytes)].map((byte) => byte.toString(16).padStart(2, "0")).join("");
  const unhex = (text) => new Uint8Array(text.match(/../g).map((pair) => parseInt(pair, 16)));
  const ECDH = { name: "ECDH", namedCurve: "P-256" };
  const AES = { name: "AES-GCM", length: 256 };
  const IV_BYTES = 12;
  const KEY_ITEM = "honist-test-key";
  const own = (async () => {
    const saved = localStorage.getItem(KEY_ITEM);
    if (saved !== null) {
      const { secret, sender } = JSON.parse(saved);
      return { privateKey: await crypto.subtle.importKey("pkcs8", unhex(secret), ECDH, true, ["deriveKey"]), sender };
    }
    const pair = await crypto.subtle.generateKey(ECDH, true, ["deriveKey"]);
    const secret = hex(await crypto.subtle.exportKey("pkcs8", pair.privateKey));
    const sender = hex(await crypto.subtle.exportKey("spki", pair.publicKey));
    localStorage.setItem(KEY_ITEM, JSON.stringify({ secret, sender }));
    return { privateKey: pair.privateKey, sender };
  })();
  const shared = new Map();
  const sharedWith = async (peer) => {
    if (!shared.has(peer)) {
      const { privateKey } = await own;
      const key = await crypto.subtle.importKey("spki", unhex(peer), ECDH, true, []);
      shared.set(peer, await crypto.subtle.deriveKey({ name: "ECDH", public: key }, privateKey, AES, false, ["encrypt", "decrypt"]));
    }
    return shared.get(peer);
  };
  const answers = new Map();
  window.honistPopupAnswer = (id, content) => answers.get(id)?.(content);
  const reply = async (event, content) => {
    const iv = crypto.getRandomValues(new Uint8Array(IV_BYTES));
    const key = await sharedWith(event.data.sender);
    const cipherText = await crypto.subtle.encrypt({ name: "AES-GCM", iv }, key, new TextEncoder().encode(JSON.stringify(content)));
    const { sender } = await own;
    event.source.postMessage({ requestId: event.data.id, sender, content: { encrypted: { iv, cipherText } }, timestamp: new Date() }, event.origin);
  };
  window.addEventListener("message", async (event) => {
    const message = event.data;
    if (message?.requestId !== undefined && message?.data !== undefined) {
      say({ config: message.data, origin: event.origin });
    } else if (message?.content?.handshake !== undefined) {
      say({ handshake: message.content.handshake, origin: event.origin });
      await reply(event, { result: { value: null } });
    } else if (message?.content?.encrypted !== undefined) {
      const { iv, cipherText } = message.content.encrypted;
      const key = await sharedWith(message.sender);
      const plain = JSON.parse(new TextDecoder().decode(await crypto.subtle.decrypt({ name: "AES-GCM", iv }, key, cipherText)));
      const content = await new Promise((resolve) => {
        answers.set(message.id, resolve);
        say({ request: { id: message.id, action: plain.action, chainId: plain.chainId }, origin: event.origin });
      });
      answers.delete(message.id);
      await reply(event, content);
    } else {
      say({ other: message ?? null, origin: event.origin });
    }
  });
  say({ loaded: { opener: window.opener !== null, href: location.href } });
  // Base Account's own window tells the SDK when it closes.
  window.addEventListener("beforeunload", () =>
    window.opener?.postMessage({ event: "PopupUnload", id: crypto.randomUUID() }, "*"));
  window.opener?.postMessage({ event: "PopupLoaded", id: crypto.randomUUID() }, "*");
})();
</script>
</body>
</html>
"#;
