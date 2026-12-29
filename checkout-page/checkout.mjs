// What the page decides, apart from the screen: the order as the engine sends it, the checks that
// run before every wallet request that spends and what stands in a payment's way, the one way to
// pay, the waits after a request, and the rule every wallet request passes first. The wallet, the
// engine, the node, and the clock come in as arguments, so the page's tests run this file with
// stand-ins.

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
const ZERO_ADDRESS = `0x${"0".repeat(40)}`;
const SIGNATURE_BYTES = 65;
const SIGNATURE_HALF = 32;
// An Ethereum signature's recovery id is 27 or 28; some wallets give 0 or 1.
const RECOVERY_BASE = 27n;
const RECOVERY_IDS = [27n, 28n];
const DIGITS = /^(?:0|[1-9][0-9]*)$/;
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
    status: oneOf(json.status, ORDER_STATUSES),
    payCutoff: digits(json.pay_cutoff_seconds),
    node: json.node,
  };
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

/** Whether `request` calls the checkout contract: the batch, `payWithPermit`, or `pay`. */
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
 * own refusals in its order, then the token's, then the node's run of the payment. The newest
 * block's time plus the pay cutoff must be before the deadline, since the payment lands in a later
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
  if (reads.revert !== null) return PAYMENT_REVERTS;
  return null;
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
 * `request` ({method, params}) is the request about to be sent, and none at the pay click.
 *
 * First the payer is not the order's receiver (the contract refuses `CallerIsReceiver`), known
 * without a read. Then three reads go out at once: whether the order's receiver is still current
 * (`receiverCurrent`, the engine's answer), the node batch of `checkCalls`, and the wallet's chain.
 * The engine's and the node's requests end at their time limit, and the wallet's at `timeLimit`,
 * so no answer is older than that limit when the request is sent. Their reasons count in order:
 * the node's answer first, so an order the chain holds as paid never gets the text of a changed
 * receiver, then the engine's, last the wallet's chain. A request the engine or the node does not
 * answer stands in the way. Returns the reads, the newest the page has; throws Stopped with the
 * reason, or the wallet's own error at `eth_chainId`.
 *
 * What the checks leave open is the wallet's own confirmation of the request that follows, which
 * the page cannot shorten: while the user holds its window open, the chain, the engine, and the
 * wallet can change. The contract still refuses then what it checks itself, but a receiver
 * replaced in that window is paid until the order's deadline.
 */
export function spendCheck({ order, payer, wallet, receiverCurrent, readNode, timeLimit }) {
  return async (request = null) => {
    if (payer === order.receiver) throw new Stopped("payer_is_receiver");
    const [receiver, node, chain] = await Promise.allSettled([
      receiverCurrent(),
      readNode(checkCalls(order, payer, request)).then(parseChecks),
      walletChain(wallet, timeLimit),
    ]);
    if (node.status === "rejected") throw new Stopped("node_unreachable");
    const reads = node.value;
    const blocked = obstacle(order, reads);
    if (blocked !== null) throw new Stopped(blocked, checkoutError(reads.revert));
    if (receiver.status === "rejected") throw new Stopped("engine_unreachable");
    if (!receiver.value) throw new Stopped("receiver_changed");
    if (chain.status === "rejected") throw chain.reason;
    if (chain.value !== order.chainId) throw new Stopped("wrong_chain");
    return reads;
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

/** The `wallet_sendCalls` request: the exact approval and the payment, atomically. */
export function batchRequest(order, payer) {
  return {
    version: SEND_CALLS_VERSION,
    chainId: quantity(order.chainId),
    from: payer,
    atomicRequired: true,
    calls: [
      { to: order.token, data: approveData(order.checkout, order.amount) },
      { to: order.checkout, data: payData(termsOf(order), order.signature) },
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

/** The error to throw after `error` answered a request that sends: the user's rejection and the
 * page's own refusal of the request as they are, since nothing was sent then; any other error as
 * MaybeSent. */
const afterSend = (error) => (userRejected(error) || error instanceof RequestRefused ? error : new MaybeSent(error));

/** Whether `check` lets `request` go; false when only the node's run of the payment reverted, for
 * a reason other than the checkout contract's own refusal: a revert of another contract, or
 * `PermitFailed`, after which the exact approval can still pay. */
async function runsOnTheNode(check, request) {
  try {
    await check(request);
    return true;
  } catch (error) {
    if (error instanceof Stopped && error.reason === PAYMENT_REVERTS && [null, PERMIT_FAILED].includes(error.contractError)) return false;
    throw error;
  }
}

/**
 * Pays `order` from `payer` by the first method that works: an atomic batch, a permit, or an
 * exact approval. `check` is `spendCheck`'s function: it runs at the pay click and right before
 * each request that sends a transaction or a batch, and its reads are the newest the page has.
 * `wallet.request` asks the wallet, and `waitForApproval` resolves once the approval is on chain.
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
export async function payOrder({ order, payer, wallet, check, waitForApproval, timeLimit, start = { way: "batch" } }) {
  const ask = (request) => wallet.request(request.method, request.params);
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
  let reads = await check();
  if (start.way === "batch") {
    const chainHex = quantity(order.chainId);
    let capabilities = null;
    try {
      capabilities = await within(ask({ method: "wallet_getCapabilities", params: [payer, [chainHex]] }), timeLimit);
    } catch (error) {
      if (userRejected(error) || unauthorized(error)) throw error;
    }
    if (atomicReady(capabilities, chainHex)) {
      const batch = { method: "wallet_sendCalls", params: [batchRequest(order, payer)] };
      reads = await check(batch);
      try {
        return { method: "batch", answer: await ask(batch) };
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
      if (userRejected(error) || unauthorized(error)) throw error;
    }
    const permit = splitSignature(signature);
    if (permit !== null) {
      const payment = sendTransaction(payer, order.checkout, payWithPermitData(terms, order.signature, permit));
      if (await runsOnTheNode(check, payment)) {
        return { method: "permit", answer: await send(payment, "approval") };
      }
    }
  }

  if (reads.allowance < order.amount) {
    const approval = sendTransaction(payer, order.token, approveData(order.checkout, order.amount));
    await check(approval);
    await waitForApproval(await send(approval, "approval"));
  }
  const payment = sendTransaction(payer, order.checkout, payData(terms, order.signature));
  await check(payment);
  return { method: "approval", answer: await send(payment, "approval") };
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

function transactionAllowed(params, order, payer) {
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
  if (tx.to === order.checkout) {
    const permit = permitOfPayWithPermit(tx.data);
    return (
      tx.data === payData(terms, order.signature) ||
      (permit !== null && tx.data === payWithPermitData(terms, order.signature, permit))
    );
  }
  return false;
}

/** Whether the page may send the wallet `method` with `params` for `order`, once `payer` (null
 * before the wallet named an account) is known. A transaction or a call goes only to the order's
 * token or checkout contract and carries no ETH; an approval or a permit names only the checkout
 * contract as spender and only the order's amount; a payment carries the order's own terms and
 * signature; a batch's status is asked only by the id the wallet gave this order's batch
 * (`batchId`, null before). */
export function allowedRequest(method, params, order, { payer, batchId = null }) {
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
      return payer !== null && sameJson(params, [batchRequest(order, payer)]);
    case "wallet_getCallsStatus":
      return batchId !== null && sameJson(params, [batchId]);
    case "eth_signTypedData_v4":
      return payer !== null && permitAllowed(params, order, payer);
    case "eth_sendTransaction":
      return payer !== null && transactionAllowed(params, order, payer);
    default:
      return false;
  }
}

/** `provider` behind `allowedRequest`, with the payer `payerOf()`: a request the order does not
 * name never reaches it. It keeps the id the wallet answers to the batch, the one id whose status
 * it lets the page ask. */
export function checkedWallet(provider, order, payerOf) {
  let batchId = null;
  return {
    async request(method, params) {
      let allowed = false;
      try {
        allowed = allowedRequest(method, params, order, { payer: payerOf(), batchId });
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
