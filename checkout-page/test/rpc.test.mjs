// The node batch: one request, answers put back in the order of the calls, any answer that is not
// a result fails the whole batch except the revert of a call marked `mayRevert`, and a request
// ends at the time limit. `fetch` is a stand-in that records the request and answers as the test
// says.

import assert from "node:assert/strict";
import { afterEach, test } from "node:test";

import { ANSWER_TIME_LIMIT_MILLISECONDS, EXECUTION_REVERTED, NodeError, Reverted, nodeBatch } from "../rpc.mjs";

const NODE = "https://node.example/rpc";
const CALLS = [
  { method: "eth_gasPrice", params: [] },
  { method: "eth_call", params: [{ to: "0x01", data: "0x02" }, "latest"] },
];
const HTTP_OK = 200;
const HTTP_SERVER_ERROR = 500;
const realFetch = globalThis.fetch;
const realTimeout = AbortSignal.timeout;
let sent = [];

function answering(status, body) {
  sent = [];
  globalThis.fetch = async (url, init) => {
    sent.push({ url, init });
    return { ok: status === HTTP_OK, status, json: async () => body };
  };
}

afterEach(() => {
  globalThis.fetch = realFetch;
  AbortSignal.timeout = realTimeout;
});

test("one POST carries every call, and the results come back in the calls' order", async () => {
  answering(HTTP_OK, [
    { jsonrpc: "2.0", id: 1, result: "0xbb" },
    { jsonrpc: "2.0", id: 0, result: "0xaa" },
  ]);
  assert.deepEqual(await nodeBatch(NODE, CALLS), ["0xaa", "0xbb"]);
  assert.equal(sent.length, 1);
  assert.equal(sent[0].url, NODE);
  assert.equal(sent[0].init.method, "POST");
  assert.equal(sent[0].init.credentials, "omit");
  assert.ok(sent[0].init.signal instanceof AbortSignal);
  assert.deepEqual(JSON.parse(sent[0].init.body), [
    { jsonrpc: "2.0", id: 0, method: "eth_gasPrice", params: [] },
    { jsonrpc: "2.0", id: 1, method: "eth_call", params: CALLS[1].params },
  ]);
});

test("a null result is an answer", async () => {
  answering(HTTP_OK, [
    { jsonrpc: "2.0", id: 0, result: null },
    { jsonrpc: "2.0", id: 1, result: "0x" },
  ]);
  assert.deepEqual(await nodeBatch(NODE, CALLS), [null, "0x"]);
});

for (const [why, status, body] of [
  ["an error answer", HTTP_OK, [{ id: 0, result: "0x" }, { id: 1, error: { code: 3, message: "execution reverted" } }]],
  ["an answer with no result", HTTP_OK, [{ id: 0, result: "0x" }, { id: 1 }]],
  ["a missing answer", HTTP_OK, [{ id: 0, result: "0x" }]],
  ["a repeated answer", HTTP_OK, [{ id: 0, result: "0x" }, { id: 0, result: "0x" }]],
  ["an answer to a call the page did not make", HTTP_OK, [{ id: 0, result: "0x" }, { id: 2, result: "0x" }]],
  ["an answer that is not a batch", HTTP_OK, { id: 0, result: "0x" }],
  ["a failed HTTP status", HTTP_SERVER_ERROR, []],
]) {
  test(`${why} fails the whole batch`, async () => {
    answering(status, body);
    await assert.rejects(nodeBatch(NODE, CALLS), NodeError);
  });
}

test("a request that never reaches the node fails the batch", async () => {
  globalThis.fetch = async () => {
    throw new TypeError("Failed to fetch");
  };
  await assert.rejects(nodeBatch(NODE, CALLS), NodeError);
});

test("a node that never answers fails the batch at the time limit", async () => {
  // AbortSignal.timeout runs on the runtime's own clock; the stand-in gives the page a signal the
  // test fires, and records the limit asked for.
  const limits = [];
  const timers = [];
  AbortSignal.timeout = (milliseconds) => {
    limits.push(milliseconds);
    const controller = new AbortController();
    timers.push(controller);
    return controller.signal;
  };
  globalThis.fetch = (url, init) =>
    new Promise((resolve, reject) => {
      init.signal.addEventListener("abort", () => reject(init.signal.reason));
    });
  const batch = nodeBatch(NODE, CALLS);
  assert.deepEqual(limits, [ANSWER_TIME_LIMIT_MILLISECONDS]);
  timers[0].abort(new DOMException("The operation timed out.", "TimeoutError"));
  await assert.rejects(batch, NodeError);
});

const MAY_REVERT = [CALLS[0], { ...CALLS[1], mayRevert: true }];
const reverted = (code) => ({ id: 1, error: { code, message: "execution reverted", data: "0x12345678" } });

test("a revert of a call that may revert stands in its place with its data and fails nothing", async () => {
  answering(HTTP_OK, [{ id: 0, result: "0xaa" }, reverted(EXECUTION_REVERTED)]);
  assert.deepEqual(await nodeBatch(NODE, MAY_REVERT), ["0xaa", new Reverted("0x12345678")]);
  // A revert with no data stands in as "0x".
  answering(HTTP_OK, [{ id: 0, result: "0xaa" }, { id: 1, error: { code: EXECUTION_REVERTED, message: "execution reverted" } }]);
  assert.deepEqual(await nodeBatch(NODE, MAY_REVERT), ["0xaa", new Reverted("0x")]);
  // The mark stays on the page's side: the node gets the call as it is.
  assert.deepEqual(JSON.parse(sent[0].init.body)[1], { jsonrpc: "2.0", id: 1, method: "eth_call", params: CALLS[1].params });
  answering(HTTP_OK, [{ id: 0, result: "0xaa" }, { id: 1, result: "0x" }]);
  assert.deepEqual(await nodeBatch(NODE, MAY_REVERT), ["0xaa", "0x"]);
});

for (const [why, calls, body] of [
  ["a revert of a call not marked", CALLS, [{ id: 0, result: "0x" }, reverted(EXECUTION_REVERTED)]],
  ["another error of a marked call", MAY_REVERT, [{ id: 0, result: "0x" }, reverted(-32000)]],
  ["a revert of the call next to a marked one", MAY_REVERT, [{ id: 0, error: { code: EXECUTION_REVERTED } }, { id: 1, result: "0x" }]],
]) {
  test(`${why} fails the whole batch`, async () => {
    answering(HTTP_OK, body);
    await assert.rejects(nodeBatch(NODE, calls), NodeError);
  });
}
