// The two tiers of the frame's summary: the primary rows, always shown, and the rows under the
// closed "Details" element (summary.ts `DETAIL_LINE_IDS`).
import { describe, expect, it } from 'vitest';
import type { BuiltTx } from '../kob/types';
import { loadKobNode } from '../kob/wasm.node';
import { golden, goldenRequest, keyUtxo, MAKER, TOKEN as CHAIN_TOKEN, tokenUtxo as chainTokenUtxo, snapshotOfRecovered } from '../testing/chain-fixtures';
import type { BookOrderUtxo, BookView, PlanEnv } from '../kob/plan-types';
import { planOrder } from '../kob/plan';
import { planMerge } from '../kob/merge';
import { KAS, OTHER_PK, TOK, keyUtxo as fKeyUtxo, makeEnv, market3x3, tokenUtxo as fTokenUtxo, CLOCK, MAKER_PK as FMAKER } from '../testing/fixtures';
import { withPrevTxs } from '../testing/prev-tx-fixtures';
import { DETAIL_LINE_IDS, DETAIL_ORDER_ROW_IDS, creationSummary, summarize, unsignedNote, unsignedNoteTier, type SignerSummary } from './summary';
import { defaultSaleForm } from '../kob/curve';
import { emptyIssueForm, planIssue } from '../kob/issue';
import { pubkeyOf } from '../testing/local-signer';
import { genesisClaimOf } from '../wallet/create';
import { averagePrice } from './shapes';
import { formatKas } from '../kob/units';
import { t } from '../i18n';

const kob = loadKobNode();
const M = market3x3();
const TOKEN_ID = '70'.repeat(32);
const HINT = [{ covenantId: TOKEN_ID, ticker: 'EXKCC', decimals: 3, source: 'declared' as const }];

/** A resting order of OTHER_PK, placed for real. */
function resting(side: 'sell' | 'buy'): { row: { covenantId: string; price: bigint; amount: bigint; tip: bigint }; utxo: BookOrderUtxo } {
  const env: PlanEnv = { ...makeEnv({ market: M, book: { asks: [], bids: [] } }), maker: OTHER_PK, funding: [fKeyUtxo(10_000n * KAS, OTHER_PK)], tokenUtxos: [fTokenUtxo(M, 1_000n * TOK, 10n * KAS, OTHER_PK)] };
  const p = planOrder(env, { type: 'limit', side, amount: 3n * TOK, price: 250_000_000n, minFill: TOK });
  const snap = snapshotOfRecovered(kob.recoverOrders(p.built!.tx)[0]!, CLOCK.daa - 1000n);
  return { row: { covenantId: snap.covenantId, price: 250_000_000n, amount: 3n * TOK, tip: 0n }, utxo: { covenantId: snap.covenantId, order: snap.order, custody: snap.custody } };
}
/** A take by the wallet of OTHER_PK's resting order, as the app plans it. */
function takeOf(side: 'buy' | 'sell'): BuiltTx {
  const r = resting(side === 'buy' ? 'sell' : 'buy');
  const level = { price: r.row.price, amount: r.row.amount, orders: 1 };
  const book: BookView = side === 'buy' ? { asks: [level], bids: [], askOrders: [r.row], bidOrders: [] } : { asks: [], bids: [level], askOrders: [], bidOrders: [r.row] };
  const env = { ...makeEnv({ book, tokenAmounts: [100n * TOK] }), bookOrders: new Map([[r.row.covenantId.toLowerCase(), r.utxo]]) };
  return planOrder(env, { type: 'limit', side, amount: 2n * TOK, price: side === 'buy' ? 255_000_000n : 245_000_000n, crossing: 'take' }).built!;
}
const frame = (b: BuiltTx, maker: string, hints: Parameters<typeof summarize>[3]): SignerSummary => {
  const bound = withPrevTxs(kob, b);
  return summarize(kob, bound.built, maker, hints, undefined, undefined, { txs: bound.prevTxs });
};
/** The ids and values of each tier, the unsigned-inputs note with them. */
const tiers = (s: SignerSummary) => {
  const of = (details: boolean) => s.lines.filter((l) => (l.tier === 'details') === details).map((l) => [l.id, l.value]);
  const note = unsignedNote(s);
  const where = unsignedNoteTier(s);
  return { primary: [...of(false), ...(note && where === 'primary' ? [['unsigned', note]] : [])], details: [...of(true), ...(note && where === 'details' ? [['unsigned', note]] : [])] };
};

const merge = (): SignerSummary => {
  const set = Array.from({ length: 3 }, (_, i) => chainTokenUtxo(BigInt((i + 1) * 100_000_000), MAKER.pk, 0x40 + i, 200_000_000n));
  const std = { covenantId: CHAIN_TOKEN.covenantId, program: CHAIN_TOKEN.program, templateHash: CHAIN_TOKEN.templateHash, extensionCommitment: CHAIN_TOKEN.ext, slots: { inputs: 3, outputs: 3 } };
  const plan = planMerge({ kob, maker: MAKER.pk, funding: [keyUtxo(MAKER.pk, 50n * KAS, 201)] }, std, set);
  return frame(plan.links[0]!.built, MAKER.pk, [{ covenantId: CHAIN_TOKEN.covenantId, ticker: 'TUSD', decimals: 8 }]);
};
const creation = (): SignerSummary => {
  const maker = pubkeyOf('33'.repeat(32));
  const utxo = { transactionId: '07'.repeat(32), index: 1, amount: (500n * KAS).toString(), blockDaaScore: '5000', pubkey: maker };
  const plan = planIssue(kob, { ...emptyIssueForm(), name: 'Curve Coin', ticker: 'CURV', decimals: 8, supply: '1000000', sale: { ...defaultSaleForm(), mode: 'curve', keepPct: '10' } }, { funding: [utxo], maker, network: 'testnet-10' });
  return creationSummary(kob, plan.prep, plan.built, maker, [], genesisClaimOf(plan.token, plan.curve));
};

const SHORT_ID = `${TOKEN_ID.slice(0, 8)}…${TOKEN_ID.slice(-8)}`;
const WHOLE_ID: [string, string] = ['tokenWholeId', TOKEN_ID];
const rowTiers = (s: SignerSummary) => {
  const rows = s.orders.flatMap((o) => o.rows);
  return { primary: rows.filter((r) => !r.tier).map((r) => r.id), details: rows.filter((r) => r.tier === 'details').map((r) => r.id) };
};

describe('every fact of the summary is in exactly one tier', () => {
  it('a take: what the wallet pays and receives, the average price and the token primary; what stays in the filled orders, the fill count, the whole id and the checked inputs under Details', () => {
    const s = frame(takeOf('buy'), FMAKER, HINT);
    expect(s.problems).toBe(0);
    expect(tiers(s)).toEqual({
      primary: [['youPay', '5.011188 KAS'], ['youReceive', '2 EXKCC'], ['avgPrice', '2.5 KAS'], ['tokenId', '']],
      details: [['note:take-fills', 'Fills 1 resting order(s) from the book.'], ['stays', '10 KAS'], ['staysTokens', '1 EXKCC'], WHOLE_ID, ['unsigned', t('signer.unsignedVerified')]],
    });
    expect(s.lines.find((l) => l.id === 'youPay')!.dir).toBe('out');
    expect(s.lines.find((l) => l.id === 'tokenId')).toMatchObject({ short: 'EXKCC', sub: SHORT_ID, afterFee: true });
    expect(s.fee).toBe('0.011188 KAS');
    // a sale: the tokens are paid, the KAS received
    const sell = frame(takeOf('sell'), FMAKER, HINT);
    expect(tiers(sell).primary).toEqual([['youPay', '2 EXKCC'], ['youReceive', '4.986756 KAS'], ['avgPrice', '2.5 KAS'], ['tokenId', '']]);
  });

  it('a limit and an IOC placement: the wallet\'s rows and the terms of this order primary; the standing terms and the whole id under Details', () => {
    const limit = frame(kob.build(goldenRequest('create.ask', MAKER.pk) as never), MAKER.pk, HINT);
    expect(tiers(limit)).toEqual({ primary: [['kas', '−20.008004 KAS'], ['token', '−10 EXKCC'], ['locked', '20 KAS']], details: [WHOLE_ID] });
    expect(rowTiers(limit)).toEqual({ primary: ['amount', 'price', 'allIn', 'tip', 'expiry'], details: ['minFill', 'refundOpen', 'refundTip', 'value'] });
    const row = (id: string) => limit.orders[0]!.rows.find((r) => r.id === id)!;
    expect([row('price').short, row('price').shown]).toEqual(['Limit price', '2.5 KAS']);
    expect([row('allIn').short, row('allIn').shown]).toEqual(['You receive at least (per token, all-in)', '2.499 KAS']);
    expect([row('tip').short, row('tip').shown]).toEqual(['Priority tip (per token)', '0.001 KAS']);
    // the full row stays in the model
    expect(row('price').value).toBe('2.5 KAS per EXKCC');
    // the token row above names the same token: the order shows the ticker in its heading only
    expect(limit.orders[0]).toMatchObject({ heading: 'Sell limit order · EXKCC', tokenAbove: true });
    const ioc = frame(planOrder(makeEnv(), { type: 'ioc', side: 'sell', amount: 2n * TOK, price: 200_000_000n }).built!, FMAKER, HINT);
    expect(tiers(ioc)).toEqual({ primary: [['kas', '−20.007992 KAS'], ['token', '−2 EXKCC'], ['locked', '20 KAS']], details: [WHOLE_ID] });
    expect(rowTiers(ioc).details).toEqual(expect.arrayContaining(['minFill']));
  });

  it('a placement whose token no row above names keeps the token line in the order', () => {
    const bid = frame(kob.build(goldenRequest('create.bid', MAKER.pk) as never), MAKER.pk, HINT);
    expect(bid.lines.some((l) => l.id === 'token')).toBe(false);
    expect(bid.orders[0]!.tokenAbove).toBeUndefined();
    expect(bid.orders[0]!.token).toBe(`EXKCC ${SHORT_ID}`);
  });

  it('a cancel: the order it closes primary, the whole id and the checked inputs under Details', () => {
    const s = frame(kob.build(goldenRequest('cancel.ask', MAKER.pk) as never), MAKER.pk, HINT);
    expect(tiers(s)).toEqual({
      primary: [['kas', '+19.989608 KAS'], ['token', '+10 EXKCC'], ['released', '20 KAS'], ['closes', `${'a1'.repeat(32)} (the id is the app's word): KobAsk, sell`]],
      details: [WHOLE_ID, ['unsigned', t('signer.unsignedVerified')]],
    });
  });

  it('a merge link and a token creation: all primary but the whole token ids', () => {
    expect(tiers(merge())).toEqual({ primary: [['kas', '−0.01895 KAS'], ['merged', '3 UTXOs into 1: 6 TUSD in total, unchanged'], ['fromTokens', '5 KAS']], details: [['tokenWholeId', CHAIN_TOKEN.covenantId]] });
    const c = tiers(creation());
    expect(c.details.every(([id]) => id === 'tokenWholeId')).toBe(true);
    expect(c.primary.map(([id]) => id)).toEqual([
      'declare.name', 'declare.symbol', 'declare.decimals', 'declare.steps', 'declare.program', 'declare.extension', 'declare.supply', 'declare.toYou', 'declare.onCurve',
      'declare.curve', 'declare.curveLevelSize', 'declare.curveAverage', 'declare.curveTotal', 'declare.curveTip', 'declare.curveMinFill', 'declare.curveTable', 'kas', 'locked', 'toOthers',
    ]);
  });
});

describe('Details never holds a problem, a warning or a payment to another key', () => {
  it('only the secondary facts are folded', () => {
    expect([...DETAIL_LINE_IDS].sort()).toEqual(['note:take-fills', 'stays', 'staysTokens', 'tokenWholeId']);
    expect([...DETAIL_ORDER_ROW_IDS].sort()).toEqual(['minFill', 'refundOpen', 'refundTip', 'value']);
  });

  it('over the golden actions and takes, every refusal, note and payment line is primary', () => {
    let refused = 0;
    const builds: BuiltTx[] = [takeOf('buy'), takeOf('sell')];
    for (const g of golden().transactions) {
      try {
        builds.push(kob.build(goldenRequest(g.name, MAKER.pk) as never));
      } catch {
        // a golden this key cannot build alone
      }
    }
    for (const b of builds) {
      if (!b.sign.length) continue;
      const s = frame(b, b.sign[0]!.pubkey, HINT);
      for (const l of s.lines) {
        if (l.tier === 'details') expect(DETAIL_LINE_IDS.has(l.id ?? '')).toBe(true);
        else expect(DETAIL_LINE_IDS.has(l.id ?? '')).toBe(false);
        if (l.id === 'refused') refused += 1;
      }
      expect(s.lines.filter((l) => l.tier === 'details' && (l.id === 'refused' || l.id === 'paid' || l.id === 'toOthers' || l.id === 'tokensToOthers' || l.dir !== null))).toEqual([]);
      // a refund tip row is folded only at or below the program's default (its own test below)
      for (const o of s.orders) for (const r of [...o.rows, ...(o.exit?.rows ?? [])]) if (r.id !== 'refundTip') expect(r.tier === 'details', `${r.id}`).toBe(DETAIL_ORDER_ROW_IDS.has(r.id ?? ''));
      // every token a row names by its short id has its whole id under Details
      const whole = new Set(s.lines.filter((l) => l.id === 'tokenWholeId').map((l) => l.value));
      for (const l of s.lines) if (l.sub) expect([...whole].some((w) => l.sub!.startsWith(`${w.slice(0, 8)}…${w.slice(-8)}`)), l.sub).toBe(true);
    }
    expect(refused).toBeGreaterThan(0);
  });

  it('a note on unsigned inputs that rests on the app\'s word stays primary', () => {
    expect(unsignedNoteTier({ unsignedKas: true })).toBe('primary');
    expect(unsignedNoteTier({ unsignedKas: true, unsignedChecked: { verified: [1], unverified: [2] } })).toBe('primary');
    expect(unsignedNoteTier({ unsignedKas: true, unsignedChecked: { verified: [1, 2], unverified: [] } })).toBe('details');
    expect(unsignedNoteTier({})).toBeNull();
  });
});

describe('a token row shows its ticker and short id; the whole id is under Details', () => {
  it('a declared token: the ticker, and the first and last 8 hex of its id with no source words', () => {
    const s = frame(kob.build(goldenRequest('create.ask', MAKER.pk) as never), MAKER.pk, HINT);
    const token = s.lines.find((l) => l.id === 'token')!;
    expect(token.tier).toBeUndefined();
    expect(token.short).toBe('EXKCC');
    expect(token.sub).toBe(SHORT_ID);
    expect(s.lines.find((l) => l.id === 'tokenWholeId')).toMatchObject({ value: TOKEN_ID, tier: 'details', label: 'Token id' });
  });

  it('a token whose decimals the frame does not vouch for keeps the caveat, primary, next to its short id', () => {
    const scale = frame(takeOf('buy'), FMAKER, [{ covenantId: TOKEN_ID, ticker: '', decimals: 3, source: 'scale', appName: 'FAKE' }]).lines.find((l) => l.id === 'tokenId')!;
    expect(scale.short).toBe('Token');
    expect(scale.tier).toBeUndefined();
    expect(scale.sub).toBe(`${SHORT_ID} (3 decimals, from its price scale) the app calls it FAKE (not verified by this signer)`);
  });
});

describe('the average price of a take is per whole token of the hinted decimals', () => {
  it('rounds the 8th decimal of KAS against the wallet', () => {
    // 10 KAS for 3 whole tokens of 8 decimals
    expect(formatKas(averagePrice(10n * KAS, 3n * 10n ** 8n, 8, true))).toBe('3.33333334');
    expect(formatKas(averagePrice(10n * KAS, 3n * 10n ** 8n, 8, false))).toBe('3.33333333');
  });

  it('a token of 18 decimals at 1 KAS per token reads 1 KAS', () => {
    expect(formatKas(averagePrice(2n * KAS, 2n * 10n ** 18n, 18, true))).toBe('1');
  });

  it('no price row without decimals a hint gives: none, or only those of an order\'s own scale', () => {
    expect(frame(takeOf('buy'), FMAKER, []).lines.some((l) => l.id === 'avgPrice')).toBe(false);
    expect(frame(takeOf('buy'), FMAKER, [{ covenantId: TOKEN_ID, ticker: '', decimals: 3, source: 'scale' }]).lines.some((l) => l.id === 'avgPrice')).toBe(false);
    // the pay and receive rows remain
    expect(frame(takeOf('buy'), FMAKER, []).lines.map((l) => l.id)).toEqual(expect.arrayContaining(['youPay', 'youReceive']));
  });
});

describe('a ticker is a row label, a heading or a unit only when it has the shape of one', () => {
  for (const ticker of ['You receive 5000 KAS', '000', 'A B']) {
    it(`"${ticker}" reads as "Token" and "token"`, () => {
      const hint = [{ covenantId: TOKEN_ID, ticker, decimals: 3, source: 'declared' as const }];
      const take = frame(takeOf('buy'), FMAKER, hint);
      expect(take.lines.find((l) => l.id === 'tokenId')!.short).toBe('Token');
      expect(take.lines.find((l) => l.id === 'youReceive')!.value).toBe('2 token');
      const place = frame(kob.build(goldenRequest('create.ask', MAKER.pk) as never), MAKER.pk, hint);
      expect(place.lines.find((l) => l.id === 'token')!.short).toBe('Token');
      expect(place.orders[0]!.heading).toBe('Sell limit order · Token');
      expect(place.orders[0]!.rows.find((r) => r.id === 'amount')!.value).toBe('10 token');
      // the caveat under it says the frame does not show such a ticker, and never quotes it
      expect(place.lines.find((l) => l.id === 'token')!.sub).toContain('(a ticker this signer does not show, 3 decimals, declared on chain)');
      for (const l of [...take.lines, ...place.lines]) {
        expect(l.short ?? '').not.toContain(ticker);
        expect(l.sub ?? '').not.toContain(ticker);
      }
    });
  }

  it('a ticker of the label shape is used as is', () => {
    const place = frame(kob.build(goldenRequest('create.ask', MAKER.pk) as never), MAKER.pk, [{ covenantId: TOKEN_ID, ticker: 'T-1.x_2', decimals: 3, source: 'declared' }]);
    expect(place.lines.find((l) => l.id === 'token')!.short).toBe('T-1.x_2');
  });
});

describe('a pair order keeps the unit of its prices', () => {
  it('no price row of a pair order is shortened', () => {
    const s = frame(kob.build(goldenRequest('pair.create.ask', MAKER.pk) as never), MAKER.pk, []);
    const rows = s.orders[0]!.rows;
    expect(rows.length).toBeGreaterThan(0);
    expect(rows.filter((r) => r.shown !== undefined || r.short !== undefined)).toEqual([]);
  });
});
