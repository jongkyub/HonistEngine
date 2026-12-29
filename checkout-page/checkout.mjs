// What the page decides, apart from the screen: the order and the receiver check as the engine
// sends them, the checks that run before every wallet request that spends and what stands in a
// payment's way, the one way to pay, the waits after a request, the time left to confirm a
// payment, and the rule every wallet request passes first. The wallet, the engine, the node, and
// the clock come in as arguments, so the page's tests run this file with stand-ins.

import {
  address,
  approveData,
  checkoutError,
  decodeAddress,
  decodeBool,
  decodeBytes32,
  decodeString,
  decodeUint,
  fromHex,
  parseChainId,
  parseQuantity,
  payData,
  payWithPermitData,
  permitOfPayWithPermit,
  quantity,
  reads as calls,
  toHex,
} from "./abi.mjs";
import { domainSeparator, permitTypedData } from "./eip712.mjs";
import { Reverted } from "./rpc.mjs";

/** EIP-1193: the user rejected the request in the wallet. */
export const USER_REJECTED = 4001;
/** EIP-1193: the user has not authorized the method or the account. Base Account's SDK ends its
 * connection when it answers so, and the page then offers the wallets again. */
export const UNAUTHORIZED = 4100;
/** EIP-1193: the provider does not support the method. */
export const UNSUPPORTED_METHOD = 4200;
/** JSON-RPC 2.0: the method does not exist. */
export const METHOD_NOT_FOUND = -32601;
/** EIP-5792: the wallet does not support a capability the request did not mark optional. */
export const UNSUPPORTED_CAPABILITY = 5700;
/** EIP-5792: the wallet does not support the request's chain id. */
export const UNSUPPORTED_CHAIN = 5710;
/** EIP-5792: the batch is too large for the wallet to process. */
export const BUNDLE_TOO_LARGE = 5740;
/** EIP-5792: the wallet can run the calls atomically after an account upgrade, and the user
 * declined the upgrade. The payment itself was not declined. */
export const ATOMIC_UPGRADE_REJECTED = 5750;
/** EIP-5792: the wallet cannot run the calls atomically, which the request requires. */
export const ATOMICITY_NOT_SUPPORTED = 5760;
/** JSON-RPC 2.0, listed by EIP-5792 for `wallet_sendCalls`: the wallet cannot parse the request. */
export const INVALID_PARAMS = -32602;
/** The `wallet_sendCalls` errors that say the wallet did not take the batch, after which the page
 * pays by permit. */
const BATCH_DECLINED = [
  UNSUPPORTED_CAPABILITY,
  UNSUPPORTED_CHAIN,
  BUNDLE_TOO_LARGE,
  ATOMIC_UPGRADE_REJECTED,
  ATOMICITY_NOT_SUPPORTED,
  INVALID_PARAMS,
];
/** EIP-5792: the version of `wallet_sendCalls` the page speaks. */
export const SEND_CALLS_VERSION = "2.0.0";
/** EIP-5792: a `wallet_getCallsStatus` status from this one up is a batch that failed: 4xx off
 * chain, 5xx reverted in full, 6xx reverted in part. */
const CALLS_FAILED_FROM = 400;
/** EIP-5792: the key under which a wallet lists the capabilities it has on every chain. */
const ALL_CHAINS = "0x0";
const ATOMIC_STATUSES = ["supported", "ready"];
const RECEIPT_SUCCESS = "0x1";
const MILLISECONDS_PER_SECOND = 1_000;
/** `timeLeftText` once no time is left. The time left counts by the faster of the browser's two
 * clocks (`secondsLeft`), and a clock set forward reaches zero early, so the text says only that a
 * confirmation may fail. */
export const TIME_UP_TEXT =
  "Do not confirm this payment now. A confirmation may fail on chain and cost the network fee. Reject the request in your wallet, then reload this page to pay.";
const ZERO_ADDRESS = `0x${"0".repeat(40)}`;
const SIGNATURE_BYTES = 65;
const SIGNATURE_TEXT = /^0x[0-9a-fA-F]{130}$/;
const SIGNATURE_HALF = 32;
const UINT64_LIMIT = 1n << 64n;
// An Ethereum signature's recovery id is 27 or 28; some wallets give 0 or 1.
const RECOVERY_BASE = 27n;
const RECOVERY_IDS = [27n, 28n];
const DIGITS = /^(?:0|[1-9][0-9]*)$/;
const ORDER_KINDS = ["purchase", "send"];
const ORDER_STATUSES = ["waiting", "unsafe", "finalized", "expired"];

/** How long the page waits for its approval to reach the chain. Base Sepolia made one block every
 * 0.2 seconds where docs/requirements.md measured it (the line on finality), so about 300 blocks
 * pass in this time, and an approval sent with the wallet's own fee lands in one of the first few.
 * After it the page offers to try again, and the next pay click reads the allowance anew. */
export const APPROVAL_WAIT_MILLISECONDS = 60_000;
/** How often the page reads the chain while it waits for the approval: about every 5 blocks at
 * that measured pace. */
export const APPROVAL_POLL_MILLISECONDS = 1_000;

/** The check's reason for an order the chain holds as paid. It outranks every other reason. */
export const ON_CHAIN = "on_chain";
/** The check's reason for a payment that the node's run of it shows reverting. */
export const PAYMENT_REVERTS = "payment_reverts";
/** The check's reason for a receiver check whose `checkedAt` lies outside the page's own window on
 * the newest block's time (`RECEIVER_CHECK_MAX_AGE_SECONDS`), or which the node's run of the
 * payment shows outside the contract's. A new check can pass, so the page offers a retry. */
export const RECEIVER_CHECK_WINDOW = "receiver_check_window";

/** How many seconds after its `checkedAt` the checkout contract takes a receiver check: the
 * contract's `RECEIVER_CHECK_LIFETIME`. */
export const RECEIVER_CHECK_LIFETIME_SECONDS = 120n;
/** The page asks the wallet only while the newest block's time minus the receiver check's
 * `checkedAt` is from 0 to this. The engine creates an order only while its newest stored block is
 * at most 30 seconds old (`MAX_NEWEST_BLOCK_AGE`), and dates a check 10 seconds before that block
 * (`RECEIVER_CHECK_BACKDATE`): 30 + 10 = 40, so the page pays an order the engine just created, and
 * the user has at least the other 80 of the contract's 120 seconds to confirm. Outside it, the
 * engine's reader is behind, or the page's node is behind the engine. */
export const RECEIVER_CHECK_MAX_AGE_SECONDS = 40n;
/** How long before the end of the time to confirm (`confirmEnd`) the page's time-left text says
 * that time is up: a transaction the user confirms now lands in a later block. 6 seconds are about
 * 30 Base blocks, which come five a second: a first value, measured anew at the Base Sepolia
 * deploy. */
export const CONFIRM_MARGIN_SECONDS = 6;
/** The reason for an order whose checkout contract names another signing key than the engine's:
 * the engine's receiver route refuses it with 409 and this code, and no receiver check can pass
 * that contract. */
export const SIGNING_KEY_ROTATED = "signing_key_rotated";
/** The checkout contract's error that a new receiver check can pass. */
const OUTSIDE_WINDOW = "ReceiverCheckOutsideWindow";
/** The checkout contract's error after which a payment by exact approval can still go through:
 * the permit failed, and the allowance is below the amount. */
const PERMIT_FAILED = "PermitFailed";
/** The reason for a wallet that gave no answer to `eth_chainId` within the time limit. */
export const CHAIN_UNANSWERED = "chain_unanswered";

export class OrderError extends Error {}

/** The wallet answered a request that sends a transaction or a batch with an error other than the
 * user's rejection, so the request may still have been sent: a wallet can send and then answer
 * with an error. `cause` is the wallet's error. */
export class MaybeSent extends Error {
  constructor(cause) {
    super("the wallet answered with an error after a request that sends");
    this.cause = cause;
  }
}

/** The approval sent on the exact-approval path failed on chain, in block `block`. */
export class ApprovalFailed extends Error {
  constructor(block) {
    super("the approval failed on chain");
    this.block = block;
  }
}

/** The approval sent on the exact-approval path did not reach the chain in time. */
export class ApprovalMissing extends Error {}

/** The page built a wallet request that the signed order does not name. */
export class RequestRefused extends Error {}

/** A check found something in the payment's way; `reason` names it. `contractError` names the
 * checkout contract's own error the node's run of the payment reverted with, or is null. */
export class Stopped extends Error {
  constructor(reason, contractError = null) {
    super(`the payment stopped: ${reason}`);
    this.reason = reason;
    this.contractError = contractError;
  }
}

function digits(value) {
  if (typeof value !== "string" || !DIGITS.test(value)) {
    throw new OrderError("a number that is not a string of digits");
  }
  return BigInt(value);
}

function oneOf(value, allowed) {
  if (!allowed.includes(value)) {
    throw new OrderError("a value the page does not know");
  }
  return value;
}

/** The engine's order answer, checked field by field. Addresses are lowercase, and numbers are
 * BigInts. */
export function parseOrder(json) {
  const terms = json.terms;
  if (typeof json.app_name !== "string" || typeof json.node !== "string") {
    throw new OrderError("an order answer without an app name or a node");
  }
  if (!/^0x[0-9a-fA-F]{32}$/.test(terms.order_id) || !/^0x[0-9a-fA-F]+$/.test(json.signature)) {
    throw new OrderError("an order id or a signature that is not hex");
  }
  if (!Number.isInteger(json.token_decimals) || json.token_decimals < 0) {
    throw new OrderError("token decimals that are not a whole number");
  }
  return {
    orderId: terms.order_id.toLowerCase(),
    token: address(terms.token),
    amount: digits(terms.amount),
    receiver: address(terms.receiver),
    deadline: digits(terms.deadline),
    signature: json.signature.toLowerCase(),
    checkout: address(json.checkout_contract),
    chainId: digits(json.chain_id),
    decimals: json.token_decimals,
    appName: json.app_name,
    kind: oneOf(json.kind, ORDER_KINDS),
    status: oneOf(json.status, ORDER_STATUSES),
    payCutoff: digits(json.pay_cutoff_seconds),
    node: json.node,
  };
}

/** The engine's receiver answer: `{ current, check }`, where `check` holds the receiver check's
 * `checkedAt` (a BigInt) and its 65-byte `signature` while the receiver is current, and is null
 * when it is not; or, for the refusal with the code SIGNING_KEY_ROTATED, `{ check: null,
 * keyRotated: true }`. A current receiver with no well-formed check does not parse. */
export function parseReceiver(json) {
  if (json?.code === SIGNING_KEY_ROTATED) {
    return { check: null, keyRotated: true };
  }
  if (typeof json?.receiver_current !== "boolean") {
    throw new OrderError("a receiver answer without receiver_current");
  }
  if (!json.receiver_current) {
    return { current: false, check: null };
  }
  const check = json.receiver_check;
  if (typeof check?.signature !== "string" || !SIGNATURE_TEXT.test(check.signature)) {
    throw new OrderError("a receiver check whose signature is not 65 bytes");
  }
  const checkedAt = digits(check.checked_at);
  if (checkedAt >= UINT64_LIMIT) {
    throw new OrderError("a receiver check's checked_at above uint64");
  }
  return { current: true, check: { checkedAt, signature: check.signature.toLowerCase() } };
}

function termsOf(order) {
  return {
    orderId: order.orderId,
    token: order.token,
    amount: order.amount,
    receiver: order.receiver,
    deadline: order.deadline,
  };
}

const ethCall = (to, data) => ({ method: "eth_call", params: [{ to, data }, "latest"] });

/** The reads the page makes once it has the order: the gas price for the fee estimate and the
 * token's symbol. */
export function tokenCalls(order) {
  return [{ method: "eth_gasPrice", params: [] }, ethCall(order.token, calls.symbol())];
}

/** The answers of `tokenCalls`, decoded. */
export function parseToken([gasPrice, symbol]) {
  return { gasPrice: parseQuantity(gasPrice), symbol: decodeString(symbol) };
}

/** Whether `request` calls the checkout contract: the batch, `payWithPermit`, or `pay`. Each
 * carries a receiver check. */
export function callsCheckout(order, request) {
  return request?.method === "wallet_sendCalls" || (request?.method === "eth_sendTransaction" && request.params[0].to === order.checkout);
}

/** The calls of the node batch of every check, in order: what stands in the payment's way, the
 * payer's allowance and permit nonce, the token's permit domain (read at each payment, decision 9
 * of docs/checkout-contract.md), and, when `request` sends a transaction to the checkout contract,
 * that transaction run from the payer, whose revert does not fail the batch. */
export function checkCalls(order, payer, request) {
  const batch = [
    ethCall(order.checkout, calls.paidBy(order.orderId)),
    ethCall(order.token, calls.paused()),
    ethCall(order.token, calls.isBlacklisted(payer)),
    ethCall(order.token, calls.isBlacklisted(order.receiver)),
    ethCall(order.token, calls.isBlacklisted(order.checkout)),
    ethCall(order.checkout, calls.retired()),
    ethCall(order.token, calls.balanceOf(payer)),
    { method: "eth_getBlockByNumber", params: ["latest", false] },
    ethCall(order.token, calls.allowance(payer, order.checkout)),
    ethCall(order.token, calls.nonces(payer)),
    ethCall(order.token, calls.name()),
    ethCall(order.token, calls.version()),
    ethCall(order.token, calls.domainSeparator()),
  ];
  const transaction = request?.method === "eth_sendTransaction" ? request.params[0] : null;
  if (transaction?.to === order.checkout) {
    batch.push({ method: "eth_call", params: [{ from: payer, to: transaction.to, data: transaction.data }, "latest"], mayRevert: true });
  }
  return batch;
}

/** The answers of `checkCalls`, decoded. Throws when one does not decode. */
export function parseChecks(answers) {
  const [paidBy, paused, payer, receiver, checkout, retired, balance, block, allowance, nonce, name, version, separator, run] =
    answers;
  if (block === null || typeof block !== "object") {
    throw new OrderError("no latest block");
  }
  return {
    paidBy: decodeAddress(paidBy),
    paused: decodeBool(paused),
    payerBlacklisted: decodeBool(payer),
    receiverBlacklisted: decodeBool(receiver),
    checkoutBlacklisted: decodeBool(checkout),
    retired: decodeBool(retired),
    balance: decodeUint(balance),
    blockTime: parseQuantity(block.timestamp),
    allowance: decodeUint(allowance),
    nonce: decodeUint(nonce),
    name: decodeString(name),
    version: decodeString(version),
    separator: decodeBytes32(separator),
    revert: run instanceof Reverted ? run.data : null,
  };
}

/** What stands in the way of paying `order` now, by the reads of a check, or null when nothing
 * does. A payment on the chain comes first and outranks every other reason. Then the contract's
 * own refusals in its order, then the token's, then the node's run of the payment: a receiver
 * check outside the contract's window when the run reverted with `ReceiverCheckOutsideWindow`,
 * since a new check can pass, and a payment that reverts for any other revert. The newest block's
 * time plus the pay cutoff must be before the deadline, since the payment lands in a later
 * block. */
export function obstacle(order, reads) {
  if (reads.paidBy !== ZERO_ADDRESS) return ON_CHAIN;
  if (reads.retired) return "retired";
  if (reads.blockTime + order.payCutoff >= order.deadline) return "deadline";
  if (reads.paused) return "paused";
  if (reads.payerBlacklisted) return "payer_blacklisted";
  if (reads.receiverBlacklisted) return "receiver_blacklisted";
  if (reads.checkoutBlacklisted) return "checkout_blacklisted";
  if (reads.balance < order.amount) return "balance";
  if (reads.revert !== null) return checkoutError(reads.revert) === OUTSIDE_WINDOW ? RECEIVER_CHECK_WINDOW : PAYMENT_REVERTS;
  return null;
}

/** The page's own window on a receiver check: the newest block's time `blockTime` minus the
 * check's `checkedAt` from 0 to RECEIVER_CHECK_MAX_AGE_SECONDS. */
export function inWindow(blockTime, checkedAt) {
  const age = blockTime - checkedAt;
  return age >= 0n && age <= RECEIVER_CHECK_MAX_AGE_SECONDS;
}

/** The first chain time at which a payment of `order` with the receiver check dated `checkedAt`
 * can no longer go through, the earlier of two: the end of the check's lifetime, `checkedAt` plus
 * RECEIVER_CHECK_LIFETIME_SECONDS, and the order's deadline less its pay cutoff, from which the
 * page's own deadline rule (`obstacle`) stops the order. */
export function confirmEnd(order, checkedAt) {
  const checkEnd = checkedAt + RECEIVER_CHECK_LIFETIME_SECONDS;
  const deadlineEnd = order.deadline - order.payCutoff;
  return checkEnd < deadlineEnd ? checkEnd : deadlineEnd;
}

/** The reason the page stops with when no time to confirm a request is left in `window` at the
 * browser's clocks `now` (`secondsLeft`), or null while time is left: the order's deadline, a
 * final stop, when the order's deadline less its pay cutoff is the end of the time to confirm
 * (`confirmEnd`), and otherwise the receiver check's window, after which a new check moves the
 * end. */
export function timeUp(order, window, now) {
  if (secondsLeft(window, now) > 0) return null;
  return window.end === order.deadline - order.payCutoff ? "deadline" : RECEIVER_CHECK_WINDOW;
}

/** The whole seconds left to confirm a wallet request that carries the receiver check of `window`,
 * at `now`, the browser's two clocks (`{ monotonic, wall }`, in milliseconds): the chain time from
 * now to CONFIRM_MARGIN_SECONDS before the window's `end` (`confirmEnd`). Chain time now is the
 * newest block's time `blockTime` the node gave at the clocks `readAt`, plus the time since that
 * read, which is the larger of what the two clocks counted: the monotonic clock can stop while the
 * computer sleeps, and the wall clock can be set back. Never below zero. */
export function secondsLeft({ end, blockTime, readAt }, now) {
  const sinceRead = Math.max(now.monotonic - readAt.monotonic, now.wall - readAt.wall) / MILLISECONDS_PER_SECOND;
  return Math.max(0, Math.floor(Number(end - blockTime) - sinceRead - CONFIRM_MARGIN_SECONDS));
}

/** The page's text while a wallet request that carries a receiver check waits for the user, with
 * `seconds` left: the time to confirm, and once none is left, that a confirmation may fail on chain
 * and cost the network fee, so the user rejects the request and starts again. The page cannot take
 * back a request it gave the wallet. */
export function timeLeftText(seconds) {
  if (seconds > 0) {
    return `Confirm the payment in your wallet within ${seconds} ${seconds === 1 ? "second" : "seconds"}.`;
  }
  return TIME_UP_TEXT;
}

/** What `within` gives in place of an answer that did not come in time. */
const NO_ANSWER = Symbol("no answer");

/** `answer`, a wallet request the user does not confirm, or NO_ANSWER once `timeLimit()` resolves
 * first. */
const within = (answer, timeLimit) => Promise.race([answer, timeLimit().then(() => NO_ANSWER)]);

/** The chain the wallet is on, by its `eth_chainId` answer within the time limit. Throws
 * Stopped(CHAIN_UNANSWERED) when no answer comes before `timeLimit()` resolves, and the wallet's
 * own error when it answers with one. */
export async function walletChain(wallet, timeLimit) {
  const answer = await within(wallet.request("eth_chainId", []), timeLimit);
  if (answer === NO_ANSWER) throw new Stopped(CHAIN_UNANSWERED);
  return parseChainId(answer);
}

/**
 * The checks of a payment, as one function that runs at the pay click and again right before each
 * wallet request that sends a transaction or a batch, so the three ways to pay check alike.
 * `build` gives the request about to be sent from the receiver check it is to carry
 * (`(check) => {method, params}`), and is null at the pay click.
 *
 * First the payer is not the order's receiver (the contract refuses `CallerIsReceiver`), known
 * without a read. Then the engine's receiver answer (`receiverAnswer`, which `parseReceiver`
 * gives), and only once it has come, the request built with its check, so a check from an earlier
 * answer never goes into a request. Then two reads go out at once: the node batch of `checkCalls`,
 * in which the node runs that same request, and the wallet's chain. The engine's and the node's
 * requests end at their time limit, and the wallet's at `timeLimit`. Their reasons count in order:
 * the node's answer first, so an order the chain holds as paid never gets the text of a changed
 * receiver, then the engine's (no answer, then a signing key the engine no longer holds, then a
 * changed receiver), then the page's own window on the receiver check (`inWindow`), then, at the
 * pay click alone, the time left to confirm read from `now()` once both reads have ended
 * (`timeUp`), last the wallet's chain. Before a request that signs or sends, `payOrder` reads the
 * time left at the moment it asks. A request the engine or the node does not answer stands in the
 * way. Returns the reads, the newest the page has, the request built (null at the pay click), and
 * the window for the time left to confirm (`secondsLeft`): its end (`confirmEnd`), the newest
 * block's time, and `now()`, the browser's two clocks, read when the node answered; throws
 * Stopped with the reason, or the wallet's own error at `eth_chainId`.
 *
 * What the checks leave open is the wallet's own confirmation of the request that follows, which
 * the page cannot shorten: while the user holds its window open, the chain, the engine, and the
 * wallet can change. The contract still refuses then what it checks itself, and a receiver
 * replaced in that window is paid only within the receiver check's lifetime from its `checkedAt`.
 */
export function spendCheck({ order, payer, wallet, receiverAnswer, readNode, timeLimit, now }) {
  return async (build = null) => {
    if (payer === order.receiver) throw new Stopped("payer_is_receiver");
    const receiver = await receiverAnswer().catch(() => null);
    const check = receiver?.check ?? null;
    const request = build !== null && check !== null ? build(check) : null;
    let readAt = null;
    const [node, chain] = await Promise.allSettled([
      readNode(checkCalls(order, payer, request)).then((answers) => {
        readAt = now();
        return parseChecks(answers);
      }),
      walletChain(wallet, timeLimit),
    ]);
    if (node.status === "rejected") throw new Stopped("node_unreachable");
    const reads = node.value;
    const blocked = obstacle(order, reads);
    if (blocked !== null) throw new Stopped(blocked, checkoutError(reads.revert));
    if (receiver === null) throw new Stopped("engine_unreachable");
    if (receiver.keyRotated) throw new Stopped(SIGNING_KEY_ROTATED);
    if (check === null) throw new Stopped("receiver_changed");
    if (!inWindow(reads.blockTime, check.checkedAt)) throw new Stopped(RECEIVER_CHECK_WINDOW);
    const window = { end: confirmEnd(order, check.checkedAt), blockTime: reads.blockTime, readAt };
    const late = build === null ? timeUp(order, window, now()) : null;
    if (late !== null) throw new Stopped(late);
    if (chain.status === "rejected") throw chain.reason;
    if (chain.value !== order.chainId) throw new Stopped("wrong_chain");
    return { reads, request, window };
  };
}

/** Whether the `wallet_getCapabilities` answer reports the `atomic` capability for the chain
 * `chainHex`, in either of two shapes: EIP-5792's `status` of exactly `supported` or `ready`, and
 * Base Account's `supported: true`. A `status` that is any other string, in another letter case or
 * with spaces too, means no batch, whatever `supported` says. The chain's own entry counts, or,
 * when the answer has none, the entry 0x0, under which a wallet lists a capability it has on every
 * chain; an entry of any other chain never counts. */
export function atomicReady(capabilities, chainHex) {
  if (capabilities === null || typeof capabilities !== "object") {
    return false;
  }
  const chain = BigInt(chainHex);
  const entry = (wanted) => {
    for (const [key, value] of Object.entries(capabilities)) {
      try {
        if (BigInt(key) === wanted) return value;
      } catch {
        // A key that is not a chain id names no chain.
      }
    }
    return undefined;
  };
  const atomic = entry(chain)?.atomic ?? entry(BigInt(ALL_CHAINS))?.atomic;
  if (typeof atomic?.status === "string") return ATOMIC_STATUSES.includes(atomic.status);
  return atomic?.supported === true;
}

/** The `wallet_sendCalls` request: the exact approval and the payment with the receiver check
 * `check`, atomically. */
export function batchRequest(order, payer, check) {
  return {
    version: SEND_CALLS_VERSION,
    chainId: quantity(order.chainId),
    from: payer,
    atomicRequired: true,
    calls: [
      { to: order.token, data: approveData(order.checkout, order.amount) },
      { to: order.checkout, data: payData(termsOf(order), order.signature, check) },
    ],
  };
}

/** `v`, `r`, and `s` of a 65-byte signature (r, s, v), or null for any other signature. */
export function splitSignature(signature) {
  let bytes;
  try {
    bytes = fromHex(signature);
  } catch {
    return null;
  }
  if (bytes.length !== SIGNATURE_BYTES) {
    return null;
  }
  let v = BigInt(bytes[SIGNATURE_BYTES - 1]);
  if (v < RECOVERY_BASE) {
    v += RECOVERY_BASE;
  }
  if (!RECOVERY_IDS.includes(v)) {
    return null;
  }
  return {
    v,
    r: toHex(bytes.slice(0, SIGNATURE_HALF)),
    s: toHex(bytes.slice(SIGNATURE_HALF, 2 * SIGNATURE_HALF)),
  };
}

const sendTransaction = (payer, to, data) => ({ method: "eth_sendTransaction", params: [{ from: payer, to, data }] });

const codeOf = (error) => (error !== null && typeof error === "object" ? error.code : undefined);
const userRejected = (error) => codeOf(error) === USER_REJECTED;
const unauthorized = (error) => codeOf(error) === UNAUTHORIZED;
const methodUnknown = (error) => [UNSUPPORTED_METHOD, METHOD_NOT_FOUND].includes(codeOf(error));
const batchDeclined = (error) => BATCH_DECLINED.includes(codeOf(error)) || methodUnknown(error);

/** The wallet requests that sign or send, which go out only while time to confirm is left. */
const SIGNS_OR_SENDS = ["wallet_sendCalls", "eth_signTypedData_v4", "eth_sendTransaction"];

/** The error to throw after `error` answered a request that sends: the user's rejection, the
 * page's own refusal of the request, and the page's stop before it asked (Stopped), as they are,
 * since nothing was sent then; any other error as MaybeSent. */
const afterSend = (error) =>
  userRejected(error) || error instanceof RequestRefused || error instanceof Stopped ? error : new MaybeSent(error);

/** What `check` gives for the request `build` makes, or null when only the node's run of the
 * payment reverted, for a reason other than the checkout contract's own refusal: a revert of
 * another contract, or `PermitFailed`, after which the exact approval can still pay. */
async function runsOnTheNode(check, build) {
  try {
    return await check(build);
  } catch (error) {
    if (error instanceof Stopped && error.reason === PAYMENT_REVERTS && [null, PERMIT_FAILED].includes(error.contractError)) return null;
    throw error;
  }
}

/**
 * Pays `order` from `payer` by the first method that works: an atomic batch, a permit, or an
 * exact approval. `check` is `spendCheck`'s function: it runs at the pay click and right before
 * each request that sends a transaction or a batch, builds that request, the batch, `payWithPermit`,
 * or `pay` with the receiver check it just fetched, and its reads and its window are the newest the
 * page has. `wallet.request` asks the wallet, `waitForApproval` resolves once the approval is on
 * chain, and `now()` gives the browser's two clocks.
 *
 * Every wallet request of the payment goes through `ask`, the one place that reads the time left
 * for a request that signs or sends (SIGNS_OR_SENDS): it asks the wallet only while time to
 * confirm is left in the newest check's window at that moment (`timeUp`), and otherwise throws
 * Stopped with the reason, having asked nothing.
 *
 * A rejection in the wallet (4001) ends the payment: the error goes to the caller and no other
 * method is tried. So does an error 4100 at a request that does not send (the capabilities request
 * and the permit signature): the wallet has ended its connection, and a way it lacks is not what
 * that error says. A capabilities request with no answer before `timeLimit()` resolves counts as a
 * wallet with no atomic batch. A batch the wallet refuses with an error of `BATCH_DECLINED`, or as
 * a method it does not know, goes on to the permit. At the permit signature, any other error of
 * the wallet's, and any answer that is not a 65-byte signature, goes on to exact approval: the
 * wallet has sent nothing then, and a signature it did not give moves no money. Any other error at
 * a request that sends (the batch, the approval, `payWithPermit`, `pay`) throws MaybeSent. A
 * payment the node's run shows reverting stops the payment when it is `pay`, and when it is the
 * permit's and the revert is one of the checkout contract's own errors but `PermitFailed`, since
 * an approval cannot change the contract's answer; any other revert of the permit's goes on to
 * exact approval. Returns the method and the wallet's answer to the request that pays.
 *
 * `start.way` is the way this try starts at: "batch", "permit", or "approval". A try that starts
 * past the batch asks for neither the capabilities nor the batch, and one that starts at the exact
 * approval asks for no permit either. A MaybeSent at a way's request that sends moves `start.way`
 * to the next way, so a later try with the same `start` asks the wallet for that way no more. The
 * exact approval is the last way, and a MaybeSent at its approval or at `pay` keeps it there.
 */
export async function payOrder({ order, payer, wallet, check, waitForApproval, timeLimit, now, start = { way: "batch" } }) {
  let reads;
  let window;
  // `check`, which keeps the reads and the window of each check that passes as the newest.
  const checked = async (build) => {
    const passed = await check(build);
    ({ reads, window } = passed);
    return passed;
  };
  const ask = (request) => {
    if (SIGNS_OR_SENDS.includes(request.method)) {
      const late = timeUp(order, window, now());
      if (late !== null) return Promise.reject(new Stopped(late));
    }
    return wallet.request(request.method, request.params);
  };
  // The error to throw after `error` answered a request that sends (`afterSend`). A MaybeSent
  // first moves `start.way` to `next`, the way a later try starts at.
  const sendFailed = (error, next) => {
    const thrown = afterSend(error);
    if (thrown instanceof MaybeSent) start.way = next;
    return thrown;
  };
  const send = (request, next) =>
    ask(request).catch((error) => {
      throw sendFailed(error, next);
    });
  await checked();
  if (start.way === "batch") {
    const chainHex = quantity(order.chainId);
    let capabilities = null;
    try {
      capabilities = await within(ask({ method: "wallet_getCapabilities", params: [payer, [chainHex]] }), timeLimit);
    } catch (error) {
      if (userRejected(error) || unauthorized(error)) throw error;
    }
    if (atomicReady(capabilities, chainHex)) {
      const batch = await checked((receiverCheck) => ({ method: "wallet_sendCalls", params: [batchRequest(order, payer, receiverCheck)] }));
      try {
        return { method: "batch", answer: await ask(batch.request) };
      } catch (error) {
        if (!batchDeclined(error)) throw sendFailed(error, "permit");
      }
    }
  }

  const terms = termsOf(order);
  const domain = { name: reads.name, version: reads.version, chainId: order.chainId, verifyingContract: order.token };
  if (start.way !== "approval" && domainSeparator(domain) === reads.separator) {
    const typedData = permitTypedData({
      name: reads.name,
      version: reads.version,
      chainId: order.chainId,
      token: order.token,
      owner: payer,
      spender: order.checkout,
      value: order.amount,
      nonce: reads.nonce,
      deadline: order.deadline,
    });
    let signature = null;
    try {
      signature = await ask({ method: "eth_signTypedData_v4", params: [payer, JSON.stringify(typedData)] });
    } catch (error) {
      if (userRejected(error) || unauthorized(error) || error instanceof Stopped) throw error;
    }
    const permit = splitSignature(signature);
    if (permit !== null) {
      const payment = await runsOnTheNode(checked, (receiverCheck) =>
        sendTransaction(payer, order.checkout, payWithPermitData(terms, order.signature, receiverCheck, permit)),
      );
      if (payment !== null) {
        return { method: "permit", answer: await send(payment.request, "approval") };
      }
    }
  }

  if (reads.allowance < order.amount) {
    const approval = sendTransaction(payer, order.token, approveData(order.checkout, order.amount));
    await checked(() => approval);
    await waitForApproval(await send(approval, "approval"));
  }
  const payment = await checked((receiverCheck) => sendTransaction(payer, order.checkout, payData(terms, order.signature, receiverCheck)));
  return { method: "approval", answer: await send(payment.request, "approval") };
}

/** The block of `receipt`, an `eth_getTransactionReceipt` answer, when it shows a failure, and
 * null when it is no receipt or a success. Throws when that block's number does not decode. */
function failedIn(receipt) {
  if (receipt === null || typeof receipt !== "object" || receipt.status === RECEIPT_SUCCESS) {
    return null;
  }
  return parseQuantity(receipt.blockNumber);
}

/**
 * Waits until the node shows `payer`'s allowance for the checkout contract at or above the
 * order's amount, which an approval sent again under another hash also reaches. Throws
 * ApprovalFailed, with the receipt's block, when the receipt of `hash` shows a failure, and
 * ApprovalMissing when neither happened within APPROVAL_WAIT_MILLISECONDS. A read the node does
 * not answer, or whose answer does not decode, is no news. `sleep` and `now` are the clock.
 */
export async function waitForApproval({ order, payer, hash, readNode, sleep, now }) {
  const reads = [
    { method: "eth_getTransactionReceipt", params: [hash] },
    ethCall(order.token, calls.allowance(payer, order.checkout)),
  ];
  const giveUpAt = now() + APPROVAL_WAIT_MILLISECONDS;
  for (;;) {
    const seen = await readNode(reads)
      .then(([receipt, allowance]) => ({ failed: failedIn(receipt), allowance: decodeUint(allowance) }))
      .catch(() => null);
    if (seen !== null) {
      if (seen.allowance >= order.amount) return;
      if (seen.failed !== null) throw new ApprovalFailed(seen.failed);
    }
    if (now() >= giveUpAt) throw new ApprovalMissing("the approval has not reached the chain");
    await sleep(APPROVAL_POLL_MILLISECONDS);
  }
}

/**
 * A function that tells, each time it runs, whether the payment `sent` (what `payOrder` returned)
 * failed: for a transaction, the node shows its receipt with a failure; for a batch, the wallet's
 * `wallet_getCallsStatus` answers a failure status, asked only of a wallet that knows the method.
 * It resolves to the failure, `{ block }` with the newest block of the receipts it saw (null when
 * the wallet gave none), or to null: any other answer, or none within `timeLimit`, is no news, and
 * so is a receipt whose block number does not decode. The wallet's `receipts` is an array, or one
 * receipt object, which EIP-5792 allows for an atomic batch and which counts as that one receipt.
 * Paid is never decided here: only the engine says an order is paid.
 */
export function failureWatch({ sent, wallet, readNode, timeLimit }) {
  if (sent.method === "batch") {
    const id = sent.answer?.id;
    let asking = typeof id === "string";
    return async () => {
      if (!asking) return null;
      try {
        const answer = await Promise.race([wallet.request("wallet_getCallsStatus", [id]), timeLimit()]);
        if (!Number.isInteger(answer?.status) || answer.status < CALLS_FAILED_FROM) return null;
        let block = null;
        const receipts = answer.receipts ?? [];
        for (const receipt of Array.isArray(receipts) ? receipts : [receipts]) {
          const number = parseQuantity(receipt.blockNumber);
          if (block === null || number > block) block = number;
        }
        return { block };
      } catch (error) {
        if (methodUnknown(error)) asking = false;
        return null;
      }
    };
  }
  return async () => {
    try {
      const [receipt] = await readNode([{ method: "eth_getTransactionReceipt", params: [sent.answer] }]);
      const block = failedIn(receipt);
      return block === null ? null : { block };
    } catch {
      return null;
    }
  };
}

/** The node batch the page reads before it says that nothing was paid: the newest block's number,
 * then the order's payer on the checkout contract at the newest block. */
export function paymentCalls(order) {
  return [{ method: "eth_blockNumber", params: [] }, ethCall(order.checkout, calls.paidBy(order.orderId))];
}

/**
 * Whether the chain holds a payment of `order`, by the reads of `paymentCalls`, which the page
 * makes right before a text that says nothing was paid. `block` is the block of the failed receipt
 * the page saw, or null when it saw none. Throws Stopped("node_unreachable") when the node does
 * not answer, when its answer does not decode, or when its newest block is older than `block`:
 * then the chain does not say that nothing was paid.
 */
export async function paidOnChain({ order, readNode, block }) {
  let newest;
  let paidBy;
  try {
    const [number, payer] = await readNode(paymentCalls(order));
    newest = parseQuantity(number);
    paidBy = decodeAddress(payer);
  } catch {
    throw new Stopped("node_unreachable");
  }
  if (block !== null && newest < block) throw new Stopped("node_unreachable");
  return paidBy !== ZERO_ADDRESS;
}

const sameJson = (a, b) => JSON.stringify(a) === JSON.stringify(b);
const PERMIT_TYPES = permitTypedData({
  name: "",
  version: "",
  chainId: 0n,
  token: ZERO_ADDRESS,
  owner: ZERO_ADDRESS,
  spender: ZERO_ADDRESS,
  value: 0n,
  nonce: 0n,
  deadline: 0n,
}).types;
const TRANSACTION_FIELDS = ["data", "from", "to"];

function permitAllowed(params, order, payer) {
  if (params.length !== 2 || params[0] !== payer || typeof params[1] !== "string") {
    return false;
  }
  const typed = JSON.parse(params[1]);
  return (
    typed.primaryType === "Permit" &&
    sameJson(typed.types, PERMIT_TYPES) &&
    typed.domain.chainId === Number(order.chainId) &&
    typed.domain.verifyingContract === order.token &&
    typed.message.owner === payer &&
    typed.message.spender === order.checkout &&
    typed.message.value === order.amount.toString() &&
    typed.message.deadline === order.deadline.toString()
  );
}

function transactionAllowed(params, order, payer, check) {
  if (params.length !== 1) {
    return false;
  }
  const [tx] = params;
  if (!sameJson(Object.keys(tx).sort(), TRANSACTION_FIELDS) || tx.from !== payer) {
    return false;
  }
  const terms = termsOf(order);
  if (tx.to === order.token) {
    return tx.data === approveData(order.checkout, order.amount);
  }
  if (tx.to === order.checkout && check !== null) {
    const permit = permitOfPayWithPermit(tx.data);
    return (
      tx.data === payData(terms, order.signature, check) ||
      (permit !== null && tx.data === payWithPermitData(terms, order.signature, check, permit))
    );
  }
  return false;
}

/** Whether the page may send the wallet `method` with `params` for `order`, once `payer` (null
 * before the wallet named an account) is known. A transaction or a call goes only to the order's
 * token or checkout contract and carries no ETH; an approval or a permit names only the checkout
 * contract as spender and only the order's amount; a payment carries the order's own terms and
 * signature, and the receiver check `check` of the engine's most recent receiver answer (none
 * when that answer held none, and then no payment goes); a batch's status is asked only by the id
 * the wallet gave this order's batch (`batchId`, null before). */
export function allowedRequest(method, params, order, { payer, batchId = null, check = null }) {
  const chainHex = quantity(order.chainId);
  switch (method) {
    case "eth_requestAccounts":
    case "eth_chainId":
      return sameJson(params, []);
    case "wallet_switchEthereumChain":
      return sameJson(params, [{ chainId: chainHex }]);
    case "wallet_getCapabilities":
      return payer !== null && sameJson(params, [payer, [chainHex]]);
    case "wallet_sendCalls":
      return payer !== null && check !== null && sameJson(params, [batchRequest(order, payer, check)]);
    case "wallet_getCallsStatus":
      return batchId !== null && sameJson(params, [batchId]);
    case "eth_signTypedData_v4":
      return payer !== null && permitAllowed(params, order, payer);
    case "eth_sendTransaction":
      return payer !== null && transactionAllowed(params, order, payer, check);
    default:
      return false;
  }
}

/** `provider` behind `allowedRequest`, with the payer `payerOf()` and the receiver check
 * `checkOf()` of the engine's most recent receiver answer: a request the order does not name
 * never reaches it. It keeps the id the wallet answers to the batch, the one id whose status it
 * lets the page ask. */
export function checkedWallet(provider, order, payerOf, checkOf) {
  let batchId = null;
  return {
    async request(method, params) {
      let allowed = false;
      try {
        allowed = allowedRequest(method, params, order, { payer: payerOf(), batchId, check: checkOf() });
      } catch {
        // A request whose parts do not parse is not one the order names.
      }
      if (!allowed) {
        throw new RequestRefused(`the page refused to send ${method}`);
      }
      const answer = await provider.request({ method, params });
      if (method === "wallet_sendCalls" && typeof answer?.id === "string") {
        batchId = answer.id;
      }
      return answer;
    },
  };
}

/** SLIP-44's coin type of Ethereum, which Trust Wallet's link takes as `coin_id`. */
const ETHEREUM_COIN_TYPE = 60;
/**
 * The wallet apps whose own documentation gives a link that opens a web page inside the app's
 * browser, each as its name and the link to a page at `origin` and `path`, in the form that
 * documentation gives:
 * - MetaMask, docs.metamask.io, "Use deeplinks": `https://link.metamask.io/dapp/{dappUrl}`, the
 *   page's address without its scheme, as in the documentation's example
 *   `https://link.metamask.io/dapp/app.uniswap.org`.
 * - Trust Wallet, its developer guide (github.com/trustwallet/tw-agent-skills,
 *   skills/sdk/references/trust-developer.md): `https://link.trustwallet.com/open_url?coin_id=60&url=`
 *   and the page's address, URL-encoded.
 * - Phantom, docs.phantom.com, "Browse": `https://phantom.com/ul/browse/<url>?ref=<ref>`, the
 *   page's address and the requesting app's address, each URL-encoded.
 */
const WALLET_APP_LINKS = [
  ["MetaMask", (origin, path) => `https://link.metamask.io/dapp/${new URL(origin).host}${path}`],
  [
    "Trust Wallet",
    (origin, path) => `https://link.trustwallet.com/open_url?coin_id=${ETHEREUM_COIN_TYPE}&url=${encodeURIComponent(origin + path)}`,
  ],
  ["Phantom", (origin, path) => `https://phantom.com/ul/browse/${encodeURIComponent(origin + path)}?ref=${encodeURIComponent(origin)}`],
];

/** The links that open the page at `location` inside each wallet app of WALLET_APP_LINKS, as
 * `{ name, href }`: each carries the page's origin and path, and nothing else of its address. */
export function walletAppLinks(location) {
  return WALLET_APP_LINKS.map(([name, link]) => ({ name, href: link(location.origin, location.pathname) }));
}
