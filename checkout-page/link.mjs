// The link page's script: it offers the wallets of this browser and Base Account
// (`wallets.mjs`), and a phone wallet through WalletConnect while the operator has it on
// (`walletconnect.mjs`), asks the wallet the user picks for an account, fetches the engine's
// message for it, asks the wallet to sign that message, and posts the signature. A phone wallet's
// account goes on only after the user confirms on this page that the address is their wallet's.

import { qrElement } from "./qr.mjs";
import { BASE_ACCOUNT_NAME, baseAccount, discoverWallets } from "./wallets.mjs";
import {
  Cancelled,
  LINK_METHODS,
  WALLETCONNECT_NAME,
  connectWalletConnect,
  endWalletConnect,
  projectIdOf,
} from "./walletconnect.mjs";

const MESSAGE_PATH = "/v1/link-page/message";
const PROOF_PATH = "/v1/link-page/proof";
// The name Base Account's window shows the user for this page.
const APP_NAME = "Link your wallet";
const NO_WALLET_TEXT =
  "No wallet answers in this browser. Connect Base Account, or open the link the app gave you in a browser with your wallet.";
const OWNER_QUESTION =
  "A phone wallet connected with the address below. Every send to your account will pay this address. Is it your wallet?";
const OWNER_YES = "Yes, this is my wallet";
const OWNER_NO = "No, not mine";
const NOT_MINE_TEXT = "you said the phone wallet is not yours, so the page ended its connection. Connect your own wallet to try again.";
const NO_ACCOUNT_TEXT = "the phone wallet shared no account for this chain.";

// The app id rides in the address's query. The page token rides in its fragment, which the
// browser never sends to a server. The token is letters, digits, and "_", which a fragment holds
// unescaped, so the script reads the fragment as it is: a fragment someone changed goes to the
// engine, which refuses it, and the page shows that refusal.
const appId = new URLSearchParams(location.search).get("app_id") || "";
// Where the token waits in this tab while the page loads again without the fragment.
const TOKEN_ITEM = "honist-link-page-token";
// Base Account's file posts the page's whole address to its window at keys.coinbase.com, and the
// browser's navigation timing entry keeps the address the document loaded from. So the script
// keeps the token in memory alone, and before any wallet is found or loaded it takes the token
// out of the address: it puts the token in this tab's sessionStorage and loads the page again at
// the same address without the fragment, in place of this one in the history, and the new
// document takes the token from sessionStorage and removes it there. Where sessionStorage throws,
// the script takes the fragment out of the address of this document instead, and its navigation
// timing entry still holds the token. Null while the page loads again.
const token = (() => {
  const inAddress = location.hash.slice(1);
  if (inAddress === "") {
    try {
      const kept = sessionStorage.getItem(TOKEN_ITEM) ?? "";
      sessionStorage.removeItem(TOKEN_ITEM);
      return kept;
    } catch {
      return "";
    }
  }
  try {
    sessionStorage.setItem(TOKEN_ITEM, inAddress);
    location.replace(location.pathname + location.search);
    return null;
  } catch {
    history.replaceState(history.state, "", location.pathname + location.search);
    return inAddress;
  }
})();

const wallets = document.getElementById("wallets");
const pairing = document.getElementById("pairing");
const shown = document.getElementById("message");
const status = document.getElementById("status");
const main = document.getElementById("link");
// The chain the engine proves signatures on, which the engine writes into the page.
const chainId = BigInt(main.dataset.chainId);
// The operator's WalletConnect project ID, or null when WalletConnect is off.
const walletConnectProject = projectIdOf(main);
// "finding" until the page has asked the wallets to announce themselves, which they may do at once,
// "ready" while the page offers the wallets, "linking" from a click until the engine has answered
// each post, and "linked" once the wallet is linked, after which the page offers no second click.
let state = "finding";

function say(text) {
  status.textContent = text;
}

async function post(path, body) {
  const response = await fetch(path, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(body),
    credentials: "omit",
    cache: "no-store",
    referrerPolicy: "no-referrer",
  });
  const reply = await response.json();
  if (!response.ok) {
    throw new Error(reply.message || "the engine refused with status " + response.status);
  }
  return reply;
}

// personal_sign takes the message as the hex of its UTF-8 bytes.
function hexOf(text) {
  const bytes = Array.from(new TextEncoder().encode(text));
  return "0x" + bytes.map((b) => b.toString(16).padStart(2, "0")).join("");
}

/** Links the wallet whose provider `provider()` gives, and turns every button off from the click
 * until the engine has answered each post. */
async function link(provider) {
  state = "linking";
  for (const button of wallets.children) button.disabled = true;
  try {
    say("Waiting for the wallet to share an account...");
    const wallet = await provider();
    const accounts = await wallet.request({ method: "eth_requestAccounts" });
    const address = accounts[0];
    const built = await post(MESSAGE_PATH, {
      app_id: appId,
      page: token,
      address: address,
    });
    shown.textContent = built.message;
    shown.hidden = false;
    say("Waiting for the wallet to sign the message above...");
    const signature = await wallet.request({
      method: "personal_sign",
      params: [hexOf(built.message), address],
    });
    say("Checking the signature...");
    const linked = await post(PROOF_PATH, {
      app_id: appId,
      page: token,
      address: address,
      signature: signature,
    });
    state = "linked";
    say("Done: " + linked.address + " is linked to your account. You can close this page.");
    endWalletConnect();
  } catch (error) {
    say(error instanceof Cancelled ? "" : "Not done: " + (error && error.message ? error.message : String(error)));
    state = "ready";
    for (const button of wallets.children) button.disabled = false;
  } finally {
    pairing.replaceChildren();
    pairing.hidden = true;
  }
}

/** Shows the whole `address` a phone wallet connected with and asks the user whether it is their
 * wallet's. Resolves with true at a click on the button that goes on and with false at a click on
 * the one that does not. Nothing else answers: no time-out and no answer from the phone. */
function ownerConfirms(address) {
  return new Promise((resolve) => {
    const question = document.createElement("p");
    question.textContent = OWNER_QUESTION;
    const shownAddress = document.createElement("pre");
    shownAddress.textContent = address;
    const answer = (text, mine) => {
      const choice = document.createElement("button");
      choice.type = "button";
      choice.textContent = text;
      choice.addEventListener("click", () => {
        pairing.replaceChildren();
        pairing.hidden = true;
        resolve(mine);
      });
      return choice;
    };
    pairing.replaceChildren(question, shownAddress, answer(OWNER_YES, true), answer(OWNER_NO, false));
    pairing.hidden = false;
    say("");
  });
}

/** The provider of a phone wallet connected through WalletConnect, for `personal_sign` alone:
 * the address the phone scans shows as a QR code and as a link, with a button that cancels. Its
 * account goes to the page only once the user has confirmed the address on the page
 * (`ownerConfirms`), and as the one account the page then signs with and posts. An answer of "not
 * mine" ends the connection and throws. */
async function phoneWallet() {
  let cancel;
  const cancelled = new Promise((resolve) => {
    cancel = resolve;
  });
  const showAddress = (uri) => {
    const link = document.createElement("a");
    link.href = uri;
    link.textContent = "Open in a wallet app on this device";
    const stop = document.createElement("button");
    stop.type = "button";
    stop.textContent = "Cancel";
    stop.addEventListener("click", cancel);
    pairing.replaceChildren(qrElement(document, uri), link, stop);
    pairing.hidden = false;
    say("Scan this code with the wallet app on your phone, or open the link on a device that holds a wallet app.");
  };
  const session = await connectWalletConnect({
    projectId: walletConnectProject,
    appName: APP_NAME,
    chainId,
    methods: LINK_METHODS,
    showAddress,
    cancelled,
  });
  return {
    async request(args) {
      if (args.method !== "eth_requestAccounts") return session.request(args);
      const accounts = await session.request(args);
      if (accounts.length === 0) throw new Error(NO_ACCOUNT_TEXT);
      const [address] = accounts;
      if (!(await ownerConfirms(address))) {
        await endWalletConnect();
        throw new Error(NOT_MINE_TEXT);
      }
      return [address];
    },
  };
}

/** Offers one button for each wallet found in this browser, one for Base Account, and one for a
 * phone wallet while WalletConnect is on, and says when the browser has no wallet. */
function offer(found) {
  const button = (name, provider) => {
    const shownButton = document.createElement("button");
    shownButton.type = "button";
    shownButton.textContent = `Connect ${name} and sign`;
    shownButton.addEventListener("click", () => link(provider));
    return shownButton;
  };
  wallets.replaceChildren(
    ...found.map(({ name, provider }) => button(name, async () => provider)),
    button(BASE_ACCOUNT_NAME, () => baseAccount({ appName: APP_NAME, chainId })),
    ...(walletConnectProject === null ? [] : [button(WALLETCONNECT_NAME, phoneWallet)]),
  );
  say(found.length === 0 ? NO_WALLET_TEXT : "");
}

if (token === null) {
  // The page loads again without the fragment.
} else if (!appId || !token) {
  say("This address has no app id or no page token. Open the whole address the app gave you.");
} else {
  const found = discoverWallets(() => {
    if (state === "ready") offer(found());
  });
  state = "ready";
  offer(found());
}
