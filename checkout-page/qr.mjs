// QR code (ISO/IEC 18004) of a text, in byte mode at error correction level M, drawn as an SVG
// element. The checkout page and the link page show WalletConnect's `wc:` pairing address with it.

const MIN_VERSION = 1;
const MAX_VERSION = 40;
// A version-V symbol is 4V + 17 modules on a side.
const SIZE_PER_VERSION = 4;
const SIZE_BASE = 17;

// Byte mode: indicator 0100, then the byte count in 8 bits (versions 1-9) or 16 bits (10-40).
const BYTE_MODE = 0b0100;
const MODE_BITS = 4;
const SHORT_COUNT_BITS = 8;
const LONG_COUNT_BITS = 16;
const LONG_COUNT_FROM_VERSION = 10;
const TERMINATOR_BITS = 4;
const BYTE_BITS = 8;
// Pad codewords alternate 11101100 and 00010001.
const PAD_CODEWORDS = [0xec, 0x11];

// Per version 1-40: total codewords (Table 1), and at level M the error correction codewords of
// each block and the number of blocks (Table 9).
const TOTAL_CODEWORDS = [
  26, 44, 70, 100, 134, 172, 196, 242, 292, 346, 404, 466, 532, 581, 655, 733, 815, 901, 991, 1085,
  1156, 1258, 1364, 1474, 1588, 1706, 1828, 1921, 2051, 2185, 2323, 2465, 2611, 2761, 2876, 3034,
  3196, 3362, 3532, 3706,
];
const M_EC_PER_BLOCK = [
  10, 16, 26, 18, 24, 16, 18, 22, 22, 26, 30, 22, 22, 24, 24, 28, 28, 26, 26, 26, 26, 28, 28, 28,
  28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28,
];
const M_BLOCKS = [
  1, 1, 1, 2, 2, 4, 4, 4, 5, 5, 5, 8, 9, 9, 10, 10, 11, 13, 14, 16, 17, 17, 18, 20, 21, 23, 25, 26,
  28, 29, 31, 33, 35, 37, 38, 40, 43, 45, 47, 49,
];

// Per version 1-40: the row and column coordinates of the alignment pattern centres (Annex E).
const ALIGNMENT_CENTRES = [
  [],
  [6, 18],
  [6, 22],
  [6, 26],
  [6, 30],
  [6, 34],
  [6, 22, 38],
  [6, 24, 42],
  [6, 26, 46],
  [6, 28, 50],
  [6, 30, 54],
  [6, 32, 58],
  [6, 34, 62],
  [6, 26, 46, 66],
  [6, 26, 48, 70],
  [6, 26, 50, 74],
  [6, 30, 54, 78],
  [6, 30, 56, 82],
  [6, 30, 58, 86],
  [6, 34, 62, 90],
  [6, 28, 50, 72, 94],
  [6, 26, 50, 74, 98],
  [6, 30, 54, 78, 102],
  [6, 28, 54, 80, 106],
  [6, 32, 58, 84, 110],
  [6, 30, 58, 86, 114],
  [6, 34, 62, 90, 118],
  [6, 26, 50, 74, 98, 122],
  [6, 30, 54, 78, 102, 126],
  [6, 26, 52, 78, 104, 130],
  [6, 30, 56, 82, 108, 134],
  [6, 34, 60, 86, 112, 138],
  [6, 30, 58, 86, 114, 142],
  [6, 34, 62, 90, 118, 146],
  [6, 30, 54, 78, 102, 126, 150],
  [6, 24, 50, 76, 102, 128, 154],
  [6, 28, 54, 80, 106, 132, 158],
  [6, 32, 58, 84, 110, 136, 162],
  [6, 26, 54, 82, 110, 138, 166],
  [6, 30, 58, 86, 114, 142, 170],
];

// GF(256) with the field polynomial x^8 + x^4 + x^3 + x^2 + 1; generator roots are powers of 2.
const FIELD_SIZE = 256;
const FIELD_POLYNOMIAL = 0x11d;
const FIELD_EXP = new Array(FIELD_SIZE * 2);
const FIELD_LOG = new Array(FIELD_SIZE);
{
  let value = 1;
  for (let power = 0; power < FIELD_SIZE - 1; power++) {
    FIELD_EXP[power] = value;
    FIELD_LOG[value] = power;
    value <<= 1;
    if (value >= FIELD_SIZE) value ^= FIELD_POLYNOMIAL;
  }
  for (let power = FIELD_SIZE - 1; power < FIELD_EXP.length; power++) {
    FIELD_EXP[power] = FIELD_EXP[power - (FIELD_SIZE - 1)];
  }
}
const fieldMultiply = (a, b) => (a === 0 || b === 0 ? 0 : FIELD_EXP[FIELD_LOG[a] + FIELD_LOG[b]]);

// Format information: 2 bits of level and 3 bits of mask, a BCH(15,5) remainder from the generator
// x^10 + x^8 + x^5 + x^4 + x^2 + x + 1, the whole XORed with 101010000010010.
const LEVEL_BITS = { L: 0b01, M: 0b00, Q: 0b11, H: 0b10 };
const MASK_BITS = 3;
const FORMAT_GENERATOR = 0x537;
const FORMAT_REMAINDER_BITS = 10;
const FORMAT_XOR = 0x5412;
const FORMAT_LENGTH = 15;
// Version information: 6 bits of version and a BCH(18,6) remainder from the generator
// x^12 + x^11 + x^10 + x^9 + x^8 + x^5 + x^2 + 1, from version 7.
const VERSION_GENERATOR = 0x1f25;
const VERSION_REMAINDER_BITS = 12;
const VERSION_LENGTH = 18;
const VERSION_INFO_FROM = 7;
// The version information sits in a 6 x 3 block whose far edge is 11 modules from the symbol's edge.
const VERSION_BLOCK_OFFSET = 11;
const VERSION_BLOCK_DEPTH = 3;

const FINDER_SIZE = 7;
// The finder pattern plus its one-module light separator.
const FINDER_AREA = FINDER_SIZE + 1;
const ALIGNMENT_RADIUS = 2;
const TIMING_LINE = 6;
const FORMAT_LINE = 8;

const MASK_COUNT = 8;
const MASKS = [
  (row, column) => (row + column) % 2 === 0,
  (row) => row % 2 === 0,
  (row, column) => column % 3 === 0,
  (row, column) => (row + column) % 3 === 0,
  (row, column) => (Math.floor(row / 2) + Math.floor(column / 3)) % 2 === 0,
  (row, column) => ((row * column) % 2) + ((row * column) % 3) === 0,
  (row, column) => (((row * column) % 2) + ((row * column) % 3)) % 2 === 0,
  (row, column) => (((row + column) % 2) + ((row * column) % 3)) % 2 === 0,
];

// Penalty weights of the four mask evaluation rules (section 7.8.3).
const PENALTY_RUN = 3;
const PENALTY_RUN_LENGTH = 5;
const PENALTY_BLOCK = 3;
const PENALTY_FINDER_LIKE = 40;
const PENALTY_BALANCE = 10;
// A finder-like pattern is dark-light-dark-dark-dark-light-dark with 4 light modules on one side.
const FINDER_LIKE = [true, false, true, true, true, false, true];
const FINDER_LIKE_LIGHT_SIDE = 4;
// The balance rule charges each full 5% step of the dark share away from 50%.
const BALANCE_STEPS_PER_WHOLE = 20;
const BALANCE_HALF_STEPS = 10;

// The error correction codewords that follow `data` in its block: the remainder of
// data(x) * x^count divided by the generator polynomial (x - 2^0)(x - 2^1)...(x - 2^(count-1)).
export function errorCorrectionCodewords(data, count) {
  let generator = [1];
  for (let root = 0; root < count; root++) {
    const next = new Array(generator.length + 1).fill(0);
    for (let i = 0; i < generator.length; i++) {
      next[i] ^= generator[i];
      next[i + 1] ^= fieldMultiply(generator[i], FIELD_EXP[root]);
    }
    generator = next;
  }
  const remainder = new Array(count).fill(0);
  for (const byte of data) {
    const factor = byte ^ remainder[0];
    remainder.shift();
    remainder.push(0);
    for (let i = 0; i < count; i++) remainder[i] ^= fieldMultiply(generator[i + 1], factor);
  }
  return remainder;
}

const bchRemainder = (value, generator, remainderBits) => {
  const generatorTop = Math.floor(Math.log2(generator));
  let remainder = value << remainderBits;
  for (let bit = generatorTop + remainderBits; bit >= generatorTop; bit--) {
    if ((remainder >>> bit) & 1) remainder ^= generator << (bit - generatorTop);
  }
  return remainder;
};

// The 15 format information bits of a level ("L", "M", "Q", "H") and a mask (0-7), most
// significant bit first as a number.
export function formatBits(level, mask) {
  const data = (LEVEL_BITS[level] << MASK_BITS) | mask;
  return ((data << FORMAT_REMAINDER_BITS) | bchRemainder(data, FORMAT_GENERATOR, FORMAT_REMAINDER_BITS)) ^ FORMAT_XOR;
}

// The 18 version information bits of a version from 7 to 40, as a number.
export function versionBits(version) {
  return (version << VERSION_REMAINDER_BITS) | bchRemainder(version, VERSION_GENERATOR, VERSION_REMAINDER_BITS);
}

const dataCodewordCount = (version) =>
  TOTAL_CODEWORDS[version - 1] - M_EC_PER_BLOCK[version - 1] * M_BLOCKS[version - 1];

const countBits = (version) => (version < LONG_COUNT_FROM_VERSION ? SHORT_COUNT_BITS : LONG_COUNT_BITS);

const smallestVersion = (byteCount) => {
  for (let version = MIN_VERSION; version <= MAX_VERSION; version++) {
    const bits = MODE_BITS + countBits(version) + byteCount * BYTE_BITS;
    if (bits <= dataCodewordCount(version) * BYTE_BITS) return version;
  }
  throw new RangeError(`QR code: ${byteCount} bytes exceed what version 40-M holds`);
};

// Mode, count, bytes, terminator and pad codewords: the data codewords of the version.
const dataCodewords = (bytes, version) => {
  const bits = [];
  const push = (value, length) => {
    for (let bit = length - 1; bit >= 0; bit--) bits.push((value >>> bit) & 1);
  };
  push(BYTE_MODE, MODE_BITS);
  push(bytes.length, countBits(version));
  for (const byte of bytes) push(byte, BYTE_BITS);
  const capacityBits = dataCodewordCount(version) * BYTE_BITS;
  push(0, Math.min(TERMINATOR_BITS, capacityBits - bits.length));
  push(0, (BYTE_BITS - (bits.length % BYTE_BITS)) % BYTE_BITS);
  const codewords = [];
  for (let i = 0; i < bits.length; i += BYTE_BITS) {
    codewords.push(bits.slice(i, i + BYTE_BITS).reduce((byte, bit) => (byte << 1) | bit, 0));
  }
  for (let pad = 0; codewords.length < dataCodewordCount(version); pad++) {
    codewords.push(PAD_CODEWORDS[pad % PAD_CODEWORDS.length]);
  }
  return codewords;
};

// Split the data codewords into blocks (the short blocks first, the long ones one codeword
// longer), add each block's error correction, and interleave codeword by codeword.
const finalCodewords = (data, version) => {
  const blockCount = M_BLOCKS[version - 1];
  const ecCount = M_EC_PER_BLOCK[version - 1];
  const shortLength = Math.floor(data.length / blockCount);
  const longBlocks = data.length % blockCount;
  const blocks = [];
  let offset = 0;
  for (let block = 0; block < blockCount; block++) {
    const length = shortLength + (block >= blockCount - longBlocks ? 1 : 0);
    const blockData = data.slice(offset, offset + length);
    offset += length;
    blocks.push({ data: blockData, ec: errorCorrectionCodewords(blockData, ecCount) });
  }
  const result = [];
  for (let i = 0; i <= shortLength; i++) {
    for (const block of blocks) if (i < block.data.length) result.push(block.data[i]);
  }
  for (let i = 0; i < ecCount; i++) for (const block of blocks) result.push(block.ec[i]);
  return result;
};

// The function patterns of a version: `dark` holds their colours, `reserved` marks every module
// that data never fills (format and version areas included).
const functionPatterns = (version) => {
  const size = version * SIZE_PER_VERSION + SIZE_BASE;
  const dark = Array.from({ length: size }, () => new Array(size).fill(false));
  const reserved = Array.from({ length: size }, () => new Array(size).fill(false));
  const set = (row, column, value) => {
    dark[row][column] = value;
    reserved[row][column] = true;
  };

  for (let i = 0; i < size; i++) {
    set(TIMING_LINE, i, i % 2 === 0);
    set(i, TIMING_LINE, i % 2 === 0);
  }
  const finderCentre = Math.floor(FINDER_SIZE / 2);
  for (const [top, left] of [[0, 0], [0, size - FINDER_SIZE], [size - FINDER_SIZE, 0]]) {
    for (let dr = -1; dr <= FINDER_SIZE; dr++) {
      for (let dc = -1; dc <= FINDER_SIZE; dc++) {
        const row = top + dr;
        const column = left + dc;
        if (row < 0 || row >= size || column < 0 || column >= size) continue;
        const ring = Math.max(Math.abs(dr - finderCentre), Math.abs(dc - finderCentre));
        // Rings from the centre: 3x3 dark core, light ring, dark ring, light separator.
        set(row, column, ring !== 2 && ring !== finderCentre + 1);
      }
    }
  }
  const centres = ALIGNMENT_CENTRES[version - 1];
  const last = centres.length - 1;
  for (let i = 0; i < centres.length; i++) {
    for (let j = 0; j < centres.length; j++) {
      // The three corners where a finder pattern sits get no alignment pattern.
      if ((i === 0 && j === 0) || (i === 0 && j === last) || (i === last && j === 0)) continue;
      for (let dr = -ALIGNMENT_RADIUS; dr <= ALIGNMENT_RADIUS; dr++) {
        for (let dc = -ALIGNMENT_RADIUS; dc <= ALIGNMENT_RADIUS; dc++) {
          set(centres[i] + dr, centres[j] + dc, Math.max(Math.abs(dr), Math.abs(dc)) !== 1);
        }
      }
    }
  }
  for (let i = 0; i <= FORMAT_LINE; i++) {
    reserved[FORMAT_LINE][i] = true;
    reserved[i][FORMAT_LINE] = true;
  }
  for (let i = 0; i < FINDER_AREA; i++) {
    reserved[FORMAT_LINE][size - 1 - i] = true;
    reserved[size - 1 - i][FORMAT_LINE] = true;
  }
  // The dark module beside the bottom-left finder pattern.
  set(size - FINDER_AREA, FORMAT_LINE, true);
  if (version >= VERSION_INFO_FROM) {
    const bits = versionBits(version);
    for (let i = 0; i < VERSION_LENGTH; i++) {
      const value = ((bits >>> i) & 1) === 1;
      const near = Math.floor(i / VERSION_BLOCK_DEPTH);
      const far = size - VERSION_BLOCK_OFFSET + (i % VERSION_BLOCK_DEPTH);
      set(near, far, value);
      set(far, near, value);
    }
  }
  return { size, dark, reserved };
};

// Place the codewords' bits in the two-column zigzag from the bottom-right corner, skipping
// the vertical timing pattern and every reserved module. Unfilled modules stay light.
const placeCodewords = (dark, reserved, codewords) => {
  const size = dark.length;
  const totalBits = codewords.length * BYTE_BITS;
  let index = 0;
  for (let right = size - 1; right >= 1; right -= 2) {
    if (right === TIMING_LINE) right--;
    const upward = ((right + 1) & 2) === 0;
    for (let step = 0; step < size; step++) {
      const row = upward ? size - 1 - step : step;
      for (const column of [right, right - 1]) {
        if (reserved[row][column] || index >= totalBits) continue;
        const byte = codewords[index >>> 3];
        dark[row][column] = ((byte >>> (BYTE_BITS - 1 - (index & 7))) & 1) === 1;
        index++;
      }
    }
  }
};

const drawFormat = (dark, mask) => {
  const size = dark.length;
  const bits = formatBits("M", mask);
  const bit = (i) => ((bits >>> i) & 1) === 1;
  // Copy beside the top-left finder: bits 0-7 up column 8 (skipping the timing row), bits 8-14
  // leftwards along row 8 (skipping the timing column).
  for (let i = 0; i < FORMAT_LENGTH; i++) {
    if (i < TIMING_LINE) dark[i][FORMAT_LINE] = bit(i);
    else if (i < FINDER_AREA) dark[i + 1][FORMAT_LINE] = bit(i);
    else if (i === FINDER_AREA) dark[FORMAT_LINE][FINDER_AREA - 1] = bit(i);
    else dark[FORMAT_LINE][FORMAT_LENGTH - 1 - i] = bit(i);
  }
  // Second copy: bits 0-7 leftwards along row 8 from the right edge, bits 8-14 down column 8
  // below the bottom-left finder.
  for (let i = 0; i < FORMAT_LENGTH; i++) {
    if (i < FINDER_AREA) dark[FORMAT_LINE][size - 1 - i] = bit(i);
    else dark[size - FORMAT_LENGTH + i][FORMAT_LINE] = bit(i);
  }
};

// Score of the four penalty rules for a finished symbol; the lowest score wins.
const penalty = (dark) => {
  const size = dark.length;
  let score = 0;
  const lines = [];
  for (let i = 0; i < size; i++) {
    lines.push(dark[i]);
    lines.push(dark.map((row) => row[i]));
  }
  for (const line of lines) {
    // Rule 1: a run of 5 or more same-colour modules costs 3, plus 1 for each module past 5.
    let runLength = 1;
    for (let i = 1; i <= size; i++) {
      if (i < size && line[i] === line[i - 1]) {
        runLength++;
        continue;
      }
      if (runLength >= PENALTY_RUN_LENGTH) score += PENALTY_RUN + runLength - PENALTY_RUN_LENGTH;
      runLength = 1;
    }
    // Rule 3: each 1:1:3:1:1 pattern with 4 light modules before or after it, counting the
    // light quiet zone outside the symbol, costs 40 per light side.
    const at = (i) => i >= 0 && i < size && line[i];
    for (let start = 0; start + FINDER_LIKE.length <= size; start++) {
      if (!FINDER_LIKE.every((value, k) => line[start + k] === value)) continue;
      const lightRun = (from, direction) => {
        for (let k = 0; k < FINDER_LIKE_LIGHT_SIDE; k++) if (at(from + direction * k)) return false;
        return true;
      };
      if (lightRun(start - 1, -1)) score += PENALTY_FINDER_LIKE;
      if (lightRun(start + FINDER_LIKE.length, 1)) score += PENALTY_FINDER_LIKE;
    }
  }
  // Rule 2: each 2 x 2 block of one colour costs 3.
  for (let row = 0; row + 1 < size; row++) {
    for (let column = 0; column + 1 < size; column++) {
      const value = dark[row][column];
      if (value === dark[row][column + 1] && value === dark[row + 1][column] && value === dark[row + 1][column + 1]) {
        score += PENALTY_BLOCK;
      }
    }
  }
  // Rule 4: 10 for each full 5% step of the dark share away from 50%.
  const total = size * size;
  const darkCount = dark.reduce((sum, row) => sum + row.filter(Boolean).length, 0);
  const steps = Math.floor(Math.abs(darkCount * BALANCE_STEPS_PER_WHOLE - total * BALANCE_HALF_STEPS) / total);
  return score + steps * PENALTY_BALANCE;
};

// The QR code of the UTF-8 bytes of `text` at level M in the smallest version that holds it.
// `dark[row][column]` is true for a dark module; row 0 is the top, column 0 the left.
export function qrMatrix(text) {
  const bytes = new TextEncoder().encode(text);
  const version = smallestVersion(bytes.length);
  const codewords = finalCodewords(dataCodewords(bytes, version), version);
  const { size, dark: base, reserved } = functionPatterns(version);
  placeCodewords(base, reserved, codewords);

  let best = null;
  for (let mask = 0; mask < MASK_COUNT; mask++) {
    const dark = base.map((row, r) => row.map((value, c) => (reserved[r][c] ? value : value !== MASKS[mask](r, c))));
    drawFormat(dark, mask);
    const score = penalty(dark);
    if (best === null || score < best.score) best = { score, dark };
  }
  return { size, dark: best.dark };
}

const SVG_NAMESPACE = "http://www.w3.org/2000/svg";
const QUIET_ZONE = 4;
const LIGHT_FILL = "#ffffff";
const DARK_FILL = "#000000";
const DEFAULT_LABEL = "QR code";

// An `svg` element of the QR code of `text`: a white background with a 4-module quiet zone and
// one black path of horizontal runs of dark modules, one unit per module.
export function qrElement(document, text, label = DEFAULT_LABEL) {
  const { size, dark } = qrMatrix(text);
  const extent = size + QUIET_ZONE * 2;
  const svg = document.createElementNS(SVG_NAMESPACE, "svg");
  svg.setAttribute("viewBox", `0 0 ${extent} ${extent}`);
  svg.setAttribute("shape-rendering", "crispEdges");
  svg.setAttribute("role", "img");
  svg.setAttribute("aria-label", label);

  const background = document.createElementNS(SVG_NAMESPACE, "rect");
  background.setAttribute("width", String(extent));
  background.setAttribute("height", String(extent));
  background.setAttribute("fill", LIGHT_FILL);

  const runs = [];
  for (let row = 0; row < size; row++) {
    let column = 0;
    while (column < size) {
      if (!dark[row][column]) {
        column++;
        continue;
      }
      const start = column;
      while (column < size && dark[row][column]) column++;
      runs.push(`M${start + QUIET_ZONE} ${row + QUIET_ZONE}h${column - start}v1h-${column - start}z`);
    }
  }
  const modules = document.createElementNS(SVG_NAMESPACE, "path");
  modules.setAttribute("d", runs.join(""));
  modules.setAttribute("fill", DARK_FILL);

  svg.append(background, modules);
  return svg;
}
