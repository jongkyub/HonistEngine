// An amount in a token's base units as exact decimal text, with integer arithmetic only: a
// JavaScript number holds integers exactly only up to 2^53, and USDC amounts pass that.

const DECIMAL_RADIX = 10n;

/** `baseUnits` (a BigInt, zero or more) of a token with `decimals` decimals as decimal text, with
 * no trailing zero after the point and no point for a whole amount: 1500000 at 6 decimals is
 * "1.5", 1 is "0.000001", and 0 is "0". */
export function decimalText(baseUnits, decimals) {
  if (typeof baseUnits !== "bigint" || baseUnits < 0n || !Number.isInteger(decimals) || decimals < 0) {
    throw new RangeError("an amount below zero or a decimals count that is not a whole number");
  }
  const scale = DECIMAL_RADIX ** BigInt(decimals);
  const whole = baseUnits / scale;
  const fraction = baseUnits % scale;
  if (fraction === 0n) {
    return whole.toString();
  }
  const digits = fraction.toString().padStart(decimals, "0").replace(/0+$/, "");
  return `${whole}.${digits}`;
}
