// Keccak-256 as Ethereum uses it: the Keccak sponge of the SHA-3 submission with the original
// padding (0x01 ... 0x80), not the SHA3-256 padding of FIPS 202. The page hashes a few short
// inputs (function signatures and the permit domain), so each 64-bit lane is a BigInt.

const LANES = 25;
const ROW = 5;
const LANE_BITS = 64n;
const LANE_BYTES = 8;
const BYTE_BITS = 8n;
const BYTE_MASK = 0xffn;
const LANE_MASK = (1n << LANE_BITS) - 1n;
const ROUNDS = 24;
// The capacity is twice the output: 512 bits, so the rate is 1600 - 512 bits.
const RATE_BYTES = 136;
const OUTPUT_BYTES = 32;
// Keccak's multi-rate padding: a 1 bit after the message and a 1 bit at the end of the block.
const PAD_FIRST = 0x01;
const PAD_LAST = 0x80;
// The round constants' LFSR (FIPS 202, Algorithm 5): x^8 + x^6 + x^5 + x^4 + 1 over 8 bits.
const LFSR_TAPS = 0x71;
const LFSR_TOP_BIT = 7;
const LFSR_STATE = 0x100;
// Each round constant sets bits 2^j - 1 for j = 0..6 of its lane.
const IOTA_BITS = 7;

// The rotation of each lane (rho) and where pi moves it, from the walk (x, y) -> (y, 2x + 3y)
// that starts at (1, 0); and each round's constant (iota).
const ROTATION = new Array(LANES).fill(0);
const ROUND_CONSTANTS = [];
{
  let x = 1;
  let y = 0;
  for (let t = 0; t < ROUNDS; t++) {
    ROTATION[x + ROW * y] = (((t + 1) * (t + 2)) / 2) % Number(LANE_BITS);
    [x, y] = [y, (2 * x + 3 * y) % ROW];
  }
  let lfsr = 1;
  for (let round = 0; round < ROUNDS; round++) {
    let constant = 0n;
    for (let j = 0; j < IOTA_BITS; j++) {
      lfsr = ((lfsr << 1) ^ ((lfsr >> LFSR_TOP_BIT) * LFSR_TAPS)) % LFSR_STATE;
      if (lfsr & 2) {
        constant ^= 1n << ((1n << BigInt(j)) - 1n);
      }
    }
    ROUND_CONSTANTS.push(constant);
  }
}

function rotate(lane, bits) {
  if (bits === 0) {
    return lane;
  }
  const shift = BigInt(bits);
  return ((lane << shift) | (lane >> (LANE_BITS - shift))) & LANE_MASK;
}

function permute(state) {
  for (let round = 0; round < ROUNDS; round++) {
    const column = [];
    for (let x = 0; x < ROW; x++) {
      column.push(state[x] ^ state[x + 5] ^ state[x + 10] ^ state[x + 15] ^ state[x + 20]);
    }
    for (let x = 0; x < ROW; x++) {
      const theta = column[(x + ROW - 1) % ROW] ^ rotate(column[(x + 1) % ROW], 1);
      for (let y = 0; y < ROW; y++) {
        state[x + ROW * y] ^= theta;
      }
    }
    const moved = new Array(LANES);
    for (let x = 0; x < ROW; x++) {
      for (let y = 0; y < ROW; y++) {
        moved[y + ROW * ((2 * x + 3 * y) % ROW)] = rotate(state[x + ROW * y], ROTATION[x + ROW * y]);
      }
    }
    for (let x = 0; x < ROW; x++) {
      for (let y = 0; y < ROW; y++) {
        const next = moved[(x + 1) % ROW + ROW * y];
        const after = moved[(x + 2) % ROW + ROW * y];
        state[x + ROW * y] = moved[x + ROW * y] ^ (~next & after & LANE_MASK);
      }
    }
    state[0] ^= ROUND_CONSTANTS[round];
  }
}

/** The 32-byte Keccak-256 digest of `bytes`, a Uint8Array. */
export function keccak256(bytes) {
  const blocks = Math.floor(bytes.length / RATE_BYTES) + 1;
  const padded = new Uint8Array(blocks * RATE_BYTES);
  padded.set(bytes);
  padded[bytes.length] |= PAD_FIRST;
  padded[padded.length - 1] |= PAD_LAST;
  const state = new Array(LANES).fill(0n);
  for (let block = 0; block < blocks; block++) {
    for (let lane = 0; lane < RATE_BYTES / LANE_BYTES; lane++) {
      let value = 0n;
      for (let byte = LANE_BYTES - 1; byte >= 0; byte--) {
        value = (value << BYTE_BITS) | BigInt(padded[block * RATE_BYTES + lane * LANE_BYTES + byte]);
      }
      state[lane] ^= value;
    }
    permute(state);
  }
  const digest = new Uint8Array(OUTPUT_BYTES);
  for (let byte = 0; byte < OUTPUT_BYTES; byte++) {
    const lane = state[Math.floor(byte / LANE_BYTES)];
    digest[byte] = Number((lane >> (BigInt(byte % LANE_BYTES) * BYTE_BITS)) & BYTE_MASK);
  }
  return digest;
}
