// The link page's script (`checkout-page/link.mjs`), run with stand-in wallets and a stand-in
// engine (harness.js): what it posts, what it asks the wallet, what it offers, and what it shows.

"use strict";

const test = require("node:test");
const assert = require("node:assert/strict");

const { loadLink, utf8Hex, steps } = require("./harness.js");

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
const BASE_ACCOUNT_BUTTON = "Connect Base Account and sign";
// The page's address holds the token only until the script loads, so the user goes back to the
// link the app gave them, not to this page.
const NO_WALLET_TEXT =
  "No wallet answers in this browser. Connect Base Account, or open the link the app gave you in a browser with your wallet.";
// Two wallets that announce themselves through EIP-6963, each with its own account.
const ANNOUNCED = [
  { uuid: "6a7c1c33-8f0e-4b8e-9c55-2c7d3f1f0a01", name: "First wallet", accounts: [OTHER_ACCOUNT], signature: "0x" + "1c".repeat(65) },
  { uuid: "6a7c1c33-8f0e-4b8e-9c55-2c7d3f1f0a02", name: "Second wallet", accounts: [ACCOUNT], signature: SIGNATURE },
];

/** The engine as the routes answer a page that works. */
function engine(path) {
  return path === MESSAGE_PATH
    ? { status: OK, body: { message: MESSAGE } }
    : { status: OK, body: { address: ACCOUNT } };
}

function open({ search = `?app_id=${APP_ID}`, hash = `#${TOKEN}`, answer = engine } = {}) {
  return loadLink({ search, hash, wallet: { accounts: [ACCOUNT, OTHER_ACCOUNT], signature: SIGNATURE }, answer });
}

const texts = (page) => page.buttons.map((button) => button.textContent);

test("a click posts the wallet's account and the engine's message, signed byte for byte", async () => {
  const page = await open();
  assert.deepEqual(texts(page), ["Connect Browser wallet and sign", BASE_ACCOUNT_BUTTON]);
  await page.buttons[0].click();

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

test("the script takes the fragment out of the address before it finds or asks any wallet, and keeps the token for its posts", async () => {
  const page = await open();
  assert.deepEqual(page.replaced, [{ address: `/v1/link-page?app_id=${APP_ID}`, callsBefore: 0, walletsAskedBefore: 0 }]);
  assert.equal(page.location.hash, "", "the fragment is still in the address");
  await page.buttons[0].click();
  assert.deepEqual(
    page.calls.filter((call) => call.to === "engine").map((call) => call.body.page),
    [TOKEN, TOKEN],
  );
});

test("the token leaves the page only in the bodies of its two posts: in no address, no header, and no wallet request", async () => {
  const page = await open();
  await page.buttons[0].click();
  const engineCalls = page.calls.filter((call) => call.to === "engine");
  assert.deepEqual(engineCalls.map((call) => call.body.page), [TOKEN, TOKEN]);
  for (const call of page.calls) {
    const { body, ...rest } = call;
    const sent = call.to === "engine" ? { ...rest, init: { ...call.init, body: undefined } } : call;
    assert.ok(!JSON.stringify(sent).includes(TOKEN), `the token outside a post's body: ${JSON.stringify(sent)}`);
  }
});

test("each wallet that announces itself gets a button beside Base Account, and only the one picked is asked", async () => {
  const page = await loadLink({ search: `?app_id=${APP_ID}`, hash: `#${TOKEN}`, announced: ANNOUNCED, answer: engine });
  assert.deepEqual(texts(page), ["Connect First wallet and sign", "Connect Second wallet and sign", BASE_ACCOUNT_BUTTON]);
  await page.buttons[1].click();

  const asked = page.calls.filter((call) => call.to === "wallet");
  assert.deepEqual(asked.map((call) => `${call.wallet} ${call.method}`), [
    `${ANNOUNCED[1].uuid} eth_requestAccounts`,
    `${ANNOUNCED[1].uuid} personal_sign`,
  ]);
  assert.deepEqual(page.calls.at(-1).body, { app_id: APP_ID, page: TOKEN, address: ACCOUNT, signature: SIGNATURE });
});

test("the link page offers buttons alone, and no wallet-app link", async () => {
  for (const wallet of [null, { accounts: [ACCOUNT], signature: SIGNATURE }]) {
    const page = await loadLink({ search: `?app_id=${APP_ID}`, hash: `#${TOKEN}`, wallet, answer: engine });
    assert.deepEqual([...new Set(page.created)], ["button"], JSON.stringify(wallet));
    assert.ok(page.buttons.every((button) => button.tag === "button"), JSON.stringify(wallet));
  }
});

test("a refusal shows the engine's message, asks the wallet for no signature, and lets the user try again", async () => {
  const page = await open({ answer: () => ({ status: NOT_FOUND, body: REFUSAL }) });
  await page.buttons[0].click();

  assert.deepEqual(steps(page.calls), ["wallet eth_requestAccounts", `post ${MESSAGE_PATH}`]);
  assert.equal(page.status.textContent, `Not done: ${REFUSAL.message}`);
  assert.ok(page.buttons.every((button) => !button.disabled), "a button stays off after a refusal");
});

test("a fragment the script cannot decode is posted as it is, and the engine's refusal shows", async () => {
  const fragment = "hl_%E0%A4%A";
  let page;
  await assert.doesNotReject(async () => {
    page = await open({ hash: `#${fragment}`, answer: () => ({ status: NOT_FOUND, body: REFUSAL }) });
  }, "the script stops on the fragment it cannot decode");
  await page.buttons[0].click();

  assert.deepEqual(page.calls[1].body, { app_id: APP_ID, page: fragment, address: ACCOUNT });
  assert.equal(page.status.textContent, `Not done: ${REFUSAL.message}`);
});

test("an address without its app id or its token shows a refusal and offers no click", async () => {
  for (const address of [{ search: "" }, { search: "?app=x" }, { hash: "" }, { hash: "#" }]) {
    const page = await open(address);
    assert.deepEqual(page.buttons, [], JSON.stringify(address));
    assert.match(page.status.textContent, /no app id or no page token/, JSON.stringify(address));
    assert.deepEqual(page.calls, []);
  }
});

test("a browser with no wallet offers Base Account alone, and says so", async () => {
  const page = await loadLink({ search: `?app_id=${APP_ID}`, hash: `#${TOKEN}` });
  assert.deepEqual(texts(page), [BASE_ACCOUNT_BUTTON]);
  assert.equal(page.status.textContent, NO_WALLET_TEXT);
  assert.deepEqual(page.calls, []);
});

test("the buttons are off from the click until the engine has answered each post", async () => {
  const seen = [];
  let page;
  page = await open({
    answer: (path) => {
      seen.push([path, page.buttons.map((button) => button.disabled)]);
      return engine(path);
    },
  });
  await page.buttons[0].click();

  assert.deepEqual(seen, [[MESSAGE_PATH, [true, true]], [PROOF_PATH, [true, true]]], "a second click could post again");
  assert.ok(page.buttons.every((button) => button.disabled), "a linked page offers no second click");
});

test("a wallet that throws a string, an object, null, or a number shows a refusal", async () => {
  for (const thrown of ["denied by the user", { code: 4001 }, null, 42]) {
    const wallet = {
      get accounts() {
        throw thrown;
      },
      signature: SIGNATURE,
    };
    const page = await loadLink({ search: `?app_id=${APP_ID}`, hash: `#${TOKEN}`, wallet });
    await page.buttons[0].click();

    assert.equal(page.status.textContent, `Not done: ${String(thrown)}`, JSON.stringify(thrown));
    assert.ok(page.buttons.every((button) => !button.disabled), JSON.stringify(thrown));
    assert.deepEqual(page.calls.filter((call) => call.to === "engine"), []);
  }
});
