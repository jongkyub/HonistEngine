// Shows that the page script tests (link_page.test.js and payout_page.test.js) fail for a wrong
// version of the link page's script (checkout-page/link.mjs), of the WalletConnect module it
// imports (checkout-page/walletconnect.mjs), or of the payout page's inline script, one wrong
// version at a time. `just check-api-mutants` runs this script before the API's own
// wrong versions.
//
// Usage: node crates/honist-api/tests/pages/mutate.js [WORD...]
// With words, it runs only the wrong versions whose name holds one of them.
//
// The script copies the three scripts, the other modules the link page imports
// (checkout-page/wallets.mjs and qr.mjs), and this folder into target/page-mutants, in the repository's layout, and edits only the copy.
// One wrong version replaces one text of a page (the text must occur exactly once), runs the tests
// of the copy, and writes the page back. A wrong version is caught when at least one test fails; a
// wrong version that names a test is caught only when that test fails. Before the first one, the
// unchanged copy must pass. The exit status is 0 only when every wrong version is caught. Logs and
// results.tsv go to target/page-mutants.

"use strict";

const fs = require("node:fs");
const path = require("node:path");
const { spawnSync } = require("node:child_process");

const REPO = path.join(__dirname, "..", "..", "..", "..");
const WORK = path.join(REPO, "target", "page-mutants");
const COPY = path.join(WORK, "repo");
const LOG_DIR = path.join(WORK, "logs");
const TESTS = path.join("crates", "honist-api", "tests", "pages");
const PAGES = {
  link: path.join("checkout-page", "link.mjs"),
  payout: path.join("crates", "honist-api", "src", "payout_page", "page.html"),
  walletconnect: path.join("checkout-page", "walletconnect.mjs"),
};
// The two pages whose scripts each write the texts of ON_BOTH_PAGES in their own way.
const BOTH_PAGES = ["link", "payout"];
// The other files the link page's script imports, copied beside it.
const IMPORTED = ["wallets.mjs", "qr.mjs"].map((name) => path.join("checkout-page", name));
// One run of the page tests takes under a second.
const RUN_TIMEOUT_MS = 60 * 1000;
const FAILED_TEST = /^\s*not ok \d+ - (.+)$/gm;

// The texts each page writes in its own way, by page.
const TOKEN_LINE = { link: "  const inAddress = location.hash.slice(1);", payout: "  var token = location.hash.slice(1);" };
const SIGN_PARAMS = "params: [hexOf(built.message), address]";
const PROOF_FIELDS = {
  link: "      page: token,\n      address: address,\n      signature: signature",
  payout: "        page: token,\n        address: address,\n        signature: signature",
};
const NO_STORE = { link: '    cache: "no-store",\n', payout: '      cache: "no-store",\n' };
const SELECTED = { link: "const address = accounts[0];", payout: "var address = accounts[0];" };
const ENABLED_AGAIN = {
  link: "    for (const button of wallets.children) button.disabled = false;\n",
  payout: "      button.disabled = false;\n",
};
/** A wrong version that changes `text` (a string for both pages, or one per page) by `change`. */
const each = (text, change) =>
  Object.fromEntries(BOTH_PAGES.map((page) => {
    const old = typeof text === "string" ? text : text[page];
    return [page, [old, change(old)]];
  }));

// (what the wrong version gets wrong, and per page the text and its replacement) for each of the
// two pages.
const ON_BOTH_PAGES = [
  ["the proof posts the page's whole address as the page token (V51)",
    each(PROOF_FIELDS, (old) => old.replace("page: token", "page: location.href"))],
  ["the posts send cookies (V52)", each('credentials: "omit"', () => 'credentials: "include"')],
  ["the token loses its last character (V53)", each(TOKEN_LINE, (old) => old.replace("slice(1)", "slice(1, -1)"))],
  ["the wallet signs other text than the engine's message (V54)",
    each(SIGN_PARAMS, (old) => old.replace("hexOf(built.message)", 'hexOf(built.message + "\\n")'))],
  ["the script decodes the fragment and stops on a malformed escape",
    each(TOKEN_LINE, (old) => old.replace("location.hash.slice(1)", "decodeURIComponent(location.hash.slice(1))"))],
  ["the proof posts another account than the one the wallet selected",
    each(PROOF_FIELDS, (old) => old.replace("address: address", "address: accounts[accounts.length - 1]"))],
  ["the posts may be served from the cache", each(NO_STORE, () => "")],
  ["the posts name the page as their referrer", each('referrerPolicy: "no-referrer"', () => 'referrerPolicy: "origin"')],
  ["the wallet signs the message's UTF-16 code units, not its UTF-8 bytes",
    each("Array.from(new TextEncoder().encode(text))", () => 'text.split("").map(function (c) { return c.charCodeAt(0); })')],
  ["a byte under 0x10 loses its leading zero in the signed hex", each('b.toString(16).padStart(2, "0")', () => "b.toString(16)")],
  ["the page uses the wallet's last account, not its selected one",
    each(SELECTED, (old) => old.replace("accounts[0]", "accounts[accounts.length - 1]"))],
  ["the page asks for the accounts the wallet already shares, without asking to connect",
    each('method: "eth_requestAccounts"', () => 'method: "eth_accounts"')],
  ["a refusal leaves the button disabled", each(ENABLED_AGAIN, () => "")],
];

// (what the wrong version gets wrong, page, text, replacement, and the test that must fail for it,
// when one is named) for one page.
const ON_ONE_PAGE = [
  ["the message route gets the page's whole address as the page token", "link",
    "      page: token,\n      address: address,\n    });",
    "      page: location.href,\n      address: address,\n    });"],
  ["the message route gets the page's whole address as the page token", "payout",
    "{ page: token, address: address }", "{ page: location.href, address: address }"],
  ["the posts name another app than the page address's", "link",
    "      app_id: appId,\n      page: token,\n      address: address,\n    });",
    "      app_id: appId.toUpperCase(),\n      page: token,\n      address: address,\n    });"],
  ["the button stays on while the click's posts wait for the engine (P01)", "link",
    "  for (const button of wallets.children) button.disabled = true;\n", "",
    "the buttons are off from the click until the engine has answered each post"],
  // The link page takes its wallets from wallets.mjs and offers no wallet-app link.
  ["the page runs on with the token in its address and its navigation entry, so Base Account's file gets the token", "link",
    "    sessionStorage.setItem(TOKEN_ITEM, inAddress);\n    location.replace(location.pathname + location.search);\n    return null;\n",
    "    return inAddress;\n",
    "the script loads the page again without the fragment before it finds or asks any wallet, and keeps the token for its posts"],
  ["the page loads again without the fragment only after the script has asked the wallets", "link",
    "    location.replace(location.pathname + location.search);\n    return null;\n",
    "    queueMicrotask(() => location.replace(location.pathname + location.search));\n    return inAddress;\n",
    "the script loads the page again without the fragment before it finds or asks any wallet, and keeps the token for its posts"],
  ["the page loads again in a new history entry, which keeps the address with the token", "link",
    "    location.replace(location.pathname + location.search);\n    return null;\n",
    "    location.assign(location.pathname + location.search);\n    return null;\n",
    "the script loads the page again without the fragment before it finds or asks any wallet, and keeps the token for its posts"],
  ["the token stays in sessionStorage once the page loaded again", "link",
    "      sessionStorage.removeItem(TOKEN_ITEM);\n", "",
    "the script loads the page again without the fragment before it finds or asks any wallet, and keeps the token for its posts"],
  ["where sessionStorage throws, the fragment stays in the address", "link",
    '    history.replaceState(history.state, "", location.pathname + location.search);\n', "",
    "where sessionStorage throws, the script takes the fragment out of the address of its document, and keeps the token for its posts"],
  ["where sessionStorage throws, the fragment leaves the address only after the script has asked the wallets", "link",
    '    history.replaceState(history.state, "", location.pathname + location.search);\n',
    '    queueMicrotask(() => history.replaceState(history.state, "", location.pathname + location.search));\n',
    "where sessionStorage throws, the script takes the fragment out of the address of its document, and keeps the token for its posts"],
  ["only the first wallet that announces itself is offered", "link",
    "    ...found.map(({ name, provider }) => button(name, async () => provider)),",
    "    ...found.slice(0, 1).map(({ name, provider }) => button(name, async () => provider)),",
    "each wallet that announces itself gets a button beside Base Account, and only the one picked is asked"],
  ["a wallet-app link on the link page", "link",
    "    button(BASE_ACCOUNT_NAME, () => baseAccount({ appName: APP_NAME, chainId })),\n",
    "    button(BASE_ACCOUNT_NAME, () => baseAccount({ appName: APP_NAME, chainId })),\n"
      + '    Object.assign(document.createElement("a"), {\n'
      + '      href: `https://link.metamask.io/dapp/${location.host}${location.pathname}`,\n'
      + '      textContent: "Open in MetaMask",\n'
      + "    }),\n",
    "the link page offers buttons alone, and no wallet-app link"],
  ["no Base Account beside the wallets of the browser", "link",
    "    button(BASE_ACCOUNT_NAME, () => baseAccount({ appName: APP_NAME, chainId })),\n", "",
    "a browser with no wallet offers Base Account alone, and says so"],
  ["the posts carry the token in a request header too", "link",
    '    headers: { "content-type": "application/json" },',
    '    headers: { "content-type": "application/json", "x-link-page": token },',
    "the token leaves the page only in the bodies of its two posts: in no address, no header, and no wallet request"],
  // A phone wallet's address goes on only after the user's click on the page confirms it.
  ["a phone wallet's address goes to the engine without the user's click", "link",
    "      if (!(await ownerConfirms(address))) {", "      if (!(ownerConfirms(address), true)) {",
    "a phone wallet's address goes to the engine only after the user's click confirms it, and the page signs and posts the address it showed"],
  ["a phone wallet the user says is not theirs goes on to the engine", "link",
    "answer(OWNER_NO, false)", "answer(OWNER_NO, true)",
    "a phone wallet the user says is not theirs ends the connection, sends nothing to the engine, and leaves the page ready for another try"],
  ["the page asks about one phone account and signs and posts another", "link",
    "await ownerConfirms(address)", "await ownerConfirms(accounts.at(-1))",
    "a phone wallet's address goes to the engine only after the user's click confirms it, and the page signs and posts the address it showed"],
  ["a phone wallet the user says is not theirs keeps its connection", "link",
    "        await endWalletConnect();\n        throw new Error(NOT_MINE_TEXT);", "        throw new Error(NOT_MINE_TEXT);",
    "a phone wallet the user says is not theirs ends the connection, sends nothing to the engine, and leaves the page ready for another try"],
  ["a wallet that throws something other than an Error shows no reason (P14)", "link",
    "(error && error.message ? error.message : String(error))", "(error.message)",
    "a wallet that throws a string, an object, null, or a number shows a refusal"],
  // A phone wallet that changes its account after the page took it gets no request.
  ["a phone wallet's changed account not checked", "walletconnect",
    "      if (given !== null && !held.some((account) => account.toLowerCase() === given.toLowerCase())) {\n",
    "      if (false) {\n",
    "a phone wallet that changes its account after the user confirmed the address gets no signature request, and the page posts no proof"],
];

const MUTANTS = [
  ...ON_BOTH_PAGES.flatMap(([what, perPage]) =>
    Object.entries(perPage).map(([page, [old, replacement]]) => ({ name: `${page} page: ${what}`, page, old, replacement }))),
  ...ON_ONE_PAGE.map(([what, page, old, replacement, caughtBy]) =>
    ({ name: `${page} page: ${what}`, page, old, replacement, caughtBy })),
];

function copyScripts() {
  fs.rmSync(WORK, { recursive: true, force: true });
  fs.mkdirSync(LOG_DIR, { recursive: true });
  for (const file of [...Object.values(PAGES), ...IMPORTED]) {
    fs.mkdirSync(path.dirname(path.join(COPY, file)), { recursive: true });
    fs.copyFileSync(path.join(REPO, file), path.join(COPY, file));
  }
  fs.cpSync(path.join(REPO, TESTS), path.join(COPY, TESTS), { recursive: true });
}

/** Runs the copy's page tests: their exit status, the names of the failing tests, and the output. */
function runTests() {
  const files = fs.readdirSync(path.join(COPY, TESTS))
    .filter((name) => name.endsWith(".test.js"))
    .map((name) => path.join(TESTS, name));
  const run = spawnSync(process.execPath, ["--test", "--test-reporter=tap", ...files], {
    cwd: COPY,
    encoding: "utf8",
    timeout: RUN_TIMEOUT_MS,
  });
  const output = `${run.stdout}${run.stderr}`;
  const failed = [...output.matchAll(FAILED_TEST)].map((match) => match[1]);
  return { status: run.status, failed, output, error: run.error };
}

function main() {
  const started = Date.now();
  const words = process.argv.slice(2);
  const selected = MUTANTS.filter((m) => words.length === 0 || words.some((word) => m.name.includes(word)));
  if (selected.length === 0) {
    throw new Error(`no wrong version's name holds any of: ${words.join(", ")}`);
  }
  const originals = Object.fromEntries(
    Object.entries(PAGES).map(([page, file]) => [page, fs.readFileSync(path.join(REPO, file), "utf8")]));
  const names = new Set();
  for (const mutant of MUTANTS) {
    const count = originals[mutant.page].split(mutant.old).length - 1;
    if (count !== 1) {
      throw new Error(`${mutant.name}: its text occurs ${count} times in the ${mutant.page} page, not once`);
    }
    if (names.has(mutant.name)) {
      throw new Error(`two wrong versions are named ${mutant.name}`);
    }
    names.add(mutant.name);
  }

  copyScripts();
  const control = runTests();
  if (control.status !== 0) {
    throw new Error(`the unchanged copy fails its page tests:\n${control.output}`);
  }
  console.log(`control (unchanged): the page tests pass; ${selected.length} wrong versions to run`);

  const rows = [];
  const survivors = [];
  const problems = [];
  selected.forEach((mutant, at) => {
    const index = String(at + 1).padStart(2, "0");
    const file = path.join(COPY, PAGES[mutant.page]);
    let result;
    try {
      fs.writeFileSync(file, originals[mutant.page].replace(mutant.old, mutant.replacement));
      result = runTests();
    } finally {
      fs.writeFileSync(file, originals[mutant.page]);
    }
    if (fs.readFileSync(file, "utf8") !== originals[mutant.page]) {
      throw new Error(`restoring the ${mutant.page} page after ${mutant.name} left it changed`);
    }
    let outcome;
    if (result.error || (result.status !== 0 && result.failed.length === 0)) {
      outcome = "PROBLEM";
      problems.push(mutant.name);
    } else if (mutant.caughtBy ? result.failed.includes(mutant.caughtBy) : result.failed.length > 0) {
      outcome = "CAUGHT";
    } else {
      outcome = "NOT CAUGHT";
      survivors.push(mutant.name);
    }
    fs.writeFileSync(path.join(LOG_DIR, `${index}.log`),
      `=== ${mutant.name}\n--- ${JSON.stringify(mutant.old)} -> ${JSON.stringify(mutant.replacement)}\n${result.output}`);
    console.log(`${index} ${outcome.padEnd(10)} ${mutant.name} | ${result.failed.length} failing: ${result.failed.join("; ")}`);
    rows.push([index, mutant.name, PAGES[mutant.page], outcome, result.failed.length, result.failed.join("; ")].join("\t"));
  });

  fs.writeFileSync(path.join(WORK, "results.tsv"),
    ["#\twrong version\tfile\tresult\tfailing tests\tnames", ...rows].join("\n") + "\n");
  const caught = selected.length - survivors.length - problems.length;
  console.log(`\n${caught} of ${selected.length} wrong versions caught; took ${Math.round((Date.now() - started) / 1000)} s`);
  if (survivors.length > 0) {
    console.log(`NOT CAUGHT: ${survivors.join("; ")}`);
  }
  if (problems.length > 0) {
    console.log(`PROBLEM: ${problems.join("; ")}`);
  }
  process.exitCode = survivors.length > 0 || problems.length > 0 ? 1 : 0;
}

main();
