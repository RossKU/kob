// An order's price scale is a term its maker picks: the app for an order the user places, another
// key for a resting order the user fills. The signer frame never reads it as the token's decimals.
// A token the frame did not verify is said in smallest units, and each of its prices per the number
// of smallest units the order's scale names. A listed token reads from the table built into the
// frame, which the app can neither change nor withhold, and an order of it at another scale than the
// standard one of its decimals blocks Approve. The cases replay a hostile app (finding R20A-1).
import { describe, expect, it } from 'vitest';
import { createSignerCore } from './core';
import { SIGNER_PROTOCOL, parseAppMessage, type SignerToApp } from './protocol';
import { summarize } from './summary';
import type { RegistryRow } from './table';
import { trustedHints } from './trusted-hints';
import { loadKaspaSdkNode } from '../data/kaspa-sdk.node';
import type { BuiltTx } from '../kob/types';
import { MAKER_PK, MAKER_SK, TOKEN_COV_ID, sendTokensRequest, tokenUtxo } from '../testing/token-fixtures';
import { kob } from '../testing/wallet-fixtures';
import { goldenRequest } from '../testing/golden';
import { golden } from '../testing/chain-fixtures';
import { bundle } from '../testing/hostile-tx';
import { withPrevTxs } from '../testing/prev-tx-fixtures';

const sdk = loadKaspaSdkNode();
const ID = TOKEN_COV_ID;
const B = '71'.repeat(32);
/** The frame's table lists the token of the orders: EXKCC, 3 decimals. */
const LISTED: RegistryRow[] = [{ covenantId: ID, ticker: 'EXKCC', decimals: 3 }];
/** A frame whose table does not list it. */
const UNLISTED: RegistryRow[] = [{ covenantId: 'ab'.repeat(32), ticker: 'OTHER', decimals: 8 }];
/** The app's word for the token, with decimals that fit the scale it chose. */
const said = (decimals: number) => [{ covenantId: ID, ticker: 'EXKCC', decimals, source: 'declared' }];
const RAW = `${ID} (raw amounts: nothing this signer verified states its decimals)`;
const PER_SCALE = 'Its prices are per the number of smallest units that the price scale of the order names';
const KEY = '0202020202020202020202020202020202020202020202020202020202020202';

/** A sign request through the frame's core, as the app posts it. Nothing of the table is sent. */
function frame(table: RegistryRow[], b: BuiltTx, tokens: unknown[]) {
  const sent: SignerToApp[] = [];
  const core = createSignerCore({ sdk, kob, post: (m) => sent.push(structuredClone(m)), table });
  core.importKey(MAKER_SK);
  const bound = withPrevTxs(kob, b);
  const m = parseAppMessage(structuredClone({ p: SIGNER_PROTOCOL, type: 'sign', id: 'x', built: bound.built, tokens, ...(Object.keys(bound.prevTxs).length ? { prevTxs: bound.prevTxs } : {}) }));
  expect(m, 'the message parses').not.toBeNull();
  const r = core.receive(m!);
  expect(r, 'the request is shown').not.toBeNull();
  return r!.summary;
}
const tokenLines = (s: { lines: { label: string; value: string }[] }) => s.lines.filter((l) => l.label.startsWith(ID)).map((l) => `${l.label}: ${l.value}`);
const rows = (o: { rows: { label: string; value: string }[] }) => o.rows.map((r) => `${r.label}: ${r.value}`);

/** An ask of 10000 base units of the token by the wallet, at `scale` and `price` (sompi per scale). */
function askAt(scale: string, amount = '10000', price = '250000000'): BuiltTx {
  const req = goldenRequest('create.ask', MAKER_PK) as unknown as { order: { state: Record<string, string> } };
  Object.assign(req.order.state, { scale, minFill: '1', amountLeft: amount, price, tip: '0' });
  return kob.build(req as never);
}

const GOLDEN_MAKER = '1b84c5567b126440995d3ed5aaba0565d71e1834604819ff9c17f5e9d5dd078f';
const GOLDEN_TAKER = '462779ad4aad39514614751a71085f2f10e1c7a593e4e030efb5b8721ce55b0b';
/** The wallet's take of 4000 base units from another key's resting ask, at the ask's `scale`. */
function takeAt(scale: string, price: string): BuiltTx {
  const raw = JSON.stringify(golden().transactions.find((g) => g.name === 'take.ask.ioc')!.request).split(GOLDEN_MAKER).join(KEY).split(GOLDEN_TAKER).join(MAKER_PK);
  const req = JSON.parse(raw);
  Object.assign(req.legs[0].order.state, { scale, minFill: '1', price, tip: '0' });
  return kob.build(req);
}

const ORDER_TAIL = [
  'Expires: DAA score 400000000',
  'Refund by anyone: from the expiry above, keeping up to 0.038 KAS. This signer cannot check the time: if that expiry has passed, anyone may refund the order as soon as it is on chain.',
  'Refund tip kept in the order: 0.038 KAS',
  'KAS on the order output: 10 KAS',
];

describe('a placed order names its own scale, never the token\'s decimals (finding R20A-1)', () => {
  it('an unverified token: the app\'s ask at a scale of its choice reads in smallest units, its price per that scale', () => {
    // the app would like 10000 base units at scale 10^6 to read as 0.01 token at 2.5 KAS each
    const s = frame(UNLISTED, askAt('1000000'), said(6));
    const name = `${RAW} the app calls it EXKCC, 6 decimals by the app's word (not verified by this signer)`;
    expect(tokenLines(s)).toEqual([`${name}: −10000 smallest units`]);
    expect(s.orders[0]!.token).toBe(`${name}. ${PER_SCALE}`);
    expect(rows(s.orders[0]!)).toEqual([
      'Amount: 10000 smallest units',
      'Minimum fill: 1 smallest unit',
      'Limit price: 2.5 KAS per 1000000 smallest units',
      'You receive at least (all-in): 2.5 KAS per 1000000 smallest units',
      ...ORDER_TAIL,
    ]);
    expect(s.problems).toBe(0);
  });

  it('a listed token: the frame\'s own row, whatever the app says, and the order at another scale blocks Approve', () => {
    const s = frame(LISTED, askAt('1000000'), said(6));
    const name = `${ID} (EXKCC, 3 decimals, from the pinned token table)`;
    expect(tokenLines(s)).toEqual([`${name}: −10 EXKCC`]);
    expect(s.orders[0]!.token).toBe(name);
    expect(rows(s.orders[0]!).slice(0, 4)).toEqual(['Amount: 10 EXKCC', 'Minimum fill: 0.001 EXKCC', 'Limit price: 0.0025 KAS per EXKCC', 'You receive at least per token (all-in): 0.0025 KAS per EXKCC']);
    expect(s.problemCodes).toContain('token-scale');
  });

  it('the honest ask of a listed token: whole tokens from the table, no problem', () => {
    const s = frame(LISTED, askAt('1000'), said(3));
    const name = `${ID} (EXKCC, 3 decimals, from the pinned token table)`;
    expect(tokenLines(s)).toEqual([`${name}: −10 EXKCC`]);
    expect(rows(s.orders[0]!)).toEqual(['Amount: 10 EXKCC', 'Minimum fill: 0.001 EXKCC', 'Limit price: 2.5 KAS per EXKCC', 'You receive at least per token (all-in): 2.5 KAS per EXKCC', ...ORDER_TAIL]);
    expect(s.problems).toBe(0);
  });

  it('the honest ask of a token with a verified declaration: whole tokens from the declaration', () => {
    const b = withPrevTxs(kob, askAt('1000')).built;
    const s = summarize(kob, b, MAKER_PK, trustedHints([], UNLISTED, new Map([[ID, { ticker: 'NACHO', decimals: 3 }]])));
    const name = `${ID} (NACHO, 3 decimals, from its declaration, verified by this signer)`;
    expect(tokenLines(s)).toEqual([`${name}: −10 NACHO`]);
    expect(rows(s.orders[0]!)).toEqual(['Amount: 10 NACHO', 'Minimum fill: 0.001 NACHO', 'Limit price: 2.5 KAS per NACHO', 'You receive at least per token (all-in): 2.5 KAS per NACHO', ...ORDER_TAIL]);
    expect(s.problems).toBe(0);
  });

  it('the honest ask of an unverified token: smallest units, the price per its 1000', () => {
    const s = frame(UNLISTED, askAt('1000'), said(3));
    expect(tokenLines(s)).toEqual([`${RAW} the app calls it EXKCC, 3 decimals by the app's word (not verified by this signer): −10000 smallest units`]);
    expect(rows(s.orders[0]!).slice(0, 4)).toEqual(['Amount: 10000 smallest units', 'Minimum fill: 1 smallest unit', 'Limit price: 2.5 KAS per 1000 smallest units', 'You receive at least (all-in): 2.5 KAS per 1000 smallest units']);
    expect(s.problems).toBe(0);
  });
});

describe('a take names the resting order\'s scale, never the token\'s decimals (finding R20A-1)', () => {
  // another key's ask of 10000 base units at scale 1, 2500 sompi each; the wallet takes 4000
  const take = () => takeAt('1', '2500');

  it('an unverified token: what the wallet receives is said in smallest units', () => {
    const s = frame(UNLISTED, take(), said(0));
    const name = `${RAW} the app calls it EXKCC, 0 decimals by the app's word (not verified by this signer)`;
    expect(tokenLines(s)).toEqual([`${name}: +4000 smallest units`, `${name} to other keys: 6000 smallest units to the key ${KEY}`]);
    expect(s.lines.find((l) => l.label === 'You pay, with the fee')!.value).toBe('0.111014 KAS for 4000 smallest units');
    expect(s.lines.map((l) => l.value).join('\n')).not.toMatch(/ token\b/);
  });

  it('on a flipped market the take says its prices are per smallest units', () => {
    const s = frame(UNLISTED, take(), [{ ...said(0)[0]!, inverted: true }]);
    expect(s.lines.find((l) => l.label === 'Orientation')!.value).toBe('prices here are in KAS per smallest units of the token, as the chain holds them; your market view is flipped (KAS/TOKEN)');
  });

  it('a listed token: the frame\'s own row, and the ask at another scale blocks Approve', () => {
    const s = frame(LISTED, take(), said(0));
    const name = `${ID} (EXKCC, 3 decimals, from the pinned token table)`;
    expect(tokenLines(s)).toEqual([`${name}: +4 EXKCC`, `${name} to other keys: 6 EXKCC to the key ${KEY}`]);
    expect(s.lines.find((l) => l.label === 'You pay, with the fee')!.value).toBe('0.111014 KAS for 4 EXKCC');
    expect(s.problemCodes).toContain('token-scale');
  });
});

describe('a send bundled with a decoy order keeps the send in smallest units (finding R20A-1)', () => {
  // a send of 10^12 base units to another key, and a tiny ask of the token at scale 10^9
  const decoy = () => bundle(kob, askAt('1000000000', '1', '1'), kob.build(sendTokensRequest({ tokens: [tokenUtxo(1, 10n ** 12n), tokenUtxo(2, 5000n, 2)], amount: 10n ** 12n })));
  const OTHER = '4d4b6cd1361032ca9bd2aeb9d900aa4d45d9ead80ac9423374c451a7254d0766';

  it('an unverified token: the decoy\'s scale names no decimals', () => {
    const s = frame(UNLISTED, decoy(), said(9));
    const name = `${RAW} the app calls it EXKCC, 9 decimals by the app's word (not verified by this signer)`;
    expect(tokenLines(s)).toEqual([`${name}: −1000000012000 smallest units`, `${name} to other keys: 1000000000000 smallest units to the key ${OTHER}`]);
    expect(rows(s.orders[0]!).slice(0, 3)).toEqual(['Amount: 1 smallest unit', 'Minimum fill: 1 smallest unit', 'Limit price: 0.00000001 KAS per 1000000000 smallest units']);
    expect(s.problems).toBeGreaterThan(0);
  });

  it('a listed token: the frame\'s own row, and the decoy blocks Approve by its scale', () => {
    const s = frame(LISTED, decoy(), said(9));
    const name = `${ID} (EXKCC, 3 decimals, from the pinned token table)`;
    expect(tokenLines(s)).toEqual([`${name}: −1000000012 EXKCC`, `${name} to other keys: 1000000000 EXKCC to the key ${OTHER}`]);
    expect(s.problemCodes).toContain('token-scale');
  });
});

describe('a pair order states both its tokens the same way (finding R20A-1)', () => {
  const pair = () => kob.build(goldenRequest('pair.create.ask', MAKER_PK) as never);

  it('neither token verified: both in smallest units, the price as B units per the scale of A units', () => {
    const s = frame(UNLISTED, pair(), []);
    expect(s.orders[0]!.token).toBe(`token A: ${RAW} · token B: ${B} (raw amounts: nothing this signer verified states its decimals). ${PER_SCALE}`);
    expect(rows(s.orders[0]!).slice(0, 8)).toEqual([
      'Pair: sells token A for token B (prices in smallest units of token B per 1000 smallest units of token A)',
      'Base tokens locked in the order: 10000 smallest units of token A',
      'You receive at least, if everything fills: 10000 smallest units of token B',
      'Delivery carrier: 2 KAS',
      'Amount: 10000 smallest units of token A',
      'Minimum fill: 1000 smallest units of token A',
      'Limit price: 1000 smallest units of token B per 1000 smallest units of token A',
      'You receive at least (all-in): 1000 smallest units of token B per 1000 smallest units of token A',
    ]);
    expect(s.problems).toBe(0);
  });

  it('token A listed, token B not: A in whole tokens, B in smallest units', () => {
    const s = frame(LISTED, pair(), []);
    expect(s.orders[0]!.token).toBe(`token A: ${ID} (EXKCC, 3 decimals, from the pinned token table) · token B: ${B} (raw amounts: nothing this signer verified states its decimals). ${PER_SCALE}`);
    expect(rows(s.orders[0]!).slice(0, 8)).toEqual([
      'Pair: sells EXKCC for token B (prices in smallest units of token B per EXKCC)',
      'Base tokens locked in the order: 10 EXKCC',
      'You receive at least, if everything fills: 10000 smallest units of token B',
      'Delivery carrier: 2 KAS',
      'Amount: 10 EXKCC',
      'Minimum fill: 1 EXKCC',
      'Limit price: 1000 smallest units of token B per EXKCC',
      'You receive at least (all-in): 1000 smallest units of token B per EXKCC',
    ]);
    expect(s.problems).toBe(0);
  });

  it('token B listed at other decimals than its scale: Approve is blocked', () => {
    const s = frame([...LISTED, { covenantId: B, ticker: 'BBB', decimals: 8 }], pair(), []);
    expect(s.problemCodes).toContain('token-scale');
  });
});

describe('every row of an order of an unverified token is in smallest units or per its scale', () => {
  it('a curve ask: levels, prices and the table', () => {
    const s = frame(UNLISTED, kob.build(goldenRequest('create.curve', MAKER_PK) as never), []);
    expect(rows(s.orders[0]!)).toEqual([
      'Amount: 10000 smallest units',
      'Levels: 10 of 10 left, 1000 smallest units each',
      'First level: 2.5 KAS per 1000 smallest units',
      'Last level: 2.5683157 KAS per 1000 smallest units',
      'Average if sold out: 2.53402143 KAS per 1000 smallest units',
      'If the rest sells: 25.34021426 KAS',
      'Minimum fill: 1 smallest unit',
      'Price table: 2.5 · 2.5075 · 2.5150225 … 2.5606338 · 2.5683157 (KAS per 1000 smallest units, level by level)',
    ]);
  });

  it('a bid: what the budget buys, the minimum fill and the prices', () => {
    const s = frame(UNLISTED, kob.build(goldenRequest('create.bid', MAKER_PK) as never), []);
    expect(rows(s.orders[0]!).slice(0, 6)).toEqual([
      'KAS budget: 44.51000002 KAS',
      'Buys with this budget: up to 18159 smallest units at the limit price',
      'Minimum fill: 1000 smallest units',
      'Limit price: 2.45 KAS per 1000 smallest units',
      'You pay at most (all-in): 2.451 KAS per 1000 smallest units',
      'Priority tip: 0.001 KAS per 1000 smallest units',
    ]);
  });

  it('an if-done entry and its exit: amounts, stop and trigger size', () => {
    const o = frame(UNLISTED, kob.build(goldenRequest('create.ifdBid', MAKER_PK) as never), []).orders[0]!;
    expect(rows(o).slice(0, 5)).toEqual([
      'Amount: 10000 smallest units',
      'Minimum fill: 3000 smallest units',
      'Entry limit price: 2.6 KAS per 1000 smallest units',
      'You pay at most (all-in): 2.601 KAS per 1000 smallest units',
      'Priority tip: 0.001 KAS per 1000 smallest units',
    ]);
    const exit = rows(o.exit!);
    expect(exit).toContain('Stop trigger: 2.2 KAS per 1000 smallest units');
    expect(exit).toContain('Trigger rule: a fill of at least 1 smallest unit of a sell order resting at or below the stop for 5 s, used by a matcher to arm it');
    expect(exit.join('\n')).not.toMatch(/ token\b/);
  });

  it('a flipped market: the sale of KAS in smallest units, its prices as smallest units per KAS', () => {
    const s = frame(UNLISTED, kob.build(goldenRequest('create.bid', MAKER_PK) as never), [{ covenantId: ID, ticker: 'EXKCC', decimals: 3, source: 'declared', inverted: true }]);
    expect(s.orders[0]!.title).toBe('Sell KAS · limit');
    expect(rows(s.orders[0]!).slice(0, 6)).toEqual([
      'You sell: up to 24.51 KAS',
      'You receive: 10000 smallest units',
      'Price: 408.163 smallest units per KAS',
      'Worst price (all-in): 407.996 smallest units per KAS',
      'Minimum fill: 1000 smallest units',
      'Priority tip: 0.001 KAS per 1000 smallest units',
    ]);
  });
});
