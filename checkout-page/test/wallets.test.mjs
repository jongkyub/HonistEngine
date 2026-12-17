// How wallets.mjs loads Base Account's pinned file: once a click asks for it, again after a load
// that failed, and never again after a load that worked. The test runs a copy of wallets.mjs next
// to a stand-in for the pinned file, which counts its runs, and a stand-in `window` whose
// `createBaseAccountSDK` can fail.

import assert from "node:assert/strict";
import { copyFileSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { after, test } from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";

const PAGE = join(dirname(fileURLToPath(import.meta.url)), "..");
const COPY = mkdtempSync(join(tmpdir(), "checkout-page-wallets-"));
after(() => rmSync(COPY, { recursive: true, force: true }));

mkdirSync(join(COPY, "vendor"));
copyFileSync(join(PAGE, "wallets.mjs"), join(COPY, "wallets.mjs"));
writeFileSync(join(COPY, "vendor", "base-account.min.js"), "globalThis.calls.loads += 1;\n");

const ORDER_CHAIN = 84532n;
const SDK_OPTIONS = { appName: "Shop", appChainIds: [Number(ORDER_CHAIN)], preference: { telemetry: false } };

const calls = { loads: 0, sdk: [], failures: 0, answer: async () => null };
globalThis.calls = calls;
globalThis.window = Object.assign(new EventTarget(), {
  createBaseAccountSDK(options) {
    calls.sdk.push(options);
    if (calls.failures > 0) {
      calls.failures -= 1;
      throw new Error("the SDK does not start");
    }
    return { getProvider: () => ({ request: (args) => calls.answer(args), disconnect: async () => {} }) };
  },
});
const { baseAccount } = await import(pathToFileURL(join(COPY, "wallets.mjs")).href);

test("a Base Account load that failed is forgotten, so the next click loads again, and a load that worked is not repeated", async () => {
  assert.equal(calls.loads, 0, "the file ran before any click");
  calls.failures = 1;
  await assert.rejects(baseAccount({ appName: "Shop", chainId: ORDER_CHAIN }), /does not start/);
  assert.equal(calls.sdk.length, 1);

  const provider = await baseAccount({ appName: "Shop", chainId: ORDER_CHAIN }).catch((error) =>
    assert.fail(`the click after a failed load got that load's failure: ${error.message}`),
  );
  assert.equal(typeof provider.request, "function", "the click after a failed load got no provider");
  assert.deepEqual(calls.sdk, [SDK_OPTIONS, SDK_OPTIONS], "the click after a failed load did not load again");

  assert.equal(await baseAccount({ appName: "Shop", chainId: ORDER_CHAIN }), provider);
  assert.equal(calls.sdk.length, 2, "a load that worked ran again");
  assert.equal(calls.loads, 1);
});

test("Base Account's closed window at a send is no rejection, and the user's rejection in its window and a closed window at a request that sends nothing stay rejections", async () => {
  const provider = await baseAccount({ appName: "Shop", chainId: ORDER_CHAIN });
  const answer = (message) => async () => {
    throw Object.assign(new Error(message), { code: 4001 });
  };
  calls.answer = answer("Request rejected");
  for (const method of ["wallet_sendCalls", "eth_sendTransaction"]) {
    await assert.rejects(provider.request({ method, params: [] }), (error) => error.code === undefined, `a closed window at ${method}`);
  }
  await assert.rejects(
    provider.request({ method: "eth_signTypedData_v4", params: [] }),
    (error) => error.code === 4001,
    "a closed window at a request that sends nothing is no rejection",
  );
  calls.answer = answer("User rejected the request.");
  for (const method of ["wallet_sendCalls", "eth_sendTransaction"]) {
    await assert.rejects(
      provider.request({ method, params: [] }),
      (error) => error.code === 4001,
      `the user's rejection in the window at ${method} is no rejection`,
    );
  }
  calls.answer = async () => null;
});
