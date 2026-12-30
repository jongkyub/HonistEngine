// Shows that the payout page's script tests (payout_page.test.js) fail for a wrong version of the
// page's inline script, one wrong version at a time. `just check-api-mutants` runs this script
// before the API's own wrong versions.
//
// Usage: node crates/honist-api/tests/pages/mutate.js [WORD...]
// With words, it runs only the wrong versions whose name holds one of them.
//
// The script copies the page and this folder into target/page-mutants, in the repository's layout,
// and edits only the copy. One wrong version replaces one text of the page (the text must occur
// exactly once), runs the tests of the copy, and writes the page back. A wrong version is caught
// when at least one test fails. Before the first one, the unchanged copy must pass. The exit status
// is 0 only when every wrong version is caught. Logs and results.tsv go to target/page-mutants.

"use strict";

const fs = require("node:fs");
const path = require("node:path");
const { spawnSync } = require("node:child_process");

const REPO = path.join(__dirname, "..", "..", "..", "..");
const WORK = path.join(REPO, "target", "page-mutants");
const COPY = path.join(WORK, "repo");
const LOG_DIR = path.join(WORK, "logs");
const TESTS = path.join("crates", "honist-api", "tests", "pages");
const PAGE = path.join("crates", "honist-api", "src", "payout_page", "page.html");
// One run of the page tests takes under a second.
const RUN_TIMEOUT_MS = 60 * 1000;
const FAILED_TEST = /^\s*not ok \d+ - (.+)$/gm;

const TOKEN_LINE = "var token = location.hash.slice(1);";
const PROOF_FIELDS = "        page: token,\n        address: address,\n        signature: signature";
const SELECTED = "var address = accounts[0];";

// (what the wrong version gets wrong, the page's text, and its replacement).
const MUTANTS = [
  ["the proof posts the page's whole address as the page token (V51)",
    PROOF_FIELDS, PROOF_FIELDS.replace("page: token", "page: location.href")],
  ["the posts send cookies (V52)", 'credentials: "omit"', 'credentials: "include"'],
  ["the token loses its last character (V53)", TOKEN_LINE, TOKEN_LINE.replace("slice(1)", "slice(1, -1)")],
  ["the wallet signs other text than the engine's message (V54)",
    "params: [hexOf(built.message), address]", 'params: [hexOf(built.message + "\\n"), address]'],
  ["the script decodes the fragment and stops on a malformed escape",
    TOKEN_LINE, TOKEN_LINE.replace("location.hash.slice(1)", "decodeURIComponent(location.hash.slice(1))")],
  ["the proof posts another account than the one the wallet selected",
    PROOF_FIELDS, PROOF_FIELDS.replace("address: address", "address: accounts[accounts.length - 1]")],
  ["the posts may be served from the cache", '      cache: "no-store",\n', ""],
  ["the posts name the page as their referrer", 'referrerPolicy: "no-referrer"', 'referrerPolicy: "origin"'],
  ["the wallet signs the message's UTF-16 code units, not its UTF-8 bytes",
    "Array.from(new TextEncoder().encode(text))", 'text.split("").map(function (c) { return c.charCodeAt(0); })'],
  ["a byte under 0x10 loses its leading zero in the signed hex", 'b.toString(16).padStart(2, "0")', "b.toString(16)"],
  ["the page uses the wallet's last account, not its selected one",
    SELECTED, SELECTED.replace("accounts[0]", "accounts[accounts.length - 1]")],
  ["the page asks for the accounts the wallet already shares, without asking to connect",
    'method: "eth_requestAccounts"', 'method: "eth_accounts"'],
  ["a refusal leaves the button disabled", "      button.disabled = false;\n", ""],
  ["the message route gets the page's whole address as the page token",
    "{ page: token, address: address }", "{ page: location.href, address: address }"],
].map(([name, old, replacement]) => ({ name, old, replacement }));

function copyPage() {
  fs.rmSync(WORK, { recursive: true, force: true });
  fs.mkdirSync(LOG_DIR, { recursive: true });
  fs.mkdirSync(path.dirname(path.join(COPY, PAGE)), { recursive: true });
  fs.copyFileSync(path.join(REPO, PAGE), path.join(COPY, PAGE));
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
  const original = fs.readFileSync(path.join(REPO, PAGE), "utf8");
  const names = new Set();
  for (const mutant of MUTANTS) {
    const count = original.split(mutant.old).length - 1;
    if (count !== 1) {
      throw new Error(`${mutant.name}: its text occurs ${count} times in the page, not once`);
    }
    if (names.has(mutant.name)) {
      throw new Error(`two wrong versions are named ${mutant.name}`);
    }
    names.add(mutant.name);
  }

  copyPage();
  const control = runTests();
  if (control.status !== 0) {
    throw new Error(`the unchanged copy fails its page tests:\n${control.output}`);
  }
  console.log(`control (unchanged): the page tests pass; ${selected.length} wrong versions to run`);

  const file = path.join(COPY, PAGE);
  const rows = [];
  const survivors = [];
  const problems = [];
  selected.forEach((mutant, at) => {
    const index = String(at + 1).padStart(2, "0");
    let result;
    try {
      fs.writeFileSync(file, original.replace(mutant.old, mutant.replacement));
      result = runTests();
    } finally {
      fs.writeFileSync(file, original);
    }
    if (fs.readFileSync(file, "utf8") !== original) {
      throw new Error(`restoring the page after ${mutant.name} left it changed`);
    }
    let outcome;
    if (result.error || (result.status !== 0 && result.failed.length === 0)) {
      outcome = "PROBLEM";
      problems.push(mutant.name);
    } else if (result.failed.length > 0) {
      outcome = "CAUGHT";
    } else {
      outcome = "NOT CAUGHT";
      survivors.push(mutant.name);
    }
    fs.writeFileSync(path.join(LOG_DIR, `${index}.log`),
      `=== ${mutant.name}\n--- ${JSON.stringify(mutant.old)} -> ${JSON.stringify(mutant.replacement)}\n${result.output}`);
    console.log(`${index} ${outcome.padEnd(10)} ${mutant.name} | ${result.failed.length} failing: ${result.failed.join("; ")}`);
    rows.push([index, mutant.name, outcome, result.failed.length, result.failed.join("; ")].join("\t"));
  });

  fs.writeFileSync(path.join(WORK, "results.tsv"),
    ["#\twrong version\tresult\tfailing tests\tnames", ...rows].join("\n") + "\n");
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
