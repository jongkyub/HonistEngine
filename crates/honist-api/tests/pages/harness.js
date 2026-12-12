// Runs the inline script of one of the engine's pages in a context of Node's vm module, as a
// browser runs it once the page has loaded. A stand-in wallet answers the script's wallet calls,
// a stand-in fetch answers its posts with the engine's replies the test chooses, and both write
// what the script asked of them into one list, in the order it asked.

"use strict";

const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

const SOURCE = path.join(__dirname, "..", "..", "src");
const PAGE_FILES = {
  link: path.join(SOURCE, "link_page", "page.html"),
  payout: path.join(SOURCE, "payout_page", "page.html"),
};
const OK = 200;
const LAST_SUCCESS = 299;

/** The one inline script of the `page` ("link" or "payout") page. */
function inlineScript(page) {
  const parts = fs.readFileSync(PAGE_FILES[page], "utf8").split("<script>");
  if (parts.length !== 2) {
    throw new Error(`the ${page} page holds ${parts.length - 1} inline scripts, not one`);
  }
  return parts[1].split("</script>")[0];
}

/**
 * Loads the `page` page at an address whose query is `search` and whose fragment is `hash`, and
 * runs its script.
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

/** The hex of `text`'s UTF-8 bytes, as personal_sign takes a message. */
function utf8Hex(text) {
  return "0x" + Buffer.from(text, "utf8").toString("hex");
}

/** What a list of calls asked, one line per call, for comparing the order of calls. */
function steps(calls) {
  return calls.map((call) => (call.to === "wallet" ? `wallet ${call.method}` : `post ${call.path}`));
}

module.exports = { load, utf8Hex, steps };
