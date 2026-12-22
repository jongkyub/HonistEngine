// Runs the script of one of the engine's pages as a browser runs it once the page has loaded: the
// payout page's inline script in a context of Node's vm module, and the link page's module
// (`checkout-page/link.mjs`) by `import()`, with the browser's globals stood in. A stand-in wallet
// answers the script's wallet calls, a stand-in fetch answers its posts with the engine's replies
// the test chooses, and both write what the script asked of them into one list, in the order it
// asked.

"use strict";

const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const vm = require("node:vm");
const { pathToFileURL } = require("node:url");

const SOURCE = path.join(__dirname, "..", "..", "src");
const PAGE_FILES = {
  payout: path.join(SOURCE, "payout_page", "page.html"),
};
const CHECKOUT_PAGE = path.join(__dirname, "..", "..", "..", "..", "checkout-page");
// The link page's module and the modules it imports, copied beside a stand-in for WalletConnect's
// file (`vendor/walletconnect.js`), which sets the file's global to the phone stand-in of the
// test that runs (`globalThis.honistPhone`).
const LINK_FILES = ["link.mjs", "wallets.mjs", "walletconnect.mjs", "qr.mjs"];
const LINK_COPY = fs.mkdtempSync(path.join(os.tmpdir(), "link-page-"));
process.on("exit", () => fs.rmSync(LINK_COPY, { recursive: true, force: true }));
for (const name of LINK_FILES) {
  fs.copyFileSync(path.join(CHECKOUT_PAGE, name), path.join(LINK_COPY, name));
}
fs.mkdirSync(path.join(LINK_COPY, "vendor"));
fs.writeFileSync(
  path.join(LINK_COPY, "vendor", "walletconnect.js"),
  'globalThis["@walletconnect/universal-provider"] = { UniversalProvider: globalThis.honistPhone.UniversalProvider };\n',
);
const LINK_MODULE = path.join(LINK_COPY, "link.mjs");
// A WalletConnect project ID, which turns WalletConnect on in the page.
const PROJECT_ID = "0123456789abcdef0123456789abcdef";
const PHONE_TOPIC = "a".repeat(64);
const PHONE_URI = "wc:" + "b".repeat(64) + "@2?relay-protocol=irn&symKey=" + "c".repeat(64);
const LINK_PATH = "/v1/link-page";
const ANNOUNCE = "eip6963:announceProvider";
const REQUEST = "eip6963:requestProvider";
const OK = 200;
const LAST_SUCCESS = 299;

/** The one inline script of the `page` ("payout") page. */
function inlineScript(page) {
  const parts = fs.readFileSync(PAGE_FILES[page], "utf8").split("<script>");
  if (parts.length !== 2) {
    throw new Error(`the ${page} page holds ${parts.length - 1} inline scripts, not one`);
  }
  return parts[1].split("</script>")[0];
}

/**
 * Loads the `page` page ("payout") at an address whose query is `search` and whose fragment is
 * `hash`, and runs its script.
 *
 * `wallet` is `{ accounts, signature }`, what the stand-in wallet shares and signs with, or null
 * for a browser with no wallet. `answer(path, body)` gives the engine's reply to a post of `body`
 * to `path`, as `{ status, body }`.
 *
 * Returns the page's three elements, the list of calls, and `click()`, which runs the click
 * handler the script installed and resolves once the handler is done.
 */
function load(page, { search = "", hash = "", wallet = null, answer = () => ({ status: OK, body: {} }) }) {
  const calls = [];
  let onClick = null;
  const button = {
    disabled: false,
    addEventListener(type, listener) {
      if (type === "click") {
        onClick = listener;
      }
    },
  };
  const message = { textContent: "", hidden: true };
  const status = { textContent: "" };
  const elements = { sign: button, message, status };
  const ethereum = wallet && {
    async request({ method, params }) {
      // As JSON, the form in which a wallet gets them, and as values of this realm, which
      // node:assert compares with the test's own.
      calls.push({ to: "wallet", method, params: params === undefined ? undefined : JSON.parse(JSON.stringify(params)) });
      if (method === "eth_requestAccounts") {
        return wallet.accounts;
      }
      if (method === "personal_sign") {
        return wallet.signature;
      }
      throw new Error(`the stand-in wallet has no ${method}`);
    },
  };
  const context = {
    location: { search, hash },
    document: { getElementById: (id) => elements[id] },
    window: ethereum ? { ethereum } : {},
    async fetch(url, init) {
      const body = JSON.parse(init.body);
      calls.push({ to: "engine", path: url, init, body });
      const reply = answer(url, body);
      return {
        ok: reply.status >= OK && reply.status <= LAST_SUCCESS,
        status: reply.status,
        json: async () => reply.body,
      };
    },
    URLSearchParams,
    TextEncoder,
  };
  vm.runInNewContext(inlineScript(page), context);
  return {
    button,
    message,
    status,
    calls,
    get clickable() {
      return onClick !== null;
    },
    async click() {
      if (onClick === null) {
        throw new Error("the script installed no click handler");
      }
      await onClick();
    },
  };
}

/** A stand-in EIP-1193 provider named `id` that shares `wallet.accounts` and signs with
 * `wallet.signature`, and writes each request into `calls`. */
function standInProvider(id, wallet, calls) {
  return {
    async request({ method, params }) {
      calls.push({ to: "wallet", wallet: id, method, params: params === undefined ? undefined : JSON.parse(JSON.stringify(params)) });
      if (method === "eth_requestAccounts") {
        return wallet.accounts;
      }
      if (method === "personal_sign") {
        return wallet.signature;
      }
      throw new Error(`the stand-in wallet has no ${method}`);
    },
  };
}

/** A stand-in element: its text, `hidden`, `disabled`, `children`, and its click listeners; it
 * takes attributes and drops them. */
function standInElement(tag) {
  const listeners = [];
  return {
    tag,
    type: "",
    textContent: "",
    hidden: false,
    disabled: false,
    children: [],
    dataset: {},
    replaceChildren(...children) {
      this.children = children;
    },
    append(...children) {
      this.children.push(...children);
    },
    setAttribute() {},
    addEventListener(type, listener) {
      if (type === "click") {
        listeners.push(listener);
      }
    },
    async click() {
      await Promise.all(listeners.map((listener) => listener()));
    },
  };
}

let linkLoads = 0;

/**
 * A stand-in for WalletConnect's file and the phone wallet behind it, with the shapes of
 * `@walletconnect/universal-provider` 2.26.1 that `walletconnect.mjs` uses. The module sets up one
 * provider per process, so the provider reads the phone of the test that runs
 * (`globalThis.honistPhone`) at each call.
 *
 * `wallet` is `{ accounts, signature }`: the accounts the phone approves the session with and the
 * signature it answers `personal_sign` with. Each request over the session goes into `calls` as
 * the wallet "phone". The phone records each end of its pairing or session in `ended`;
 * `approve()` approves the pairing that waits, `uri` is the address the page showed, and
 * `session` is the session it approved, whose accounts a test can change.
 */
function standInPhone(wallet, calls) {
  const phone = { ended: [], uri: null, approve: null };
  phone.UniversalProvider = {
    async init() {
      const listeners = new Map();
      const clientListeners = new Map();
      const sessions = new Map();
      const add = (map, name, listener) => map.set(name, new Set([...(map.get(name) ?? []), listener]));
      const emit = (map, name, value) => [...(map.get(name) ?? [])].forEach((listener) => listener(value));
      const current = () => globalThis.honistPhone;
      const provider = {
        session: undefined,
        on: (name, listener) => add(listeners, name, listener),
        removeListener: (name, listener) => listeners.get(name)?.delete(listener),
        client: {
          on: (name, listener) => add(clientListeners, name, listener),
          removeListener: (name, listener) => clientListeners.get(name)?.delete(listener),
          session: {
            get(topic) {
              if (!sessions.has(topic)) throw new Error(`No matching key. session topic doesn't exist: ${topic}`);
              return sessions.get(topic);
            },
          },
          async request({ request }) {
            return current().request(request);
          },
        },
        async connect(options) {
          const { chains, methods } = options.optionalNamespaces.eip155;
          const answering = current();
          await new Promise((resolve) => {
            answering.approve = resolve;
            answering.uri = PHONE_URI;
            emit(listeners, "display_uri", PHONE_URI);
          });
          const accounts = answering.accounts.map((account) => `${chains[0]}:${account}`);
          provider.session = { topic: PHONE_TOPIC, namespaces: { eip155: { accounts, methods, events: [] } } };
          sessions.set(PHONE_TOPIC, provider.session);
          answering.session = provider.session;
          return provider.session;
        },
        async cleanupPendingPairings(options) {
          current().ended.push({ pairings: options });
        },
        async disconnect() {
          const topic = provider.session?.topic ?? null;
          current().ended.push({ disconnect: topic });
          sessions.delete(topic);
          provider.session = undefined;
          emit(clientListeners, "session_delete", { id: 1, topic });
        },
      };
      return provider;
    },
  };
  phone.accounts = wallet.accounts;
  phone.request = standInProvider("phone", wallet, calls).request;
  return phone;
}

/** A stand-in for the tab's sessionStorage: its items in `items`, or, when `blocked`, a storage
 * whose every call throws, as a browser that refuses the page storage does. */
function standInStorage(blocked) {
  const items = new Map();
  const refuse = () => {
    throw new Error("the browser refuses this page storage");
  };
  return {
    items,
    getItem: (key) => (blocked ? refuse() : (items.get(key) ?? null)),
    setItem: (key, value) => (blocked ? refuse() : void items.set(key, String(value))),
    removeItem: (key) => (blocked ? refuse() : void items.delete(key)),
  };
}

/**
 * Loads the link page at an address whose query is `search` and whose fragment is `hash`, with
 * `chainId` as the chain the engine writes into the page, and runs its module. With `phone`, the
 * engine writes a WalletConnect project ID into the page, and a stand-in phone wallet
 * (`standInPhone`) answers through WalletConnect. A call of
 * `location.replace` loads a new document at the address it names, with this tab's
 * sessionStorage, as a browser does, and runs the module again in it.
 *
 * `wallet` is `{ accounts, signature }`, what the stand-in wallet at `window.ethereum` shares and
 * signs with, or null for none. `announced` lists the wallets that announce themselves through
 * EIP-6963, each `{ uuid, name, accounts, signature }`. `answer(path, body)` gives the engine's
 * reply to a post of `body` to `path`, as `{ status, body }`. `storageBlocked` makes every call of
 * sessionStorage throw. `phone` is `{ accounts, signature }` for the stand-in phone wallet, or
 * null for WalletConnect off.
 *
 * Returns the elements of the last document, the list of calls, the tags of the elements the
 * script created, the addresses `history.replaceState` and `location.replace` were given (`replaced`
 * and `loaded`), each with the calls made before it and the times the script had asked the wallets
 * to announce themselves (EIP-6963) before it, the addresses `location.assign` was given
 * (`assigned`), the last document's address, the tab's
 * sessionStorage, and the stand-in phone (`phone`), when there is one.
 */
async function loadLink({
  search = "",
  hash = "",
  chainId = "84532",
  wallet = null,
  announced = [],
  answer = () => ({ status: OK, body: {} }),
  storageBlocked = false,
  phone = null,
}) {
  const calls = [];
  const phoneStandIn = phone && standInPhone(phone, calls);
  globalThis.honistPhone = phoneStandIn;
  const created = [];
  const replaced = [];
  const loaded = [];
  const assigned = [];
  const sessionStorage = standInStorage(storageBlocked);
  let walletsAsked = 0;
  let elements = null;
  let location = null;
  let address = { search, hash };
  while (address !== null) {
    elements = {
      wallets: standInElement("div"),
      pairing: Object.assign(standInElement("div"), { hidden: true }),
      message: Object.assign(standInElement("pre"), { hidden: true }),
      status: standInElement("p"),
      link: Object.assign(standInElement("main"), {
        dataset: phone ? { chainId, walletconnect: PROJECT_ID } : { chainId },
      }),
    };
    let next = null;
    location = {
      pathname: LINK_PATH,
      ...address,
      replace(to) {
        loaded.push({ address: to, callsBefore: calls.length, walletsAskedBefore: walletsAsked });
        const url = new URL(to, "https://engine.example");
        next = { search: url.search, hash: url.hash };
      },
      // Loads the address as `replace` does, but in a new history entry, which keeps the address
      // with the token in the tab's history.
      assign(to) {
        assigned.push(to);
        const url = new URL(to, "https://engine.example");
        next = { search: url.search, hash: url.hash };
      },
    };
    const window = new EventTarget();
    if (wallet) {
      window.ethereum = standInProvider("window.ethereum", wallet, calls);
    }
    window.addEventListener(REQUEST, () => {
      walletsAsked += 1;
      for (const { uuid, name, ...shared } of announced) {
        const provider = standInProvider(uuid, shared, calls);
        window.dispatchEvent(new CustomEvent(ANNOUNCE, { detail: { info: { uuid, name }, provider } }));
      }
    });
    const shownElements = elements;
    const shownLocation = location;
    Object.assign(globalThis, {
      window,
      location,
      sessionStorage,
      document: {
        getElementById: (id) => shownElements[id],
        createElement: (tag) => {
          created.push(tag);
          return standInElement(tag);
        },
        // The QR code's SVG elements.
        createElementNS: (namespace, tag) => standInElement(tag),
      },
      history: {
        state: null,
        replaceState(state, unused, to) {
          replaced.push({ address: to, callsBefore: calls.length, walletsAskedBefore: walletsAsked });
          const at = to.indexOf("#");
          shownLocation.hash = at < 0 ? "" : to.slice(at);
        },
      },
      async fetch(url, init) {
        const body = JSON.parse(init.body);
        calls.push({ to: "engine", path: url, init, body });
        const reply = answer(url, body);
        return {
          ok: reply.status >= OK && reply.status <= LAST_SUCCESS,
          status: reply.status,
          json: async () => reply.body,
        };
      },
    });
    linkLoads += 1;
    await import(`${pathToFileURL(LINK_MODULE).href}?load=${linkLoads}`);
    address = next;
  }
  return {
    ...elements,
    calls,
    created,
    replaced,
    loaded,
    assigned,
    location,
    sessionStorage,
    phone: phoneStandIn,
    get buttons() {
      return elements.wallets.children;
    },
  };
}

/** The hex of `text`'s UTF-8 bytes, as personal_sign takes a message. */
function utf8Hex(text) {
  return "0x" + Buffer.from(text, "utf8").toString("hex");
}

/** What a list of calls asked, one line per call, for comparing the order of calls. */
function steps(calls) {
  return calls.map((call) => (call.to === "wallet" ? `wallet ${call.method}` : `post ${call.path}`));
}

module.exports = { load, loadLink, utf8Hex, steps };
