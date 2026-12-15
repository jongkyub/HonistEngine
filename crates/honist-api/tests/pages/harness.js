// Runs the script of one of the engine's pages as a browser runs it once the page has loaded: the
// payout page's inline script in a context of Node's vm module, and the link page's module
// (`checkout-page/link.mjs`) by `import()`, with the browser's globals stood in. A stand-in wallet
// answers the script's wallet calls, a stand-in fetch answers its posts with the engine's replies
// the test chooses, and both write what the script asked of them into one list, in the order it
// asked.

"use strict";

const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const { pathToFileURL } = require("node:url");

const SOURCE = path.join(__dirname, "..", "..", "src");
const PAGE_FILES = {
  payout: path.join(SOURCE, "payout_page", "page.html"),
};
const LINK_MODULE = path.join(__dirname, "..", "..", "..", "..", "checkout-page", "link.mjs");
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

/** A stand-in element: its text, `hidden`, `disabled`, `children`, and its click listeners. */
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
 * Loads the link page at an address whose query is `search` and whose fragment is `hash`, with
 * `chainId` as the chain the engine writes into the page, and runs its module.
 *
 * `wallet` is `{ accounts, signature }`, what the stand-in wallet at `window.ethereum` shares and
 * signs with, or null for none. `announced` lists the wallets that announce themselves through
 * EIP-6963, each `{ uuid, name, accounts, signature }`. `answer(path, body)` gives the engine's
 * reply to a post of `body` to `path`, as `{ status, body }`.
 *
 * Returns the page's elements, the list of calls, the tags of the elements the script created,
 * and the addresses `history.replaceState` was given, each with the calls made before it and the
 * times the script had asked the wallets to announce themselves (EIP-6963) before it.
 */
async function loadLink({ search = "", hash = "", chainId = "84532", wallet = null, announced = [], answer = () => ({ status: OK, body: {} }) }) {
  const calls = [];
  const created = [];
  const replaced = [];
  let walletsAsked = 0;
  const elements = {
    wallets: standInElement("div"),
    message: Object.assign(standInElement("pre"), { hidden: true }),
    status: standInElement("p"),
    link: Object.assign(standInElement("main"), { dataset: { chainId } }),
  };
  const location = { pathname: LINK_PATH, search, hash };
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
  Object.assign(globalThis, {
    window,
    location,
    document: {
      getElementById: (id) => elements[id],
      createElement: (tag) => {
        created.push(tag);
        return standInElement(tag);
      },
    },
    history: {
      state: null,
      replaceState(state, unused, address) {
        replaced.push({ address, callsBefore: calls.length, walletsAskedBefore: walletsAsked });
        const at = address.indexOf("#");
        location.hash = at < 0 ? "" : address.slice(at);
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
  return {
    ...elements,
    calls,
    created,
    replaced,
    location,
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
