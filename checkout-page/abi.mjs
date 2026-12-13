// The Solidity ABI of the calls the page makes: the call data of the checkout contract's two pay
// functions, the token's `approve`, and the read-only calls of the checks before a payment, the
// decoding of their answers, and the checkout contract's errors by their selectors. Every value is
// hex text with 0x; every number is a BigInt.

import { keccak256 } from "./keccak.mjs";

const WORD_BYTES = 32;
const WORD_DIGITS = WORD_BYTES * 2;
const SELECTOR_DIGITS = 8;
const ADDRESS_DIGITS = 40;
const BYTES16_DIGITS = 32;
const UINT256_LIMIT = 1n << 256n;
const UINT64_LIMIT = 1n << 64n;
const UINT8_LIMIT = 1n << 8n;
const HEX_RADIX = 16;
const ADDRESS_TEXT = /^0x[0-9a-fA-F]{40}$/;
const HEX_TEXT = /^0x(?:[0-9a-fA-F]{2})*$/;
const BYTES16_TEXT = /^0x[0-9a-fA-F]{32}$/;
const BYTES32_TEXT = /^0x[0-9a-fA-F]{64}$/;
const CHAIN_ID_TEXT = /^0x[0-9a-fA-F]+$/;
// The fields of the checkout contract's `OrderTerms`, in order, as `contracts/src/ICheckout.sol`
// declares them. A static tuple: its five words sit in the head of the call data.
const ORDER_TERMS = "(bytes16,address,uint256,address,uint64)";
const ORDER_TERMS_WORDS = 5;

export class AbiError extends Error {}

/** `bytes` as lowercase hex with 0x. */
export function toHex(bytes) {
  return `0x${Array.from(bytes, (byte) => byte.toString(HEX_RADIX).padStart(2, "0")).join("")}`;
}

/** The bytes of `text`, hex with 0x and an even number of digits. */
export function fromHex(text) {
  if (typeof text !== "string" || !HEX_TEXT.test(text)) {
    throw new AbiError("not hex bytes");
  }
  const bytes = new Uint8Array((text.length - 2) / 2);
  for (let i = 0; i < bytes.length; i++) {
    bytes[i] = Number.parseInt(text.slice(2 + 2 * i, 4 + 2 * i), HEX_RADIX);
  }
  return bytes;
}

/** keccak256 of UTF-8 `text`, as hex. */
export function keccakText(text) {
  return toHex(keccak256(new TextEncoder().encode(text)));
}

/** `address` in lowercase, after checking that it is 20 bytes of hex with 0x. */
export function address(text) {
  if (typeof text !== "string" || !ADDRESS_TEXT.test(text)) {
    throw new AbiError("not an address");
  }
  return text.toLowerCase();
}

// EIP-55: a hex letter is upper case when the matching digit of keccak256 of the lowercase
// address is 8 or more.
const CHECKSUM_UPPER_FROM = 8;

/** `text` with the EIP-55 checksum's capitals, as wallets and explorers show an address. */
export function checksummed(text) {
  const digits = address(text).slice(2);
  const hash = keccakText(digits).slice(2);
  let shown = "0x";
  for (let i = 0; i < digits.length; i++) {
    shown += Number.parseInt(hash[i], HEX_RADIX) >= CHECKSUM_UPPER_FROM ? digits[i].toUpperCase() : digits[i];
  }
  return shown;
}

/** A JSON-RPC quantity: hex with 0x and no leading zero. */
export function quantity(value) {
  return `0x${value.toString(HEX_RADIX)}`;
}

/** The value of a JSON-RPC quantity. */
export function parseQuantity(text) {
  if (typeof text !== "string" || !/^0x(?:0|[1-9a-fA-F][0-9a-fA-F]*)$/.test(text)) {
    throw new AbiError("not a quantity");
  }
  return BigInt(text);
}

/** The value of the chain id a wallet answers `eth_chainId` with: hex with 0x, read as a number,
 * so leading zeros, which some wallets write, change nothing. The node's answers keep
 * `parseQuantity`. */
export function parseChainId(text) {
  if (typeof text !== "string" || !CHAIN_ID_TEXT.test(text)) {
    throw new AbiError("not a chain id");
  }
  return BigInt(text);
}

/** The first four bytes of the keccak256 of a function's or an error's `signature`. */
export function selector(signature) {
  return keccakText(signature).slice(0, 2 + SELECTOR_DIGITS);
}

function uintWord(value, limit) {
  if (typeof value !== "bigint" || value < 0n || value >= limit) {
    throw new AbiError("a number out of its type's range");
  }
  return value.toString(HEX_RADIX).padStart(WORD_DIGITS, "0");
}

const uint256 = (value) => uintWord(value, UINT256_LIMIT);

function addressWord(text) {
  return address(text).slice(2).padStart(WORD_DIGITS, "0");
}

function bytes16Word(text) {
  if (typeof text !== "string" || !BYTES16_TEXT.test(text)) {
    throw new AbiError("not 16 bytes");
  }
  return text.slice(2).toLowerCase().padEnd(WORD_DIGITS, "0");
}

function bytes32Word(text) {
  if (typeof text !== "string" || !BYTES32_TEXT.test(text)) {
    throw new AbiError("not 32 bytes");
  }
  return text.slice(2).toLowerCase();
}

// Dynamic `bytes`: its length, then its bytes padded with zeros to whole words.
function bytesTail(text) {
  const bytes = fromHex(text);
  const digits = text.slice(2).toLowerCase();
  const padded = Math.ceil(bytes.length / WORD_BYTES) * WORD_DIGITS;
  return uint256(BigInt(bytes.length)) + digits.padEnd(padded, "0");
}

function termsWords(terms) {
  return (
    bytes16Word(terms.orderId) +
    addressWord(terms.token) +
    uint256(terms.amount) +
    addressWord(terms.receiver) +
    uintWord(terms.deadline, UINT64_LIMIT)
  );
}

/** An argument list: each item is `{ words }`, static words in the head, or `{ bytes }`, a dynamic
 * `bytes` whose tail follows the head and whose offset from the list's start stands in the head. */
function encodeArguments(items) {
  const headBytes = items.reduce((sum, item) => sum + (item.words === undefined ? WORD_BYTES : item.words.length / 2), 0);
  let head = "";
  let tail = "";
  for (const item of items) {
    if (item.words === undefined) {
      head += uint256(BigInt(headBytes + tail.length / 2));
      tail += bytesTail(item.bytes);
    } else {
      head += item.words;
    }
  }
  return head + tail;
}

/** The arguments `pay` and `payWithPermit` share: the terms, the order's signature, and the
 * receiver check (`checkedAt` and its signature). */
const paymentArguments = (terms, signature, check) => [
  { words: termsWords(terms) },
  { bytes: signature },
  { words: uintWord(check.checkedAt, UINT64_LIMIT) },
  { bytes: check.signature },
];

// The selectors, from the functions' signatures.
const APPROVE = selector("approve(address,uint256)");
const PAY = selector(`pay(${ORDER_TERMS},bytes,uint64,bytes)`);
const PAY_WITH_PERMIT = selector(`payWithPermit(${ORDER_TERMS},bytes,uint64,bytes,uint8,bytes32,bytes32)`);
// The head words of `payWithPermit` before `v`: the terms, the order signature's offset,
// `checkedAt`, and the receiver check signature's offset.
const WORDS_BEFORE_V = ORDER_TERMS_WORDS + 3;
const PAID_BY = selector("paidBy(bytes16)");
const RETIRED = selector("retired()");
const PAUSED = selector("paused()");
const IS_BLACKLISTED = selector("isBlacklisted(address)");
const BALANCE_OF = selector("balanceOf(address)");
const ALLOWANCE = selector("allowance(address,address)");
const NONCES = selector("nonces(address)");
const NAME = selector("name()");
const VERSION = selector("version()");
const SYMBOL = selector("symbol()");
const DOMAIN_SEPARATOR = selector("DOMAIN_SEPARATOR()");

/** `token.approve(spender, amount)`. */
export function approveData(spender, amount) {
  return APPROVE + addressWord(spender) + uint256(amount);
}

/** `checkout.pay(terms, signature, checkedAt, receiverCheck)`. `terms` holds `orderId` (bytes16
 * hex), `token`, `amount`, `receiver`, and `deadline`; `check` holds the receiver check's
 * `checkedAt` (a BigInt) and `signature`. */
export function payData(terms, signature, check) {
  return PAY + encodeArguments(paymentArguments(terms, signature, check));
}

/** `checkout.payWithPermit(terms, signature, checkedAt, receiverCheck, v, r, s)`. */
export function payWithPermitData(terms, signature, check, permit) {
  const permitWords = { words: uintWord(permit.v, UINT8_LIMIT) + bytes32Word(permit.r) + bytes32Word(permit.s) };
  return PAY_WITH_PERMIT + encodeArguments([...paymentArguments(terms, signature, check), permitWords]);
}

/** The `v`, `r`, `s` words of `payWithPermit` call data, or null when `data` is not such a call. */
export function permitOfPayWithPermit(data) {
  if (typeof data !== "string" || !data.startsWith(PAY_WITH_PERMIT)) {
    return null;
  }
  const word = (index) => data.slice(2 + SELECTOR_DIGITS + index * WORD_DIGITS, 2 + SELECTOR_DIGITS + (index + 1) * WORD_DIGITS);
  const v = word(WORDS_BEFORE_V);
  if (v.length !== WORD_DIGITS) {
    return null;
  }
  return { v: BigInt(`0x${v}`), r: `0x${word(WORDS_BEFORE_V + 1)}`, s: `0x${word(WORDS_BEFORE_V + 2)}` };
}

/** The errors of the checkout contract, as `contracts/src/ICheckout.sol` declares them. */
export const CHECKOUT_ERRORS = [
  "ZeroSigner()",
  "ContractRetired()",
  "OrderAlreadyPaid(bytes16,address)",
  "OrderExpired(bytes16,uint64,uint256)",
  "ZeroAmount(bytes16)",
  "CallerIsReceiver(bytes16)",
  "ReceiverIsCheckout(bytes16)",
  "InvalidSignature(bytes16)",
  "PermitFailed(bytes16)",
  "ReceivedAmountMismatch(bytes16,uint256,uint256)",
  "InvalidRetireSignature()",
  "ReceiverCheckOutsideWindow(bytes16,uint64,uint256)",
  "InvalidReceiverCheckSignature(bytes16)",
];
const CHECKOUT_ERROR_SELECTORS = new Map(CHECKOUT_ERRORS.map((signature) => [selector(signature), signature.split("(")[0]]));

/** The name of the checkout contract's error that revert data `data` holds, by its first four
 * bytes, or null when `data` starts with no such error's selector. */
export function checkoutError(data) {
  if (typeof data !== "string") {
    return null;
  }
  return CHECKOUT_ERROR_SELECTORS.get(data.slice(0, 2 + SELECTOR_DIGITS).toLowerCase()) ?? null;
}

export const reads = {
  paidBy: (orderId) => PAID_BY + bytes16Word(orderId),
  retired: () => RETIRED,
  paused: () => PAUSED,
  isBlacklisted: (account) => IS_BLACKLISTED + addressWord(account),
  balanceOf: (account) => BALANCE_OF + addressWord(account),
  allowance: (owner, spender) => ALLOWANCE + addressWord(owner) + addressWord(spender),
  nonces: (owner) => NONCES + addressWord(owner),
  name: () => NAME,
  version: () => VERSION,
  symbol: () => SYMBOL,
  domainSeparator: () => DOMAIN_SEPARATOR,
};

function words(answer, count) {
  if (typeof answer !== "string" || !HEX_TEXT.test(answer) || answer.length !== 2 + count * WORD_DIGITS) {
    throw new AbiError("an answer of another length");
  }
  return answer.slice(2);
}

/** A `uint256` answer. */
export function decodeUint(answer) {
  return BigInt(`0x${words(answer, 1)}`);
}

/** A `bool` answer: exactly 0 or 1. */
export function decodeBool(answer) {
  const value = decodeUint(answer);
  if (value > 1n) {
    throw new AbiError("a bool other than 0 or 1");
  }
  return value === 1n;
}

/** An `address` answer, lowercase. */
export function decodeAddress(answer) {
  const word = words(answer, 1);
  if (!/^0{24}/.test(word)) {
    throw new AbiError("an address with high bytes set");
  }
  return `0x${word.slice(WORD_DIGITS - ADDRESS_DIGITS).toLowerCase()}`;
}

/** A `bytes32` answer, lowercase. */
export function decodeBytes32(answer) {
  return `0x${words(answer, 1).toLowerCase()}`;
}

/** A `string` answer: its offset word, its length word, and its UTF-8 bytes. */
export function decodeString(answer) {
  if (typeof answer !== "string" || !HEX_TEXT.test(answer) || answer.length < 2 + 2 * WORD_DIGITS) {
    throw new AbiError("not a string answer");
  }
  const offset = BigInt(`0x${answer.slice(2, 2 + WORD_DIGITS)}`);
  if (offset !== BigInt(WORD_BYTES)) {
    throw new AbiError("a string at another offset");
  }
  const length = BigInt(`0x${answer.slice(2 + WORD_DIGITS, 2 + 2 * WORD_DIGITS)}`);
  const body = answer.slice(2 + 2 * WORD_DIGITS);
  const padded = Math.ceil(Number(length) / WORD_BYTES) * WORD_DIGITS;
  if (body.length !== padded) {
    throw new AbiError("a string of another length");
  }
  const bytes = fromHex(`0x${body.slice(0, Number(length) * 2)}`);
  return new TextDecoder("utf-8", { fatal: true }).decode(bytes);
}
