import { describe, expect, it } from 'vitest';
import { compareFacts, crossCheckIndexers, indexerTrust, type IndexerFacts } from './indexer-crosscheck';

const facts = (over: Partial<IndexerFacts> = {}): IndexerFacts => ({ token: { powers: [] }, bestAsk: 250_000_000n, bestBid: 245_000_000n, ...over });
const ID = 'aa'.repeat(32);
/** The fields of a token row that tell its price scale. */
type Scales = { decimals?: number | null; scale?: number | null; market_scale?: number | null };
const api = (o: { powers?: string[]; ask?: string; bid?: string; listed?: boolean; fail?: boolean; scales?: Scales }) =>
  ({
    tokens: async () => {
      if (o.fail) throw new Error('down');
      return o.listed === false ? [] : [{ ticker: 'X', covenant_id: ID, powers: o.powers ?? [], open_asks: 1, open_bids: 1, ...o.scales }];
    },
    book: async () => ({
      token: ID,
      aggregated: true,
      node_daa: 1,
      asks: o.ask ? [{ price: o.ask, amount: '1000', amount_estimated: false, orders: 1, scale: 1000 }] : [],
      bids: o.bid ? [{ price: o.bid, amount: '1000', amount_estimated: false, orders: 1, scale: 1000 }] : [],
    }),
  }) as never;

describe('compareFacts', () => {
  it('identical facts, or prices within the book-lag tolerance, agree', () => {
    expect(compareFacts(facts(), facts(), 'b')).toEqual([]);
    expect(compareFacts(facts(), facts({ bestAsk: 251_000_000n }), 'b')).toEqual([]);
  });
  it('different powers, best ask / bid or a missing token is a finding', () => {
    expect(compareFacts(facts(), facts({ token: { powers: ['freeze'] } }), 'b').map((f) => f.code)).toEqual(['powers-differ']);
    expect(compareFacts(facts(), facts({ bestAsk: 2_500_000_000n, bestBid: null }), 'b').map((f) => f.code)).toEqual(['best-ask-differs', 'best-bid-differs']);
    expect(compareFacts(facts(), facts({ token: null }), 'b').map((f) => f.code)).toEqual(['token-missing']);
  });
  it('the scale of the market of an open-list token (it sets the price scale of new orders) differs: a finding; one indexer not reporting it: none', () => {
    const t = (marketScale?: number | null) => facts({ token: { powers: [], ...(marketScale !== undefined ? { marketScale } : {}) } });
    expect(compareFacts(t(1_000_000), t(100), 'b')).toEqual([{ code: 'market-scale-differs', other: 'b', primary: '1000000', otherValue: '100' }]);
    expect(compareFacts(t(1000), t(null), 'b').map((f) => f.code)).toEqual(['market-scale-differs']);
    expect(compareFacts(t(1000), t(1000), 'b')).toEqual([]);
    expect(compareFacts(t(1000), t(), 'b')).toEqual([]);
  });
});

describe('crossCheckIndexers', () => {
  it('a lying primary (no powers + 10x price) is caught by an honest second indexer', async () => {
    const liar = api({ powers: [], ask: '2500000000', bid: '2450000000' });
    const honest = { label: 'https://b.example', api: api({ powers: ['freeze'], ask: '250000000', bid: '245000000' }) };
    const r = await crossCheckIndexers(liar, [honest], ID);
    expect(r.checked).toBe(1);
    expect(r.findings.map((f) => f.code).sort()).toEqual(['best-ask-differs', 'best-bid-differs', 'powers-differ']);
    expect(r.findings.every((f) => f.other === 'https://b.example')).toBe(true);
  });
  it('agreeing indexers give no finding; an unreachable verifier is reported, never counted as agreement', async () => {
    const same = () => api({ ask: '250000000', bid: '245000000' });
    expect((await crossCheckIndexers(same(), [{ label: 'b', api: same() }], ID)).findings).toEqual([]);
    const r = await crossCheckIndexers(same(), [{ label: 'b', api: api({ fail: true }) }], ID);
    expect(r).toMatchObject({ checked: 0, findings: [{ code: 'unreachable', other: 'b' }] });
  });
  it('an indexer with the declaration and one without it (market_scale of the first order) agree on the same price scale', async () => {
    // The rows as an indexer serves them: a declared token has decimals and no scale, a registry token has both.
    const declared: Scales = { decimals: 8, scale: null, market_scale: null };
    const registry: Scales = { decimals: 8, scale: 100_000_000, market_scale: null };
    const fromOrders = (market_scale: number | null): Scales => ({ decimals: null, scale: null, market_scale });
    const codes = async (a: Scales, b: Scales) =>
      (await crossCheckIndexers(api({ scales: a }), [{ label: 'b', api: api({ scales: b }) }], ID)).findings.map((f) => [f.code, f.primary, f.otherValue]);
    for (const known of [declared, registry]) {
      expect(await codes(known, fromOrders(100_000_000))).toEqual([]);
      expect(await codes(fromOrders(100_000_000), known)).toEqual([]);
      expect(await codes(known, declared)).toEqual([]);
      expect(await codes(known, fromOrders(1000))).toEqual([['market-scale-differs', '100000000', '1000']]);
      // It knows no scale at all: still shown.
      expect(await codes(known, fromOrders(null))).toEqual([['market-scale-differs', '100000000', '-']]);
      // A build that reports no market scale: nothing to compare.
      expect(await codes(known, { decimals: null, scale: null })).toEqual([]);
    }
    // More than 9 decimals still trade at 10^9.
    expect(await codes({ decimals: 18, scale: null, market_scale: null }, fromOrders(1_000_000_000))).toEqual([]);
  });
  it('no verifiers: nothing to compare; trust level none / single / multi', async () => {
    expect(await crossCheckIndexers(api({}), [], ID)).toEqual({ checked: 0, findings: [] });
    expect([indexerTrust(false, 0), indexerTrust(true, 0), indexerTrust(true, 2)]).toEqual(['none', 'single', 'multi']);
  });
});
