// The page's decisions with a stand-in wallet, engine, node, and clock: which way it pays for each
// capability answer and error of EIP-5792, EIP-2612, and EIP-1193, the checks before each request
// that spends and what stands in a payment's way, the receiver check each payment carries and the
// page's window on it, the time left to confirm, the waits after a request, and which wallet
// requests the page may send for an order.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import {
  AbiError,
  CHECKOUT_ERRORS,
  approveData,
  parseChainId,
  payData,
  payWithPermitData,
  quantity,
  reads as readCalls,
  selector,
} from "../abi.mjs";
import {
  APPROVAL_POLL_MILLISECONDS,
  APPROVAL_WAIT_MILLISECONDS,
  ApprovalFailed,
  ApprovalMissing,
  CHAIN_UNANSWERED,
  CONFIRM_MARGIN_SECONDS,
  MaybeSent,
  ON_CHAIN,
  PAYMENT_REVERTS,
  RECEIVER_CHECK_LIFETIME_SECONDS,
  RECEIVER_CHECK_WINDOW,
  RequestRefused,
  SIGNING_KEY_ROTATED,
  Stopped,
  allowedRequest,
  atomicReady,
  batchRequest,
  callsCheckout,
  checkCalls,
  checkedWallet,
  confirmEnd,
  failureWatch,
  obstacle,
  paidOnChain,
  parseOrder,
  parseReceiver,
  payOrder,
  paymentCalls,
  secondsLeft,
  spendCheck,
  splitSignature,
  timeLeftText,
  timeUp,
  waitForApproval,
  walletAppLinks,
} from "../checkout.mjs";
import { domainSeparator, permitTypedData } from "../eip712.mjs";
import { NodeError, Reverted } from "../rpc.mjs";

const vectors = JSON.parse(readFileSync(new URL("../../test-vectors/checkout.json", import.meta.url)));
const pageVectors = JSON.parse(readFileSync(new URL("../../test-vectors/checkout-page.json", import.meta.url)));
const signed = vectors.orders[0];
const PAYER = pageVectors.payer.toLowerCase();
const CHAIN = "0x14a34";
const ZERO_ADDRESS = `0x${"0".repeat(40)}`;

const engineAnswer = (changes = {}) => ({
  id: "018f3a2c-7b1e-7000-8000-000000000001",
  terms: {
    order_id: signed.order_id,
    token: signed.token,
    amount: signed.amount,
    receiver: signed.receiver,
    deadline: signed.deadline,
  },
  signature: signed.signature,
  checkout_contract: vectors.domain.verifying_contract,
  chain_id: vectors.domain.chain_id,
  token_decimals: 6,
  app_name: "Sword shop",
  kind: "purchase",
  status: "waiting",
  pay_cutoff_seconds: "0",
  node: "https://node.example/",
  ...changes,
});
const order = parseOrder(engineAnswer());
const terms = {
  orderId: order.orderId,
  token: order.token,
  amount: order.amount,
  receiver: order.receiver,
  deadline: order.deadline,
};

// 65 bytes r || s || v, with v 27.
const SIGNATURE_65 = `0x${"11".repeat(32)}${"22".repeat(32)}1b`;
const PERMIT = { v: 27n, r: `0x${"11".repeat(32)}`, s: `0x${"22".repeat(32)}` };
const TOKEN_NAME = "USDC";
const TOKEN_VERSION = "2";
const SEPARATOR = domainSeparator({
  name: TOKEN_NAME,
  version: TOKEN_VERSION,
  chainId: order.chainId,
  verifyingContract: order.token,
});
/** The seconds from the newest block of `readsOk` to the order's deadline: time to confirm a
 * request is left at a check's read (`timeUp`), and the deadline has not come. */
const DEADLINE_AFTER_BLOCK_SECONDS = 60n;
const readsOk = {
  paidBy: ZERO_ADDRESS,
  paused: false,
  payerBlacklisted: false,
  receiverBlacklisted: false,
  checkoutBlacklisted: false,
  retired: false,
  balance: order.amount,
  blockTime: order.deadline - DEADLINE_AFTER_BLOCK_SECONDS,
  allowance: 0n,
  nonce: 3n,
  name: TOKEN_NAME,
  version: TOKEN_VERSION,
  separator: SEPARATOR,
  revert: null,
};
const domainDiffers = { ...readsOk, separator: `0x${"cd".repeat(32)}` };

const walletError = (code) => Object.assign(new Error(`wallet error ${code}`), { code });
/** An error a wallet gives with no code at all. */
const NO_CODE = new Error("wallet error with no code");
/** The errors after a request that sends that the review saw: EIP-1193's disconnected, JSON-RPC's
 * internal error, and an error with no code. */
const ERRORS_AFTER_A_SEND = [walletError(4900), walletError(-32603), NO_CODE];

/** A promise that never settles: a wallet or a clock that never answers. */
const never = () => new Promise(() => {});
/** A time limit that has already run out. */
const timeIsUp = async () => null;
const PENDING = "still pending";
/** `promise`, or PENDING when it has not settled once every pending microtask has run. With
 * stand-ins that answer at once, a promise still pending then waits for ever, so a test reads
 * PENDING instead of running into the test runner's own time limit. */
const settledNow = (promise) =>
  Promise.race([promise, new Promise((resolve) => setImmediate(() => resolve(PENDING)))]);

/** A wallet error that is a plain object with a code, as Base Account's SDK gives its errors,
 * as an answer of `standInWallet`. */
const plainError = (code) => ({ thrown: { code, message: `plain wallet error ${code}` } });

/** A wallet that answers each method by `answers` (a value, an error to throw, a `plainError`, or
 * a promise to answer with once it settles) and records every request in `log`. */
function standInWallet(log, answers) {
  return {
    request: async (method, params) => {
      log.push({ method, params });
      const answer = answers[method];
      if (answer instanceof Error) throw answer;
      if (answer?.thrown !== undefined) throw answer.thrown;
      return answer;
    },
  };
}

/** The receiver check of the vectors for the order (`amount_one_at_deadline`), which the vectors'
 * page calls carry. */
const vectorCheck = vectors.receiver_checks.find((check) => check.name === pageVectors.calls[0].receiver_check);
const RECEIVER_CHECK = { checkedAt: BigInt(vectorCheck.checked_at), signature: vectorCheck.signature };

const CHECK = "check";

/** The browser's two clocks when the node answers, in milliseconds: 5 seconds of the monotonic
 * clock, and 2026-12-13 00:00:00 UTC on the wall clock. The stand-ins below read them as now. */
const READ_AT = { monotonic: 5_000, wall: 1_765_584_000_000 };
/** The window `standInCheck` gives every check: the receiver check's 120 seconds from the newest
 * block of `readsOk`, read at READ_AT, so 114 seconds are left to confirm at READ_AT. */
const TIME_ENOUGH_WINDOW = { end: readsOk.blockTime + 120n, blockTime: readsOk.blockTime, readAt: READ_AT };

/** A check that builds the request it guards with the receiver check `checks(n)` of its n-th
 * engine answer (from 0), records itself in `log` with that request, and answers by `verdict`:
 * the reads to return, or a Stopped to throw. */
function standInCheck(log, verdict, checks = () => RECEIVER_CHECK) {
  let answers = 0;
  return async (build = null) => {
    const receiverCheck = checks(answers);
    answers += 1;
    const request = build === null ? null : build(receiverCheck);
    log.push({ method: CHECK, params: request });
    const answer = verdict(request);
    if (answer instanceof Error) throw answer;
    return { reads: answer, request, window: TIME_ENOUGH_WINDOW };
  };
}

const SENT = "0xfeed";
const answersWith = (changes) => ({
  wallet_getCapabilities: { [CHAIN]: { atomic: { status: "supported" } } },
  wallet_sendCalls: { id: "0x01" },
  eth_signTypedData_v4: SIGNATURE_65,
  eth_sendTransaction: SENT,
  ...changes,
});

async function pay({
  answers = {},
  reads = readsOk,
  verdict = () => reads,
  checks,
  approval = async () => {},
  wallet = standInWallet,
  timeLimit = never,
  start,
} = {}) {
  const log = [];
  const approvals = [];
  const result = await payOrder({
    order,
    payer: PAYER,
    wallet: wallet(log, answersWith(answers)),
    check: standInCheck(log, verdict, checks),
    waitForApproval: async (hash) => {
      approvals.push(hash);
      await approval(hash);
    },
    timeLimit,
    now: () => READ_AT,
    start,
  }).catch((error) => ({ error }));
  return { result, requests: log, approvals };
}

const send = (to, data) => ({ method: "eth_sendTransaction", params: [{ from: PAYER, to, data }] });
const capabilities = { method: "wallet_getCapabilities", params: [PAYER, [CHAIN]] };
const batch = { method: "wallet_sendCalls", params: [batchRequest(order, PAYER, RECEIVER_CHECK)] };
const permitSignature = (nonce = readsOk.nonce) => ({
  method: "eth_signTypedData_v4",
  params: [
    PAYER,
    JSON.stringify(
      permitTypedData({
        name: TOKEN_NAME,
        version: TOKEN_VERSION,
        chainId: order.chainId,
        token: order.token,
        owner: PAYER,
        spender: order.checkout,
        value: order.amount,
        nonce,
        deadline: order.deadline,
      }),
    ),
  ],
});
const payWithPermit = send(order.checkout, payWithPermitData(terms, order.signature, RECEIVER_CHECK, PERMIT));
const approve = send(order.token, approveData(order.checkout, order.amount));
const payCall = send(order.checkout, payData(terms, order.signature, RECEIVER_CHECK));
const checkBefore = (request = null) => ({ method: CHECK, params: request });
const click = [checkBefore(), capabilities];

test("the batch request carries the exact approval and the payment, atomically, with no ETH", () => {
  assert.deepEqual(batchRequest(order, PAYER, RECEIVER_CHECK), {
    version: "2.0.0",
    chainId: CHAIN,
    from: PAYER,
    atomicRequired: true,
    calls: [
      { to: order.token, data: pageVectors.calls[0].approve },
      { to: order.checkout, data: pageVectors.calls[0].pay },
    ],
  });
});

for (const status of ["supported", "ready"]) {
  test(`atomic ${status} pays by one batch, checked right before it`, async () => {
    const answers = { wallet_getCapabilities: { [CHAIN]: { atomic: { status } } } };
    const { result, requests } = await pay({ answers });
    assert.equal(result.method, "batch");
    assert.deepEqual(requests, [...click, checkBefore(batch), batch]);
  });
}

test("atomic listed for every chain under 0x0 pays by one batch", async () => {
  const { result } = await pay({ answers: { wallet_getCapabilities: { "0x0": { atomic: { status: "supported" } } } } });
  assert.equal(result.method, "batch");
});

test("atomic supported: true, Base Account's form, pays by one batch, checked right before it", async () => {
  const { result, requests } = await pay({ answers: { wallet_getCapabilities: { [CHAIN]: { atomic: { supported: true } } } } });
  assert.equal(result.method, "batch");
  assert.deepEqual(requests, [...click, checkBefore(batch), batch]);
});

test("atomic counts in either form for the order's chain or 0x0 only, and supported only as true", () => {
  assert.equal(atomicReady({ "0x0": { atomic: { supported: true } } }, CHAIN), true);
  for (const capabilities of [
    { "0x2105": { atomic: { supported: true } } },
    { "0x1": { atomic: { supported: true } }, [CHAIN]: {} },
    { [CHAIN]: { atomic: { supported: false } } },
    { [CHAIN]: { atomic: { supported: "true" } } },
    { [CHAIN]: { atomic: { supported: 1 } } },
    { [CHAIN]: { atomicBatch: { supported: true } } },
    { [CHAIN]: { atomic: {} } },
  ]) {
    assert.equal(atomicReady(capabilities, CHAIN), false, JSON.stringify(capabilities));
  }
});

test("the chain's own entry wins over 0x0, in any letter case", () => {
  assert.equal(atomicReady({ "0x14A34": { atomic: { status: "supported" } } }, CHAIN), true);
  assert.equal(
    atomicReady({ "0x0": { atomic: { status: "supported" } }, [CHAIN]: { atomic: { status: "unsupported" } } }, CHAIN),
    false,
  );
  assert.equal(atomicReady({ "0x2105": { atomic: { status: "supported" } } }, CHAIN), false);
  assert.equal(atomicReady(null, CHAIN), false);
});

const permitTail = [permitSignature(), checkBefore(payWithPermit), payWithPermit];
const toPermit = [
  ["the capability is unsupported", { wallet_getCapabilities: { [CHAIN]: { atomic: { status: "unsupported" } } } }],
  ["the capability is missing", { wallet_getCapabilities: { [CHAIN]: {} } }],
  ["the chain is missing", { wallet_getCapabilities: {} }],
  ["wallet_getCapabilities is unsupported (4200)", { wallet_getCapabilities: walletError(4200) }],
  ["wallet_getCapabilities does not exist (-32601)", { wallet_getCapabilities: walletError(-32601) }],
  // walletconnect.mjs gives a phone wallet's refusal of wallet_getCapabilities WalletConnect's code.
  ["a phone wallet refused wallet_getCapabilities (5000)", { wallet_getCapabilities: walletError(5000) }],
];
for (const [why, answers] of toPermit) {
  test(`${why}: the page pays by permit, checked right before payWithPermit`, async () => {
    const { result, requests } = await pay({ answers });
    assert.equal(result.method, "permit");
    assert.deepEqual(requests, [...click, ...permitTail]);
  });
}

test("a capabilities request with no answer within the time limit leads to permit", async () => {
  const paid = await settledNow(pay({ answers: { wallet_getCapabilities: never() }, timeLimit: timeIsUp }));
  assert.notEqual(paid, PENDING, "the payment still waits for the capabilities answer");
  assert.equal(paid.result.method, "permit");
  assert.deepEqual(paid.requests, [...click, ...permitTail]);
});

// The errors of EIP-5792's table that say the wallet did not take the batch.
for (const [code, why] of [
  [5700, "the wallet does not support a capability the request needs"],
  [5710, "the wallet does not support the chain"],
  [5740, "the batch is too large for the wallet"],
  [5750, "the user declined the account upgrade"],
  [5760, "the wallet cannot run the batch atomically"],
  [-32602, "the wallet cannot parse the request"],
]) {
  test(`wallet_sendCalls failing with ${code} (${why}) leads to permit`, async () => {
    const { result, requests } = await pay({ answers: { wallet_sendCalls: walletError(code) } });
    assert.equal(result.method, "permit");
    assert.deepEqual(requests, [...click, checkBefore(batch), batch, ...permitTail]);
  });
}

// Any other error but the user's rejection may follow a batch the wallet sent: 5720 names a batch
// the wallet already holds, and 4100 is not listed among the batch's refusals.
for (const error of [...ERRORS_AFTER_A_SEND, walletError(5720), walletError(4100)]) {
  test(`wallet_sendCalls failing with ${error.message} may have sent the batch, and asks for no permit`, async () => {
    const { result, requests } = await pay({ answers: { wallet_sendCalls: error } });
    assert.ok(result.error instanceof MaybeSent, String(result.error));
    assert.equal(result.error.cause, error);
    assert.deepEqual(requests, [...click, checkBefore(batch), batch]);
  });
}

const unsupported = { wallet_getCapabilities: { [CHAIN]: { atomic: { status: "unsupported" } } } };
const approvalTail = [checkBefore(approve), approve, checkBefore(payCall), payCall];

test("the permit is signed over the domain and nonce of the newest check", async () => {
  // The batch's check reads nonce 7 and the token's domain under another version; the click's
  // check read nonce 3 and version 2.
  const newer = { ...readsOk, nonce: 7n, version: "3" };
  newer.separator = domainSeparator({ name: TOKEN_NAME, version: "3", chainId: order.chainId, verifyingContract: order.token });
  const verdict = (request) => (request === null ? readsOk : newer);
  const { result, requests } = await pay({ answers: { wallet_sendCalls: walletError(5760) }, verdict });
  assert.equal(result.method, "permit");
  const typed = JSON.parse(requests.find((request) => request.method === "eth_signTypedData_v4").params[1]);
  assert.equal(typed.message.nonce, "7");
  assert.equal(typed.domain.version, "3");
});

test("each payment request carries the check of the engine's answer fetched right before it", async () => {
  // The engine's n-th answer (from 0) holds a check dated n seconds after the vectors' check.
  const checks = (index) => ({ checkedAt: RECEIVER_CHECK.checkedAt + BigInt(index), signature: RECEIVER_CHECK.signature });
  // The pay click's check is answer 0; the batch's, payWithPermit's, and the approval's are 1; pay's is 2.
  const batchWay = await pay({ checks });
  assert.deepEqual(batchWay.requests.at(-1).params, [batchRequest(order, PAYER, checks(1))]);
  const permitWay = await pay({ answers: unsupported, checks });
  assert.equal(permitWay.requests.at(-1).params[0].data, payWithPermitData(terms, order.signature, checks(1), PERMIT));
  const approvalWay = await pay({ answers: unsupported, reads: domainDiffers, checks });
  assert.equal(approvalWay.requests.at(-1).params[0].data, payData(terms, order.signature, checks(2)));
  assert.notEqual(checks(1).checkedAt, checks(2).checkedAt);
});

test("a domain that differs from the token's leads to exact approval, checked before each request", async () => {
  const { result, requests, approvals } = await pay({ answers: unsupported, reads: domainDiffers });
  assert.equal(result.method, "approval");
  assert.deepEqual(requests, [...click, ...approvalTail]);
  assert.deepEqual(approvals, [SENT]);
});

for (const [bytes, signature] of [
  [67, `${SIGNATURE_65}0000`],
  [64, `${SIGNATURE_65.slice(0, -4)}1b`],
]) {
  test(`a ${bytes}-byte permit signature leads to exact approval`, async () => {
    const { result, requests } = await pay({ answers: { ...unsupported, eth_signTypedData_v4: signature } });
    assert.equal(result.method, "approval");
    assert.deepEqual(requests, [...click, permitSignature(), ...approvalTail]);
  });
}

test("an answer to the permit signature that is no 65-byte signature leads to exact approval", async () => {
  for (const signature of [null, undefined, "", "0x", "signed", 65, {}, [SIGNATURE_65], `${SIGNATURE_65.slice(0, -2)}1d`]) {
    const { result, requests } = await pay({ answers: { ...unsupported, eth_signTypedData_v4: signature } });
    assert.equal(result.method, "approval", JSON.stringify(signature));
    assert.deepEqual(requests, [...click, permitSignature(), ...approvalTail], JSON.stringify(signature));
  }
});

// The errors the review saw wallets give at the permit signature: invalid params, an internal
// error, disconnected, and a code no standard lists; then the two codes of a method the wallet
// does not know.
for (const code of [-32602, -32603, 4900, 5101, 4200, -32601]) {
  test(`a permit signature that fails with ${code} leads to exact approval`, async () => {
    const { result, requests, approvals } = await pay({ answers: { ...unsupported, eth_signTypedData_v4: walletError(code) } });
    assert.equal(result.method, "approval");
    assert.deepEqual(requests, [...click, permitSignature(), ...approvalTail]);
    assert.deepEqual(approvals, [SENT]);
  });
}

test("a payWithPermit the node's run shows reverting leads to exact approval", async () => {
  const verdict = (request) =>
    request?.params?.[0]?.data === payWithPermit.params[0].data ? new Stopped(PAYMENT_REVERTS) : readsOk;
  const { result, requests } = await pay({ answers: unsupported, verdict });
  assert.equal(result.method, "approval");
  assert.deepEqual(requests, [...click, permitSignature(), checkBefore(payWithPermit), ...approvalTail]);
});

/** Revert data of the checkout contract's error `signature`, with one word of arguments. */
const revertOf = (signature) => `${selector(signature)}${"00".repeat(32)}`;

for (const signature of CHECKOUT_ERRORS) {
  const name = signature.split("(")[0];
  const goesOn = name === "PermitFailed";
  test(`a payWithPermit the node's run shows reverting with the checkout's ${name} ${goesOn ? "leads to exact approval" : "stops with no approval request"}`, async () => {
    const reason = name === "ReceiverCheckOutsideWindow" ? RECEIVER_CHECK_WINDOW : PAYMENT_REVERTS;
    const verdict = (request) =>
      request?.params?.[0]?.data === payWithPermit.params[0].data ? new Stopped(reason, name) : readsOk;
    const { result, requests } = await pay({ answers: unsupported, verdict });
    if (goesOn) {
      assert.equal(result.method, "approval");
      assert.deepEqual(requests, [...click, permitSignature(), checkBefore(payWithPermit), ...approvalTail]);
    } else {
      assert.equal(result.error.reason, reason);
      assert.deepEqual(requests, [...click, permitSignature(), checkBefore(payWithPermit)]);
      assert.ok(!requests.some((request) => JSON.stringify(request) === JSON.stringify(approve)), "an approval request");
    }
  });
}

test("a pay the node's run shows reverting reaches no wallet", async () => {
  const verdict = (request) =>
    request?.params?.[0]?.data === payCall.params[0].data ? new Stopped(PAYMENT_REVERTS) : domainDiffers;
  const { result, requests } = await pay({ answers: unsupported, verdict });
  assert.equal(result.error.reason, PAYMENT_REVERTS);
  assert.deepEqual(requests, [...click, checkBefore(approve), approve, checkBefore(payCall)]);
});

test("an allowance that already covers the amount leads to pay alone", async () => {
  const reads = { ...domainDiffers, allowance: order.amount };
  const { result, requests, approvals } = await pay({ answers: unsupported, reads });
  assert.equal(result.method, "approval");
  assert.deepEqual(requests, [...click, checkBefore(payCall), payCall]);
  assert.deepEqual(approvals, []);
});

test("an approval that fails on chain sends no payment", async () => {
  const approval = async () => {
    throw new ApprovalFailed(1n);
  };
  const { result, requests } = await pay({ answers: unsupported, reads: domainDiffers, approval });
  assert.ok(result.error instanceof ApprovalFailed);
  assert.deepEqual(requests, [...click, checkBefore(approve), approve]);
});

// A check that stops right before each request that spends: the request never reaches the wallet.
for (const [why, answers, reads, guarded, before] of [
  ["the batch", {}, readsOk, batch, click],
  ["the approval", unsupported, domainDiffers, approve, click],
  ["payWithPermit", unsupported, readsOk, payWithPermit, [...click, permitSignature()]],
  ["pay", unsupported, domainDiffers, payCall, [...click, checkBefore(approve), approve]],
]) {
  test(`a check that stops right before ${why} sends nothing more`, async () => {
    const verdict = (request) =>
      request?.method === guarded.method && JSON.stringify(request.params) === JSON.stringify(guarded.params)
        ? new Stopped("receiver_changed")
        : reads;
    const { result, requests } = await pay({ answers, verdict });
    assert.equal(result.error.reason, "receiver_changed");
    assert.deepEqual(requests, [...before, checkBefore(guarded)]);
  });
}

test("a check that stops at the pay click asks the wallet nothing", async () => {
  const { result, requests } = await pay({ verdict: () => new Stopped("deadline") });
  assert.equal(result.error.reason, "deadline");
  assert.deepEqual(requests, [checkBefore()]);
});

for (const [step, answers, expected] of [
  ["wallet_getCapabilities", { wallet_getCapabilities: walletError(4001) }, click],
  ["wallet_sendCalls", { wallet_sendCalls: walletError(4001) }, [...click, checkBefore(batch), batch]],
  ["eth_signTypedData_v4", { ...unsupported, eth_signTypedData_v4: walletError(4001) }, [...click, permitSignature()]],
]) {
  test(`a rejection of ${step} ends the payment with no further request`, async () => {
    const { result, requests } = await pay({ answers });
    assert.equal(result.error.code, 4001);
    assert.deepEqual(requests, expected);
  });
}

test("a rejected approval sends nothing more", async () => {
  const { result, requests } = await pay({
    answers: { ...unsupported, eth_sendTransaction: walletError(4001) },
    reads: domainDiffers,
  });
  assert.equal(result.error.code, 4001);
  assert.deepEqual(requests, [...click, checkBefore(approve), approve]);
});

/** A wallet that answers as `standInWallet` does, and the transaction of `failing` with `error`. */
const failingAt = (failing, error) => (log, answers) => {
  const wallet = standInWallet(log, answers);
  return {
    request: async (method, params) => {
      const answer = await wallet.request(method, params);
      if (method === failing.method && JSON.stringify(params) === JSON.stringify(failing.params)) throw error;
      return answer;
    },
  };
};

// Each transaction that sends: the approval, payWithPermit, and pay after an allowance that covers
// the amount. Only the user's rejection, and the page's own refusal, say that nothing was sent.
for (const [why, failing, reads, before] of [
  ["the approval", approve, domainDiffers, [...click, checkBefore(approve)]],
  ["payWithPermit", payWithPermit, readsOk, [...click, permitSignature(), checkBefore(payWithPermit)]],
  ["pay", payCall, { ...domainDiffers, allowance: order.amount }, [...click, checkBefore(payCall)]],
]) {
  for (const error of ERRORS_AFTER_A_SEND) {
    test(`${why} answered with ${error.message} may have been sent, and nothing more is asked`, async () => {
      const { result, requests } = await pay({ answers: unsupported, reads, wallet: failingAt(failing, error) });
      assert.ok(result.error instanceof MaybeSent, String(result.error));
      assert.equal(result.error.cause, error);
      assert.deepEqual(requests, [...before, failing]);
    });
  }
  for (const error of [walletError(4001), new RequestRefused("refused")]) {
    test(`${why} answered with ${error.message} ends the payment as it is`, async () => {
      const { result, requests } = await pay({ answers: unsupported, reads, wallet: failingAt(failing, error) });
      assert.equal(result.error, error);
      assert.deepEqual(requests, [...before, failing]);
    });
  }
}

// A way whose request that sends ended in MaybeSent is not asked again by a later try with the
// same `start`; the exact approval is the last way and is always tried.
const failsAt = (request) => failingAt(request, walletError(-32603));
const fromPermit = [checkBefore(), ...permitTail];
const fromApproval = [checkBefore(), ...approvalTail];
for (const [why, first, next, retried] of [
  ["the batch", { answers: { wallet_sendCalls: walletError(-32603) } }, "permit", fromPermit],
  ["payWithPermit", { answers: unsupported, wallet: failsAt(payWithPermit) }, "approval", fromApproval],
  ["the approval", { answers: unsupported, reads: domainDiffers, wallet: failsAt(approve) }, "approval", fromApproval],
  ["pay", { answers: unsupported, reads: domainDiffers, wallet: failsAt(payCall) }, "approval", fromApproval],
]) {
  test(`once ${why} may have been sent, a later try starts at the ${next} way`, async () => {
    const start = { way: "batch" };
    const { result } = await pay({ ...first, start });
    assert.ok(result.error instanceof MaybeSent, String(result.error));
    assert.equal(start.way, next);
    const again = await pay({ start });
    assert.deepEqual(again.requests, retried);
  });
}

for (const [why, answers] of [
  ["a declined batch", { wallet_sendCalls: walletError(5760) }],
  ["a rejected batch", { wallet_sendCalls: walletError(4001) }],
  ["a batch the page refused", { wallet_sendCalls: new RequestRefused("refused") }],
]) {
  test(`after ${why}, a later try starts at the batch again`, async () => {
    const start = { way: "batch" };
    await pay({ answers, start });
    assert.equal(start.way, "batch");
    const again = await pay({ start });
    assert.deepEqual(again.requests, [...click, checkBefore(batch), batch]);
  });
}

test("a signature splits into v, r, and s only at 65 bytes and v 27, 28, 0, or 1", () => {
  assert.deepEqual(splitSignature(SIGNATURE_65), PERMIT);
  assert.deepEqual(splitSignature(`${SIGNATURE_65.slice(0, -2)}01`), { ...PERMIT, v: 28n });
  assert.equal(splitSignature(`${SIGNATURE_65.slice(0, -2)}1d`), null);
  assert.equal(splitSignature(`${SIGNATURE_65}00`), null);
  assert.equal(splitSignature(null), null);
  // 64 bytes whose last byte is a recovery id: no permit, like every other length.
  for (const last of ["00", "01", "1b", "1c"]) {
    assert.equal(splitSignature(`${SIGNATURE_65.slice(0, -4)}${last}`), null, `64 bytes ending in ${last}`);
  }
});

test("each read that stands in the way is named, a payment on the chain first, and none when all pass", () => {
  assert.equal(obstacle(order, readsOk), null);
  const cases = [
    [{ paidBy: PAYER }, ON_CHAIN],
    [{ paidBy: PAYER, retired: true, blockTime: order.deadline, revert: "0x" }, ON_CHAIN],
    [{ retired: true }, "retired"],
    [{ paused: true }, "paused"],
    [{ payerBlacklisted: true }, "payer_blacklisted"],
    [{ receiverBlacklisted: true }, "receiver_blacklisted"],
    [{ checkoutBlacklisted: true }, "checkout_blacklisted"],
    [{ balance: order.amount - 1n }, "balance"],
    [{ blockTime: order.deadline }, "deadline"],
    [{ blockTime: order.deadline + 1n }, "deadline"],
    [{ revert: "0x" }, PAYMENT_REVERTS],
    [{ revert: "0x" }, PAYMENT_REVERTS],
    [{ revert: revertOf("Error(string)") }, PAYMENT_REVERTS],
    [{ revert: revertOf("ReceiverCheckOutsideWindow(bytes16,uint64,uint256)") }, RECEIVER_CHECK_WINDOW],
    [{ revert: revertOf("InvalidReceiverCheckSignature(bytes16)") }, PAYMENT_REVERTS],
    [{ revert: "0x", blockTime: order.deadline }, "deadline"],
  ];
  for (const [change, reason] of cases) {
    assert.equal(obstacle(order, { ...readsOk, ...change }), reason, JSON.stringify(change, (_, v) => String(v)));
  }
});

test("the pay cutoff counts before the deadline", () => {
  const cutoff = 60n;
  const withCutoff = parseOrder(engineAnswer({ pay_cutoff_seconds: cutoff.toString() }));
  // The newest block's time plus the cutoff must stay below the deadline: one second below pays,
  // equal does not.
  assert.equal(obstacle(withCutoff, { ...readsOk, blockTime: order.deadline - cutoff - 1n }), null);
  assert.equal(obstacle(withCutoff, { ...readsOk, blockTime: order.deadline - cutoff }), "deadline");
});

// The node's answers to `checkCalls`, as ABI words.
const WORD_DIGITS = 64;
const word = (value) => `0x${BigInt(value).toString(16).padStart(WORD_DIGITS, "0")}`;
const addressWord = (text) => `0x${text.slice(2).padStart(WORD_DIGITS, "0")}`;
function stringAnswer(text) {
  const bytes = Buffer.from(text, "utf8");
  const padded = Math.ceil(bytes.length / 32) * WORD_DIGITS;
  return `${word(32)}${word(bytes.length).slice(2)}${bytes.toString("hex").padEnd(padded, "0")}`;
}
function nodeAnswers(reads, run) {
  const answers = [
    addressWord(reads.paidBy),
    word(reads.paused ? 1 : 0),
    word(reads.payerBlacklisted ? 1 : 0),
    word(reads.receiverBlacklisted ? 1 : 0),
    word(reads.checkoutBlacklisted ? 1 : 0),
    word(reads.retired ? 1 : 0),
    word(reads.balance),
    { timestamp: quantity(reads.blockTime) },
    word(reads.allowance),
    word(reads.nonce),
    stringAnswer(reads.name),
    stringAnswer(reads.version),
    reads.separator,
  ];
  return run === undefined ? answers : [...answers, run];
}

/** A receiver check dated `age` seconds before the newest block's time of `readsOk`. */
const checkAged = (age, signature = SIGNATURE_65) => ({ checkedAt: readsOk.blockTime - age, signature });
/** The engine's receiver answers: current with a check 10 seconds old, and changed. */
const CURRENT = { current: true, check: checkAged(10n) };
const CHANGED = { current: false, check: null };
/** The engine's refusal of an order whose checkout contract names another signing key. */
const KEY_ROTATED = { check: null, keyRotated: true };

/** `spendCheck` against a stand-in engine (`receiver`: a parsed receiver answer, an Error for no
 * answer, a promise of one, or a function of the answer's index from 0 that gives one), node
 * (`reads`, the payment's run, an Error, or a promise to wait for first), wallet on `chain` (or
 * the wallet's error, or a promise of its answer), and clocks (`timeLimit`, and `now` at READ_AT).
 * Every request lands in `log`. */
function check({ payer = PAYER, receiver = CURRENT, reads = readsOk, run, node, chain = CHAIN, timeLimit = never } = {}) {
  const log = [];
  let answers = 0;
  const fn = spendCheck({
    order,
    payer,
    wallet: standInWallet(log, { eth_chainId: chain }),
    receiverAnswer: async () => {
      log.push({ method: "engine" });
      const answer = await (typeof receiver === "function" ? receiver(answers) : receiver);
      answers += 1;
      if (answer instanceof Error) throw answer;
      return answer;
    },
    readNode: async (calls) => {
      log.push({ method: "node", params: calls.map((call) => call.method), calls });
      if (node instanceof Error) throw node;
      await node;
      return nodeAnswers(reads, calls.length > nodeAnswers(reads).length ? (run ?? "0x") : undefined);
    },
    timeLimit,
    now: () => READ_AT,
  });
  return { log, fn };
}
/** `log` without the calls the node was sent. */
const named = (log) => log.map(({ calls, ...request }) => request);

const stopsWith = async (promise) => promise.then(() => null, (error) => (error instanceof Stopped ? error.reason : error));
const CHECK_BATCH = checkCalls(order, PAYER, null).map((call) => call.method);
const engineAndNode = [{ method: "engine" }, { method: "node", params: CHECK_BATCH }];
const chainId = { method: "eth_chainId", params: [] };
const allThree = [...engineAndNode, chainId];

test("a check that finds nothing in the way asks the engine, the node, and the wallet's chain", async () => {
  const { log, fn } = check();
  // The order's deadline is 60 seconds after the newest block, before the check's end 110
  // seconds after it, so the deadline ends the time to confirm.
  assert.deepEqual(await fn(), {
    reads: readsOk,
    request: null,
    window: { end: order.deadline, blockTime: readsOk.blockTime, readAt: READ_AT },
  });
  assert.deepEqual(named(log), allThree);
});

test("the engine is asked first, then the node and the wallet's chain at once", async () => {
  let answerEngine;
  const engineAnswered = new Promise((resolve) => (answerEngine = resolve));
  let answerNode;
  const nodeAnswered = new Promise((resolve) => (answerNode = resolve));
  const { log, fn } = check({ receiver: engineAnswered.then(() => CURRENT), node: nodeAnswered });
  const checked = fn();
  assert.equal(await settledNow(checked), PENDING);
  assert.deepEqual(named(log), [{ method: "engine" }], "the node and the wallet's chain wait for the engine's answer");
  answerEngine();
  assert.equal(await settledNow(checked), PENDING);
  assert.deepEqual(named(log), allThree, "the wallet's chain waits for the node's answer");
  answerNode();
  assert.deepEqual((await checked).reads, readsOk);
});

test("each request is built with the check of the engine's answer fetched right before it", async () => {
  // A newest block 1,000 seconds before the deadline, so each check's own end ends the time to
  // confirm.
  const reads = { ...readsOk, blockTime: order.deadline - 1_000n };
  const first = { checkedAt: reads.blockTime - 5n, signature: `0x${"aa".repeat(65)}` };
  const second = { checkedAt: reads.blockTime - 6n, signature: `0x${"bb".repeat(65)}` };
  const { log, fn } = check({ reads, receiver: (index) => ({ current: true, check: [first, second][index] }) });
  const built = [];
  const build = (receiverCheck) => {
    built.push(receiverCheck);
    return send(order.checkout, payData(terms, order.signature, receiverCheck));
  };
  const one = await fn(build);
  const two = await fn(build);
  assert.deepEqual(built, [first, second]);
  assert.equal(one.request.params[0].data, payData(terms, order.signature, first));
  assert.equal(two.request.params[0].data, payData(terms, order.signature, second));
  // The node runs the same request the wallet gets.
  const runs = log.filter((request) => request.method === "node").map((request) => request.calls.at(-1).params[0].data);
  assert.deepEqual(runs, [one.request.params[0].data, two.request.params[0].data]);
  // 120 - 5 = 115 and 120 - 6 = 114 seconds after the newest block.
  assert.deepEqual([one.window.end, two.window.end], [reads.blockTime + 115n, reads.blockTime + 114n]);
});

test("a receiver that is not current builds no request, and the node runs none", async () => {
  const { log, fn } = check({ receiver: CHANGED });
  let built = false;
  assert.equal(
    await stopsWith(
      fn(() => {
        built = true;
        return payCall;
      }),
    ),
    "receiver_changed",
  );
  assert.equal(built, false);
  assert.deepEqual(named(log), allThree);
});

// The page's window on the check: the newest block's time minus `checkedAt` from 0 to 40 seconds.
for (const [age, reason] of [
  [41n, RECEIVER_CHECK_WINDOW],
  [40n, null],
  [10n, null],
  [0n, null],
  [-1n, RECEIVER_CHECK_WINDOW],
]) {
  test(`a receiver check ${age} seconds old ${reason === null ? "passes" : "stops"} the check, at the pay click and before a payment`, async () => {
    for (const build of [null, () => payCall]) {
      const { fn } = check({ receiver: { current: true, check: checkAged(age) } });
      assert.equal(await stopsWith(fn(build)), reason, String(build));
    }
  });
}

test("a receiver check outside the window stops after the node's and the engine's reasons, before the wallet's chain", async () => {
  const outside = { current: true, check: checkAged(41n) };
  assert.equal(await stopsWith(check({ receiver: outside, reads: { ...readsOk, paidBy: PAYER } }).fn()), ON_CHAIN);
  assert.equal(await stopsWith(check({ receiver: outside, chain: "0x1" }).fn()), RECEIVER_CHECK_WINDOW);
  assert.equal(await stopsWith(check({ receiver: outside, chain: walletError(4900) }).fn()), RECEIVER_CHECK_WINDOW);
});

test("the engine's receiver answer parses, and a current receiver with no well-formed check is an engine that does not answer", async () => {
  const signature = `0x${"ab".repeat(65)}`;
  assert.deepEqual(parseReceiver({ receiver_current: false }), CHANGED);
  assert.deepEqual(parseReceiver({ receiver_current: true, receiver_check: { checked_at: "1700000000", signature } }), {
    current: true,
    check: { checkedAt: 1_700_000_000n, signature },
  });
  // The largest uint64, 2^64 - 1, and a signature in capital letters, read in small ones.
  assert.deepEqual(
    parseReceiver({ receiver_current: true, receiver_check: { checked_at: "18446744073709551615", signature: signature.toUpperCase().replace("0X", "0x") } }),
    { current: true, check: { checkedAt: 18_446_744_073_709_551_615n, signature } },
  );
  for (const malformed of [
    {},
    { receiver_current: "true" },
    { receiver_current: true },
    { receiver_current: true, receiver_check: null },
    { receiver_current: true, receiver_check: { checked_at: "1700000000" } },
    { receiver_current: true, receiver_check: { checked_at: "1700000000", signature: `0x${"ab".repeat(64)}` } },
    { receiver_current: true, receiver_check: { checked_at: "1700000000", signature: `0x${"ab".repeat(66)}` } },
    { receiver_current: true, receiver_check: { checked_at: "1700000000", signature: `0x${"zz".repeat(65)}` } },
    { receiver_current: true, receiver_check: { checked_at: "1700000000", signature: "ab".repeat(65) } },
    { receiver_current: true, receiver_check: { checked_at: 1_700_000_000, signature } },
    { receiver_current: true, receiver_check: { checked_at: "1.7e9", signature } },
    { receiver_current: true, receiver_check: { checked_at: "-1", signature } },
    { receiver_current: true, receiver_check: { checked_at: "", signature } },
    // 2^64, one above the largest uint64.
    { receiver_current: true, receiver_check: { checked_at: "18446744073709551616", signature } },
  ]) {
    assert.throws(() => parseReceiver(malformed), JSON.stringify(malformed));
  }
});

test("the engine's 409 refusal for a checkout contract of another signing key parses as such, and no other code does", () => {
  assert.deepEqual(parseReceiver({ code: "signing_key_rotated", message: "the engine no longer holds the signing key" }), KEY_ROTATED);
  for (const other of [{ code: "order_not_found" }, { code: "SIGNING_KEY_ROTATED" }, { code: "signer_failed" }]) {
    assert.throws(() => parseReceiver(other), JSON.stringify(other));
  }
});

test("a checkout contract of another signing key stops the check at the pay click and before a payment, and builds no request", async () => {
  for (const build of [null, () => payCall]) {
    const { log, fn } = check({ receiver: KEY_ROTATED, chain: "0x1" });
    let built = false;
    const stopped = await stopsWith(
      fn(
        build === null
          ? null
          : () => {
              built = true;
              return build();
            },
      ),
    );
    assert.equal(stopped, SIGNING_KEY_ROTATED, String(build));
    assert.equal(built, false);
    assert.deepEqual(named(log), allThree);
  }
  // The chain's own answers still come first: an order already paid, a passed deadline.
  assert.equal(await stopsWith(check({ receiver: KEY_ROTATED, reads: { ...readsOk, paidBy: PAYER } }).fn()), ON_CHAIN);
  assert.equal(await stopsWith(check({ receiver: KEY_ROTATED, reads: { ...readsOk, blockTime: order.deadline } }).fn()), "deadline");
});

test("a payment of an order whose checkout contract names another signing key asks the wallet nothing after the pay click", async () => {
  const { result, requests } = await pay({ verdict: () => new Stopped(SIGNING_KEY_ROTATED) });
  assert.equal(result.error.reason, SIGNING_KEY_ROTATED);
  assert.deepEqual(requests, [checkBefore()]);
});

test("a malformed receiver check stops the check as an engine that does not answer, and builds no request", async () => {
  const { log, fn } = check({ receiver: new Error("a receiver check whose signature is not 65 bytes") });
  assert.equal(await stopsWith(fn(() => payCall)), "engine_unreachable");
  assert.deepEqual(named(log), allThree);
  assert.equal(log[1].calls.length, 13, "the node ran a payment");
});

test("a wallet that does not answer its chain within the time limit stops the check, after the engine answered", async () => {
  // The engine and the node answer at once, and the wallet holds its answer: the engine's answer
  // must not be sent on once the time limit has passed.
  let timeUp;
  const clock = new Promise((resolve) => (timeUp = resolve));
  const { log, fn } = check({ chain: never(), timeLimit: () => clock });
  const checked = stopsWith(fn());
  assert.equal(await settledNow(checked), PENDING);
  timeUp();
  assert.equal(await settledNow(checked), CHAIN_UNANSWERED);
  assert.deepEqual(named(log), allThree);
});

test("the wallet's error at its chain stops the check as it is, after the node's and the engine's reasons", async () => {
  const error = walletError(4900);
  assert.equal(await stopsWith(check({ chain: error }).fn()), error);
  assert.equal(await stopsWith(check({ chain: error, receiver: CHANGED }).fn()), "receiver_changed");
  assert.equal(await stopsWith(check({ chain: never(), receiver: CHANGED, timeLimit: timeIsUp }).fn()), "receiver_changed");
});

test("a payer that is the order's receiver is stopped with no request at all", async () => {
  const { log, fn } = check({ payer: order.receiver });
  assert.equal(await stopsWith(fn()), "payer_is_receiver");
  assert.deepEqual(log, []);
});

test("an order the chain holds as paid outranks every answer of the engine", async () => {
  for (const receiver of [CHANGED, CURRENT, new Error("no answer")]) {
    const { log, fn } = check({ receiver, reads: { ...readsOk, paidBy: PAYER } });
    assert.equal(await stopsWith(fn()), ON_CHAIN, String(receiver));
    assert.deepEqual(named(log), allThree);
  }
});

for (const [why, setup, reason] of [
  ["a receiver that is no longer current", { receiver: CHANGED }, "receiver_changed"],
  ["an engine that does not answer", { receiver: new Error("no answer") }, "engine_unreachable"],
  ["a node that does not answer, whatever the engine says", { receiver: CHANGED, node: new NodeError("down") }, "node_unreachable"],
  ["a node answer that does not decode", { reads: { ...readsOk, separator: "0x12" } }, "node_unreachable"],
  ["a deadline passed, before a changed receiver", { receiver: CHANGED, reads: { ...readsOk, blockTime: order.deadline } }, "deadline"],
]) {
  test(`${why} stops the check before the wallet's chain counts`, async () => {
    const { log, fn } = check({ ...setup, chain: "0x1" });
    assert.equal(await stopsWith(fn()), reason);
    assert.deepEqual(named(log), allThree);
  });
}

test("a wallet on another chain stops the check last", async () => {
  const { log, fn } = check({ chain: "0x1" });
  assert.equal(await stopsWith(fn()), "wrong_chain");
  assert.deepEqual(named(log), allThree);
});

test("the wallet's chain id is read as a number, with leading zeros or none, and in any letter case", async () => {
  for (const chain of [CHAIN, "0x014a34", "0x00014A34"]) {
    const { fn } = check({ chain });
    assert.deepEqual((await fn()).reads, readsOk, chain);
  }
  // Chain 1, and chain 0x114a34, whose digits end in the order's chain's digits.
  for (const chain of ["0x01", "0x0114a34", "0x00"]) {
    const { fn } = check({ chain });
    assert.equal(await stopsWith(fn()), "wrong_chain", chain);
  }
  for (const chain of ["84532", "0x", "14a34", "0x14a34 ", "0x-1", 84532, null]) {
    assert.throws(() => parseChainId(chain), AbiError, String(chain));
  }
});

test("the node runs a payment from the payer before the wallet is asked, and its revert stops the check", async () => {
  for (const payment of [payCall, payWithPermit]) {
    const calls = checkCalls(order, PAYER, payment);
    assert.deepEqual(calls.at(-1), {
      method: "eth_call",
      params: [{ from: PAYER, to: order.checkout, data: payment.params[0].data }, "latest"],
      mayRevert: true,
    });
    assert.deepEqual(calls.slice(0, -1), checkCalls(order, PAYER, null));
    const { fn } = check({ run: new Reverted("0x") });
    assert.equal(await stopsWith(fn(() => payment)), PAYMENT_REVERTS);
    const { fn: passes } = check({ run: "0x" });
    assert.deepEqual((await passes(() => payment)).reads, readsOk);
  }
  // A revert with the checkout's own error names it on the Stopped.
  const { fn: named } = check({ run: new Reverted(revertOf("InvalidSignature(bytes16)")) });
  const stopped = await named(() => payCall).catch((error) => error);
  assert.deepEqual([stopped.reason, stopped.contractError], [PAYMENT_REVERTS, "InvalidSignature"]);
  const { fn: window } = check({ run: new Reverted(revertOf("ReceiverCheckOutsideWindow(bytes16,uint64,uint256)")) });
  assert.equal(await stopsWith(window(() => payCall)), RECEIVER_CHECK_WINDOW);
  // Nothing else is run: the approval and the batch go to the wallet as they are.
  for (const request of [approve, batch, null]) {
    assert.deepEqual(checkCalls(order, PAYER, request), checkCalls(order, PAYER, null));
  }
  assert.equal(checkCalls(order, PAYER, null).length, 13);
  assert.deepEqual(checkCalls(order, PAYER, null).slice(-3), [
    { method: "eth_call", params: [{ to: order.token, data: readCalls.name() }, "latest"] },
    { method: "eth_call", params: [{ to: order.token, data: readCalls.version() }, "latest"] },
    { method: "eth_call", params: [{ to: order.token, data: readCalls.domainSeparator() }, "latest"] },
  ]);
});

/** A wait that sleeps again once its time limit has passed: the stand-in clock ends it with this,
 * since that clock never lets the test runner's own time limit run. */
class WaitRanOn extends Error {}

/** A clock whose `sleep` moves `now` on at once, and a node that answers each read of the approval
 * wait from `answers` in turn (the last one again once they run out). */
function approvalWait(answers) {
  let time = 0;
  const reads = [];
  const wait = waitForApproval({
    order,
    payer: PAYER,
    hash: SENT,
    readNode: async (calls) => {
      reads.push(calls);
      const answer = answers[Math.min(reads.length, answers.length) - 1];
      if (answer instanceof Error) throw answer;
      return answer;
    },
    sleep: async (milliseconds) => {
      if (time >= APPROVAL_WAIT_MILLISECONDS) throw new WaitRanOn("the approval wait went on past its time limit");
      time += milliseconds;
    },
    now: () => time,
  });
  return { wait, reads, elapsed: () => time };
}

const POLLS_IN_THE_WAIT = APPROVAL_WAIT_MILLISECONDS / APPROVAL_POLL_MILLISECONDS;

test("the approval wait reads the receipt and the allowance, and ends once the allowance covers the amount", async () => {
  const { wait, reads, elapsed } = approvalWait([
    [null, word(0)],
    [null, word(order.amount - 1n)],
    [null, word(order.amount)],
  ]);
  await wait;
  assert.equal(reads.length, 3);
  assert.deepEqual(reads[0], [
    { method: "eth_getTransactionReceipt", params: [SENT] },
    { method: "eth_call", params: [{ to: order.token, data: readCalls.allowance(PAYER, order.checkout) }, "latest"] },
  ]);
  assert.equal(elapsed(), 2 * APPROVAL_POLL_MILLISECONDS);
});

test("an approval replaced under another hash ends the wait by its allowance", async () => {
  const { wait } = approvalWait([[null, word(0)], [null, word(order.amount)]]);
  await wait;
});

test("a failed receipt of the approval ends the wait with ApprovalFailed and the receipt's block", async () => {
  const { wait, reads } = approvalWait([[null, word(0)], [{ status: "0x0", blockNumber: "0x2a" }, word(0)]]);
  await assert.rejects(wait, (error) => error instanceof ApprovalFailed && error.block === 42n);
  assert.equal(reads.length, 2);
});

test("an approval that never reaches the chain ends the wait at its time limit, and a node with no answer is no news", async () => {
  // A node's block number is a quantity with no leading zero.
  const failedInNoBlock = [{ status: "0x0", blockNumber: "0x02a" }, word(0)];
  for (const answers of [[[null, word(0)]], [[{ status: "0x1" }, word(0)]], [new NodeError("down")], [[null, "0xzz"]], [failedInNoBlock]]) {
    const { wait, reads, elapsed } = approvalWait(answers);
    await assert.rejects(wait, ApprovalMissing);
    assert.equal(elapsed(), APPROVAL_WAIT_MILLISECONDS);
    assert.equal(reads.length, POLLS_IN_THE_WAIT + 1);
  }
});

test("a transaction whose receipt shows a failure counts as failed in the receipt's block, and nothing else does", async () => {
  for (const [receipt, failed] of [
    [{ status: "0x0", blockNumber: "0x2a" }, { block: 42n }],
    [{ status: "0x1", blockNumber: "0x2a" }, null],
    [{ status: "0x0", blockNumber: "0x02a" }, null],
    [{ status: "0x0" }, null],
    [null, null],
    [new NodeError("down"), null],
  ]) {
    const asked = [];
    const watch = failureWatch({
      sent: { method: "permit", answer: SENT },
      wallet: standInWallet([], {}),
      readNode: async (calls) => {
        asked.push(calls);
        if (receipt instanceof Error) throw receipt;
        return [receipt];
      },
      timeLimit: never,
    });
    assert.deepEqual(await watch(), failed, JSON.stringify(receipt));
    assert.deepEqual(asked, [[{ method: "eth_getTransactionReceipt", params: [SENT] }]]);
  }
});

test("a batch whose status is 400 or above counts as failed, asked by its own id", async () => {
  for (const [status, failed] of [
    [100, null],
    [200, null],
    [399, null],
    [400, { block: null }],
    [500, { block: null }],
    [600, { block: null }],
  ]) {
    const log = [];
    const watch = failureWatch({
      sent: { method: "batch", answer: { id: "0xabc" } },
      wallet: standInWallet(log, { wallet_getCallsStatus: { status } }),
      readNode: never,
      timeLimit: never,
    });
    assert.deepEqual(await watch(), failed, String(status));
    assert.deepEqual(log, [{ method: "wallet_getCallsStatus", params: ["0xabc"] }]);
  }
});

test("a failed batch counts as failed in the newest block of the receipts the wallet gives, an array or one receipt object", async () => {
  for (const [receipts, failed] of [
    [[{ status: "0x0", blockNumber: "0x2a" }], { block: 42n }],
    [[{ status: "0x1", blockNumber: "0x2b" }, { status: "0x0", blockNumber: "0x2a" }], { block: 43n }],
    [[], { block: null }],
    [null, { block: null }],
    [[{ status: "0x0", blockNumber: "0x02a" }], null],
    [[{ status: "0x0" }], null],
    [{ status: "0x0", blockNumber: "0x2a" }, { block: 42n }],
    [{ status: "0x0", blockNumber: "0x02a" }, null],
  ]) {
    const watch = failureWatch({
      sent: { method: "batch", answer: { id: "0xabc" } },
      wallet: standInWallet([], { wallet_getCallsStatus: { status: 500, receipts } }),
      readNode: never,
      timeLimit: never,
    });
    assert.deepEqual(await watch(), failed, JSON.stringify(receipts));
  }
});

test("a wallet that does not know wallet_getCallsStatus is asked once, and one that does not answer is no news", async () => {
  const log = [];
  const watch = failureWatch({
    sent: { method: "batch", answer: { id: "0xabc" } },
    wallet: standInWallet(log, { wallet_getCallsStatus: walletError(4200) }),
    readNode: never,
    timeLimit: never,
  });
  assert.equal(await watch(), null);
  assert.equal(await watch(), null);
  assert.equal(log.length, 1);
  const silent = failureWatch({
    sent: { method: "batch", answer: { id: "0xabc" } },
    wallet: { request: never },
    readNode: never,
    timeLimit: async () => null,
  });
  assert.equal(await silent(), null);
});

/** `paidOnChain` after a failure seen in block `block`, against a node that answers the newest
 * block `newest` and the order's payer `paidBy`, or throws `node`: whether the order is paid, or
 * the reason of the Stopped it throws. */
async function readAfterFailure({ block = 42n, newest = "0x2a", paidBy = ZERO_ADDRESS, node } = {}) {
  const asked = [];
  const read = paidOnChain({
    order,
    block,
    readNode: async (calls) => {
      asked.push(calls);
      if (node instanceof Error) throw node;
      return [newest, addressWord(paidBy)];
    },
  });
  const result = await read.then(
    (paid) => paid,
    (error) => (error instanceof Stopped ? error.reason : error),
  );
  return { result, asked };
}

test("before saying nothing was paid, the page reads the newest block and the order's payer", async () => {
  const { result, asked } = await readAfterFailure();
  assert.equal(result, false);
  assert.deepEqual(asked, [
    [
      { method: "eth_blockNumber", params: [] },
      { method: "eth_call", params: [{ to: order.checkout, data: readCalls.paidBy(order.orderId) }, "latest"] },
    ],
  ]);
  assert.deepEqual(asked[0], paymentCalls(order));
});

test("a read after a failure that shows the order paid says so, at the failure's block or after", async () => {
  for (const setup of [{ newest: "0x2a" }, { newest: "0x2b" }, { block: null }]) {
    const { result } = await readAfterFailure({ ...setup, paidBy: PAYER });
    assert.equal(result, true, JSON.stringify(setup, (_, v) => String(v)));
  }
});

test("a read after a failure says nothing was paid only from a node at the failure's block or after", async () => {
  // The failure was seen in block 42 (0x2a).
  for (const [setup, result] of [
    [{ newest: "0x2a" }, false],
    [{ newest: "0x2b" }, false],
    [{ newest: "0x29" }, "node_unreachable"],
    [{ newest: "0x0" }, "node_unreachable"],
    [{ block: null, newest: "0x0" }, false],
    [{ node: new NodeError("down") }, "node_unreachable"],
    [{ newest: "0x02a" }, "node_unreachable"],
    [{ newest: null }, "node_unreachable"],
  ]) {
    const { result: shown } = await readAfterFailure(setup);
    assert.equal(shown, result, JSON.stringify(setup, (_, v) => String(v)));
  }
  const undecoded = await stopsWith(paidOnChain({ order, block: 42n, readNode: async () => ["0x2a", "0x12"] }));
  assert.equal(undecoded, "node_unreachable");
});

test("the engine's answer parses, and a malformed one does not", () => {
  assert.equal(order.amount, 1n);
  assert.equal(order.token, signed.token.toLowerCase());
  assert.equal(order.chainId, 84532n);
  for (const changes of [
    { terms: { ...engineAnswer().terms, amount: "1e6" } },
    { terms: { ...engineAnswer().terms, receiver: "0x12" } },
    { kind: "gift" },
    { status: "pending" },
    { token_decimals: 1.5 },
    { app_name: 7 },
  ]) {
    assert.throws(() => parseOrder(engineAnswer(changes)), JSON.stringify(changes));
  }
});

test("the wallet may be asked only what the signed order names", () => {
  const allowed = (method, params, payer = PAYER) => allowedRequest(method, params, order, { payer, check: RECEIVER_CHECK });
  for (const request of [batch, permitSignature(), payWithPermit, approve, payCall, capabilities]) {
    assert.equal(allowed(request.method, request.params), true, request.method);
  }
  assert.equal(allowed("eth_requestAccounts", [], null), true);
  assert.equal(allowed("eth_chainId", [], null), true);
  assert.equal(allowed("wallet_switchEthereumChain", [{ chainId: CHAIN }], null), true);
  assert.equal(allowedRequest("wallet_getCallsStatus", ["0xabc"], order, { payer: PAYER, batchId: "0xabc" }), true);

  const other = "0x000000000000000000000000000000000000dead";
  const refused = [
    ["an approval above the amount", send(order.token, approveData(order.checkout, order.amount + 1n))],
    ["an approval to another spender", send(order.token, approveData(other, order.amount))],
    ["a transaction that carries ETH", { method: "eth_sendTransaction", params: [{ ...payCall.params[0], value: "0x1" }] }],
    ["a transaction from another account", { method: "eth_sendTransaction", params: [{ ...payCall.params[0], from: other }] }],
    ["a transaction to another contract", send(other, payCall.params[0].data)],
    ["a payment with other terms", send(order.checkout, payData({ ...terms, amount: terms.amount + 1n }, order.signature, RECEIVER_CHECK))],
    ["a payment with another signature", send(order.checkout, payData(terms, SIGNATURE_65, RECEIVER_CHECK))],
    [
      "a permit payment with other terms",
      send(order.checkout, payWithPermitData({ ...terms, receiver: other }, order.signature, RECEIVER_CHECK, PERMIT)),
    ],
    ["a batch without atomicRequired", { method: "wallet_sendCalls", params: [{ ...batch.params[0], atomicRequired: false }] }],
    ["a batch on another chain", { method: "wallet_sendCalls", params: [{ ...batch.params[0], chainId: "0x1" }] }],
    ["a switch to another chain", { method: "wallet_switchEthereumChain", params: [{ chainId: "0x1" }] }],
    ["a method the page never uses", { method: "eth_sign", params: [PAYER, "0x00"] }],
    ["a batch status before any batch", { method: "wallet_getCallsStatus", params: ["0xabc"] }],
  ];
  const permitWith = (change) => {
    const typed = JSON.parse(permitSignature().params[1]);
    change(typed);
    return { method: "eth_signTypedData_v4", params: [PAYER, JSON.stringify(typed)] };
  };
  refused.push(
    ["a permit for more than the amount", permitWith((t) => (t.message.value = (order.amount + 1n).toString()))],
    ["a permit for another spender", permitWith((t) => (t.message.spender = other))],
    ["a permit of another token", permitWith((t) => (t.domain.verifyingContract = other))],
    ["a permit past the deadline", permitWith((t) => (t.message.deadline = (order.deadline + 1n).toString()))],
  );
  for (const [why, request] of refused) {
    assert.equal(allowed(request.method, request.params), false, why);
  }
  assert.equal(allowed(batch.method, batch.params, null), false, "a batch before the wallet named an account");
  assert.equal(allowedRequest("wallet_getCallsStatus", ["0xdef"], order, { payer: PAYER, batchId: "0xabc" }), false, "another batch's status");
});

test("the wallet's guard lets a payment carry only the check of the engine's most recent answer", () => {
  const earlier = { checkedAt: RECEIVER_CHECK.checkedAt - 1n, signature: RECEIVER_CHECK.signature };
  const otherSignature = { checkedAt: RECEIVER_CHECK.checkedAt, signature: `0x${"cd".repeat(65)}` };
  const requestsWith = (receiverCheck) => [
    { method: "wallet_sendCalls", params: [batchRequest(order, PAYER, receiverCheck)] },
    send(order.checkout, payWithPermitData(terms, order.signature, receiverCheck, PERMIT)),
    send(order.checkout, payData(terms, order.signature, receiverCheck)),
  ];
  for (const request of requestsWith(RECEIVER_CHECK)) {
    assert.equal(allowedRequest(request.method, request.params, order, { payer: PAYER, check: RECEIVER_CHECK }), true, request.method);
    // An answer that held no check lets no payment go.
    assert.equal(allowedRequest(request.method, request.params, order, { payer: PAYER, check: null }), false, request.method);
  }
  for (const stale of [earlier, otherSignature]) {
    for (const request of requestsWith(stale)) {
      assert.equal(allowedRequest(request.method, request.params, order, { payer: PAYER, check: RECEIVER_CHECK }), false, request.method);
    }
  }
  // The approval and the permit signature carry no check.
  assert.equal(allowedRequest(approve.method, approve.params, order, { payer: PAYER, check: null }), true);
  const permit = permitSignature();
  assert.equal(allowedRequest(permit.method, permit.params, order, { payer: PAYER, check: null }), true);
});

test("a checked wallet reads the most recent check at each request", async () => {
  const forwarded = [];
  const provider = { request: async (request) => forwarded.push(request.method) };
  let latest = RECEIVER_CHECK;
  const wallet = checkedWallet(provider, order, () => PAYER, () => latest);
  await wallet.request(payCall.method, payCall.params);
  latest = { checkedAt: RECEIVER_CHECK.checkedAt + 1n, signature: RECEIVER_CHECK.signature };
  await assert.rejects(wallet.request(payCall.method, payCall.params), RequestRefused);
  assert.deepEqual(forwarded, ["eth_sendTransaction"]);
});

test("only the batch, payWithPermit, and pay call the checkout contract", () => {
  for (const request of [batch, payWithPermit, payCall]) {
    assert.equal(callsCheckout(order, request), true, request.method);
  }
  for (const request of [approve, permitSignature(), capabilities, null]) {
    assert.equal(callsCheckout(order, request), false, String(request?.method));
  }
});

// A check dated 10 seconds before the newest block, which the node gave at the clocks READ_AT. The
// check's lifetime ends 120 - 10 = 110 seconds after that block, and the time to confirm 6 seconds
// before that: 104 seconds left at the read, one fewer each whole second after.
const BLOCK_TIME = 1_700_000_010n;
const CHECKED_AT = BLOCK_TIME - 10n;
const window = { end: CHECKED_AT + 120n, blockTime: BLOCK_TIME, readAt: READ_AT };
/** The clocks `monotonic` and `wall` milliseconds after READ_AT. */
const after = (monotonic, wall = monotonic) => ({ monotonic: READ_AT.monotonic + monotonic, wall: READ_AT.wall + wall });
const TIME_UP =
  "The time to confirm this payment has run out: a confirmation now fails on chain and costs the network fee. Reject the request in your wallet, then reload this page to pay.";

test("the time to confirm ends at the earlier of the check's end and the order's deadline less its pay cutoff", () => {
  // The check's end is CHECKED_AT + 120 = BLOCK_TIME + 110.
  for (const [deadline, payCutoff, end] of [
    [BLOCK_TIME + 1_000n, 0n, BLOCK_TIME + 110n],
    [BLOCK_TIME + 111n, 0n, BLOCK_TIME + 110n],
    [BLOCK_TIME + 110n, 0n, BLOCK_TIME + 110n],
    [BLOCK_TIME + 109n, 0n, BLOCK_TIME + 109n],
    [BLOCK_TIME + 37n, 0n, BLOCK_TIME + 37n],
    [BLOCK_TIME + 100n, 20n, BLOCK_TIME + 80n],
    [BLOCK_TIME + 130n, 20n, BLOCK_TIME + 110n],
  ]) {
    assert.equal(confirmEnd({ deadline, payCutoff }, CHECKED_AT), end, `${deadline} ${payCutoff}`);
  }
});

test("the time left counts to 6 seconds before the end, from the newest block's time and the clocks", () => {
  assert.equal(CONFIRM_MARGIN_SECONDS, 6);
  for (const [since, left] of [
    [0, 104],
    [999, 103],
    [1_000, 103],
    [10_000, 94],
    // 7, 6, and 5 seconds before the check's end.
    [103_000, 1],
    [103_001, 0],
    [104_000, 0],
    [105_000, 0],
    [200_000, 0],
  ]) {
    assert.equal(secondsLeft(window, after(since)), left, String(since));
  }
});

test("an order whose deadline comes 37 seconds after the newest block shows at most 31 seconds, never past the deadline", () => {
  const deadline = BLOCK_TIME + 37n;
  const deadlineWindow = { ...window, end: confirmEnd({ deadline, payCutoff: 0n }, CHECKED_AT) };
  assert.equal(secondsLeft(deadlineWindow, after(0)), 31);
  for (let since = 0; since <= 40_000; since += 250) {
    const left = secondsLeft(deadlineWindow, after(since));
    assert.equal(left, Math.max(0, Math.floor(31 - since / 1_000)), String(since));
    // A confirmation at the end of the seconds shown, with the 6 seconds it takes to land, lands
    // by the deadline.
    if (left > 0) {
      assert.ok(Number(BLOCK_TIME) + since / 1_000 + left + CONFIRM_MARGIN_SECONDS <= Number(deadline), String(since));
    }
  }
  assert.equal(timeLeftText(secondsLeft(deadlineWindow, after(31_000))), TIME_UP);
});

test("the time left counts the larger of the two clocks' times since the read", () => {
  // The wall clock moved 200 seconds on while the monotonic clock stood, as across a sleep: time up.
  assert.equal(secondsLeft(window, after(0, 200_000)), 0);
  assert.equal(timeLeftText(secondsLeft(window, after(0, 200_000))), TIME_UP);
  assert.equal(secondsLeft(window, after(0, 50_000)), 54);
  // The wall clock set back 200 seconds changes nothing: the monotonic clock counts.
  assert.equal(secondsLeft(window, after(10_000, -200_000)), 94);
  assert.equal(secondsLeft(window, after(50_000, 0)), 54);
});

test("the time-left text gives the seconds, and once none are left tells the user to reject the request", () => {
  assert.equal(timeLeftText(104), "Confirm the payment in your wallet within 104 seconds.");
  assert.equal(timeLeftText(2), "Confirm the payment in your wallet within 2 seconds.");
  assert.equal(timeLeftText(1), "Confirm the payment in your wallet within 1 second.");
  assert.equal(timeLeftText(0), TIME_UP);
  assert.equal(timeLeftText(secondsLeft(window, after(104_000))), TIME_UP);
});

test("no time left at a check's read stops it: with the deadline when the deadline ends the time to confirm, with the check's window when the check's end does", () => {
  const margin = BigInt(CONFIRM_MARGIN_SECONDS);
  const at = (endsAt, blockTime) => ({ end: endsAt, blockTime, readAt: READ_AT });
  // The order's deadline less its pay cutoff of 20 seconds ends the time, before the check's end.
  const cutoffOrder = { deadline: BLOCK_TIME + 100n, payCutoff: 20n };
  const deadlineEnd = cutoffOrder.deadline - cutoffOrder.payCutoff;
  assert.equal(timeUp(cutoffOrder, at(deadlineEnd, deadlineEnd - margin - 1n), READ_AT), null);
  assert.equal(timeUp(cutoffOrder, at(deadlineEnd, deadlineEnd - margin), READ_AT), "deadline");
  assert.equal(timeUp(cutoffOrder, at(deadlineEnd, deadlineEnd - margin + 1n), READ_AT), "deadline");
  // The check's end comes before the order's deadline.
  const checkEnd = CHECKED_AT + 120n;
  const lateOrder = { deadline: checkEnd + 1_000n, payCutoff: 0n };
  assert.equal(timeUp(lateOrder, at(checkEnd, checkEnd - margin - 1n), READ_AT), null);
  assert.equal(timeUp(lateOrder, at(checkEnd, checkEnd - margin), READ_AT), RECEIVER_CHECK_WINDOW);
  // Both ends at once: a new check cannot move the deadline.
  const sameOrder = { deadline: checkEnd, payCutoff: 0n };
  assert.equal(timeUp(sameOrder, at(checkEnd, checkEnd - margin), READ_AT), "deadline");
});

// `payOrder` with the real checks of `spendCheck`, at the edge of the time to confirm, with clocks
// that stand still: the order's deadline ends it, 1 second left at a check's read asks the wallet,
// and none stops the payment before the wallet is asked anything more that signs or sends.
const ONE_SECOND_LEFT = order.deadline - order.payCutoff - BigInt(CONFIRM_MARGIN_SECONDS) - 1n;
const NO_TIME_LEFT = ONE_SECOND_LEFT + 1n;
const TIME_ENOUGH = readsOk.blockTime;
/** The answers of the three ways to pay: a batch; a permit, from a wallet with no atomic batch;
 * and the exact approval, from a wallet that gives no signature either. */
const WAYS = {
  batch: {},
  permit: { wallet_getCapabilities: {} },
  approval: { wallet_getCapabilities: {}, eth_signTypedData_v4: null },
};

/** Pays the order with the answers `WAYS[way]` through `spendCheck`, against a stand-in engine
 * whose receiver check is dated 10 seconds before each read's newest block and a node whose n-th
 * read (from 0) gives the newest block's time `blockTimes[n]`, the last one for every later read.
 * Returns the payment's result, or its error as `{ error }`, and the wallet's requests by method. */
async function payAt(way, blockTimes) {
  const log = [];
  let reads = 0;
  const blockTime = () => blockTimes[Math.min(reads, blockTimes.length - 1)];
  const wallet = standInWallet(log, { eth_chainId: CHAIN, ...answersWith(WAYS[way]) });
  const check = spendCheck({
    order,
    payer: PAYER,
    wallet,
    receiverAnswer: async () => ({ current: true, check: { checkedAt: blockTime() - 10n, signature: SIGNATURE_65 } }),
    readNode: async (calls) => {
      const answers = nodeAnswers({ ...readsOk, blockTime: blockTime() }, calls.length > CHECK_BATCH.length ? "0x" : undefined);
      reads += 1;
      return answers;
    },
    timeLimit: never,
    now: () => READ_AT,
  });
  const result = await payOrder({
    order,
    payer: PAYER,
    wallet,
    check,
    waitForApproval: async () => {},
    timeLimit: never,
    now: () => READ_AT,
  }).catch((error) => ({ error }));
  return { result, methods: log.map((request) => request.method) };
}

/** The wallet's requests of each way to pay, by method, up to the payment: each check asks the
 * wallet's chain. */
const WAY_REQUESTS = {
  batch: ["eth_chainId", "wallet_getCapabilities", "eth_chainId", "wallet_sendCalls"],
  permit: ["eth_chainId", "wallet_getCapabilities", "eth_signTypedData_v4", "eth_chainId", "eth_sendTransaction"],
  approval: [
    "eth_chainId",
    "wallet_getCapabilities",
    "eth_signTypedData_v4",
    "eth_chainId",
    "eth_sendTransaction",
    "eth_chainId",
    "eth_sendTransaction",
  ],
};

for (const way of Object.keys(WAYS)) {
  test(`one second left at each check's read pays by ${way === "approval" ? "the exact approval" : `the ${way}`}`, async () => {
    const { result, methods } = await payAt(way, [ONE_SECOND_LEFT]);
    assert.equal(result.method, way, String(result.error));
    assert.deepEqual(methods, WAY_REQUESTS[way]);
  });

  test(`no time left at the pay click of the ${way} way stops it with the deadline, after the check's read of the wallet's chain`, async () => {
    const { result, methods } = await payAt(way, [NO_TIME_LEFT]);
    assert.equal(result.error?.reason, "deadline", String(result.error));
    assert.deepEqual(methods, ["eth_chainId"]);
  });

  // Each check before a request that sends: the reads before it leave time, its own leaves none.
  const sends = WAY_REQUESTS[way].flatMap((method, at) => (at > 0 && method === "eth_chainId" ? [at] : []));
  sends.forEach((at, index) => {
    test(`no time left at the check before request ${index + 1} that sends of the ${way} way stops it with the deadline`, async () => {
      const { result, methods } = await payAt(way, [...Array(index + 1).fill(TIME_ENOUGH), NO_TIME_LEFT]);
      assert.equal(result.error?.reason, "deadline", String(result.error));
      assert.deepEqual(methods, WAY_REQUESTS[way].slice(0, at + 1));
    });
  });
}

// The time left to confirm, read at the moment the page asks the wallet for a request that signs
// or sends, with clocks that move while one step is slow.

/** The wallet requests that sign or send. */
const SIGNS_OR_SENDS = ["wallet_sendCalls", "eth_signTypedData_v4", "eth_sendTransaction"];
/** The approval's wait for the chain, as a slow step. */
const APPROVAL_WAIT = "approval wait";
/** A slow step of 9 seconds, under the 10 seconds a wallet request the user does not confirm may
 * take, on both clocks. */
const SLOW_MILLISECONDS = 9_000;
const SLOW_SECONDS = 9n;
const MILLISECONDS_PER_SECOND = 1_000;
/** How long before its newest block the stand-in engine dates each receiver check, as the engine
 * does. */
const CHECK_AGE_SECONDS = 10n;
const MARGIN = BigInt(CONFIRM_MARGIN_SECONDS);
/** The seconds left to confirm at a check's read with a receiver check CHECK_AGE_SECONDS old:
 * 120 - 10 - 6 = 104. */
const CHECK_SECONDS_LEFT = RECEIVER_CHECK_LIFETIME_SECONDS - CHECK_AGE_SECONDS - MARGIN;

/**
 * Pays with the answers `WAYS[way]` through `spendCheck` and `payOrder`, against clocks that move
 * only in the one slow step `slow`: the `nth` request (from 1) of `slow.method`, or the approval's
 * wait when `slow.method` is APPROVAL_WAIT, moves the monotonic clock by `slow.monotonic` and the
 * wall clock by `slow.wall` milliseconds before it answers. A slow `eth_chainId` moves them once
 * the node's answer to the same check has come. The node's newest block is `blockTime(seconds)`,
 * with `seconds` the whole seconds the larger clock has moved, and the engine dates each receiver
 * check CHECK_AGE_SECONDS before it. Returns the payment's result, or its error as `{ error }`, the
 * wallet's requests by method, and each request that signs or sends as its place among them
 * (`at`) and the seconds left at its ask, read against the window of the newest check that passed.
 */
async function payMoving(way, { slow, blockTime }) {
  const clocks = { ...READ_AT };
  const now = () => ({ ...clocks });
  const moved = () =>
    BigInt(Math.floor(Math.max(clocks.monotonic - READ_AT.monotonic, clocks.wall - READ_AT.wall) / MILLISECONDS_PER_SECOND));
  const move = () => {
    clocks.monotonic += slow.monotonic;
    clocks.wall += slow.wall;
  };
  const answers = { eth_chainId: CHAIN, ...answersWith(WAYS[way]) };
  const methods = [];
  const asked = [];
  const counts = {};
  let newest = null;
  const wallet = {
    request: async (method) => {
      methods.push(method);
      counts[method] = (counts[method] ?? 0) + 1;
      if (method === slow.method && counts[method] === slow.nth) {
        await new Promise((resolve) => setImmediate(resolve));
        move();
      }
      if (SIGNS_OR_SENDS.includes(method)) asked.push({ at: methods.length - 1, left: secondsLeft(newest, now()) });
      return answers[method];
    },
  };
  const spend = spendCheck({
    order,
    payer: PAYER,
    wallet,
    receiverAnswer: async () => ({ current: true, check: { checkedAt: blockTime(moved()) - CHECK_AGE_SECONDS, signature: SIGNATURE_65 } }),
    readNode: async (calls) =>
      nodeAnswers({ ...readsOk, blockTime: blockTime(moved()) }, calls.length > CHECK_BATCH.length ? "0x" : undefined),
    timeLimit: never,
    now,
  });
  const result = await payOrder({
    order,
    payer: PAYER,
    wallet,
    check: async (build) => {
      const passed = await spend(build);
      newest = passed.window;
      return passed;
    },
    waitForApproval: async () => {
      if (slow.method === APPROVAL_WAIT) move();
    },
    timeLimit: never,
    now,
  }).catch((error) => ({ error }));
  return { result, methods, asked };
}

const slowly = (method, nth) => ({ method, nth, monotonic: SLOW_MILLISECONDS, wall: SLOW_MILLISECONDS });
/** The computer slept through the step: the wall clock moved `seconds` on, and the monotonic
 * clock stood. */
const asleep = (method, nth, seconds) => ({ method, nth, monotonic: 0, wall: seconds * MILLISECONDS_PER_SECOND });
const DEADLINE_END = order.deadline - order.payCutoff;

// The review's cases: a node whose newest block stays 1 second short of no time left, and a wallet
// slow at its first answer that the pay click waits for.
for (const way of Object.keys(WAYS)) {
  test(`one second left at the pay click's node read and an eth_chainId 9 seconds slow stop the ${way} way at the pay click, with the deadline and nothing asked after`, async () => {
    const { result, methods, asked } = await payMoving(way, {
      slow: slowly("eth_chainId", 1),
      blockTime: () => DEADLINE_END - MARGIN - 1n,
    });
    assert.equal(result.error?.reason, "deadline", String(result.error));
    assert.deepEqual(methods, ["eth_chainId"]);
    assert.deepEqual(asked, []);
  });
}

test("one second left at the pay click and a wallet_getCapabilities 9 seconds slow ask for no permit signature, and stop with the deadline", async () => {
  const { result, methods, asked } = await payMoving("permit", {
    slow: slowly("wallet_getCapabilities", 1),
    blockTime: () => DEADLINE_END - MARGIN - 1n,
  });
  assert.equal(result.error?.reason, "deadline", String(result.error));
  assert.deepEqual(methods, ["eth_chainId", "wallet_getCapabilities"]);
  assert.deepEqual(asked, []);
});

// Each slow step, the way it slows, and the place in `WAY_REQUESTS[way]` of the request that signs
// or sends whose ask comes right after it. The n-th eth_chainId is the one of the check right
// before that request.
const SLOW_STEPS = [
  ["batch", "eth_chainId", 2, 3, "the batch"],
  ["batch", "wallet_getCapabilities", 1, 3, "the batch"],
  ["permit", "wallet_getCapabilities", 1, 2, "the permit signature"],
  ["permit", "eth_chainId", 2, 4, "payWithPermit"],
  ["approval", "wallet_getCapabilities", 1, 2, "the permit signature"],
  ["approval", "eth_chainId", 2, 4, "the approval"],
  ["approval", APPROVAL_WAIT, 1, 6, "pay"],
];

/** Checks the payment of `way` whose ask at `target` had `left` seconds: with time left the wallet
 * is asked every request and the payment goes out; with none the payment stops with `reason`
 * before that ask. No request that signs or sends is ever asked with no time left. */
function askedOnlyInTime(way, { result, methods, asked }, target, left, reason) {
  for (const request of asked) {
    assert.ok(request.left > 0, `${methods[request.at]} asked with ${request.left} seconds left`);
  }
  if (left > 0) {
    assert.equal(result.method, way, String(result.error));
    assert.deepEqual(methods, WAY_REQUESTS[way]);
    assert.equal(asked.find((request) => request.at === target)?.left, left);
  } else {
    assert.equal(result.error?.reason, reason, String(result.error));
    assert.deepEqual(methods, WAY_REQUESTS[way].slice(0, target));
  }
}

for (const [way, method, nth, target, name] of SLOW_STEPS) {
  const slowText = { [APPROVAL_WAIT]: "an approval wait", eth_chainId: "an eth_chainId" }[method] ?? `a ${method}`;
  for (const left of [1n, 0n]) {
    test(`${way} way, ${slowText} 9 seconds slow before ${name}: ${left} second${left === 1n ? "" : "s"} left to the deadline at its ask ${left > 0n ? "asks" : "stops with the deadline"}`, async () => {
      // The node's newest block moves with the clocks, so the time left at the ask is the
      // deadline's end less the margin, the slow step, and the block at the start.
      const start = DEADLINE_END - MARGIN - SLOW_SECONDS - left;
      const paid = await payMoving(way, { slow: slowly(method, nth), blockTime: (seconds) => start + seconds });
      askedOnlyInTime(way, paid, target, Number(left), "deadline");
    });
  }
  // The receiver check's end comes first, which only a computer asleep between the check's node
  // read and the ask reaches: a check that reads after the step gets a new receiver check.
  if (method === APPROVAL_WAIT || (way === "batch" && method === "wallet_getCapabilities")) continue;
  for (const left of [1n, 0n]) {
    test(`${way} way, ${slowText} that the computer slept through before ${name}: ${left} second${left === 1n ? "" : "s"} left to the receiver check's end at its ask ${left > 0n ? "asks" : "stops with the receiver check's retry"}`, async () => {
      const start = order.deadline - 1_000n;
      const slow = asleep(method, nth, Number(CHECK_SECONDS_LEFT - left));
      const paid = await payMoving(way, { slow, blockTime: (seconds) => start + seconds });
      askedOnlyInTime(way, paid, target, Number(left), RECEIVER_CHECK_WINDOW);
    });
  }
}

// An error 4100 at a request that does not send: the wallet ended its connection, so the try ends
// with that error (which the page shows as an ended connection, with the wallets offered again),
// and a later try in the same page load starts at the batch again.
for (const [form, error] of [
  ["an Error", walletError(4100)],
  ["a plain object", plainError(4100)],
]) {
  for (const [step, answers, before, next, way] of [
    ["wallet_getCapabilities", { wallet_getCapabilities: error }, click, {}, "batch"],
    ["eth_signTypedData_v4", { ...unsupported, eth_signTypedData_v4: error }, [...click, permitSignature()], unsupported, "permit"],
  ]) {
    test(`a 4100 as ${form} at ${step} ends the try with that error, never as a way the wallet lacks, and the next try pays`, async () => {
      const start = { way: "batch" };
      const { result, requests } = await pay({ answers, start });
      assert.equal(result.error?.code, 4100, String(result.error));
      assert.equal(result.error, error instanceof Error ? error : error.thrown);
      assert.deepEqual(requests, before);
      assert.equal(start.way, "batch");
      const again = await pay({ answers: next, start });
      assert.equal(again.result.method, way, String(again.result.error));
    });
  }
}

test("atomic counts only for a status of exactly supported or ready, and any other status text means no batch, whatever supported says", () => {
  for (const status of ["supported", "ready"]) {
    assert.equal(atomicReady({ [CHAIN]: { atomic: { status } } }, CHAIN), true, status);
    assert.equal(atomicReady({ [CHAIN]: { atomic: { status, supported: true } } }, CHAIN), true, status);
  }
  for (const status of ["Supported", "READY", "Ready", " supported", "ready ", "unsupported", ""]) {
    assert.equal(atomicReady({ [CHAIN]: { atomic: { status } } }, CHAIN), false, JSON.stringify(status));
    assert.equal(atomicReady({ [CHAIN]: { atomic: { status, supported: true } } }, CHAIN), false, `${JSON.stringify(status)} beside supported: true`);
  }
});

test("a wallet error that is a plain object with a code reads by its code: a rejection ends the payment, a declined batch leads to the permit, any other error after a send may have sent", async () => {
  const rejected = await pay({ answers: { wallet_sendCalls: plainError(4001) } });
  assert.equal(rejected.result.error.code, 4001);
  assert.deepEqual(rejected.requests, [...click, checkBefore(batch), batch]);
  const declined = await pay({ answers: { wallet_sendCalls: plainError(5760) } });
  assert.equal(declined.result.method, "permit");
  assert.deepEqual(declined.requests, [...click, checkBefore(batch), batch, ...permitTail]);
  const capabilitiesRejected = await pay({ answers: { wallet_getCapabilities: plainError(4001) } });
  assert.equal(capabilitiesRejected.result.error.code, 4001);
  assert.deepEqual(capabilitiesRejected.requests, click);
  const failed = await pay({ answers: { ...unsupported, eth_sendTransaction: plainError(-32603) } });
  assert.ok(failed.result.error instanceof MaybeSent, String(failed.result.error));
  assert.equal(failed.result.error.cause.code, -32603);
});

test("each wallet-app link carries the page's origin and path, encoded as its app's documentation asks, and nothing else of its address", () => {
  const page = "https://pay.example/checkout/0193a6b2-7c1e-7000-8000-000000000001/018f3a2c-7b1e-7000-8000-000000000002";
  const location = new URL(`${page}?app_id=x&token=y#hl_secret`);
  assert.deepEqual(walletAppLinks(location), [
    {
      name: "MetaMask",
      href: "https://link.metamask.io/dapp/pay.example/checkout/0193a6b2-7c1e-7000-8000-000000000001/018f3a2c-7b1e-7000-8000-000000000002",
    },
    {
      name: "Trust Wallet",
      href: `https://link.trustwallet.com/open_url?coin_id=60&url=${encodeURIComponent(page)}`,
    },
    {
      name: "Phantom",
      href: `https://phantom.com/ul/browse/${encodeURIComponent(page)}?ref=${encodeURIComponent("https://pay.example")}`,
    },
  ]);
  // A port stays in the address.
  assert.equal(walletAppLinks(new URL("http://127.0.0.1:8080/checkout/a/b?c#d"))[0].href, "https://link.metamask.io/dapp/127.0.0.1:8080/checkout/a/b");
});

test("a checked wallet never forwards a refused request", async () => {
  const forwarded = [];
  const provider = { request: async (request) => forwarded.push(request) };
  const wallet = checkedWallet(provider, order, () => PAYER, () => RECEIVER_CHECK);
  await assert.rejects(wallet.request("eth_sendTransaction", [{ from: PAYER, to: order.token, data: "0x" }]), RequestRefused);
  await wallet.request("eth_chainId", []);
  assert.deepEqual(forwarded, [{ method: "eth_chainId", params: [] }]);
  assert.equal(quantity(order.chainId), CHAIN);
});

test("a checked wallet asks a batch's status only by the id the wallet gave the batch", async () => {
  const forwarded = [];
  const provider = {
    request: async (request) => {
      forwarded.push(request);
      return request.method === "wallet_sendCalls" ? { id: "0xabc" } : { status: 100 };
    },
  };
  const wallet = checkedWallet(provider, order, () => PAYER, () => RECEIVER_CHECK);
  await assert.rejects(wallet.request("wallet_getCallsStatus", ["0xabc"]), RequestRefused);
  await wallet.request(batch.method, batch.params);
  await assert.rejects(wallet.request("wallet_getCallsStatus", ["0xdef"]), RequestRefused);
  await wallet.request("wallet_getCallsStatus", ["0xabc"]);
  assert.deepEqual(
    forwarded.map((request) => request.method),
    ["wallet_sendCalls", "wallet_getCallsStatus"],
  );
});
