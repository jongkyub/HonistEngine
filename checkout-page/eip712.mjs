// EIP-712 for the token's permit (ERC-2612): the domain separator the page builds from what the
// token reports, and the typed data the wallet signs.

import { address, keccakText, toHex, fromHex } from "./abi.mjs";
import { keccak256 } from "./keccak.mjs";

const DOMAIN_TYPE = "EIP712Domain(string name,string version,uint256 chainId,address verifyingContract)";
const WORD_DIGITS = 64;
const HEX_RADIX = 16;

const DOMAIN_FIELDS = [
  { name: "name", type: "string" },
  { name: "version", type: "string" },
  { name: "chainId", type: "uint256" },
  { name: "verifyingContract", type: "address" },
];
const PERMIT_FIELDS = [
  { name: "owner", type: "address" },
  { name: "spender", type: "address" },
  { name: "value", type: "uint256" },
  { name: "nonce", type: "uint256" },
  { name: "deadline", type: "uint256" },
];

/** keccak256(typeHash, keccak256(name), keccak256(version), chainId, verifyingContract) as
 * EIP-712 encodes a domain of these four fields. */
export function domainSeparator({ name, version, chainId, verifyingContract }) {
  const word = (hex) => hex.slice(2);
  const encoded =
    word(keccakText(DOMAIN_TYPE)) +
    word(keccakText(name)) +
    word(keccakText(version)) +
    chainId.toString(HEX_RADIX).padStart(WORD_DIGITS, "0") +
    address(verifyingContract).slice(2).padStart(WORD_DIGITS, "0");
  return toHex(keccak256(fromHex(`0x${encoded}`)));
}

/** The `eth_signTypedData_v4` typed data of the permit the checkout contract's `payWithPermit`
 * hands to the token: owner the payer, spender the checkout contract, value the order's amount,
 * the token's nonce for the owner, and the order's deadline. Numbers above 2^53 travel as
 * decimal strings. */
export function permitTypedData({ name, version, chainId, token, owner, spender, value, nonce, deadline }) {
  return {
    types: { EIP712Domain: DOMAIN_FIELDS, Permit: PERMIT_FIELDS },
    primaryType: "Permit",
    domain: { name, version, chainId: Number(chainId), verifyingContract: address(token) },
    message: {
      owner: address(owner),
      spender: address(spender),
      value: value.toString(),
      nonce: nonce.toString(),
      deadline: deadline.toString(),
    },
  };
}
