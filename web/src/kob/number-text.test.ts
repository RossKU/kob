import { describe, expect, it } from 'vitest';
import { readDecimalText, readSmallWhole, readWholeText } from './number-text';
import { tryParseUnits } from './units';
import { parseDecimal as issueDecimal } from './issue';
import { parseDecimal as pairDecimal } from './pair';
import { parseOpenDecimals } from './open-token';
import { parseBps, parsePrice, parseWhole } from '../ui/ticket/form-state';
import { invertedToNativePriceText } from '../ui/market/orientation';
import { parseDecimalsText } from '../ui/issue/issue-model';
import { parseDecimalsInput } from '../ui/settings/recover-issued';

// typed text -> 1.5 as a decimal string, or null when refused.
const CASES: [string, string | null][] = [
  ['1.5', '1.5'],
  [' 1.5 ', '1.5'],
  ['.5', '0.5'],
  ['5.', '5'],
  ['1,5', null],
  ['1,500', null],
  ['1.500,5', null],
  ['1 500', null],
  ['1e3', null],
  ['0x10', null],
  ['-1', null],
  ['+1', null],
  ['１．５', null],
  ['１５', null],
  ['', null],
  ['.', null],
  ['1.2.3', null],
];

const units = (s: string): string | null => {
  const v = tryParseUnits(s, 8);
  return v === null ? null : (Number(v) / 1e8).toString();
};
const issue = (s: string): string | null => {
  const r = issueDecimal(s, 8);
  return 'error' in r ? null : (Number(r.value) / 1e8).toString();
};
const pair = (s: string): string | null => {
  const r = pairDecimal(s);
  return r === null ? null : (Number(r.num) / Number(r.den)).toString();
};
const price = (s: string): string | null => {
  const r = parsePrice(s, 'sell', { decimals: 8, scale: 100_000_000n, tick: 1n, quoteDecimals: 8 });
  return r.ok ? (Number(r.value.price) / 1e8).toString() : null;
};

describe('the one rule of typed numbers', () => {
  it('every reader gives the same answer for the same text', () => {
    for (const [text, want] of CASES) {
      const r = readDecimalText(text);
      expect(r.ok ? Number(`${r.whole}.${r.frac || '0'}`).toString() : null, text).toBe(want);
      expect(units(text), `units ${text}`).toBe(want);
      expect(issue(text), `issue ${text}`).toBe(want);
      expect(pair(text), `pair ${text}`).toBe(want);
      expect(price(text), `price ${text}`).toBe(want);
    }
  });

  it('names why a text is refused', () => {
    expect(readDecimalText('')).toEqual({ ok: false, error: 'empty' });
    expect(readDecimalText('   ')).toEqual({ ok: false, error: 'empty' });
    expect(readDecimalText('-1')).toEqual({ ok: false, error: 'negative' });
    expect(readDecimalText('1,5')).toEqual({ ok: false, error: 'format' });
    expect(readDecimalText('+1')).toEqual({ ok: false, error: 'format' });
  });

  it('the inverted price box refuses a comma instead of reading 1,5 as 15', () => {
    // A refused text passes through unchanged, so the form shows its own format error.
    expect(invertedToNativePriceText('1,5', 'up')).toBe('1,5');
    expect(invertedToNativePriceText('1,500', 'up')).toBe('1,500');
    expect(invertedToNativePriceText('1.5', 'up')).toBe('0.66666667');
    expect(invertedToNativePriceText(' 2 ', 'down')).toBe('0.5');
  });

  it('percents refuse a comma too', () => {
    expect(parseBps('1.5')).toBe(150n);
    expect(parseBps(' 1.5 ')).toBe(150n);
    expect(parseBps('1,5')).toBeNull();
    expect(parseBps('1e1')).toBeNull();
    expect(parseBps('-1')).toBeNull();
    expect(parseBps('１')).toBeNull();
  });

  it('whole numbers are ASCII digits only, with no point', () => {
    for (const [text, want] of [['12', '12'], [' 12 ', '12'], ['1,2', null], ['1.2', null], ['12.', null], ['1e1', null], ['0x1', null], ['+1', null], ['-1', null], ['１２', null], ['1 2', null]] as const) {
      const r = readWholeText(text);
      expect(r.ok ? r.digits : null, text).toBe(want);
      const w = parseWhole(text);
      expect(w.ok ? w.value.toString() : null, text).toBe(want);
    }
    expect(parseWhole('-1')).toMatchObject({ ok: false, code: 'negative' });
    expect(parseWhole('1,5')).toMatchObject({ ok: false, code: 'format' });
    expect(readSmallWhole('123', 2)).toBeNull();
    expect(parseDecimalsText('1,8')).toBeNaN();
    expect(parseDecimalsText('18')).toBe(18);
    expect(parseDecimalsInput('1,8')).toBeNull();
    expect(parseDecimalsInput(' 8 ')).toBe(8);
    expect(parseOpenDecimals('８')).toBeNull();
    expect(parseOpenDecimals('8')).toBe(8);
  });
});
