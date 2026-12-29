// The checkout page: it shows one order, connects the wallet the user picks, checks at each pay
// click and again right before each wallet request that spends that the payment can go through,
// and asks the wallet to pay only then, with the engine's newest receiver check, and shows the time
// left to confirm. Every value from the engine, the node, or the wallet reaches the screen as
// text.
//
// `main[data-state]` names what the page is doing, and `main[data-reason]` why it stopped.

import { checksummed, address, quantity } from "./abi.mjs";
import { decimalText } from "./amount.mjs";
import {
  ApprovalFailed,
  ApprovalMissing,
  CHAIN_UNANSWERED,
  MaybeSent,
  ON_CHAIN,
  PAYMENT_REVERTS,
  RECEIVER_CHECK_WINDOW,
  RequestRefused,
  SIGNING_KEY_ROTATED,
  Stopped,
  UNAUTHORIZED,
  USER_REJECTED,
  callsCheckout,
  checkedWallet,
  failureWatch,
  paidOnChain,
  parseOrder,
  parseReceiver,
  parseToken,
  payOrder,
  secondsLeft,
  spendCheck,
  timeLeftText,
  tokenCalls,
  waitForApproval,
  walletAppLinks,
  walletChain,
} from "./checkout.mjs";
import { ANSWER_TIME_LIMIT_MILLISECONDS, answerTimeLimit, nodeBatch } from "./rpc.mjs";
import { qrElement } from "./qr.mjs";
import { BASE_ACCOUNT_NAME, baseAccount, discoverWallets, endBaseAccount } from "./wallets.mjs";
import {
  CHECKOUT_METHODS,
  Cancelled,
  WALLETCONNECT_NAME,
  connectWalletConnect,
  endWalletConnect,
  projectIdOf,
} from "./walletconnect.mjs";

// The gas of the costliest single pay call, from two measurements in the appendix of
// docs/checkout-contract.md: 170,278 gas of `payWithPermit` to a receiver that never held USDC,
// with the real USDC contract on a fork of Base Sepolia, measured before the receiver check; and
// 7,894 gas that the receiver check adds to a permit pay, from `forge test --gas-report` with the
// test token. Both are measured anew with the real USDC contract at the Base Sepolia deploy. The
// estimate is that gas at the node's gas price, and leaves out Base's L1 data fee.
const FEE_GAS_UNITS = 170_278n + 7_894n;
const ETH_DECIMALS = 18;
// How often the page reads the engine, and what it sent, while a payment is on its way: about 10
// blocks at the 0.2 seconds a block docs/requirements.md measured on Base Sepolia.
const ENGINE_POLL_MILLISECONDS = 2_000;
const HTTP_NOT_FOUND = 404;
// The status of the receiver route's refusal of an order whose checkout contract names another
// signing key than the engine's (SIGNING_KEY_ROTATED).
const HTTP_CONFLICT = 409;
// The statuses of an order the engine has a payment of. The page shows both as paid.
const PAID_STATUSES = ["unsafe", "finalized"];
// How often the page counts down the time left to confirm a payment.
const COUNTDOWN_MILLISECONDS = 1_000;
// The reasons of a check after which the pay click may simply be tried again.
const RETRY_REASONS = [
  "node_unreachable",
  "engine_unreachable",
  PAYMENT_REVERTS,
  CHAIN_UNANSWERED,
  "wrong_chain",
  RECEIVER_CHECK_WINDOW,
];

const MESSAGES = {
  loading: "Loading the order.",
  unavailable: "This order cannot be found. Go back to the app.",
  load_failed: "The order could not be loaded.",
  ready: "Pick the wallet to pay with.",
  no_wallet: "No wallet found in this browser. Connect Base Account, or open this page in a wallet app.",
  base_account_unavailable: "Base Account could not be loaded.",
  walletconnect_unavailable: "WalletConnect could not be loaded.",
  pairing: "Scan this code with the wallet app on your phone, or open the link on a device that holds a wallet app.",
  disconnected: "Your wallet ended the connection. Pick the wallet to pay with again.",
  connecting: "Confirm in your wallet.",
  connected: "Ready to pay.",
  checking: "Checking that the payment can go through.",
  paying: "Confirm the payment in your wallet.",
  approving: "Waiting for the approval to reach the chain.",
  sent: "Payment sent. Waiting for the network to confirm it.",
  [ON_CHAIN]: "A payment for this order is on the chain. Waiting for the network to confirm it.",
  unsafe: "Paid.",
  finalized: "Paid.",
  expired: "This order expired. Go back to the app for a new order.",
  receiver_changed: "The receiver of this order has changed. Go back to the app for a new order.",
  engine_unreachable: "The receiver of this order could not be confirmed.",
  [RECEIVER_CHECK_WINDOW]: "The receiver of this order could not be confirmed for the chain's current time.",
  retired: "This checkout no longer takes payments. Go back to the app for a new order.",
  [SIGNING_KEY_ROTATED]: "This checkout no longer takes payments. Go back to the app for a new order.",
  deadline: "The time to pay this order has run out. Go back to the app for a new order.",
  paused: "Transfers of this token are paused.",
  payer_blacklisted: "The token's issuer has blocked your wallet.",
  receiver_blacklisted: "The token's issuer has blocked the receiver's wallet.",
  checkout_blacklisted: "The token's issuer has blocked the checkout contract.",
  balance: "Your wallet holds less than the amount.",
  payer_is_receiver: "The wallet you connected is this order's receiver, and cannot pay it.",
  [PAYMENT_REVERTS]: "The payment would fail on chain, so your wallet was not asked to send it.",
  node_unreachable: "The page could not read the chain.",
  [CHAIN_UNANSWERED]: "Your wallet did not say which network it is on.",
  wrong_chain: "Your wallet is on another network, and did not switch.",
  rejected: "You rejected the request in your wallet. Nothing more will be asked.",
  approval_failed: "The approval failed on chain. Nothing was paid.",
  approval_missing: "The approval has not reached the chain yet. Nothing was paid.",
  payment_failed: "The payment failed. Nothing was paid.",
  refused: "The page stopped a wallet request this order does not name.",
  wallet_error: "Your wallet answered with an error: ",
  maybe_sent:
    "The page cannot tell what your wallet sent, and keeps checking the chain for a payment of this order. Your wallet answered with an error: ",
  // Before the text of each stop after a request that sends ended in MaybeSent (`refuse`).
  sent_earlier: "A payment your wallet may have sent earlier can still arrive, and the page keeps checking for it. ",
};

const element = (id) => document.getElementById(id);
const view = {
  main: element("checkout"),
  appName: element("app-name"),
  amount: element("amount"),
  symbol: element("symbol"),
  fee: element("fee"),
  receiver: element("receiver"),
  payer: element("payer"),
  status: element("status"),
  wallets: element("wallets"),
  pay: element("pay"),
  retry: element("retry"),
};
// The operator's WalletConnect project ID, or null when WalletConnect is off.
const walletConnectProject = projectIdOf(view.main);

const [appId, orderId] = window.location.pathname.split("/").slice(-2);
const orderPath = `/v1/checkout/${encodeURIComponent(appId)}/${encodeURIComponent(orderId)}`;
const receiverPath = `${orderPath}/receiver`;

let order = null;
let payer = null;
let wallet = null;
let retryStep = null;
// The receiver check of the engine's most recent receiver answer, null while a receiver read runs
// and after an answer that held none: the one check the wallet's guard lets a payment carry.
let latestCheck = null;
// The timer of the time left to confirm a payment, while one counts down.
let countdown = null;
// The way to pay each pay click starts at (`payOrder`'s `start`), which `payOrder` moves past a way
// whose request that sends ended in MaybeSent. It lives in this page load's memory only, so a
// reload starts at the batch again.
const start = { way: "batch" };
// Whether a request that sends ended in MaybeSent in this page load (`maybeSent`): the payment it
// may have sent can still arrive, so every stop after it keeps watching (`refuse`). It lives in
// this page load's memory only, as `start` does.
let maybeSentEarlier = false;
// The number of the newest watch (`watch`); a watch whose number is older has ended.
let watching = 0;
const wallets = discoverWallets(() => {
  if (view.main.dataset.state === "ready") showWallets();
});

function show(state, { reason = "", text = MESSAGES[reason || state], retry = null } = {}) {
  clearInterval(countdown);
  countdown = null;
  view.main.dataset.state = state;
  view.main.dataset.reason = reason;
  view.status.textContent = text;
  retryStep = retry;
  view.retry.hidden = retry === null;
  view.pay.hidden = state !== "connected";
  if (state !== "ready") view.wallets.replaceChildren();
  if (PAID_STATUSES.includes(state)) {
    endBaseAccount();
    endWalletConnect();
  }
}

/** Shows that the payment stopped for `reason`, with `text` and with `retry` as the step to try
 * again (none when null). Every stop with no watch of its own goes through here, and nothing else
 * shows the state refused. Once a request that sends ended in MaybeSent in this page load, the payment it
 * may have sent can still arrive: the stop then says so before its own text, and watches as
 * `maybeSent` does, reading the engine until it says paid or expired and after each read the
 * order's payer on the chain (`payerOnChain`). */
function refuse(reason, retry = null, text = MESSAGES[reason]) {
  if (!maybeSentEarlier) {
    show("refused", { reason, text, retry });
    return undefined;
  }
  return watch("refused", { shown: { reason, text: MESSAGES.sent_earlier + text, retry }, next: payerOnChain });
}

const sleep = (milliseconds) => new Promise((resolve) => setTimeout(resolve, milliseconds));
// Resolves to null at the time limit of a wallet request the user does not confirm.
const timeLimit = () => sleep(ANSWER_TIME_LIMIT_MILLISECONDS).then(() => null);
const errorText = (error) => String(error?.message ?? error);

/** The engine answered with this HTTP status. */
class EngineError extends Error {
  constructor(status) {
    super(`the engine answered ${status}`);
    this.status = status;
  }
}

/** The engine's JSON answer at `path`, and with `refusal`, the body of an answer with that status
 * too (none when null). A request with no answer within the time limit throws. */
async function engine(path, refusal = null) {
  const response = await fetch(path, { cache: "no-store", credentials: "omit", signal: answerTimeLimit() });
  if (!response.ok && response.status !== refusal) {
    throw new EngineError(response.status);
  }
  return response.json();
}

const readNode = (calls) => nodeBatch(order.node, calls);

function showRow(id, text) {
  const value = element(id);
  value.textContent = text;
  value.hidden = false;
  element(`${id}-label`).hidden = false;
}

async function load() {
  show("loading");
  try {
    order = parseOrder(await engine(orderPath));
  } catch (error) {
    if (error instanceof EngineError && error.status === HTTP_NOT_FOUND) {
      show("unavailable");
    } else {
      refuse("load_failed", load);
    }
    return;
  }
  view.appName.textContent = order.appName;
  view.amount.textContent = decimalText(order.amount, order.decimals);
  if (order.kind === "send") {
    showRow("receiver", checksummed(order.receiver));
  }
  if (order.status !== "waiting") {
    show(order.status);
    return;
  }
  await loadToken();
}

async function loadToken() {
  show("loading");
  try {
    const token = parseToken(await readNode(tokenCalls(order)));
    view.symbol.textContent = token.symbol;
    view.fee.textContent = `about ${decimalText(FEE_GAS_UNITS * token.gasPrice, ETH_DECIMALS)} ETH`;
  } catch {
    refuse("node_unreachable", loadToken);
    return;
  }
  showWallets();
}

/** Offers the wallets: one button for each wallet found in this browser, one for Base Account,
 * one for a phone wallet through WalletConnect while the operator has it on, and, when the browser
 * has no wallet, a link for each wallet app that opens this page in its own browser. */
function showWallets() {
  const found = wallets();
  show("ready", { reason: found.length === 0 ? "no_wallet" : "" });
  const button = (name, connected) => {
    const shown = document.createElement("button");
    shown.type = "button";
    shown.textContent = `Connect ${name}`;
    shown.addEventListener("click", connected);
    return shown;
  };
  const links = found.length === 0 ? walletAppLinks(window.location) : [];
  view.wallets.replaceChildren(
    ...found.map(({ name, provider: chosen }) => button(name, () => connect(chosen))),
    button(BASE_ACCOUNT_NAME, connectBaseAccount),
    ...(walletConnectProject === null ? [] : [button(WALLETCONNECT_NAME, connectPhoneWallet)]),
    ...links.map(({ name, href }) => {
      const link = document.createElement("a");
      link.href = href;
      link.textContent = `Open in ${name}`;
      return link;
    }),
  );
}

/** Loads Base Account's file, at the user's click and not before, and connects its provider. */
async function connectBaseAccount() {
  show("connecting");
  let provider;
  try {
    provider = await baseAccount({ appName: order.appName, chainId: order.chainId });
  } catch {
    refuse("base_account_unavailable", showWallets);
    return;
  }
  await connect(provider);
}

/** Connects a phone wallet through WalletConnect: it loads the file at the user's click, shows the
 * address the phone scans as a QR code and as a link, with a way to cancel, and connects the
 * session's provider once the phone approves. A cancel offers the wallets again. */
async function connectPhoneWallet() {
  show("connecting");
  let cancel;
  const cancelled = new Promise((resolve) => {
    cancel = resolve;
  });
  let provider;
  try {
    provider = await connectWalletConnect({
      projectId: walletConnectProject,
      appName: order.appName,
      chainId: order.chainId,
      methods: CHECKOUT_METHODS,
      showAddress: (uri) => showPairing(uri, cancel),
      cancelled,
    });
  } catch (error) {
    if (error instanceof Cancelled) {
      showWallets();
    } else {
      refuse("walletconnect_unavailable", showWallets);
    }
    return;
  }
  await connect(provider);
}

/** Shows the `wc:` address `uri` as a QR code and as a link, and a button that runs `cancel`. */
function showPairing(uri, cancel) {
  show("pairing");
  const link = document.createElement("a");
  link.href = uri;
  link.textContent = "Open in a wallet app on this device";
  const stop = document.createElement("button");
  stop.type = "button";
  stop.textContent = "Cancel";
  stop.addEventListener("click", cancel);
  view.wallets.replaceChildren(qrElement(document, uri), link, stop);
}

async function connect(chosen) {
  wallet = checkedWallet(chosen, order, () => payer, () => latestCheck);
  payer = null;
  show("connecting");
  try {
    const accounts = await wallet.request("eth_requestAccounts", []);
    payer = address(accounts[0]);
    const chain = await walletChain(wallet, timeLimit);
    if (chain !== order.chainId) {
      try {
        await wallet.request("wallet_switchEthereumChain", [{ chainId: quantity(order.chainId) }]);
      } catch (error) {
        if (error?.code === USER_REJECTED) throw error;
        refuse("wrong_chain", () => connect(chosen));
        return;
      }
    }
  } catch (error) {
    stopped(error, () => connect(chosen));
    return;
  }
  showRow("payer", checksummed(payer));
  show("connected");
}

/** The engine's receiver answer (`parseReceiver`), its 409 refusal of an order whose checkout
 * contract names another signing key included, which also becomes the one whose check the
 * wallet's guard lets a payment carry. */
async function receiverAnswer() {
  latestCheck = null;
  const answer = parseReceiver(await engine(receiverPath, HTTP_CONFLICT));
  latestCheck = answer.check;
  return answer;
}

/** The browser's two clocks, in milliseconds: the monotonic clock, which can stop while the
 * computer sleeps, and the wall clock, which can be set. */
const clocks = () => ({ monotonic: performance.now(), wall: Date.now() });

/** Shows the time left to confirm a wallet request that carries the receiver check of `window`,
 * once a second by the browser's clocks, until the page shows something else. */
function showTimeLeft(window) {
  show("paying");
  const tick = () => {
    view.status.textContent = timeLeftText(secondsLeft(window, clocks()));
  };
  tick();
  countdown = setInterval(tick, COUNTDOWN_MILLISECONDS);
}

/** The checks of `spendCheck` for this order and payer, with the screen saying what happens,
 * through `asking`, the wallet of the pay that runs. Right before a request that carries a
 * receiver check, it runs `waiting`. Once `overtaken()`, a check never ends and shows nothing
 * (`halted`). */
function checks(asking, overtaken, waiting) {
  const check = spendCheck({
    order,
    payer,
    wallet: asking,
    receiverAnswer,
    readNode,
    timeLimit,
    now: clocks,
  });
  return async (build) => {
    if (overtaken()) return halted();
    show("checking");
    const checked = await check(build);
    if (overtaken()) return halted();
    if (callsCheckout(order, checked.request)) {
      showTimeLeft(checked.window);
      waiting();
    } else {
      show("paying");
    }
    return checked;
  };
}

function approvalLands(hash) {
  show("approving");
  return waitForApproval({ order, payer, hash, readNode, sleep, now: Date.now });
}

/** Shows why the payment stopped, with `retry` as the step to try again where the stop offers one.
 * An order the chain holds as paid is watched until the engine says so, an approval that failed or
 * did not land says that nothing was paid only through `nothingPaid`, an error after a request
 * that sends is watched through `maybeSent`, and every other stop goes to `refuse` as
 * `refusalOf` names it. */
function stopped(error, retry = pay) {
  if (error instanceof Stopped && error.reason === ON_CHAIN) return watch(ON_CHAIN);
  if (error instanceof ApprovalFailed) return nothingPaid("approval_failed", error.block);
  if (error instanceof ApprovalMissing) return nothingPaid("approval_missing", null, pay);
  if (error instanceof MaybeSent) return maybeSent(error.cause);
  return refuse(...refusalOf(error, retry));
}

/** The arguments of `refuse` for `error`, a check's reason, the user's rejection, a request the
 * wallet has not authorized, after which the page offers the wallets again, the page's own refusal
 * of a request, or the wallet's error: the reason, then the step to try again (none when left
 * out), then the text when it is not the reason's own. */
function refusalOf(error, retry) {
  if (error instanceof Stopped) return [error.reason, RETRY_REASONS.includes(error.reason) ? retry : null];
  if (error?.code === USER_REJECTED) return ["rejected"];
  if (error?.code === UNAUTHORIZED) return ["disconnected", showWallets];
  if (error instanceof RequestRefused) return ["refused"];
  return ["wallet_error", retry, MESSAGES.wallet_error + errorText(error)];
}

/** Shows the wallet's error `cause` after a request that sends, says that the payment may still
 * have been sent, and offers a retry, the wallets again after a request the wallet has not
 * authorized, while it watches as after a payment it sent: it reads the engine until the engine
 * says paid or expired, and after each read the order's payer on the chain (`payerOnChain`). From
 * then on in this page load, every stop watches the same way (`refuse`). */
function maybeSent(cause) {
  maybeSentEarlier = true;
  const retry = cause?.code === UNAUTHORIZED ? showWallets : pay;
  return watch("maybe_sent", {
    shown: { reason: "wallet_error", text: MESSAGES.maybe_sent + errorText(cause), retry },
    next: payerOnChain,
  });
}

/** The read a watch of a payment that may have been sent makes after each read of the engine: the
 * order's payer on the chain, which moves the page to the payment on the chain once it is set. A
 * read the node does not answer is no news. */
async function payerOnChain() {
  const paid = await paidOnChain({ order, readNode, block: null }).catch(() => false);
  return paid ? () => watch(ON_CHAIN) : null;
}

/** Shows `reason`, a text that says nothing was paid, only once the chain shows no payment of the
 * order, read at or after `block`, the block of the failed receipt (null when the page saw none),
 * and with `retry`. A payment of the order on the chain is watched until the engine says paid; a
 * read that cannot tell shows that the chain could not be read, with a retry. */
async function nothingPaid(reason, block, retry = null) {
  try {
    if (await paidOnChain({ order, readNode, block })) return watch(ON_CHAIN);
  } catch (error) {
    return stopped(error);
  }
  return refuse(reason, retry);
}

/** Ends the watch that runs, if one does. */
const endWatch = () => {
  watching += 1;
};

/** A step of a pay that a watch took over from: it never ends, so nothing of that pay runs after
 * it. */
const halted = () => new Promise(() => {});

/** Pays the order, after it ends any watch, so a retry never leaves two.
 *
 * From the first wallet request that carries a receiver check on, while the wallet's answer is
 * open, it reads the engine and the order's payer on the chain as `maybeSent` does, and leaves the
 * screen as it is (`watch` with no state). A read that fails is no news, and paying never waits
 * for these reads. Once they show a payment, or the engine says the order expired, a watch takes
 * over from this pay (paid, expired, or the payment on the chain): from then on this pay asks the
 * wallet nothing, shows nothing, and starts nothing, and a late answer of the wallet is dropped.
 *
 * After the payment is sent, it watches for its failure on chain (`failureWatch`), and on a
 * failure goes to `nothingPaid`, with a way to try again. */
async function pay() {
  endWatch();
  const own = watching;
  const overtaken = () => own !== watching;
  let reading = false;
  const readWhileWaiting = () => {
    if (reading) return;
    reading = true;
    watch(null, { next: payerOnChain });
  };
  const asking = {
    request: (method, params) => (overtaken() ? halted() : wallet.request(method, params)),
  };
  let sent;
  try {
    sent = await payOrder({
      order,
      payer,
      wallet: asking,
      check: checks(asking, overtaken, readWhileWaiting),
      waitForApproval: (hash) => (overtaken() ? halted() : approvalLands(hash)),
      timeLimit,
      now: clocks,
      start,
    });
  } catch (error) {
    if (overtaken()) return;
    endWatch();
    await stopped(error);
    return;
  }
  if (overtaken()) return;
  const failed = failureWatch({ sent, wallet, readNode, timeLimit });
  await watch("sent", {
    next: async () => {
      const failure = await failed();
      return failure === null ? null : () => nothingPaid("payment_failed", failure.block, pay);
    },
  });
}

/** Shows `state`, with `shown` as the rest of what `show` takes, and reads the engine until it
 * says the order is paid or expired, which it then shows; only the engine says paid. After each
 * read it runs `next`, whose answer is null to read on, or the step the page takes instead. A
 * watch ends once a newer one starts or `pay` starts, so two never run at once. With `state` null,
 * the watch leaves the screen and the watch that runs as they are, and ends with them: the reads
 * of `pay` while the wallet's answer is open. */
async function watch(state, { shown = {}, next = async () => null } = {}) {
  if (state !== null) {
    endWatch();
    show(state, shown);
  }
  const own = watching;
  const ended = () => own !== watching;
  for (;;) {
    await sleep(ENGINE_POLL_MILLISECONDS);
    if (ended()) return undefined;
    let latest = null;
    try {
      latest = parseOrder(await engine(orderPath));
    } catch {
      // No answer this time: the next read follows.
    }
    if (ended()) return undefined;
    if (latest !== null && PAID_STATUSES.includes(latest.status)) {
      endWatch();
      show("unsafe");
      return undefined;
    }
    if (latest?.status === "expired") {
      endWatch();
      show("expired");
      return undefined;
    }
    const step = await next();
    if (ended()) return undefined;
    if (step !== null) return step();
  }
}

view.pay.addEventListener("click", pay);
view.retry.addEventListener("click", () => retryStep?.());
load();
