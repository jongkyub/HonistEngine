// A stand-in for WalletConnect's file (`dist/index.umd.js` of `@walletconnect/universal-provider`
// 2.26.1) that the committed browser tests give the engine in its place. It sets the global the
// file sets, with the shapes of UniversalProvider that `checkout-page/walletconnect.mjs` uses, and
// plays the relay and the phone wallet in the page itself: the test drives the phone through
// `window.honistWalletConnect` (`approve`, `setAccounts`, `end`), and each session request goes to the test
// wallet through the provider script's `honistTestProvider`, as the wallet "walletconnect".
// It records what the page asks of it in `window.honistWalletConnect`: `inits` (the options of
// `init` but the storage, and the page's address then), `connects`, `sent` (each session request
// with the page's address then), and `ended`; `keys()` gives the keys in the storage the page
// gave the file.
(() => {
  const URI =
    "wc:7f6e504bfad60b485450578e05678ed3e8e8c4751d3c6160be17160d63ec90f9@2?relay-protocol=irn" +
    "&symKey=587d5484ce2a2a6ee3ba1962fdd7e8588e06200c46823bd18fbd67def96ad303&expiryTimestamp=1975000000";
  const TOPIC = "1".repeat(64);
  const control = { inits: [], connects: [], sent: [], ended: [], uri: URI, topic: TOPIC };
  window.honistWalletConnect = control;
  const listenersOf = () => new Map();
  const add = (map, name, listener) => map.set(name, new Set([...(map.get(name) ?? []), listener]));
  const emit = (map, name, value) => [...(map.get(name) ?? [])].forEach((listener) => listener(value));

  const UniversalProvider = {
    async init(options) {
      const { storage, ...rest } = options;
      control.inits.push({ ...rest, href: location.href });
      const listeners = listenersOf();
      const clientListeners = listenersOf();
      const sessions = new Map();
      const wallet = window.honistTestProvider("walletconnect");
      control.keys = () => storage.getKeys();
      const client = {
        on: (name, listener) => add(clientListeners, name, listener),
        removeListener: (name, listener) => clientListeners.get(name)?.delete(listener),
        session: {
          get(topic) {
            if (!sessions.has(topic)) throw new Error(`No matching key. session topic doesn't exist: ${topic}`);
            return sessions.get(topic);
          },
        },
        async request({ topic, chainId, request }) {
          control.sent.push({ topic, chainId, method: request.method, href: location.href });
          if (!sessions.has(topic)) throw new Error("No matching key. session topic doesn't exist");
          return wallet.request(request);
        },
      };
      const provider = {
        client,
        session: undefined,
        on: (name, listener) => add(listeners, name, listener),
        removeListener: (name, listener) => listeners.get(name)?.delete(listener),
        async connect(connectOptions) {
          control.connects.push(connectOptions);
          await storage.setItem("wc@2:core:0.3:keychain", { [TOPIC]: "key" });
          const { chains, methods } = connectOptions.optionalNamespaces.eip155;
          const accounts = await new Promise((resolve, reject) => {
            control.approve = resolve;
            control.refuse = (message, code) => reject(Object.assign(new Error(message), { code }));
            emit(listeners, "display_uri", URI);
          });
          const session = {
            topic: TOPIC,
            namespaces: { eip155: { accounts: accounts.map((account) => `${chains[0]}:${account}`), methods, events: [] } },
          };
          sessions.set(TOPIC, session);
          provider.session = session;
          // The phone changes the accounts of its session on the chain, as a wallet app does when
          // the user picks another account.
          control.setAccounts = (changed) => {
            session.namespaces.eip155.accounts = changed.map((account) => `${chains[0]}:${account}`);
          };
          control.end = () => {
            sessions.delete(TOPIC);
            provider.session = undefined;
            emit(clientListeners, "session_delete", { id: 1, topic: TOPIC });
          };
          return session;
        },
        async cleanupPendingPairings(cleanupOptions) {
          control.ended.push({ pairings: cleanupOptions });
        },
        async disconnect() {
          control.ended.push({ disconnect: provider.session?.topic ?? null });
          sessions.delete(TOPIC);
          provider.session = undefined;
          emit(clientListeners, "session_delete", { id: 2, topic: TOPIC });
        },
      };
      return provider;
    },
  };
  globalThis["@walletconnect/universal-provider"] = { UniversalProvider };
})();
