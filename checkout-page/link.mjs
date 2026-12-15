// The link page's script: it offers the wallets of this browser and Base Account
// (`wallets.mjs`), asks the wallet the user picks for an account, fetches the engine's message for
// it, asks the wallet to sign that message, and posts the signature.

import { BASE_ACCOUNT_NAME, baseAccount, discoverWallets } from "./wallets.mjs";

const MESSAGE_PATH = "/v1/link-page/message";
const PROOF_PATH = "/v1/link-page/proof";
// The name Base Account's window shows the user for this page.
const APP_NAME = "Link your wallet";
const NO_WALLET_TEXT =
  "No wallet answers in this browser. Connect Base Account, or open the link the app gave you in a browser with your wallet.";

// The app id rides in the address's query. The page token rides in its fragment, which the
// browser never sends to a server. The token is letters, digits, and "_", which a fragment holds
// unescaped, so the script reads the fragment as it is: a fragment someone changed goes to the
// engine, which refuses it, and the page shows that refusal.
const appId = new URLSearchParams(location.search).get("app_id") || "";
const token = location.hash.slice(1);
// Base Account's file posts the page's whole address to its window at keys.coinbase.com. The
// script keeps the token in memory alone and takes the fragment out of the address before any
// wallet is found or loaded.
history.replaceState(history.state, "", location.pathname + location.search);

const wallets = document.getElementById("wallets");
const shown = document.getElementById("message");
const status = document.getElementById("status");
// The chain the engine proves signatures on, which the engine writes into the page.
const chainId = BigInt(document.getElementById("link").dataset.chainId);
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
  } catch (error) {
    say("Not done: " + (error && error.message ? error.message : String(error)));
    state = "ready";
    for (const button of wallets.children) button.disabled = false;
  }
}

/** Offers one button for each wallet found in this browser and one for Base Account, and says
 * when the browser has no wallet. */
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
  );
  say(found.length === 0 ? NO_WALLET_TEXT : "");
}

if (!appId || !token) {
  say("This address has no app id or no page token. Open the whole address the app gave you.");
} else {
  const found = discoverWallets(() => {
    if (state === "ready") offer(found());
  });
  state = "ready";
  offer(found());
}
