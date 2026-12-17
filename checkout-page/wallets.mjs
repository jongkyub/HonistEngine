// The wallets a page offers: each wallet in this browser that announces itself through EIP-6963,
// or, when none does, the one provider at `window.ethereum`; and Base Account, whose provider comes
// from the pinned file `vendor/base-account.min.js` (`@base-org/account` 2.6.0, see
// vendor/NOTES.md), which the engine serves next to this module. The checkout page and the link
// page both take their wallets from here.

const ANNOUNCE = "eip6963:announceProvider";
const REQUEST = "eip6963:requestProvider";
const FALLBACK_NAME = "Browser wallet";
export const BASE_ACCOUNT_NAME = "Base Account";
// The pinned file, as a module address next to this one. The page fetches and runs it only at the
// user's click on Base Account, through `import()`: the policy's trusted types rule refuses a
// script element's `src`.
const BASE_ACCOUNT_FILE = new URL("vendor/base-account.min.js", import.meta.url).href;

/** Starts listening for wallets and asks every wallet to announce itself. Returns a function that
 * lists the wallets found so far as {name, provider}; `changed` runs after each announcement. */
export function discoverWallets(changed) {
  const announced = new Map();
  window.addEventListener(ANNOUNCE, (event) => {
    const detail = event.detail;
    if (typeof detail?.info?.uuid !== "string" || typeof detail?.provider?.request !== "function") {
      return;
    }
    announced.set(detail.info.uuid, { name: String(detail.info.name), provider: detail.provider });
    changed();
  });
  window.dispatchEvent(new Event(REQUEST));
  return () => {
    if (announced.size > 0) {
      return [...announced.values()];
    }
    const fallback = window.ethereum;
    return typeof fallback?.request === "function" ? [{ name: FALLBACK_NAME, provider: fallback }] : [];
  };
}

// The Base Account provider of this page load, once a click asked for it: one per page load, so a
// second click connects the same provider again.
let baseAccountProvider = null;
// The requests that send a transaction or a batch.
const SENDS = ["wallet_sendCalls", "eth_sendTransaction"];
// EIP-1193: the user rejected the request in the wallet.
const USER_REJECTED = 4001;
// The message of the error the pinned file gives every request that waits when its window closes
// (its communicator's `disconnect`, run on the window's unload), with the code USER_REJECTED. The
// user may close the window after the wallet sent the payment, so this is no clear rejection.
const WINDOW_CLOSED = "Request rejected";

/** `provider`, the SDK's provider, with one change: a request that sends, which waited when Base
 * Account's window closed, ends with an error that has no code, as an answer that does not say
 * whether the wallet sent it. A rejection the window gives keeps its code. */
function windowClosedIsNoRejection(provider) {
  return {
    async request(args) {
      try {
        return await provider.request(args);
      } catch (error) {
        if (SENDS.includes(args?.method) && error?.code === USER_REJECTED && error?.message === WINDOW_CLOSED) {
          throw new Error("Base Account's window closed before it said whether the request was sent.");
        }
        throw error;
      }
    },
    disconnect: () => provider.disconnect(),
  };
}

/** The Base Account provider for the app `appName` on the chain `chainId` (a bigint) alone. The
 * first call loads the pinned file and creates its SDK with telemetry off: the SDK's telemetry
 * writes an inline script, which the policy refuses. */
export function baseAccount({ appName, chainId }) {
  baseAccountProvider ??= import(BASE_ACCOUNT_FILE).then(() =>
    windowClosedIsNoRejection(
      window
        .createBaseAccountSDK({ appName, appChainIds: [Number(chainId)], preference: { telemetry: false } })
        .getProvider(),
    ),
  );
  const provider = baseAccountProvider;
  // A load that failed leaves the next click free to load the file again.
  provider.catch(() => {
    if (baseAccountProvider === provider) baseAccountProvider = null;
  });
  return provider;
}

/** Ends the Base Account connection of this page load, if a click asked for Base Account: the SDK
 * keeps its connection in localStorage for the whole origin, so an order page opened later in this
 * browser would otherwise start connected. */
export async function endBaseAccount() {
  try {
    const provider = await baseAccountProvider;
    await provider?.disconnect();
  } catch {
    // A file that did not load holds no connection, and a disconnect that fails leaves the page
    // nothing to do.
  }
}
