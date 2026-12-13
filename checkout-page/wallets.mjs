// The wallets in this browser: each wallet that announces itself through EIP-6963, or, when none
// does, the one provider at `window.ethereum`.

const ANNOUNCE = "eip6963:announceProvider";
const REQUEST = "eip6963:requestProvider";
const FALLBACK_NAME = "Browser wallet";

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
