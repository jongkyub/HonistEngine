// The page's encodings against `test-vectors/checkout.json` and `test-vectors/checkout-page.json`,
// which `cast` built (test-vectors/generate.sh), and keccak256 against published digests.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import {
  CHECKOUT_ERRORS,
  approveData,
  checkoutError,
  checksummed,
  decodeAddress,
  decodeBool,
  decodeString,
  decodeUint,
  payData,
  payWithPermitData,
  permitOfPayWithPermit,
  reads,
  toHex,
} from "../abi.mjs";
import { decimalText } from "../amount.mjs";
import { domainSeparator } from "../eip712.mjs";
import { keccak256 } from "../keccak.mjs";

const vectors = JSON.parse(readFileSync(new URL("../../test-vectors/checkout.json", import.meta.url)));
const page = JSON.parse(readFileSync(new URL("../../test-vectors/checkout-page.json", import.meta.url)));
const text = (value) => toHex(keccak256(new TextEncoder().encode(value)));

test("keccak256 gives the published digests", () => {
  // Ethereum's hash of no bytes (the empty code hash), and the Keccak team's "abc" and
  // pangram digests for Keccak-256.
  assert.equal(text(""), "0xc5d2460186f7233c927e7db2dcc703c0e500b653ca82273b7bfad8045d85a470");
  assert.equal(text("abc"), "0x4e03657aea45a94fc7d47ba826c8d667c0d1e6e33a64a036ec44f58fa12d6c45");
  assert.equal(
    text("The quick brown fox jumps over the lazy dog"),
    "0x4d741b6f1eb29cb2a9b9911c82f56fa8d73b04959d3d9d222895df6c0b28aa15",
  );
});

test("keccak256 on both sides of the 136-byte block equals cast's", () => {
  const lengths = page.keccak256.map((entry) => entry.length);
  assert.deepEqual(lengths, [135, 136, 137, 272]);
  for (const entry of page.keccak256) {
    const bytes = new Uint8Array(entry.length).fill(Number.parseInt(entry.byte, 16));
    assert.equal(toHex(keccak256(bytes)), entry.keccak256, `${entry.length} bytes`);
  }
});

const termsOf = (order) => ({
  orderId: order.order_id,
  token: order.token,
  amount: BigInt(order.amount),
  receiver: order.receiver,
  deadline: BigInt(order.deadline),
});

const receiverCheckOf = (name) => {
  const check = vectors.receiver_checks.find((entry) => entry.name === name);
  return { checkedAt: BigInt(check.checked_at), signature: check.signature };
};

test("approve, pay, and payWithPermit call data equals cast's for every vector order", () => {
  const permit = {
    v: BigInt(page.permit_signature.v),
    r: page.permit_signature.r,
    s: page.permit_signature.s,
  };
  assert.equal(page.calls.length, vectors.orders.length);
  for (const order of vectors.orders) {
    const expected = page.calls.find((call) => call.order === order.name);
    const terms = termsOf(order);
    const check = receiverCheckOf(expected.receiver_check);
    assert.equal(approveData(page.checkout, terms.amount), expected.approve, order.name);
    assert.equal(payData(terms, order.signature, check), expected.pay, order.name);
    const withPermit = payWithPermitData(terms, order.signature, check, permit);
    assert.equal(withPermit, expected.pay_with_permit, order.name);
    assert.deepEqual(permitOfPayWithPermit(withPermit), permit, order.name);
    assert.equal(reads.paidBy(order.order_id), expected.paid_by, order.name);
  }
});

test("each read's call data equals cast's", () => {
  const payer = page.payer;
  assert.equal(reads.paused(), page.reads.paused);
  assert.equal(reads.retired(), page.reads.retired);
  assert.equal(reads.isBlacklisted(payer), page.reads.is_blacklisted);
  assert.equal(reads.balanceOf(payer), page.reads.balance_of);
  assert.equal(reads.allowance(payer, page.checkout), page.reads.allowance);
  assert.equal(reads.nonces(payer), page.reads.nonces);
  assert.equal(reads.name(), page.reads.name);
  assert.equal(reads.version(), page.reads.version);
  assert.equal(reads.symbol(), page.reads.symbol);
  assert.equal(reads.domainSeparator(), page.reads.domain_separator);
});

test("an encoder refuses a value outside its type", () => {
  const order = termsOf(vectors.orders[0]);
  assert.throws(() => approveData(page.checkout, 1n << 256n));
  assert.throws(() => approveData(page.checkout, -1n));
  assert.throws(() => approveData("0x1234", 1n));
  const check = receiverCheckOf("amount_one_at_deadline");
  assert.throws(() => payData({ ...order, deadline: 1n << 64n }, vectors.orders[0].signature, check));
  // 2^64, one above the largest `checkedAt` of uint64.
  assert.throws(() => payData(order, vectors.orders[0].signature, { ...check, checkedAt: 18_446_744_073_709_551_616n }));
});

test("the page's checkout errors are the ones contracts/src/ICheckout.sol declares, by cast's selectors", () => {
  const source = readFileSync(new URL("../../contracts/src/ICheckout.sol", import.meta.url), "utf8");
  const declared = [...source.matchAll(/^\s*error (\w+)\(([^)]*)\);/gm)].map(
    ([, name, params]) => `${name}(${params.split(",").map((param) => param.trim().split(/\s+/)[0]).filter(Boolean).join(",")})`,
  );
  assert.equal(declared.length, 13);
  assert.deepEqual(CHECKOUT_ERRORS, declared);
  // `cast sig` of each error.
  const selectors = {
    ZeroSigner: "0xe5c48ac5",
    ContractRetired: "0x8766c344",
    OrderAlreadyPaid: "0xfdea7cf0",
    OrderExpired: "0xa117a847",
    ZeroAmount: "0x9317f5ef",
    CallerIsReceiver: "0x22fc681d",
    ReceiverIsCheckout: "0x605b11dd",
    InvalidSignature: "0xa210368e",
    PermitFailed: "0x2b0847c8",
    ReceivedAmountMismatch: "0x1257fd73",
    InvalidRetireSignature: "0x81e60886",
    ReceiverCheckOutsideWindow: "0xbf99e5d5",
    InvalidReceiverCheckSignature: "0x5d8f5c92",
  };
  for (const [name, selector] of Object.entries(selectors)) {
    assert.equal(checkoutError(`${selector}${"00".repeat(32)}`), name);
    assert.equal(checkoutError(selector.toUpperCase().replace("0X", "0x")), name);
  }
  // Error(string), a revert of another contract, and no data name none of the checkout's errors.
  assert.equal(checkoutError(`0x08c379a0${"00".repeat(32)}`), null);
  assert.equal(checkoutError("0x"), null);
  assert.equal(checkoutError(null), null);
});

test("answers decode, and malformed answers do not", () => {
  for (const entry of page.strings) {
    assert.equal(decodeString(entry.encoded), entry.text);
  }
  const word = (hex) => `0x${hex.padStart(64, "0")}`;
  assert.equal(decodeUint(word("ff")), 255n);
  assert.equal(decodeBool(word("1")), true);
  assert.equal(decodeBool(word("0")), false);
  assert.throws(() => decodeBool(word("2")));
  assert.throws(() => decodeUint("0x"));
  assert.throws(() => decodeUint(`${word("1")}00`));
  assert.equal(decodeAddress(word(page.payer.slice(2))), page.payer.toLowerCase());
  assert.throws(() => decodeAddress(`0x01${page.payer.slice(2).padStart(62, "0")}`));
});

test("checksummed addresses match the vectors' EIP-55 text", () => {
  for (const shown of [page.payer, page.checkout, vectors.orders[0].token, vectors.orders[0].receiver]) {
    assert.equal(checksummed(shown.toLowerCase()), shown);
  }
});

test("the permit domain separator built from name, version, chain, and token equals the token's", () => {
  const domain = page.permit_domain;
  assert.equal(
    domainSeparator({
      name: domain.name,
      version: domain.version,
      chainId: BigInt(domain.chain_id),
      verifyingContract: domain.token,
    }),
    domain.separator,
  );
  // The same construction gives the checkout contract's own separator.
  assert.equal(
    domainSeparator({
      name: vectors.domain.name,
      version: vectors.domain.version,
      chainId: BigInt(vectors.domain.chain_id),
      verifyingContract: vectors.domain.verifying_contract,
    }),
    vectors.domain.separator,
  );
  assert.notEqual(
    domainSeparator({ name: "USD Coin", version: domain.version, chainId: BigInt(domain.chain_id), verifyingContract: domain.token }),
    domain.separator,
  );
});

test("an amount shows as exact decimal text", () => {
  const usdc = 6;
  assert.equal(decimalText(0n, usdc), "0");
  assert.equal(decimalText(1n, usdc), "0.000001");
  assert.equal(decimalText(1_500_000n, usdc), "1.5");
  assert.equal(decimalText(1_000_000n, usdc), "1");
  // 2^53 + 1, the first integer a JavaScript number cannot hold.
  assert.equal(decimalText(9_007_199_254_740_993n, usdc), "9007199254.740993");
  assert.equal(decimalText((1n << 256n) - 1n, usdc), `${((1n << 256n) - 1n) / 1_000_000n}.${((1n << 256n) - 1n) % 1_000_000n}`);
  assert.equal(decimalText(7n, 0), "7");
  assert.throws(() => decimalText(-1n, usdc));
});
