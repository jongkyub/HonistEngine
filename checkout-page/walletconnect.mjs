// WalletConnect for the checkout page and the link page, when the operator turned it on: the
// engine then writes the operator's project ID into the page (`data-walletconnect` on the page's
// `main`) and serves the operator's copy of WalletConnect's file at `vendor/walletconnect.js`
// beside this module (`dist/index.umd.js` of `@walletconnect/universal-provider` 2.26.1, whose
// SHA-256 the engine checked at start). The page loads the file with `import()` at the user's
// click and not before.
//
// The file's storage is a map in this page load's memory (`memoryStorage`), never IndexedDB or
// localStorage: so no session of an earlier page load reopens, no session key stays in the
// browser after the page closes, and ending a session (`endWalletConnect`) drops what the file
// stored. Every request the page makes goes to the phone wallet over the relay through the file's
// own sign client, or is answered here from the session the wallet approved (`sessionProvider`):
// none reaches the node or the bundler addresses the file would pick itself.

const FILE = new URL("vendor/walletconnect.js", import.meta.url).href;
// The global the file sets when it runs as a module.
const GLOBAL = "@walletconnect/universal-provider";
const PROJECT_ID = /^[0-9a-fA-F]{32}$/;
export const WALLETCONNECT_NAME = "WalletConnect";
/** The methods each page asks a phone wallet for, and no other: what each page sends a wallet,
 * less `eth_requestAccounts` and `eth_chainId`, which the session answers. */
export const CHECKOUT_METHODS = [
  "wallet_switchEthereumChain",
  "wallet_getCapabilities",
  "wallet_sendCalls",
  "wallet_getCallsStatus",
  "eth_signTypedData_v4",
  "eth_sendTransaction",
];
export const LINK_METHODS = ["personal_sign"];
/** The methods the user confirms or refuses on the phone: the sends, the signatures, and the chain
 * switch. Only a refusal of one of these is the user's rejection. */
const CONFIRMED_ON_THE_PHONE = [
  "wallet_switchEthereumChain",
  "wallet_sendCalls",
  "eth_signTypedData_v4",
  "eth_sendTransaction",
  "personal_sign",
];
/** EIP-1193: the user rejected the request in the wallet. */
const USER_REJECTED = 4001;
/** WalletConnect's own code for a request the user rejected in the wallet, which wallets built on
 * WalletConnect's SDK answer with (`getSdkError("USER_REJECTED")`). */
const WALLETCONNECT_USER_REJECTED = 5000;
/** EIP-1193: the wallet has ended the connection. A request after the session ended gets it. */
const UNAUTHORIZED = 4100;
/** EIP-1193: the provider does not support the method. */
const UNSUPPORTED_METHOD = 4200;
/** EIP-1193: the provider is not connected to the requested chain. */
const CHAIN_DISCONNECTED = 4901;

/** The user cancelled the connection before the phone wallet approved it. */
export class Cancelled extends Error {}

/** The project ID the engine wrote into `main`, or null when WalletConnect is off. */
export function projectIdOf(main) {
  const id = main.dataset.walletconnect ?? "";
  return PROJECT_ID.test(id) ? id : null;
}

/** A store with the shape of the file's key-value storage, kept in this page load's memory. Each
 * value goes in and comes out as a copy, as from a store that serializes. */
function memoryStorage() {
  const items = new Map();
  const copy = (value) => (value === undefined ? undefined : structuredClone(value));
  return {
    items,
    async getKeys() {
      return [...items.keys()];
    },
    async getEntries() {
      return [...items].map(([key, value]) => [key, copy(value)]);
    },
    async getItem(key) {
      return copy(items.get(key));
    },
    async setItem(key, value) {
      items.set(key, copy(value));
    },
    async removeItem(key) {
      items.delete(key);
    },
  };
}

const storage = memoryStorage();
// The file's provider of this page load, once a click asked for it: one per page load.
let universal = null;
// The end of the session or the pairing that runs, if one does.
let ending = null;

/** The file's provider, loaded at the first call, with telemetry off and the engine's origin as
 * the one address in the metadata the wallet sees. */
function loaded(projectId, appName) {
  universal ??= import(FILE).then(() =>
    globalThis[GLOBAL].UniversalProvider.init({
      projectId,
      metadata: { name: appName, description: appName, url: location.origin, icons: [] },
      telemetryEnabled: false,
      storage,
    }),
  );
  const provider = universal;
  // A load that failed leaves the next click free to load the file again.
  provider.catch(() => {
    if (universal === provider) universal = null;
  });
  return provider;
}

/**
 * Connects a phone wallet for the chain `chainId` (a bigint) and the `methods` alone, after it has
 * ended any session or pairing that runs. `showAddress(uri)` runs with the `wc:` address the phone
 * scans; `cancelled` is a promise that resolves when the user cancels, which ends the pairing and
 * throws Cancelled. Returns the session's provider (`sessionProvider`).
 */
export async function connectWalletConnect({ projectId, appName, chainId, methods, showAddress, cancelled }) {
  await endWalletConnect();
  const provider = await loaded(projectId, appName);
  const chain = `eip155:${chainId}`;
  provider.on("display_uri", showAddress);
  const connecting = provider.connect({ optionalNamespaces: { eip155: { chains: [chain], methods, events: [] } } });
  // A pairing the user cancelled ends with an error the page no longer waits for.
  connecting.catch(() => {});
  ending = () => provider.cleanupPendingPairings({ deletePairings: true });
  try {
    await Promise.race([
      connecting,
      cancelled.then(() => {
        throw new Cancelled("the user cancelled the connection");
      }),
    ]);
  } catch (error) {
    await endWalletConnect();
    throw error;
  } finally {
    provider.removeListener("display_uri", showAddress);
  }
  return sessionProvider(provider, chain, methods);
}

/** Ends the session or the pairing that runs, if one does, and drops what the file stored. */
export async function endWalletConnect() {
  const end = ending;
  ending = null;
  try {
    await end?.();
  } catch {
    // A session the relay cannot reach ends on the phone at its expiry; the page holds no key of
    // it once the store is empty.
  }
  storage.items.clear();
}

/**
 * The EIP-1193 provider of the session the phone wallet approved on `provider`, for `chain`
 * ("eip155:" and the chain id) and `methods`.
 *
 * It answers `eth_requestAccounts` with the session's accounts on the chain it reports,
 * `eth_chainId` with that chain in hex (`chain` when the wallet approved it, else the first chain
 * the wallet approved), and `wallet_switchEthereumChain` to a chain the session holds with null.
 * Every other request goes to the wallet through the file's sign client for `chain` alone, when it
 * is one of `methods` and the wallet approved it, and is refused with 4200 otherwise. While the
 * session holds no account on `chain`, every such request but `wallet_switchEthereumChain`, which
 * asks the wallet to add the chain, is refused with 4901 and sends nothing. The session is read
 * again at each request, so a session the wallet changed since an earlier request counts as it is
 * now. Once it gave an account at `eth_requestAccounts`, it refuses every request with 4100 and
 * sends nothing while that account, compared without regard to letter case, is not among the
 * session's accounts on the chain it reports: the phone wallet changed its account, and the page
 * then offers the wallets again. The wallet's rejection with WalletConnect's own code counts as
 * the user's rejection (4001) only for a request the user confirms on the phone
 * (`CONFIRMED_ON_THE_PHONE`). The phone's refusal of any other request, such as
 * `wallet_getCapabilities`, is never the user's rejection: a 4001 there comes back as
 * WalletConnect's code, and the checkout page takes it as it takes any other error of that
 * request. Once the session ends, by the wallet, by its expiry, or by `endWalletConnect`, a
 * request that waits and every later one end with 4100.
 */
function sessionProvider(provider, chain, methods) {
  const client = provider.client;
  const { topic } = provider.session;
  let ended = false;
  const waiting = new Set();
  const lost = () => Object.assign(new Error("The WalletConnect session ended."), { code: UNAUTHORIZED });
  const changed = () => Object.assign(lost(), { message: "The phone wallet changed its account." });
  // The account this provider gave at its first `eth_requestAccounts`, null before.
  let given = null;
  const end = () => {
    ended = true;
    for (const reject of waiting) reject(lost());
    waiting.clear();
    client.removeListener("session_delete", endedHere);
    client.removeListener("session_expire", endedHere);
  };
  function endedHere({ topic: endedTopic }) {
    if (endedTopic === topic) end();
  }
  client.on("session_delete", endedHere);
  client.on("session_expire", endedHere);
  ending = async () => {
    end();
    await provider.disconnect();
  };
  const approved = () => {
    try {
      return client.session.get(topic).namespaces.eip155 ?? null;
    } catch {
      return null;
    }
  };
  // The wallet's error for `method`, with the code of the user's rejection only where the user
  // confirms the request on the phone.
  const refusal = (method, error) => {
    const rejected = error?.code === WALLETCONNECT_USER_REJECTED || error?.code === USER_REJECTED;
    if (!rejected) return error;
    const code = CONFIRMED_ON_THE_PHONE.includes(method) ? USER_REJECTED : WALLETCONNECT_USER_REJECTED;
    return Object.assign(new Error(error.message), { code });
  };
  const asked = (method, request) =>
    new Promise((resolve, reject) => {
      waiting.add(reject);
      request
        .then(resolve, (error) => reject(refusal(method, error)))
        .finally(() => waiting.delete(reject));
    });
  return {
    async request({ method, params }) {
      const namespace = ended ? null : approved();
      if (namespace === null) {
        end();
        throw lost();
      }
      const accounts = namespace.accounts ?? [];
      const chains = [...new Set(accounts.map((account) => account.split(":").slice(0, 2).join(":")))];
      const current = chains.includes(chain) ? chain : chains[0];
      const held = accounts.filter((account) => account.startsWith(`${current}:`)).map((account) => account.split(":")[2]);
      if (given !== null && !held.some((account) => account.toLowerCase() === given.toLowerCase())) {
        throw changed();
      }
      const reference = (caip) => caip.split(":")[1];
      switch (method) {
        case "eth_requestAccounts":
          given ??= held[0] ?? null;
          return held;
        case "eth_chainId":
          return `0x${BigInt(reference(current ?? chain)).toString(16)}`;
        case "wallet_switchEthereumChain":
          if (chains.some((held) => BigInt(reference(held)) === BigInt(params?.[0]?.chainId))) return null;
          break;
        default:
          break;
      }
      if (!methods.includes(method) || !(namespace.methods ?? []).includes(method)) {
        throw Object.assign(new Error(`The phone wallet did not approve ${method}.`), { code: UNSUPPORTED_METHOD });
      }
      if (!chains.includes(chain) && method !== "wallet_switchEthereumChain") {
        throw Object.assign(new Error(`The phone wallet holds no account on ${chain}.`), { code: CHAIN_DISCONNECTED });
      }
      return asked(method, client.request({ topic, chainId: chain, request: { method, params } }));
    },
  };
}
