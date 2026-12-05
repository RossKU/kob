// The signer's numbers at a reader's precision: exact when short, a few significant digits
// otherwise, and a bound never rounded the kind way.
import { describe, expect, it } from 'vitest';
import { decimalText, kasPerTokenWords, kasWords, tokenWords, tokensPerKasWords, untilWords, valueParts } from './words';

describe('decimalText', () => {
  it('keeps short values exact and cuts long ones to significant digits, grouped', () => {
    expect(decimalText(1_000n, 8)).toBe('0.00001');
    expect(decimalText(2_000_000_00000000n, 8)).toBe('2,000,000');
    expect(decimalText(123_456_789n, 8, { sig: 4 })).toBe('1.235');
    expect(decimalText(-5n, 0)).toBe('−5');
  });

  it('rounds a bound down or up, never the kind way', () => {
    expect(decimalText(123_456_789n, 8, { sig: 4, mode: 'down' })).toBe('1.234');
    expect(decimalText(123_401_000n, 8, { sig: 4, mode: 'up' })).toBe('1.235');
    expect(decimalText(199_999_999n, 8, { fixed: 2, mode: 'nearest' })).toBe('2.00');
  });
});

describe('the words of the sentence', () => {
  it('KAS: two decimals from 1 KAS on, two significant digits below', () => {
    expect(kasWords(2_400_223_001n)).toBe('24.00');
    expect(kasWords(223_001n)).toBe('0.0022');
    expect(kasWords(223_001n, 'up')).toBe('0.0023');
  });

  it('tokens: exact when short, six significant digits otherwise', () => {
    expect(tokenWords(1_000n, 8)).toBe('0.00001');
    expect(tokenWords(72_345_678n, 8)).toBe('0.723457');
  });

  it('a price per whole token, and the same price as tokens per KAS', () => {
    // 2,000,000 KAS per TBTC (8 decimals, scale 1e8)
    expect(kasPerTokenWords(2_000_000n * 100_000_000n, 100_000_000n, 8)).toBe('2,000,000');
    expect(tokensPerKasWords(2_000_000n * 100_000_000n, 100_000_000n, 8)).toBe('0.0000005');
    // 27.66 KAS per TUSD: about 0.0361533 TUSD per KAS
    expect(tokensPerKasWords(2_766_000_000n, 100_000_000n, 8)).toBe('0.0361533');
  });
});

describe('untilWords', () => {
  const words = { now: 'now', s: (n: number) => 'in ' + n + ' s', min: (n: number) => 'in ' + n + ' min', h: (n: number) => 'in ' + n + ' h', d: (n: number) => 'in ' + n + ' d' };
  it('says a DAA score from the clock: now once reached, then seconds, minutes, hours, days (10 DAA a second)', () => {
    expect(untilWords(1000n, 1000n, words)).toBe('now');
    expect(untilWords(900n, 1000n, words)).toBe('now');
    expect(untilWords(1280n, 1000n, words)).toBe('in 28 s');
    expect(untilWords(1000n + 3000n, 1000n, words)).toBe('in 5 min');
    expect(untilWords(1000n + 36_000n * 3n, 1000n, words)).toBe('in 3 h');
    expect(untilWords(1000n + 864_000n * 12n, 1000n, words)).toBe('in 12 d');
  });
});

describe('valueParts', () => {
  it('splits a number and its unit, and leaves any other value whole', () => {
    expect(valueParts('−100.331748 KAS')).toEqual({ num: '−100.331748', unit: 'KAS' });
    expect(valueParts('+2.18452982 TUSD')).toEqual({ num: '+2.18452982', unit: 'TUSD' });
    expect(valueParts('2.5 KAS per EXKCC')).toEqual({ num: '2.5', unit: 'KAS per EXKCC' });
    expect(valueParts('1,234.5 TUSD per KAS')).toEqual({ num: '1,234.5', unit: 'TUSD per KAS' });
    expect(valueParts('−9000')).toEqual({ num: '−9000', unit: '' });
    for (const v of ['3 UTXOs into 1: 6 TUSD in total, unchanged', 'up to 18.159 EXKCC at the limit price', 'DAA score 400000000', '0'.repeat(64), 'at most 3', '10 KAS to the public key ab']) expect(valueParts(v), v).toBeNull();
  });
});
