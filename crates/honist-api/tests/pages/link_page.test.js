// The link page's script, run with a stand-in wallet and a stand-in engine (harness.js): what it
// posts, what it asks the wallet, and what it shows.

"use strict";

const test = require("node:test");
const assert = require("node:assert/strict");

const { load, utf8Hex, steps } = require("./harness.js");

const MESSAGE_PATH = "/v1/link-page/message";
const PROOF_PATH = "/v1/link-page/proof";
const APP_ID = "01939e0c-7a2b-7c3d-8e4f-5a6b7c8d9e0f";
const TOKEN = "hl_" + "0123456789abcdef".repeat(4);
// The wallet's selected account comes first. Both are EIP-55 test vectors.
const ACCOUNT = "0x52908400098527886E0F7030069857D2E4169EE7";
const OTHER_ACCOUNT = "0xde709f2102306220921060314715629080e2fb77";
const SIGNATURE = "0x" + "1b".repeat(65);
// A byte under 0x10 (the line feeds) and characters of two, three, and four UTF-8 bytes, so a
// hex of anything but the message's UTF-8 bytes shows.
const MESSAGE =
  `engine.example wants you to sign in with your Ethereum account:\n${ACCOUNT}\n\n` +
  `Link this wallet to your user account in the app ${APP_ID}. Café ☕ 🙂\n\nNonce: 0f1e2d3c`;
const REFUSAL = { code: "page_unavailable", message: "this link page does not exist, was used, or expired" };
const NOT_FOUND = 404;
const OK = 200;

/** The engine as the routes answer a page that works. */
function engine(path) {
  return path === MESSAGE_PATH
    ? { status: OK, body: { message: MESSAGE } }
    : { status: OK, body: { address: ACCOUNT } };
}

function open({ search = `?app_id=${APP_ID}`, hash = `#${TOKEN}`, answer = engine } = {}) {
  return load("link", { search, hash, wallet: { accounts: [ACCOUNT, OTHER_ACCOUNT], signature: SIGNATURE }, answer });
}

test("a click posts the wallet's account and the engine's message, signed byte for byte", async () => {
  const page = open();
  await page.click();

  assert.deepEqual(steps(page.calls), [
    "wallet eth_requestAccounts",
    `post ${MESSAGE_PATH}`,
    "wallet personal_sign",
    `post ${PROOF_PATH}`,
  ]);
  const [, built, signing, proven] = page.calls;
  assert.deepEqual(built.body, { app_id: APP_ID, page: TOKEN, address: ACCOUNT });
  assert.deepEqual(signing.params, [utf8Hex(MESSAGE), ACCOUNT], "the wallet signs the engine's message");
  assert.deepEqual(proven.body, { app_id: APP_ID, page: TOKEN, address: ACCOUNT, signature: SIGNATURE });
  for (const post of [built, proven]) {
    assert.equal(post.init.method, "POST");
    assert.equal(post.init.credentials, "omit", "the post sends no cookie");
    assert.equal(post.init.referrerPolicy, "no-referrer", "the post names no page as its referrer");
    assert.equal(post.init.cache, "no-store", "the post is not cached");
  }
  assert.equal(page.message.textContent, MESSAGE);
  assert.equal(page.message.hidden, false);
  assert.ok(page.status.textContent.startsWith(`Done: ${ACCOUNT} `), page.status.textContent);
});

test("a refusal shows the engine's message, asks the wallet for no signature, and lets the user try again", async () => {
  const page = open({ answer: () => ({ status: NOT_FOUND, body: REFUSAL }) });
  await page.click();

  assert.deepEqual(steps(page.calls), ["wallet eth_requestAccounts", `post ${MESSAGE_PATH}`]);
  assert.equal(page.status.textContent, `Not done: ${REFUSAL.message}`);
  assert.equal(page.button.disabled, false);
});

test("a fragment the script cannot decode is posted as it is, and the engine's refusal shows", async () => {
  const fragment = "hl_%E0%A4%A";
  let page;
  assert.doesNotThrow(() => {
    page = open({ hash: `#${fragment}`, answer: () => ({ status: NOT_FOUND, body: REFUSAL }) });
  }, "the script stops on the fragment before it installs its click handler");
  await page.click();

  assert.deepEqual(page.calls[1].body, { app_id: APP_ID, page: fragment, address: ACCOUNT });
  assert.equal(page.status.textContent, `Not done: ${REFUSAL.message}`);
});

test("an address without its app id or its token shows a refusal and offers no click", () => {
  for (const address of [{ search: "" }, { search: "?app=x" }, { hash: "" }, { hash: "#" }]) {
    const page = open(address);
    assert.equal(page.clickable, false, JSON.stringify(address));
    assert.equal(page.button.disabled, true, JSON.stringify(address));
    assert.match(page.status.textContent, /no app id or no page token/, JSON.stringify(address));
    assert.deepEqual(page.calls, []);
  }
});

test("a browser with no wallet shows a refusal and offers no click", () => {
  const page = load("link", { search: `?app_id=${APP_ID}`, hash: `#${TOKEN}` });
  assert.equal(page.clickable, false);
  assert.equal(page.button.disabled, true);
  assert.match(page.status.textContent, /No wallet/);
});

test("the button is off from the click until the engine has answered each post", async () => {
  const seen = [];
  let page;
  page = open({
    answer: (path) => {
      seen.push([path, page.button.disabled]);
      return engine(path);
    },
  });
  await page.click();

  assert.deepEqual(seen, [[MESSAGE_PATH, true], [PROOF_PATH, true]], "a second click could post again");
  assert.equal(page.button.disabled, true, "a linked page offers no second click");
});

test("a wallet that throws a string, an object, null, or a number shows a refusal", async () => {
  for (const thrown of ["denied by the user", { code: 4001 }, null, 42]) {
    const wallet = {
      get accounts() {
        throw thrown;
      },
      signature: SIGNATURE,
    };
    const page = load("link", { search: `?app_id=${APP_ID}`, hash: `#${TOKEN}`, wallet });
    await page.click();

    assert.equal(page.status.textContent, `Not done: ${String(thrown)}`, JSON.stringify(thrown));
    assert.equal(page.button.disabled, false, JSON.stringify(thrown));
    assert.deepEqual(page.calls.filter((call) => call.to === "engine"), []);
  }
});
