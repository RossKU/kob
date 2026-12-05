// The signer frame's own summary must show what the user agrees to beyond the net effect: two
// requests that differ only in an order's price (or stop) move the same KAS and tokens, so a
// summary of the net effect alone shows them identically.
import { describe, expect, it } from 'vitest';
import { summarize } from './summary';
import { goldenRequest } from '../testing/golden';
import { goldenRequest as chainGoldenRequest, MAKER as CHAIN_MAKER, OTHER as CHAIN_OTHER, TOKEN as CHAIN_TOKEN, keyUtxo, tokenUtxo as chainTokenUtxo } from '../testing/chain-fixtures';
import { planMerge } from '../kob/merge';
import { loadKobNode } from '../kob/wasm.node';
import { MAKER_PK, TOKEN_COV_ID } from '../testing/token-fixtures';
import { kob } from '../testing/wallet-fixtures';
import type { ActionRequest, BuiltTx } from '../kob/types';
import { planOrder } from '../kob/plan';
import { MAKER_PK as FIXTURE_MAKER, TOKEN_COV } from '../testing/fixtures';
import { buildIntent } from '../ui/ticket/form-state';
import { CTX, form, ticketEnv } from '../ui/ticket/ticket-fixtures';

const KAS_SOMPI = 100_000_000n;
const HINTS = [{ covenantId: TOKEN_COV_ID, ticker: 'EXKCC', decimals: 3 }];

function build(name: string, edit: (state: Record<string, string>) => void = () => undefined): BuiltTx {
  const req = goldenRequest(name, MAKER_PK) as ActionRequest & { order: { state: Record<string, string> } };
  edit(req.order.state);
  return kob.build(req);
}

describe('signer summary (AUDIT-2026-10, section 13)', () => {
  it('a cancel names the order it closes by its whole covenant id (never shortened in the middle); a create names none', () => {
    const cancel = summarize(kob, build('cancel.ask'), MAKER_PK, HINTS);
    const closes = cancel.lines.filter((l) => l.label === 'Closes order');
    expect(closes).toHaveLength(1);
    // the id (the app's word) and the order's terms from its bound state
    expect(closes[0]!.value).toMatch(/^[0-9a-f]{64} \(the id is the app.s word\): KobAsk, sell$/);
    expect(closes[0]!.mono).toBe(true);
    expect(summarize(kob, build('create.ask'), MAKER_PK, HINTS).lines.some((l) => l.label === 'Closes order')).toBe(false);
  });
  it('a cancel spends inputs the wallet does not sign and says their KAS is the word of the node; a plain create does not', () => {
    expect(summarize(kob, build('cancel.ask'), MAKER_PK, HINTS).unsignedKas).toBe(true);
    expect(summarize(kob, build('create.ask'), MAKER_PK, HINTS).unsignedKas).toBeUndefined();
  });
});

describe('signer summary: order terms', () => {
  it('a sell order at another price shows another summary (the net effect alone is the same)', () => {
    const fair = summarize(kob, build('create.ask'), MAKER_PK, HINTS);
    const cheap = summarize(kob, build('create.ask', (s) => (s.price = (BigInt(s.price) / 1000n).toString())), MAKER_PK, HINTS);
    // the same tokens paid and KAS locked for this key (the wallet's net KAS differs only by the fee of
    // a shorter encoding, a few sompi)
    const same = (x: typeof fair) => x.lines.filter((l) => l.id === 'youPay' || l.id === 'lockedOrder');
    expect(same(cheap)).toEqual(same(fair));
    // but the order's terms differ, and the price is on screen
    expect(fair.orders).toHaveLength(1);
    expect(cheap.orders).toHaveLength(1);
    expect(cheap.orders).not.toEqual(fair.orders);
    const price = (o: (typeof fair.orders)[number]) => o.rows.find((r) => /price/i.test(r.label))?.value;
    expect(price(fair.orders[0]!)).toBeDefined();
    expect(price(cheap.orders[0]!)).not.toBe(price(fair.orders[0]!));
  });

  it('names the order, its side and its token, the whole covenant id under Details, and nests an if-done exit', () => {
    const s = summarize(kob, build('create.ask'), MAKER_PK, HINTS);
    expect(s.orders[0]!.title.toLowerCase()).toContain('sell');
    // a token the frame vouches for is named by its ticker alone; its id is under Details only
    expect(s.lines.find((l) => l.id === 'tokenWholeId')).toMatchObject({ value: TOKEN_COV_ID, tier: 'details' });
    expect(s.title).toBe('Sell EXKCC');
    expect(s.orders[0]!.token).toBe('EXKCC');
    const ifd = summarize(kob, build('create.ifdBid'), MAKER_PK, HINTS);
    expect(ifd.orders).toHaveLength(1);
    expect(ifd.orders[0]!.exit).not.toBeNull();
    expect(ifd.orders[0]!.exit!.rows.length).toBeGreaterThan(0);
  });

  it('a stop at another level shows another summary', () => {
    const a = summarize(kob, build('create.condAsk'), MAKER_PK, HINTS);
    const b = summarize(kob, build('create.condAsk', (s) => (s.stopPrice = (BigInt(s.stopPrice) * 9n / 10n).toString())), MAKER_PK, HINTS);
    expect(b.lines.filter((l) => l.label !== 'KAS')).toEqual(a.lines.filter((l) => l.label !== 'KAS'));
    expect(b.orders).not.toEqual(a.orders);
  });

  it('every order kind of the golden vectors (KAS and pair, new and amended) is listed with its terms', () => {
    const names = ['create.ask', 'create.ask.twap', 'create.ask.dutch', 'create.bid', 'create.bid.dca', 'create.condBid', 'create.ifdAsk.repeat', 'amend.ask', 'amend.bid', 'cancelReplace.ask',
      'pair.create.ask', 'pair.create.bid', 'pair.create.condAsk', 'pair.create.ifdBid', 'pair.create.ifdAsk'];
    for (const name of names) {
      const s = summarize(kob, kob.build(chainGoldenRequest(name, MAKER_PK)), MAKER_PK, HINTS);
      expect(s.orders.length, name).toBeGreaterThan(0);
      for (const o of s.orders) expect(o.rows.length, name).toBeGreaterThan(0);
    }
  });

  it('a cancel creates no order and lists none', () => {
    const s = summarize(kob, kob.build(goldenRequest('cancel.ask', MAKER_PK)), MAKER_PK, HINTS);
    expect(s.orders).toEqual([]);
  });
});

describe('signer summary: a token merge', () => {
  const hints = [{ covenantId: CHAIN_TOKEN.covenantId, ticker: 'TUSD', decimals: 8 }];
  const mergeBuilt = (n: number, borrowScheme = 0) => {
    const chainKob = loadKobNode();
    const set = Array.from({ length: n }, (_, i) => chainTokenUtxo(BigInt((i + 1) * 100_000_000), CHAIN_MAKER.pk, 0x40 + i, 2n * KAS_SOMPI)).map((u) =>
      borrowScheme ? { ...u, state: { ...u.state, borrow_scheme: borrowScheme, borrow_guard: CHAIN_OTHER.pk } as typeof u.state } : u,
    );
    const std = { covenantId: CHAIN_TOKEN.covenantId, program: CHAIN_TOKEN.program, templateHash: CHAIN_TOKEN.templateHash, extensionCommitment: CHAIN_TOKEN.ext, slots: { inputs: 3, outputs: 3 } };
    const plan = planMerge({ kob: chainKob, maker: CHAIN_MAKER.pk, funding: [keyUtxo(CHAIN_MAKER.pk, 50n * KAS_SOMPI, 201)] }, std, set);
    expect(plan.ok, JSON.stringify(plan.issues)).toBe(true);
    return { chainKob, built: plan.links[0]!.built, plan };
  };

  it('is not titled "Send" with KAS only: it says N token UTXOs become 1, the token amount unchanged, and the KAS freed', () => {
    const { chainKob, built } = mergeBuilt(3);
    const s = summarize(chainKob, built, CHAIN_MAKER.pk, hints);
    expect(s.title).toBe('Merge token UTXOs');
    const line = s.lines.find((l) => /merged$/.test(l.label))!;
    expect(line.label).toContain('TUSD');
    expect(line.value).toBe('3 UTXOs into 1: 6 TUSD in total, unchanged');
    // no token leaves or arrives: the net effect lists no TUSD movement line
    expect(s.lines.filter((l) => l.dir !== null && /TUSD/.test(l.label))).toEqual([]);
    // the KAS the freed carriers make spendable is still said
    expect(s.lines.find((l) => /freed/.test(l.label))!.value).toMatch(/ KAS$/);
    expect(s.orders).toEqual([]);
  });

  it('option A: the merge of holdings with a borrow setting (scheme 2) shows as a merge with no problem; its output keeps the setting', () => {
    const { chainKob, built, plan } = mergeBuilt(3, 2);
    expect(plan.links[0]!.output.state).toMatchObject({ borrow_scheme: 2, borrow_guard: CHAIN_OTHER.pk });
    const s = summarize(chainKob, built, CHAIN_MAKER.pk, hints);
    expect(s.title).toBe('Merge token UTXOs');
    expect(s.decoded.blocking).toEqual([]);
    expect(s.lines.find((l) => /merged$/.test(l.label))!.value).toBe('3 UTXOs into 1: 6 TUSD in total, unchanged');
  });

  it('read for another key, the same request is no merge of its own tokens (no merge title or line)', () => {
    const { chainKob, built } = mergeBuilt(2);
    const edited = summarize(chainKob, built, CHAIN_MAKER.pk, hints);
    expect(edited.title).toBe('Merge token UTXOs');
    // the same request read for ANOTHER key: its token inputs are not that key's, so it is no merge
    // of its own tokens
    const other = summarize(chainKob, built, CHAIN_OTHER.pk, hints);
    expect(other.title).not.toBe('Merge token UTXOs');
    expect(other.lines.some((l) => /merged$/.test(l.label))).toBe(false);
  });
});

describe('signer summary: timing without a clock', () => {
  it("a plain GTC order's expiry is its DAA score, not an if-done exit's (TN10 2026-10-14); an exit's sentinel still reads as one", () => {
    const expiry = (name: string, edit: (s: Record<string, string>) => void) =>
      summarize(kob, build(name, edit), MAKER_PK, HINTS).orders[0]!.rows.find((r) => /expir/i.test(r.label))?.value;
    // a GTC order placed on testnet-10 (DAA ~595.8M) with a 90 day expiry
    expect(expiry('create.ask', (s) => (s.expiryDaa = '673560000'))).toBe('DAA score 673560000');
    expect(expiry('create.bid', (s) => (s.expiryDaa = '673560000'))).toBe('DAA score 673560000');
    expect(expiry('create.ask', (s) => (s.expiryDaa = (1n << 62n).toString()))).toContain('when the exit is created');
  });
});

describe('signer summary: a token without a hint', () => {
  it('says its amounts and prices in whole tokens on the scale its order names, as the ticket did (TN10 2026-10-15)', () => {
    const s = summarize(kob, build('create.ask'), MAKER_PK, []);
    const rows = s.orders[0]!.rows;
    // the unit is the plain word "token"; the token is named above, its whole id under Details
    expect(rows.find((r) => /amount/i.test(r.label))?.value).toBe('10 token');
    const price = rows.find((r) => /limit price/i.test(r.label))?.value ?? '';
    expect(price).toMatch(/KAS per token$/);
    expect(s.orders[0]!.token).toMatch(/^[0-9a-f]{8}…[0-9a-f]{8} \(3 decimals, from its price scale\)$/);
    expect(s.lines.find((l) => l.id === 'tokenWholeId')!.value).toMatch(/^[0-9a-f]{64}$/);
    expect(rows.map((r) => r.value).join(' ')).not.toMatch(/base unit/);
    // with the decimals known the price stays per whole token
    const known = summarize(kob, build('create.ask'), MAKER_PK, HINTS).orders[0]!.rows.find((r) => /limit price/i.test(r.label))?.value ?? '';
    expect(known).not.toMatch(/base units/);
  });
});

describe('signer summary: prices that cannot be misread, the flipped view in its own words', () => {
  const plan = (f: ReturnType<typeof form>) => planOrder(ticketEnv(), buildIntent(f, { ...CTX, ref: { buy: 250_000_000n, sell: 245_000_000n } }).intent!).built!;
  const hint = (inverted: boolean) => [{ covenantId: TOKEN_COV, ticker: 'TUSD', decimals: 8, ...(inverted ? { inverted: true } : {}) }];
  const rows = (o: { rows: { label: string; value: string }[] }) => Object.fromEntries(o.rows.map((r) => [r.label, r.value]));

  it('a native limit buy: every price is "X KAS per TOKEN", never the pair notation', () => {
    const s = summarize(kob, plan(form('limit', 'buy', { amount: '5', price: '2.3' })), FIXTURE_MAKER, hint(false));
    const o = s.orders[0]!;
    expect(o.title).toBe('Buy limit order');
    expect(rows(o)['Limit price']).toBe('2.3 KAS per TUSD');
    expect(o.rows.some((r) => / \/ /.test(r.value))).toBe(false);
  });

  it('a market sell of KAS on the flipped view (a chain buy of tokens): said as placed, the prices in TUSD per KAS, the chain terms below', () => {
    const s = summarize(kob, plan({ ...form('market', 'buy', { amount: '20' }), kas: true }), FIXTURE_MAKER, hint(true));
    const o = s.orders[0]!;
    expect(o.title).toBe('Sell KAS · market (auction)');
    expect(o.token).toBe('TUSD · on chain: Buy market order (auction)');
    const r = rows(o);
    expect(r['You sell']).toMatch(/^up to (19[.]\d\d|20[.]00) KAS$/);
    expect(r['You receive']).toMatch(/^7[.]\d+ TUSD$/);
    expect(r['Expected price (auction start)']).toBe('0.4 TUSD per KAS');
    // the worst price (all-in, the tip included) rounded against the user: fewer tokens per KAS
    expect(r['Worst price (all-in)']).toBe('0.388349 TUSD per KAS');
    // the chain's own terms stay, its prices and its budget are not said twice ("You sell" is the budget)
    expect(r['KAS budget']).toBeUndefined();
    expect(r['Buys with this budget']).toBeUndefined();
    expect(o.rows.filter((x) => /per TUSD/.test(x.value))).toEqual([]);
    expect(o.rows.some((x) => / \/ /.test(x.value))).toBe(false);
  });

  it('a market buy of several fills: named so, the fills its escrow budgets, when the rest returns and the carriers it deposits', () => {
    const s = summarize(kob, plan(form('market', 'buy', { amount: '10', maxFills: '3' })), FIXTURE_MAKER, hint(false));
    const o = s.orders[0]!;
    expect(o.title).toBe('Buy market order (auction, several fills)');
    const fills = o.rows.find((r) => r.id === 'tifFills')!;
    expect(fills.label).toBe('Time in force');
    expect(fills.value).toMatch(/^fills in up to 3 transactions within the worst price; what is not filled returns after /);
    // 3 delivery carriers of the fixture's 10 KAS
    expect(o.rows.find((r) => r.id === 'fillCarriers')).toMatchObject({ label: 'Delivery carriers deposited', value: '30 KAS' });
    // a one-transaction market buy has neither
    const one = summarize(kob, plan(form('market', 'buy', { amount: '5' })), FIXTURE_MAKER, hint(false)).orders[0]!;
    expect(one.title).toBe('Buy market order (auction)');
    expect(one.rows.map((r) => r.id)).not.toContain('tifFills');
    expect(one.rows.map((r) => r.id)).not.toContain('fillCarriers');
  });

  it('a market buy of several fills, said as a trade, pays at most for the most it may receive', () => {
    const s = summarize(kob, plan(form('market', 'buy', { amount: '10', maxFills: '3' })), FIXTURE_MAKER, hint(false));
    const line = (id: string) => s.lines.find((l) => l.id === id)!;
    expect(s.title).toBe('Buy TUSD');
    expect(line('youReceive').label).toBe('You receive up to');
    expect(line('youPay').label).toBe('You pay at most');
    const units = (v: string, dec: number) => { const [w, f = ''] = v.split(' ')[0]!.split('.'); return BigInt(w! + f.padEnd(dec, '0')); };
    const quantity = units(line('youReceive').value, 8);
    const d = s.decoded.orders[0]!.description;
    const end = d.auction && d.auction.slope > 0n ? d.auction.priceEnd : d.price;
    // more than the 10 typed, and the pay row is for that same quantity at the worst price with the tip
    expect(quantity).toBeGreaterThan(10n * 10n ** 8n);
    expect(units(line('youPay').value, 8)).toBe((quantity * (end + d.tip) + d.scale - 1n) / d.scale);
  });

  it('a market buy of several fills says plainly that it may deliver MORE than the amount, and that Fills is cut to what the minimum fill allows', () => {
    // 10 tokens, minimum fill 2.5: 4 fills at most, so the 5 typed are cut to 4; 4 carriers of 10
    // KAS in the escrow
    const o = summarize(kob, plan(form('market', 'buy', { amount: '10', maxFills: '5' })), FIXTURE_MAKER, hint(false)).orders[0]!;
    const by = Object.fromEntries(o.rows.map((r) => [r.id, r.value]));
    expect(by.tifFills).toMatch(/^fills in up to 4 transactions/);
    expect(by.fillsLimit).toBe('at most 4 transactions: with a minimum fill of 2.5 TUSD the amount cannot be split into more (a larger Fills value is cut to this)');
    // the most the escrow lets the fills deliver: 10 tokens plus the 3 carriers (30 KAS) of fills
    // that need not happen, at the worst price 2.575
    expect(by.maxReceive).toMatch(/^2[1-3][.]\d+ TUSD$/);
    expect(Number(by.maxReceive!.split(' ')[0])).toBeCloseTo(10 + 30 / 2.575, 0);
    // a one-transaction market buy can never deliver more than its amount: no such row
    const one = summarize(kob, plan(form('market', 'buy', { amount: '5' })), FIXTURE_MAKER, hint(false)).orders[0]!;
    expect(one.rows.map((r) => r.id)).not.toContain('maxReceive');
    expect(one.rows.map((r) => r.id)).not.toContain('fillsLimit');
    // on the flipped view the receive line is an upper bound too
    const flip = summarize(kob, plan({ ...form('market', 'buy', { amount: '10', maxFills: '3' }), kas: true }), FIXTURE_MAKER, [{ covenantId: TOKEN_COV, ticker: 'TUSD', decimals: 8, inverted: true }]).orders[0]!;
    expect(flip.rows.find((r) => r.label === 'You receive')!.value).toMatch(/^up to /);
  });

  it('a market sell of several fills: no carrier per fill, the tokens not sold return after its expiry', () => {
    const o = summarize(kob, plan(form('market', 'sell', { amount: '3', maxFills: '3' })), FIXTURE_MAKER, hint(false)).orders[0]!;
    expect(o.title).toBe('Sell market order (auction, several fills)');
    expect(o.rows.find((r) => r.id === 'tifFills')!.value).toMatch(/^fills in several transactions within the worst price; the tokens not sold return after /);
    expect(o.rows.map((r) => r.id)).not.toContain('fillCarriers');
  });

  it('a market buy of KAS on the flipped view (a chain sell of tokens): pays the tokens, receives at least the KAS of the worst price', () => {
    const s = summarize(kob, plan(form('market', 'sell', { amount: '3' })), FIXTURE_MAKER, hint(true));
    const o = s.orders[0]!;
    expect(o.title).toBe('Buy KAS · market (auction)');
    const r = rows(o);
    expect(r['You pay']).toBe('3 TUSD');
    expect(r['You receive']).toMatch(/^at least 7[.]\d\d KAS$/);
    // a higher price in tokens per KAS is worse for a buyer of KAS: rounded up
    expect(Number(r['Worst price (all-in)']!.split(' ')[0])).toBeGreaterThan(Number(r['Expected price (auction start)']!.split(' ')[0]));
  });
});

describe("the frame holds a cancel's token line to the spent order's scale", () => {
  it('app decimals that do not fit the cancelled order block Approve', () => {
    const b = build('cancel.ask');
    expect(summarize(kob, b, MAKER_PK, [{ covenantId: TOKEN_COV_ID, ticker: 'EXKCC', decimals: 3, source: 'declared' }]).problemCodes).not.toContain('token-scale');
    expect(summarize(kob, b, MAKER_PK, [{ covenantId: TOKEN_COV_ID, ticker: 'EXKCC', decimals: 8, source: 'declared' }]).problemCodes).toContain('token-scale');
  });
});
