import { readFileSync } from 'node:fs';
import { describe, expect, it } from 'vitest';
import { DEFAULT_REGISTRY_PATH } from '../../registry-pin.mjs';
import { SIGNER_PROTOCOL, parseAppMessage, type TokenHint } from './protocol';
import { canonicalRows, canonicalTable, rowsOfRegistryJson, type RegistryRow } from './table';
import { trustedHints } from './trusted-hints';
import { buildSend } from '../testing/wallet-fixtures';

const A = 'a'.repeat(64);
const B = 'b'.repeat(64);
const C = 'c'.repeat(64);
const rows = (): RegistryRow[] => [
  { covenantId: B, ticker: 'BBB', decimals: 6 },
  { covenantId: A, ticker: 'AAA', decimals: 8 },
];
const hint = (r: RegistryRow, over: Partial<TokenHint> = {}): TokenHint => ({ ...r, ...over });

describe('the signer frame trusts a listed token only through the token table built into it (AUDIT-2026-10, section 16)', () => {
  it('the canonical table: ordered by covenant id, every field kept', () => {
    expect(canonicalTable(rows())).toBe(`[["${A}","AAA",8],["${B}","BBB",6]]`);
    expect(canonicalTable([...rows()].reverse())).toBe(canonicalTable(rows()));
    expect(canonicalRows(rows())).toEqual([rows()[1], rows()[0]]);
  });

  it('the build refuses a registry row the frame could not show', () => {
    for (const bad of [
      [rows()[0]!, { ...rows()[1]!, covenantId: B }],
      [{ covenantId: 'AB'.repeat(32), ticker: 'AAA', decimals: 8 }],
      [{ covenantId: A, ticker: '', decimals: 8 }],
      [{ covenantId: A, ticker: 'A\nB', decimals: 8 }],
      [{ covenantId: A, ticker: 'AAA', decimals: 19 }],
    ]) {
      expect(() => canonicalRows(bad), JSON.stringify(bad)).toThrow();
    }
  });

  it('the table of a build is the registry file\'s: every listed token reads from its row', () => {
    const json = JSON.parse(readFileSync(DEFAULT_REGISTRY_PATH, 'utf8')) as { tokens: { decimals: number; ticker: string }[] };
    const table = canonicalRows(rowsOfRegistryJson(json));
    expect(table.length).toBe(json.tokens.length);
    expect(table.length).toBeGreaterThan(0);
    const hints = rowsOfRegistryJson(json).map((r) => hint(r, { decimals: (r.decimals + 1) % 10, ticker: 'EVIL' }));
    expect(trustedHints(hints, table)).toEqual(rowsOfRegistryJson(json));
  });

  it('a hint of a listed token is trusted as the row says; a listed token the app gives no hint for is added', () => {
    const hints = [hint(rows()[0]!, { inverted: true })];
    expect(trustedHints(hints, rows())).toEqual([hint(rows()[0]!, { inverted: true }), rows()[1]]);
  });

  it('a hint with a source for a token the table lists takes the table row, never its own decimals (finding R9FB2-3)', () => {
    const out = trustedHints([hint(rows()[1]!, { decimals: 12, ticker: 'AAA', source: 'declared' }), hint({ covenantId: C, ticker: 'CCC', decimals: 3 }, { source: 'program' })], rows());
    expect(out[0]).toEqual({ covenantId: A, ticker: 'AAA', decimals: 8 });
    // a token the table does not list: raw amounts, the app's ticker and decimals as its word only
    expect(out[1]).toEqual({ covenantId: C, ticker: '', decimals: 0, source: 'assumed', appName: 'CCC', appDecimals: 3 });
  });

  it('a frame built with no table or an empty one trusts no ticker or decimals of the app', () => {
    const h = [hint(rows()[0]!)];
    for (const table of [undefined, []]) expect(trustedHints(h, table)).toEqual([{ covenantId: B, ticker: '', decimals: 0, source: 'assumed' }]);
  });

  it('the frame takes the table\'s ticker and decimals, never the hint\'s; a token the table does not list is assumed', () => {
    const out = trustedHints([hint(rows()[0]!, { ticker: 'XXX' }), hint(rows()[1]!, { decimals: 9 }), hint({ covenantId: C, ticker: 'CCC', decimals: 1 }), hint(rows()[1]!)], rows());
    expect(out).toEqual([
      { covenantId: B, ticker: 'BBB', decimals: 6 },
      { covenantId: A, ticker: 'AAA', decimals: 8 },
      { covenantId: C, ticker: '', decimals: 0, source: 'assumed' },
      { covenantId: A, ticker: 'AAA', decimals: 8 },
    ]);
  });

  it('a hint that carries its own source is the app\'s word: raw amounts, its ticker and decimals kept only to be said as the app\'s', () => {
    const issued = hint({ covenantId: C, ticker: 'MINE', decimals: 3 }, { source: 'issued' });
    const declared = hint({ covenantId: C, ticker: 'DECL', decimals: 12 }, { source: 'declared', inverted: true });
    const program = hint({ covenantId: C, ticker: '', decimals: 3 }, { source: 'program', convention: 'KaspaRocket convention' });
    const scale = hint({ covenantId: C, ticker: '', decimals: 6 }, { source: 'scale', appName: 'TUSD' });
    expect(trustedHints([issued, declared, program, scale], undefined)).toEqual([
      { covenantId: C, ticker: '', decimals: 0, source: 'assumed', appName: 'MINE', appDecimals: 3 },
      { covenantId: C, ticker: '', decimals: 0, source: 'assumed', inverted: true, appName: 'DECL', appDecimals: 12 },
      { covenantId: C, ticker: '', decimals: 0, source: 'assumed', appDecimals: 3 },
      { covenantId: C, ticker: '', decimals: 0, source: 'assumed', appName: 'TUSD', appDecimals: 6 },
    ]);
    // the same with a table that does not list it
    expect(trustedHints([declared], rows())[0]).toEqual({ covenantId: C, ticker: '', decimals: 0, source: 'assumed', inverted: true, appName: 'DECL', appDecimals: 12 });
  });

  it('a verified declaration gives its ticker and decimals; for a listed token the table wins and other declared decimals are kept to be said', () => {
    const declared = new Map([[C, { ticker: 'CCC', decimals: 5 }]]);
    // a hint of the app for it, of any source, gives way
    expect(trustedHints([hint({ covenantId: C, ticker: 'XXX', decimals: 12 }, { source: 'declared', inverted: true })], undefined, declared)).toEqual([{ covenantId: C, ticker: 'CCC', decimals: 5, source: 'declared', inverted: true }]);
    // no hint: added
    expect(trustedHints([], undefined, declared)).toEqual([{ covenantId: C, ticker: 'CCC', decimals: 5, source: 'declared' }]);
    // a declaration without decimals scales nothing
    expect(trustedHints([], undefined, new Map([[C, { ticker: 'CCC', decimals: null }]]))).toEqual([]);
    // a listed token keeps its row; the same decimals agree, other ones are said next to it
    expect(trustedHints([hint(rows()[1]!)], rows(), new Map([[A, { ticker: 'OTHER', decimals: 8 }]]))[0]).toEqual({ covenantId: A, ticker: 'AAA', decimals: 8 });
    expect(trustedHints([hint(rows()[1]!)], rows(), new Map([[A, { ticker: 'AAA', decimals: 2 }]]))[0]).toEqual({ covenantId: A, ticker: 'AAA', decimals: 8, declaredDecimals: 2 });
  });

  it('a declared ticker that is the ticker of another listed token is no unit (finding R20A-2)', () => {
    for (const ticker of ['AAA', 'aaa', 'B8B']) {
      expect(trustedHints([], rows(), new Map([[C, { ticker, decimals: 5 }]])).find((h) => h.covenantId === C)).toEqual({ covenantId: C, ticker: '', decimals: 5, source: 'declared', listedElsewhere: ticker });
    }
    expect(trustedHints([], rows(), new Map([[C, { ticker: 'CCC', decimals: 5 }]])).find((h) => h.covenantId === C)).toEqual({ covenantId: C, ticker: 'CCC', decimals: 5, source: 'declared' });
  });

  it('the app message carries the table, and the frame drops a malformed one', () => {
    const built = buildSend();
    const base = { p: SIGNER_PROTOCOL, type: 'sign', id: 'r1', built, tokens: [] };
    const ok = parseAppMessage({ ...base, registry: rows() });
    expect(ok && ok.type === 'sign' && ok.registry).toEqual(rows());
    const upd = parseAppMessage({ p: SIGNER_PROTOCOL, type: 'update', id: 'r1', built, tokens: [], registry: rows() });
    expect(upd && upd.type === 'update' && upd.registry).toEqual(rows());
    expect(parseAppMessage(base)).not.toBeNull();
    for (const bad of [
      [{ covenantId: A, ticker: 'AAA', decimals: 8 }, { covenantId: A, ticker: 'AAB', decimals: 8 }], // the same token twice
      [{ covenantId: A, ticker: '', decimals: 8 }],
      [{ covenantId: A, ticker: 'A\nB', decimals: 8 }],
      [{ covenantId: A, ticker: 'AAA', decimals: 19 }],
      [{ covenantId: 'zz', ticker: 'AAA', decimals: 8 }],
      [{ covenantId: A, ticker: 'AAA', decimals: 8, extra: 1 }],
      'rows',
      Array.from({ length: 4097 }, (_, i) => ({ covenantId: i.toString(16).padStart(64, '0'), ticker: 'T', decimals: 1 })),
    ]) {
      expect(parseAppMessage({ ...base, registry: bad }), JSON.stringify(bad).slice(0, 60)).toBeNull();
      expect(parseAppMessage({ p: SIGNER_PROTOCOL, type: 'update', id: 'r1', built, tokens: [], registry: bad })).toBeNull();
    }
  });
});
