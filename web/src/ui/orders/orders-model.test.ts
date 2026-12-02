import { describe, expect, it } from 'vitest';
import type { OrderSnapshot } from '../../kob/cancel';
import { MARKET_AUCTION_DAA, MAX_IDLE_DAA, daaToUnix, gtcRenewalUnix } from '../../kob/daa';
import { decaySlope } from '../../kob/orders/simple';
import type { Clock } from '../../kob/plan-types';
import { recordsFromBuilt, type ResolvedRecord } from '../../kob/records';
import type { OrderStatus } from '../../data/indexer-types';
import type { AnyState, OrderState } from '../../kob/types';
import { loadKobNode } from '../../kob/wasm.node';
import { MAKER, orderViewOf, placeGolden } from '../../testing/chain-fixtures';
import { buildEntries, isOwnFill, ownOrderIds, countByStatus, describeEntry, entryState, recordsToResolve, type OrderTypeKey } from './orders-model';
import { buildListItems, filterItems, tabCounts } from './list-model';

const kob = loadKobNode();
const CLOCK: Clock = { daa: 1000n, unixSeconds: 1_790_000_000n, rateMilli: 10_000 };
const ctx = { kob, clock: CLOCK };

const rowOf = (name: string, over = {}) => {
  const p = placeGolden(kob, name);
  const [e] = buildEntries([orderViewOf(kob, p.snapshots[0], over)], []);
  return { p, row: describeEntry(e, ctx) };
};

describe('orderTypeKey via describeEntry (real golden orders)', () => {
  const cases: [string, OrderTypeKey, 'sell' | 'buy'][] = [
    ['create.ask', 'limit-gtd', 'sell'],
    ['create.ask.day', 'limit-day', 'sell'],
    ['create.ask.twap', 'twap', 'sell'],
    ['create.ask.dutch', 'dutch', 'sell'],
    ['create.ask.market', 'market', 'sell'],
    ['create.bid', 'limit-gtd', 'buy'],
    ['create.bid.dca', 'dca', 'buy'],
    ['create.bid.market', 'market', 'buy'],
    ['create.condAsk', 'oco', 'sell'],
    ['create.condBid', 'oco', 'buy'],
    ['create.ifdBid', 'ifo', 'buy'],
    ['create.ifdBid.repeat', 'repeat', 'buy'],
    ['create.ifdAsk', 'ifo', 'sell'],
    ['create.ifdAsk.repeat', 'repeat', 'sell'],
  ];
  for (const [name, type, side] of cases) {
    it(`${name} is ${type} (${side})`, () => {
      const { row } = rowOf(name);
      expect(row.typeKey).toBe(type);
      expect(row.side).toBe(side);
      expect(row.live).toBe(true);
    });
  }

  it('a limit that crossed the book (an auction from the touch to the limit over MARKET_AUCTION_DAA) is a limit, not a Dutch', () => {
    const p = placeGolden(kob, 'create.ask.dutch');
    const snap = p.snapshots[0];
    const st = snap.order.state as Extract<OrderState, { kind: 'KobAsk' | 'KobAskKron' }>;
    const price = BigInt(st.state.price);
    const priceEnd = BigInt(st.state.priceEnd);
    const marketable: OrderSnapshot = {
      ...snap,
      order: { ...snap.order, state: { ...st, state: { ...st.state, decayStep: '1', slope: decaySlope(price, priceEnd, MARKET_AUCTION_DAA, 1n).toString() } } },
    };
    expect(describeEntry(buildEntries([orderViewOf(kob, marketable)], [])[0], ctx).typeKey).not.toBe('dutch');
    expect(rowOf('create.ask.dutch').row.typeKey).toBe('dutch');
  });

  it('a market order of several fills (the market auction resting for its short life) is a market order; the Dutch it is shaped from is not', () => {
    const p = placeGolden(kob, 'create.ask.dutch');
    const snap = p.snapshots[0];
    const st = snap.order.state as Extract<OrderState, { kind: 'KobAsk' | 'KobAskKron' }>;
    const from = BigInt(st.state.activeFrom) > 0n ? BigInt(st.state.activeFrom) : 2000n;
    const multi: OrderSnapshot = {
      ...snap,
      order: { ...snap.order, state: { ...st, state: { ...st.state, tif: '0', activeFrom: from.toString(), expiryDaa: (from + 300n).toString() } } },
    };
    expect(describeEntry(buildEntries([orderViewOf(kob, multi)], [])[0], ctx).typeKey).toBe('market');
  });

  it('a stop entry keeps its trigger price and armed flag', () => {
    const { row } = rowOf('create.ifdBid.stopEntry');
    expect(row.stopPrice).toBe(255_000_000n);
    expect(row.armed).toBe(false);
  });

  it('a GTC limit is recognised from expiry = genesis + 90 days, a shorter one is GTD', () => {
    const p = placeGolden(kob, 'create.ask');
    const snap = p.snapshots[0];
    const genesis = Number(snap.order.blockDaaScore);
    const withExpiry = (daa: bigint): OrderSnapshot => {
      const st = snap.order.state as Extract<OrderState, { kind: 'KobAsk' | 'KobAskKron' }>;
      return { ...snap, order: { ...snap.order, state: { ...st, state: { ...st.state, expiryDaa: daa.toString() } } } };
    };
    const gtc = describeEntry(buildEntries([orderViewOf(kob, withExpiry(BigInt(genesis) + MAX_IDLE_DAA), { last_daa: 1000 })], [])[0], ctx);
    expect(gtc.typeKey).toBe('limit');
    expect(gtc.expiry.kind).toBe('gtc');
    const gtd = describeEntry(buildEntries([orderViewOf(kob, withExpiry(BigInt(genesis) + MAX_IDLE_DAA / 2n))], [])[0], ctx);
    expect(gtd.typeKey).toBe('limit-gtd');
    expect(gtd.expiry.kind).toBe('gtd');
    expect(gtd.expiry.approxUnix).toBe(daaToUnix(CLOCK, BigInt(genesis) + MAX_IDLE_DAA / 2n));
  });
});

describe('an ended order without a current state', () => {
  const ended = (name: string, status: OrderStatus, withPlaced: boolean) => {
    const p = placeGolden(kob, name);
    const v = orderViewOf(kob, p.snapshots[0], { status, amount_left: '0' });
    return describeEntry(buildEntries([{ ...v, state_known: false, state: null, current: null, placed_state: withPlaced ? v.state : undefined }], [])[0], ctx);
  };

  it('keeps its type, side and price from the placement state the indexer reports (no "state unknown")', () => {
    const limit = ended('create.ask', 'cancelled', true);
    expect([limit.typeKey, limit.side, limit.source, limit.price]).toEqual(['limit-gtd', 'sell', 'indexer', 250_000_000n]);
    expect(limit.live).toBe(false);
    expect(limit.canCancel).toBe(false);
    expect(ended('create.bid.market', 'filled', true).typeKey).toBe('market');
  });

  it('without it (an older indexer) the type stays unknown', () => {
    const row = ended('create.ask', 'cancelled', false);
    expect([row.typeKey, row.source]).toEqual(['unknown', 'none']);
  });

  it('a live order never takes its terms from the placement state', () => {
    const p = placeGolden(kob, 'create.ask');
    const v = orderViewOf(kob, p.snapshots[0]);
    const [e] = buildEntries([{ ...v, state_known: false, state: null, placed_state: v.state }], []);
    expect(entryState(e, kob)).toBeNull();
  });
});

describe('prices, amounts and expiry', () => {
  it('shows the all-in price: a buy pays limit + tip, a sell receives limit - tip', () => {
    const sell = rowOf('create.ask').row;
    expect(sell.price).toBe(250_000_000n);
    expect(sell.tip).toBe(100_000n);
    expect(sell.allInPrice).toBe(249_900_000n);
    const buy = rowOf('create.bid').row;
    expect(buy.price).toBe(245_000_000n);
    expect(buy.allInPrice).toBe(245_100_000n);
  });

  it('never lets a sell tip push the all-in price below zero', () => {
    const p = placeGolden(kob, 'create.ask');
    const st = p.snapshots[0].order.state as Extract<OrderState, { kind: 'KobAsk' | 'KobAskKron' }>;
    const snap: OrderSnapshot = { ...p.snapshots[0], order: { ...p.snapshots[0].order, state: { ...st, state: { ...st.state, tip: '999999999' } } } };
    expect(describeEntry(buildEntries([orderViewOf(kob, snap)], [])[0], ctx).allInPrice).toBe(0n);
  });

  it('reports the amount left / total in base units, estimates for bids, and the day-order deadline', () => {
    const ask = rowOf('create.ask', { filled_amount: '4', amount_left: '6', initial_amount: '10', status: 'partial' }).row;
    expect(ask).toMatchObject({ amountTotal: 10n, amountLeft: 6n, status: 'partial', live: true, amountEstimated: false });
    const bid = rowOf('create.bid', { amount_estimated: true }).row;
    expect(bid.amountEstimated).toBe(true);
    // the order's scale and minimum fill come from its state
    expect(ask.scale).toBeGreaterThan(0n);
    expect(ask.minFill).toBeGreaterThan(0n);
    const day = rowOf('create.ask.day').row;
    expect(day.expiry.kind).toBe('day');
    expect(day.expiry.deadlineUnix).not.toBeNull();
  });

  it('a timed order that has not started reports its start', () => {
    const p = placeGolden(kob, 'create.ask.dutch'); // activeFrom 1000 with clock daa 1000: already started
    const st = p.snapshots[0].order.state as Extract<OrderState, { kind: 'KobAsk' | 'KobAskKron' }>;
    const future: OrderSnapshot = { ...p.snapshots[0], order: { ...p.snapshots[0].order, state: { ...st, state: { ...st.state, slope: '0', priceEnd: '0', activeFrom: '5000' } } } };
    const row = describeEntry(buildEntries([orderViewOf(kob, future)], [])[0], ctx);
    expect(row.typeKey).toBe('timed');
    expect(row.startsAtDaa).toBe(5000n);
  });
});

describe('the KAS budget of a plain bid', () => {
  const placed = placeGolden(kob, 'create.bid');
  const [rec] = recordsFromBuilt(kob, placed.built, { maker: MAKER.pk, network: 'testnet-10', placedAtUnix: 1_789_990_000n, placedAtDaa: 900n });
  const view = (over = {}) => orderViewOf(kob, placed.snapshots[0], over);
  const nonBudget = (() => {
    const row = describeEntry(buildEntries([view()], [])[0], ctx);
    return row.budget!.left === null ? 0n : BigInt(view().current!.value!) - row.budget!.left;
  })();

  it('is the order UTXO value less the refund tip, reserve and carrier: placed from the record, left from the current UTXO', () => {
    const row = describeEntry(buildEntries([view()], [rec])[0], ctx);
    expect(row.amountTotal).toBeNull();
    expect(row.budget).toEqual({ placed: BigInt(rec.value) - nonBudget, left: BigInt(view().current!.value!) - nonBudget });
    // a fill spends escrow: the placed budget stays, what is left drops
    const spent = describeEntry(buildEntries([view({ status: 'partial', current: { ...view().current!, value: String(BigInt(rec.value) - 5_000_000n) } })], [rec])[0], ctx);
    expect(spent.budget!.placed! - spent.budget!.left!).toBe(5_000_000n);
  });

  it('without a placement record only what is left is known; a filled bid has none left; other kinds have no budget', () => {
    expect(describeEntry(buildEntries([view()], [])[0], ctx).budget).toMatchObject({ placed: null, left: expect.any(BigInt) });
    expect(describeEntry(buildEntries([view({ status: 'filled', current: null, state_known: false, state: null, placed_state: placed.snapshots[0].order.state as AnyState })], [rec])[0], ctx).budget!.left).toBe(0n);
    expect(rowOf('create.ask').row.budget).toBeNull();
  });
});

describe('bids that can no longer fund one base unit, and orders the token program may have frozen', () => {
  it('a live bid with amount 0 left is unfundable, can be cancelled (refunded) and amended with a top-up', () => {
    const { row } = rowOf('create.bid', { status: 'partial', amount_left: '0', amount_estimated: true });
    expect(row).toMatchObject({ unfundable: true, live: true, canCancel: true, canAmend: true, amountLeft: 0n, amountEstimated: true });
  });

  it('a funded bid, an ask, a finished bid and an unknown amount are not unfundable', () => {
    expect(rowOf('create.bid', { amount_left: '3' }).row.unfundable).toBe(false);
    expect(rowOf('create.bid', { amount_left: null, amount_estimated: true }).row.unfundable).toBe(false);
    expect(rowOf('create.ask', { amount_left: '0' }).row.unfundable).toBe(false);
    expect(rowOf('create.bid', { amount_left: '0', status: 'filled' }).row.unfundable).toBe(false);
  });

  it('possibly_frozen marks a live order and only that; it stays cancellable', () => {
    const frozen = rowOf('create.ask', { possibly_frozen: true }).row;
    expect(frozen).toMatchObject({ possiblyFrozen: true, live: true, canCancel: true });
    expect(rowOf('create.ask').row.possiblyFrozen).toBe(false);
    expect(rowOf('create.ask', { possibly_frozen: false }).row.possiblyFrozen).toBe(false);
    expect(rowOf('create.ask', { possibly_frozen: true, status: 'cancelled' }).row.possiblyFrozen).toBe(false);
  });
});

describe('unlisted orders (listed: false)', () => {
  it('carries the indexer reason through on a live order', () => {
    const r = rowOf('create.ask', { listed: false, unlisted_reason: 'order_value_below_minimum' }).row;
    expect(r.unlisted).toEqual({ reason: 'order_value_below_minimum' });
    expect(r).toMatchObject({ live: true, canCancel: true });
    expect(rowOf('create.bid', { listed: false, unlisted_reason: 'bad_state:scale:not positive', status: 'partial' }).row.unlisted).toEqual({ reason: 'bad_state:scale:not positive' });
  });

  it('an unlisted order without a reason (an older executor) is still unlisted', () => {
    expect(rowOf('create.ask', { listed: false, unlisted_reason: null }).row.unlisted).toEqual({ reason: null });
  });

  it('a listed order, and an order of an executor that does not say, is not marked', () => {
    expect(rowOf('create.ask').row.unlisted).toBeNull();
    expect(rowOf('create.ask', { listed: true, unlisted_reason: null }).row.unlisted).toBeNull();
    expect(rowOf('create.ask', { listed: undefined }).row.unlisted).toBeNull();
  });

  it('an ended order is never marked, whatever the indexer says', () => {
    for (const status of ['filled', 'cancelled', 'refunded', 'killed', 'closed'] as const) {
      expect(rowOf('create.ask', { listed: false, unlisted_reason: 'order_value_below_minimum', status }).row.unlisted, status).toBeNull();
    }
  });

  it('an order the indexer does not know (a record only) is not marked', () => {
    const row = describeEntry({ id: '11'.repeat(32), view: null, record: null, resolved: null }, ctx);
    expect(row.unlisted).toBeNull();
  });
});

describe('status, refund and renewal', () => {
  it('finished orders are not live and cannot be cancelled', () => {
    for (const status of ['filled', 'cancelled', 'refunded', 'closed'] as const) {
      const { row } = rowOf('create.ask', { status });
      expect(row).toMatchObject({ status, live: false, canCancel: false, canRefund: false, canAmend: false });
    }
    expect(rowOf('create.ask', { status: 'weird' as never }).row.status).toBe('unknown');
  });

  it('an order is refundable from its due DAA on, and only while live', () => {
    expect(rowOf('create.ask', { refund_due_daa: 999 }).row.canRefund).toBe(true);
    expect(rowOf('create.ask', { refund_due_daa: 1000 }).row.canRefund).toBe(true); // due exactly now
    expect(rowOf('create.ask', { refund_due_daa: 1001 }).row.canRefund).toBe(false);
    expect(rowOf('create.ask', { refund_due_daa: 10, status: 'cancelled' }).row.canRefund).toBe(false);
    expect(rowOf('create.ask', { expired: true }).row.expired).toBe(true);
  });

  // Between its deadline (00:00 UTC) and its on-chain expiry a day order is ended, not live,
  // because matchers stop at the deadline.
  it('a day order past its deadline reads ended (refund pending), from the indexer flag or the clock', () => {
    expect(rowOf('create.ask.day', { deadline_passed: true }).row.expired).toBe(true);
    expect(rowOf('create.ask.day', { deadline: Number(CLOCK.unixSeconds) - 1, deadline_passed: false }).row.expired).toBe(true);
    expect(rowOf('create.ask.day', { deadline: Number(CLOCK.unixSeconds) + 60, deadline_passed: false }).row.expired).toBe(false);
    expect(rowOf('create.ask.day', { deadline_passed: true, status: 'cancelled' }).row.expired).toBe(false);
  });

  it('cancel needs proven state and a current outpoint', () => {
    expect(rowOf('create.ask').row.canCancel).toBe(true);
    expect(rowOf('create.ask', { state_known: false }).row.canCancel).toBe(false);
    expect(rowOf('create.ask', { current: null }).row.canCancel).toBe(false);
  });

  // The reminder comes from the on-chain expiry. A GTC's expiryDaa is placement + 90 days and
  // fills do not extend it, so the rule is min(expiryDaa, utxoDaa + 90 days), not the last
  // activity. With no fill both give the same date.
  it('GTC renewal is day 85 of the on-chain expiry (placement + 90 days), and turns due when the time comes', () => {
    const p = placeGolden(kob, 'create.ask');
    const st = p.snapshots[0].order.state as Extract<OrderState, { kind: 'KobAsk' | 'KobAskKron' }>;
    const genesis = Number(p.snapshots[0].order.blockDaaScore);
    const snap: OrderSnapshot = { ...p.snapshots[0], order: { ...p.snapshots[0].order, state: { ...st, state: { ...st.state, expiryDaa: (BigInt(genesis) + MAX_IDLE_DAA).toString() } } } };
    const view = orderViewOf(kob, snap, { last_daa: 1000 });
    const early = describeEntry(buildEntries([view], [])[0], ctx);
    expect(early.renewalUnix).toBe(gtcRenewalUnix(daaToUnix(CLOCK, BigInt(genesis))));
    expect(early.renewalDue).toBe(false);
    // The chain advances 85 days (10 DAA per second): the reminder is due exactly then, not a
    // second before.
    const at = (secs: bigint): Clock => ({ daa: 1000n + secs * 10n, unixSeconds: CLOCK.unixSeconds + secs, rateMilli: 10_000 });
    const later = describeEntry(buildEntries([view], [])[0], { kob, clock: at(85n * 86_400n) });
    const justBefore = describeEntry(buildEntries([view], [])[0], { kob, clock: at(85n * 86_400n - 1n) });
    expect(justBefore.renewalDue).toBe(false);
    expect(later.renewalDue).toBe(true);
  });
});

describe('GTC of every kind (expiry = placement + 90 days)', () => {
  // order-types.md Defaults: GTC = 90 days idle, renew before day 85 (matcher.md §10.10) - for a
  // stop, OCO or if-done entry as for a limit.
  const withExpiry = (name: string, f: (genesis: bigint) => bigint) => {
    const p = placeGolden(kob, name);
    const snap = p.snapshots[0];
    const genesis = BigInt(snap.order.blockDaaScore ?? '0');
    const st = snap.order.state as unknown as { kind: string; state: Record<string, unknown> };
    const s2 = { ...snap, order: { ...snap.order, state: { ...st, state: { ...st.state, expiryDaa: f(genesis).toString() } } as unknown as OrderState } };
    return describeEntry(buildEntries([orderViewOf(kob, s2, { last_daa: 1000 })], [])[0], ctx);
  };

  for (const name of ['create.condAsk', 'create.condBid', 'create.ifdBid', 'create.ifdAsk', 'create.ask.twap', 'create.bid.dca', 'create.ask.dutch']) {
    it(`${name}: GTC with a renewal reminder; a shorter date stays GTD`, () => {
      const gtc = withExpiry(name, (g) => g + MAX_IDLE_DAA);
      expect(gtc.expiry.kind).toBe('gtc');
      expect(gtc.renewalUnix).not.toBeNull();
      const gtd = withExpiry(name, (g) => g + MAX_IDLE_DAA / 2n);
      expect(gtd.expiry.kind).toBe('gtd');
      expect(gtd.renewalUnix).toBeNull();
    });
  }
});

describe('merging with placement records', () => {
  const placed = placeGolden(kob, 'create.ask');
  const [rec] = recordsFromBuilt(kob, placed.built, { maker: MAKER.pk, network: 'testnet-10', placedAtUnix: 1_789_990_000n, placedAtDaa: 900n, label: 'limit sell' });
  const view = orderViewOf(kob, placed.snapshots[0]);

  it('a record the indexer knows is attached, not duplicated; unknown ones are listed for node resolution', () => {
    const other = { ...rec, covenantId: 'ab'.repeat(32) };
    expect(buildEntries([view], [rec, other]).map((e) => [e.id, e.view !== null, e.record !== null])).toEqual(
      expect.arrayContaining([[rec.covenantId, true, true], [other.covenantId, false, true]]),
    );
    expect(buildEntries([view], [rec, other])).toHaveLength(2);
    expect(recordsToResolve([view], [rec, other]).map((r) => r.covenantId)).toEqual([other.covenantId]);
  });

  it('an ended order the indexer lists without a current state is not looked up on the node (its placement state describes it)', () => {
    // Resolving every filled order of the browser's records on the node before the list shows is
    // slow (about 30 s over a tunnel), so ended orders are not looked up.
    for (const status of ['filled', 'cancelled', 'refunded', 'killed', 'closed'] as const) {
      const ended = { ...view, status, state_known: false, state: null };
      expect(recordsToResolve([ended], [rec]), status).toEqual([]);
    }
    // a live order without a proven state still is (the record path may find and cancel it)
    expect(recordsToResolve([{ ...view, state_known: false }], [rec]).map((r) => r.covenantId)).toEqual([rec.covenantId]);
  });

  it('the tab counts are the items each tab lists, for ended orders known through records and views without a current state', () => {
    const ended = [1, 2, 3, 4, 5].map((n) => ({ ...view, covenant_id: `${n}`.padStart(64, '0'), status: 'filled' as const, state_known: false, state: null }));
    const records = ended.map((v) => ({ ...rec, covenantId: v.covenant_id }));
    const entries = buildEntries(ended, records);
    const rows = new Map(entries.map((e) => [e.id, describeEntry(e, ctx)]));
    const items = buildListItems(entries, []);
    const counts = tabCounts(items, rows);
    expect(counts).toEqual({ active: filterItems(items, rows, 'active').length, history: filterItems(items, rows, 'history').length, all: filterItems(items, rows, 'all').length });
    expect(counts).toEqual({ active: 0, history: 5, all: 5 });
  });

  it('sorts newest first', () => {
    const older = { ...rec, covenantId: 'cd'.repeat(32), placedAtDaa: '10' };
    const newer = { ...rec, covenantId: 'ef'.repeat(32), placedAtDaa: '5000' };
    expect(buildEntries([], [older, newer]).map((e) => e.id)).toEqual([newer.covenantId, older.covenantId]);
  });

  const live: ResolvedRecord = { status: 'live', covenantId: rec.covenantId, order: placed.snapshots[0].order, custody: placed.snapshots[0].custody, strays: [], stateChanged: false, checked: 1 };

  it('a fresh placement the indexer has not seen yet still shows up, cancellable once resolved live on the node', () => {
    const [e] = buildEntries([], [rec], new Map([[rec.covenantId, live]]));
    const row = describeEntry(e, ctx);
    expect(row).toMatchObject({ status: 'open', live: true, source: 'node', canCancel: true, side: 'sell', typeKey: 'limit-gtd', label: 'Sell · Limit', placementTx: placed.txid });
    expect(row.price).toBe(250_000_000n);
  });

  it('a node-resolved Collected bid holding bought tokens is cancellable only once its bought-custody was found; the block says whether it was looked for (finding R3A-1)', () => {
    const bid = placeGolden(kob, 'create.bid');
    const brec = recordsFromBuilt(kob, bid.built, { maker: MAKER.pk, network: 'testnet-10', placedAtUnix: 1n, placedAtDaa: 1000n })[0]!;
    const o = bid.snapshots[0]!.order;
    const order = { ...o, state: { ...o.state, state: { ...o.state.state, mode: '1', bought: '4000' } } as OrderState };
    const res: ResolvedRecord = { status: 'live', covenantId: brec.covenantId, order, custody: null, strays: [], stateChanged: true, checked: 2 };
    const row = (r: ResolvedRecord) => describeEntry(buildEntries([], [brec], new Map([[brec.covenantId, r]]))[0], ctx);
    const custody = { transactionId: 'ab'.repeat(32), index: 1, amount: '1', covenantId: '70'.repeat(32), state: { amount: '4000', owner: brec.covenantId, owner_scheme: 4, borrow_scheme: 0, borrow_guard: '00'.repeat(32), extension_commitment: 'ee'.repeat(32) } };
    expect(row({ ...res, boughtCustody: custody, boughtIssue: null })).toMatchObject({ canCancel: true, cancelBlocked: null });
    expect(row({ ...res, boughtCustody: null, boughtIssue: 'not-found' })).toMatchObject({ canCancel: false, cancelBlocked: 'bought-missing' });
    expect(row({ ...res, boughtCustody: null, boughtIssue: 'not-searched' })).toMatchObject({ canCancel: false, cancelBlocked: 'bought-unsearched' });
    expect(row(res)).toMatchObject({ canCancel: false, cancelBlocked: 'bought-unsearched' });
  });

  it('a record whose UTXO is gone is closed; an unresolved one is unknown (nothing can be cancelled)', () => {
    const spent = describeEntry(buildEntries([], [rec], new Map([[rec.covenantId, { ...live, status: 'spent' as const, order: null, custody: null }]]))[0], ctx);
    expect(spent).toMatchObject({ status: 'closed', live: false, canCancel: false });
    const unknown = describeEntry(buildEntries([], [rec])[0], ctx);
    expect(unknown).toMatchObject({ status: 'unknown', live: false, canCancel: false, source: 'record' });
    expect(unknown.price).toBe(250_000_000n); // the recorded terms still describe it
  });

  it('entryState prefers the proven indexer state over the node and the record', () => {
    const [e] = buildEntries([view], [rec], new Map());
    expect(entryState(e, kob)?.source).toBe('indexer');
    const [n] = buildEntries([], [rec], new Map([[rec.covenantId, live]]));
    expect(entryState(n, kob)?.source).toBe('node');
    expect(entryState(buildEntries([], [rec])[0], kob)?.source).toBe('record');
    expect(entryState(buildEntries([], [rec])[0], null)).toBeNull();
  });

  it('counts by status', () => {
    const rows = [
      describeEntry(buildEntries([view], [])[0], ctx),
      describeEntry(buildEntries([orderViewOf(kob, placed.snapshots[0], { status: 'filled' })], [])[0], ctx),
      describeEntry(buildEntries([], [rec])[0], ctx),
    ];
    expect(countByStatus(rows)).toEqual({ live: 1, done: 1, unknown: 1 });
  });

  it('typing survives a view without a decoded state (list view of an older indexer)', () => {
    const row = describeEntry(buildEntries([{ ...view, state: undefined, state_known: false }], [])[0], ctx);
    expect(row.typeKey).toBe('unknown');
    expect(row.canCancel).toBe(false);
    expect((view.state as AnyState).kind).toBe('KobAsk');
  });
});

describe('a Collected bid holding what it bought (bid-delivery-spec §10)', () => {
  const collectedView = (bought: string, utxo = true) => {
    const p = placeGolden(kob, 'create.bid');
    const s = p.snapshots[0];
    const state = { ...s.order.state, state: { ...s.order.state.state, mode: '1', bought } } as OrderState;
    const snap = { ...s, order: { ...s.order, state } };
    const u = { txid: 'ab'.repeat(32), index: 1, token: (state.state as { tokenCovId: string }).tokenCovId, owner: s.covenantId, amount: bought, value: '1000000000', role: 'bought', created_daa: 1, spent: false, spent_txid: null, confirmations: 10, settled: true };
    const cv = { expected_amount: bought, utxo: utxo ? u : null, ok: utxo };
    return orderViewOf(kob, snap, { delivery: 'order', delivery_mode: 1, bought, custody: cv, bought_custody: cv });
  };

  it('the row names the delivery and the bought amount, and offers Claim (negative: nothing bought, no Claim)', () => {
    const [e] = buildEntries([collectedView('4000')], []);
    const row = describeEntry(e, ctx);
    expect(row.delivery).toBe('1');
    expect(row.bought).toMatchObject({ amount: 4000n, ok: true });
    expect(row.canClaim).toBe(true);
    const [z] = buildEntries([collectedView('0')], []);
    expect(describeEntry(z, ctx)).toMatchObject({ delivery: '1', bought: null, canClaim: false });
  });

  it('no Claim while the indexer has not proven the custody UTXO', () => {
    const [e] = buildEntries([collectedView('4000', false)], []);
    expect(describeEntry(e, ctx)).toMatchObject({ bought: { ok: false }, canClaim: false });
  });

  it('an order of the legacy layout has no delivery row', () => {
    const { row } = rowOf('create.ask');
    expect(row.delivery).toBeNull();
    expect(row.bought).toBeNull();
  });
});

describe('own fill notices (Portfolio reload)', () => {
  const own = ownOrderIds([{ id: 'AB' as never }], [{ covenantId: 'cd' as never }]);
  it('matches the wallet orders, either case', () => {
    expect(isOwnFill(own, { order: 'ab' })).toBe(true);
    expect(isOwnFill(own, { order: 'CD' })).toBe(true);
  });
  it('ignores the fills of other orders and notices without an order', () => {
    expect(isOwnFill(own, { order: 'ef' })).toBe(false);
    expect(isOwnFill(own, {})).toBe(false);
  });
});
