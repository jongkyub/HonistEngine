// How walletconnect.mjs uses WalletConnect's file: loaded only at a connect, set up with telemetry
// off and the engine's origin alone, asked for the order's chain and the page's methods alone, and
// its session's requests answered from the session or sent to the wallet through the file's sign
// client, never to an address the file picks. The test runs a copy of walletconnect.mjs next to a
// stand-in for the file, with the shapes of `@walletconnect/universal-provider` 2.26.1 that the
// module uses, which records what it is asked.

import assert from "node:assert/strict";
import { copyFileSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { after, beforeEach, test } from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";

const PAGE = join(dirname(fileURLToPath(import.meta.url)), "..");
const COPY = mkdtempSync(join(tmpdir(), "checkout-page-walletconnect-"));
after(() => rmSync(COPY, { recursive: true, force: true }));

mkdirSync(join(COPY, "vendor"));
copyFileSync(join(PAGE, "walletconnect.mjs"), join(COPY, "walletconnect.mjs"));
writeFileSync(
  join(COPY, "vendor", "walletconnect.js"),
  'globalThis.standIn.loads += 1;\nglobalThis["@walletconnect/universal-provider"] = { UniversalProvider: globalThis.standIn.UniversalProvider };\n',
);

const PROJECT_ID = "0123456789abcdef0123456789abcdef";
const ORDER_CHAIN = 84532n;
const CHAIN = `eip155:${ORDER_CHAIN}`;
const PAYER = "0x52908400098527886e0f7030069857d2e4169ee7";
const OTHER = "0xde709f2102306220921060314715629080e2fb77";
const TOPIC = "a".repeat(64);
const URI = "wc:" + "b".repeat(64) + "@2?relay-protocol=irn&symKey=" + "c".repeat(64);
const METHODS = ["eth_sendTransaction", "eth_signTypedData_v4"];

// What the stand-in records and how it answers, reset before each test. The module sets up one
// provider per page load, so the stand-in's provider reads this object at each call.
const record = {};
function reset() {
  Object.assign(record, {
    connects: [],
    sent: [],
    ended: [],
    wallet: { accounts: [`${CHAIN}:${PAYER}`, `eip155:1:${OTHER}`], methods: METHODS },
    answer: async () => "0xhash",
    approve: null,
  });
}
reset();

/** A stand-in for the file's provider, with the shapes of UniversalProvider 2.26.1 that the
 * module uses: `init`, `on` and `removeListener`, `connect` (which writes the file's keys into its
 * storage, emits `display_uri`, and resolves once `record.approve` runs), `session`,
 * `cleanupPendingPairings`, `disconnect`, and the sign client at `client`. */
const standIn = {
  loads: 0,
  inits: [],
  UniversalProvider: {
    async init(options) {
      standIn.inits.push(options);
      const listeners = new Map();
      const clientListeners = new Map();
      const sessions = new Map();
      const add = (map, name, listener) => map.set(name, new Set([...(map.get(name) ?? []), listener]));
      const emit = (map, name, value) => [...(map.get(name) ?? [])].forEach((listener) => listener(value));
      const client = {
        on: (name, listener) => add(clientListeners, name, listener),
        removeListener: (name, listener) => clientListeners.get(name)?.delete(listener),
        session: {
          get(topic) {
            if (!sessions.has(topic)) throw new Error(`No matching key. session topic doesn't exist: ${topic}`);
            return sessions.get(topic);
          },
        },
        async request(request) {
          record.sent.push(request);
          return record.answer(request);
        },
      };
      const provider = {
        client,
        session: undefined,
        on: (name, listener) => add(listeners, name, listener),
        removeListener: (name, listener) => listeners.get(name)?.delete(listener),
        async connect(connectOptions) {
          record.connects.push(connectOptions);
          await options.storage.setItem("wc@2:core:0.3:keychain", { key: "secret" });
          await new Promise((resolve) => {
            record.approve = resolve;
            emit(listeners, "display_uri", URI);
          });
          const namespace = { accounts: record.wallet.accounts, methods: record.wallet.methods, events: [] };
          sessions.set(TOPIC, { topic: TOPIC, namespaces: { eip155: namespace } });
          provider.session = sessions.get(TOPIC);
          record.session = provider.session;
          record.walletEnds = () => {
            sessions.delete(TOPIC);
            emit(clientListeners, "session_delete", { id: 2, topic: TOPIC });
          };
          record.emit = (name, value) => emit(clientListeners, name, value);
          return provider.session;
        },
        async cleanupPendingPairings(cleanupOptions) {
          record.ended.push({ pairings: cleanupOptions });
        },
        async disconnect() {
          const topic = provider.session?.topic;
          record.ended.push({ disconnect: topic });
          sessions.delete(topic);
          provider.session = undefined;
          emit(clientListeners, "session_delete", { id: 1, topic });
        },
      };
      return provider;
    },
  },
};

globalThis.standIn = standIn;
globalThis.location = new URL("https://engine.example/checkout/order?x=1");
const { CHECKOUT_METHODS, Cancelled, connectWalletConnect, endWalletConnect, projectIdOf } = await import(
  pathToFileURL(join(COPY, "walletconnect.mjs")).href
);

beforeEach(async () => {
  await endWalletConnect();
  reset();
});

/** Connects with `methods` and the wallet's approval; returns the session's provider. */
async function connected(methods = METHODS, shown = []) {
  const connecting = connectWalletConnect({
    projectId: PROJECT_ID,
    appName: "Shop",
    chainId: ORDER_CHAIN,
    methods,
    showAddress: (uri) => {
      shown.push(uri);
      queueMicrotask(() => record.approve());
    },
    cancelled: new Promise(() => {}),
  });
  return connecting;
}

test("the project ID counts only as 32 hex digits", () => {
  assert.equal(projectIdOf({ dataset: { walletconnect: PROJECT_ID } }), PROJECT_ID);
  assert.equal(projectIdOf({ dataset: { walletconnect: "" } }), null);
  assert.equal(projectIdOf({ dataset: { walletconnect: "{walletconnect_project_id}" } }), null);
  assert.equal(projectIdOf({ dataset: { walletconnect: PROJECT_ID + "0" } }), null);
  assert.equal(projectIdOf({ dataset: { walletconnect: PROJECT_ID.slice(1) + "g" } }), null);
  assert.equal(projectIdOf({ dataset: {} }), null);
});

test("the file loads at the first connect alone, with telemetry off, the engine's origin, and a storage in memory", async () => {
  assert.equal(standIn.loads, 0, "the file ran before any connect");
  const shown = [];
  await connected(METHODS, shown);
  assert.equal(standIn.loads, 1);
  assert.deepEqual(shown, [URI]);
  const [options] = standIn.inits;
  assert.equal(options.projectId, PROJECT_ID);
  assert.equal(options.telemetryEnabled, false);
  assert.deepEqual(options.metadata, { name: "Shop", description: "Shop", url: "https://engine.example", icons: [] });
  assert.equal(typeof options.storage.setItem, "function", "the file got no storage of the module's own");
  assert.deepEqual(Object.keys(options).sort(), ["metadata", "projectId", "storage", "telemetryEnabled"]);
  await connected();
  assert.equal(standIn.loads, 1, "the file loaded again");
  assert.equal(standIn.inits.length, 1, "a second provider was set up in one page load");
});

test("the connect asks for the order's chain and the page's methods alone, with no required namespace", async () => {
  await connected(CHECKOUT_METHODS);
  assert.deepEqual(record.connects, [
    { optionalNamespaces: { eip155: { chains: [CHAIN], methods: CHECKOUT_METHODS, events: [] } } },
  ]);
});

test("the session answers the account, the chain in hex, and a switch to its chain without the wallet", async () => {
  const provider = await connected();
  assert.deepEqual(await provider.request({ method: "eth_requestAccounts" }), [PAYER]);
  assert.equal(await provider.request({ method: "eth_chainId" }), "0x14a34");
  assert.equal(await provider.request({ method: "wallet_switchEthereumChain", params: [{ chainId: "0x14a34" }] }), null);
  assert.deepEqual(record.sent, []);
});

test("a request the page names and the wallet approved goes to the wallet over the session, and any other is refused with 4200", async () => {
  const provider = await connected();
  const params = [{ from: PAYER, to: OTHER, data: "0x" }];
  assert.equal(await provider.request({ method: "eth_sendTransaction", params }), "0xhash");
  assert.deepEqual(record.sent, [
    { topic: TOPIC, chainId: CHAIN, request: { method: "eth_sendTransaction", params } },
  ]);
  for (const method of ["eth_call", "eth_blockNumber", "wallet_getCallsStatus", "personal_sign"]) {
    await assert.rejects(provider.request({ method, params: [] }), (error) => error.code === 4200, method);
  }
  record.wallet.methods = [...METHODS, "eth_call", "personal_sign"];
  const wide = await connected();
  for (const method of ["eth_call", "personal_sign"]) {
    await assert.rejects(wide.request({ method, params: [] }), (error) => error.code === 4200, `${method} the wallet approved`);
  }
  record.wallet.methods = ["eth_signTypedData_v4"];
  const narrow = await connected();
  await assert.rejects(narrow.request({ method: "eth_sendTransaction", params }), (error) => error.code === 4200);
  assert.equal(record.sent.length, 1, "a refused request reached the wallet");
});

test("the wallet's rejection with WalletConnect's code is the user's rejection, and any other error keeps its code", async () => {
  const provider = await connected();
  record.answer = async () => {
    throw Object.assign(new Error("User rejected."), { code: 5000 });
  };
  await assert.rejects(provider.request({ method: "eth_sendTransaction", params: [] }), (error) => error.code === 4001);
  record.answer = async () => {
    throw Object.assign(new Error("Request expired."), { code: 8000 });
  };
  await assert.rejects(provider.request({ method: "eth_sendTransaction", params: [] }), (error) => error.code === 8000);
});

test("only a request the user confirms on the phone turns the phone's refusal into the user's rejection, and a refused wallet_getCapabilities never reads as one", async () => {
  record.wallet.methods = [...CHECKOUT_METHODS, "personal_sign"];
  const provider = await connected(CHECKOUT_METHODS);
  const confirmed = ["wallet_switchEthereumChain", "wallet_sendCalls", "eth_signTypedData_v4", "eth_sendTransaction"];
  for (const code of [5000, 4001]) {
    record.answer = async () => {
      throw Object.assign(new Error("Refused."), { code });
    };
    for (const method of confirmed) {
      const params = method === "wallet_switchEthereumChain" ? [{ chainId: "0x2" }] : [];
      await assert.rejects(provider.request({ method, params }), (error) => error.code === 4001, `${method} refused with ${code}`);
    }
    for (const method of ["wallet_getCapabilities", "wallet_getCallsStatus"]) {
      await assert.rejects(
        provider.request({ method, params: [] }),
        (error) => error.code === 5000,
        `${method} refused with ${code} reads as the user's rejection`,
      );
    }
  }
  record.answer = async () => {
    throw Object.assign(new Error("Unsupported chains."), { code: 5001 });
  };
  await assert.rejects(
    provider.request({ method: "eth_sendTransaction", params: [] }),
    (error) => error.code === 5001,
    "a WalletConnect code other than 5000 reads as the user's rejection",
  );
  const link = await connected(["personal_sign"]);
  record.answer = async () => {
    throw Object.assign(new Error("User rejected."), { code: 5000 });
  };
  await assert.rejects(link.request({ method: "personal_sign", params: [] }), (error) => error.code === 4001);
});

test("a session with no account on the order's chain sends nothing and refuses every request with 4901 but a switch, which goes to the wallet for the order's chain alone", async () => {
  record.wallet.accounts = [`eip155:1:${OTHER}`];
  record.wallet.methods = CHECKOUT_METHODS;
  const provider = await connected(CHECKOUT_METHODS);
  assert.deepEqual(await provider.request({ method: "eth_requestAccounts" }), [OTHER]);
  assert.equal(await provider.request({ method: "eth_chainId" }), "0x1", "the chain the session holds");
  assert.equal(await provider.request({ method: "wallet_switchEthereumChain", params: [{ chainId: "0x1" }] }), null);
  for (const method of ["eth_sendTransaction", "wallet_sendCalls", "eth_signTypedData_v4", "wallet_getCapabilities", "wallet_getCallsStatus"]) {
    await assert.rejects(provider.request({ method, params: [] }), (error) => error.code === 4901, method);
  }
  assert.deepEqual(record.sent, [], "a request went to the wallet for a chain the session holds no account on");
  const switchTo = { method: "wallet_switchEthereumChain", params: [{ chainId: "0x14a34" }] };
  assert.equal(await provider.request(switchTo), "0xhash");
  assert.deepEqual(record.sent, [{ topic: TOPIC, chainId: CHAIN, request: switchTo }], "the switch to a chain the session lacks");
});

test("each request reads the session again: a request after the wallet moved its account off the order's chain sends nothing", async () => {
  const provider = await connected();
  const params = [{ from: PAYER }];
  assert.equal(await provider.request({ method: "eth_sendTransaction", params }), "0xhash");
  record.session.namespaces.eip155.accounts = [`eip155:1:${OTHER}`];
  await assert.rejects(provider.request({ method: "eth_sendTransaction", params }), (error) => error.code === 4901);
  assert.deepEqual(record.sent, [{ topic: TOPIC, chainId: CHAIN, request: { method: "eth_sendTransaction", params } }]);
});

test("once the session gave an account, a request after the phone changed that account on the chain is refused with 4100 and sends nothing, while the same account in other letters or after a later eth_requestAccounts passes", async () => {
  record.wallet.methods = CHECKOUT_METHODS;
  const provider = await connected(CHECKOUT_METHODS);
  const params = [{ from: PAYER }];
  assert.deepEqual(await provider.request({ method: "eth_requestAccounts" }), [PAYER]);
  record.session.namespaces.eip155.accounts = [`${CHAIN}:0x${PAYER.slice(2).toUpperCase()}`];
  assert.equal(await provider.request({ method: "eth_chainId" }), "0x14a34", "the same account in capital letters");
  assert.equal(await provider.request({ method: "eth_sendTransaction", params }), "0xhash", "the same account in capital letters");
  record.session.namespaces.eip155.accounts = [`${CHAIN}:${OTHER}`, `${CHAIN}:${PAYER}`];
  assert.deepEqual(await provider.request({ method: "eth_requestAccounts" }), [OTHER, PAYER], "the accounts in another order");
  record.session.namespaces.eip155.accounts = [`${CHAIN}:${PAYER}`];
  assert.equal(await provider.request({ method: "eth_chainId" }), "0x14a34", "the account given first, after a later eth_requestAccounts");
  record.session.namespaces.eip155.accounts = [`${CHAIN}:${OTHER}`, `eip155:1:${PAYER}`];
  const switchTo = { method: "wallet_switchEthereumChain", params: [{ chainId: "0x14a34" }] };
  for (const request of [
    { method: "eth_requestAccounts" },
    { method: "eth_chainId" },
    switchTo,
    ...CHECKOUT_METHODS.map((method) => ({ method, params })),
  ]) {
    await assert.rejects(provider.request(request), (error) => error.code === 4100, request.method);
  }
  assert.deepEqual(record.sent, [{ topic: TOPIC, chainId: CHAIN, request: { method: "eth_sendTransaction", params } }]);
});

test("the session's expiry ends it as its deletion does, and the end of another topic's session leaves it", async () => {
  const provider = await connected();
  record.emit("session_delete", { id: 3, topic: "b".repeat(64) });
  record.emit("session_expire", { topic: "b".repeat(64) });
  assert.equal(await provider.request({ method: "eth_sendTransaction", params: [] }), "0xhash", "another topic's end ended this session");
  record.emit("session_expire", { topic: TOPIC });
  await assert.rejects(provider.request({ method: "eth_sendTransaction", params: [] }), (error) => error.code === 4100, "the expiry left the session on");
  assert.equal(record.sent.length, 1, "a request after the expiry reached the wallet");
});

for (const [who, end] of [
  ["the wallet", () => record.walletEnds()],
  ["the page", () => endWalletConnect()],
]) {
  test(`a session ${who} ends ends a request that waits and every later one with 4100, never with 4001`, async () => {
    const provider = await connected();
    record.answer = () => new Promise(() => {});
    const waiting = provider.request({ method: "eth_sendTransaction", params: [] });
    await new Promise((resolve) => setImmediate(resolve));
    await end();
    await assert.rejects(waiting, (error) => error.code === 4100);
    await assert.rejects(provider.request({ method: "eth_requestAccounts" }), (error) => error.code === 4100);
    await assert.rejects(provider.request({ method: "eth_sendTransaction", params: [] }), (error) => error.code === 4100);
    assert.equal(record.sent.length, 1, "a request after the end reached the wallet");
  });
}

test("a cancel ends the pairing, drops what the file stored, and throws Cancelled", async () => {
  let cancel;
  const cancelled = new Promise((resolve) => {
    cancel = resolve;
  });
  const connecting = connectWalletConnect({
    projectId: PROJECT_ID,
    appName: "Shop",
    chainId: ORDER_CHAIN,
    methods: METHODS,
    showAddress: () => queueMicrotask(cancel),
    cancelled,
  });
  await assert.rejects(connecting, (error) => error instanceof Cancelled);
  assert.deepEqual(record.ended, [{ pairings: { deletePairings: true } }]);
  const [options] = standIn.inits;
  assert.deepEqual(await options.storage.getKeys(), [], "the file's keys stayed after the cancel");
});

test("a new connect ends the session before it, and ending a session drops what the file stored", async () => {
  await connected();
  const [options] = standIn.inits;
  assert.notDeepEqual(await options.storage.getKeys(), []);
  await connected();
  assert.deepEqual(record.ended, [{ disconnect: TOPIC }]);
  await endWalletConnect();
  assert.deepEqual(record.ended, [{ disconnect: TOPIC }, { disconnect: TOPIC }]);
  assert.deepEqual(await options.storage.getKeys(), []);
});
