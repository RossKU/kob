// The frame caps the refund tip of every order it creates or continues (signer/terms.ts).
//
// On chain anyone may refund an order once its expiry has passed and keep up to its refund tip
// (KobBid.sil `refund`: `outputs[self].value + refundTip >= inputs[self].value`). An expiry of 0
// has passed at once, and the frame has no clock to tell. So an app that builds the user's buy with
// expiry 0 and a refund tip of nearly the whole escrow would hand the escrow to whoever refunds the
// order first, with no further signature. Each hostile transaction here is a golden request with
// its order terms changed, built by kob-wasm, so the protocol's own checks pass.
import { describe, expect, it } from 'vitest';
import type { PrevTxs } from '../kob/prev-tx';
import type { BuiltTx, OrderState } from '../kob/types';
import { buildWithPrevTxs } from '../testing/prev-tx-fixtures';
import { loadKobNode } from '../kob/wasm.node';
import { golden, goldenRequest, MAKER } from '../testing/chain-fixtures';
import { summarize } from './summary';
import { KEEPER_TIP_CAP, REFUND_TIP_CAP } from './terms';
import { TOPUP_TIP_MAX } from '../kob/orders/delivery';
import { SCALED_REFUND_TIP_MAX } from '../kob/fee-policy';

const kob = loadKobNode();
/** A built request and the previous transactions of the inputs it does not sign. */
type Bound = { built: BuiltTx; prevTxs: PrevTxs };
const frame = (b: Bound) => summarize(kob, b.built, MAKER.pk, [], undefined, undefined, { txs: b.prevTxs });
const REFUSED = 'This signer does not sign this transaction';
const CAP_REFUSAL = /^An order has a refund tip of .* KAS, above the 0\.5 KAS this signer signs\./;
type Req = Record<string, any>;
type State = Record<string, string>;

/** Golden request `name` with `edit` applied, built by kob-wasm with its previous transactions. */
function built(name: string, edit: (r: Req) => void): Bound {
  const r = goldenRequest<Req>(name, MAKER.pk);
  edit(r);
  return buildWithPrevTxs(kob, r);
}

/** The frame refuses `b` for its terms, and for nothing else. */
function expectCapped(b: Bound): void {
  const s = frame(b);
  expect(s.problemCodes).toEqual(['frame-terms']);
  expect(s.lines.find((l) => l.label === REFUSED)!.value).toMatch(CAP_REFUSAL);
}

/** Golden request `name`, a KAS if-done bid, with its committed exit's state changed by `patch`. */
function withExit(name: string, patch: State): Bound {
  return built(name, (r) => {
    const st = r.order.state as State;
    // the exit span without the repeat fields and the commitment the entry writes itself
    const pad = `20${'00'.repeat(32)}08${'00'.repeat(8)}08${'00'.repeat(8)}20${st.extensionCommitment}`;
    const exit = kob.decodeState('KobCondAsk', st.exitState + pad) as OrderState;
    const hostile = { ...exit, state: { ...exit.state, ...patch } } as OrderState;
    st.exitState = kob.encodeState(hostile).slice(0, st.exitState!.length);
  });
}

/** The value a refunder of a bid placed by golden `name` may keep, all but 0.2 KAS of it. */
const nearlyAll = (name: string) => BigInt(goldenRequest<Req>(name, MAKER.pk).value) - 20_000_000n;

describe('a buy whose escrow the first refunder keeps is refused', () => {
  it('a placement with expiry 0 and a refund tip of nearly the whole escrow', () => {
    const b = built('create.bid', (r) => Object.assign(r.order.state, { expiryDaa: '0', refundTip: nearlyAll('create.bid').toString() }));
    expectCapped(b);
  });

  it('the same through an in-place amend, whose change line names the refund tip', () => {
    const b = built('amend.bid', (r) => Object.assign(r.amended.state, { expiryDaa: '0', refundTip: '2400000000' }));
    const s = frame(b);
    expect(s.problemCodes).toEqual(['frame-terms']);
    expect(s.lines.find((l) => l.label === 'Changes order')!.value).toContain('refundTip 0.038 KAS → 24 KAS');
  });

  it('the same through the new order of a cancel-replace', () => {
    expectCapped(built('cancelReplace.bid', (r) => Object.assign(r.replace.order.state, { expiryDaa: '0', refundTip: (BigInt(r.replace.value) - 20_000_000n).toString() })));
  });
});

describe('the refund tip is capped on every kind the web places', () => {
  const over = (REFUND_TIP_CAP + 1n).toString();
  const at = REFUND_TIP_CAP.toString();
  const kinds = [
    'create.ask', 'create.bid', 'create.bid.topup', 'create.condAsk', 'create.condBid', 'create.ifdBid', 'create.ifdBid.stopEntry', 'create.ifdAsk',
    'kron.create.ask', 'kron.create.bid', 'kron.create.condAsk', 'kron.create.condBid', 'kron.create.ifdBid', 'kron.create.ifdAsk',
    'pair.create.ask', 'pair.create.bid', 'pair.create.condAsk', 'pair.create.condBid', 'pair.create.ifdBid', 'pair.create.ifdAsk',
  ];
  for (const name of kinds) {
    it(`${name}: refused above the cap, signed at it`, () => {
      expectCapped(built(name, (r) => Object.assign(r.order.state, { refundTip: over })));
      expect(frame(built(name, (r) => Object.assign(r.order.state, { refundTip: at }))).problems).toBe(0);
    });
  }

  it("an if-done entry's committed exit", () => {
    expectCapped(withExit('create.ifdBid', { refundTip: over }));
  });
});

describe('the keeper tip is capped on every kind that has a trigger', () => {
  const KEEPER_REFUSAL = /^An order has a keeper tip of .* KAS, above the 0.5 KAS this signer signs./;
  const over = (KEEPER_TIP_CAP + 1n).toString();
  const at = KEEPER_TIP_CAP.toString();
  const kinds = [
    'create.condAsk', 'create.condBid', 'create.ifdBid', 'create.ifdBid.stopEntry', 'create.ifdAsk',
    'kron.create.condAsk', 'kron.create.condBid', 'kron.create.ifdBid', 'kron.create.ifdAsk',
    'pair.create.condAsk', 'pair.create.condBid', 'pair.create.ifdBid', 'pair.create.ifdAsk',
  ];
  for (const name of kinds) {
    it(`${name}: refused above the cap, signed at it`, () => {
      const s = frame(built(name, (r) => Object.assign(r.order.state, { keeperTip: over })));
      expect(s.problemCodes).toEqual(['frame-terms']);
      expect(s.lines.find((l) => l.label === REFUSED)!.value).toMatch(KEEPER_REFUSAL);
      expect(frame(built(name, (r) => Object.assign(r.order.state, { keeperTip: at }))).problems).toBe(0);
    });
  }
});

describe('the other tips a third party may take', () => {
  // A top-up fill of a mode 2 bid keeps topupTip in place of the delivery carrier. The protocol
  // caps it at placement (kob-protocol `check_delivery`, TOPUP_TIP_MAX), and an amend keeps it.
  it('a top-up tip above TOPUP_TIP_MAX is refused by the build itself', () => {
    expect(() => built('create.bid.topup', (r) => Object.assign(r.order.state, { topupTip: (TOPUP_TIP_MAX + 1n).toString() }))).toThrow();
    expect(frame(built('create.bid.topup', (r) => Object.assign(r.order.state, { topupTip: TOPUP_TIP_MAX.toString() }))).problems).toBe(0);
  });
});

describe('the honest goldens stay within the cap', () => {
  it('no golden that places or continues an order sets a refund tip above it', () => {
    const tips: bigint[] = [];
    const walk = (v: unknown): void => {
      if (Array.isArray(v)) v.forEach(walk);
      else if (v && typeof v === 'object') for (const [k, x] of Object.entries(v)) k === 'refundTip' && typeof x === 'string' ? tips.push(BigInt(x)) : walk(x);
    };
    for (const g of golden().transactions) walk(g.request);
    expect(tips.length).toBeGreaterThan(100);
    expect(tips.every((x) => x <= REFUND_TIP_CAP)).toBe(true);
  });
  it('the most the planners raise a refund tip to for the network fee is this cap', () => {
    expect(SCALED_REFUND_TIP_MAX).toBe(REFUND_TIP_CAP);
  });
});

describe('the screen says when anyone may refund', () => {
  const rows = (b: Bound) => frame(b).orders[0]!.rows;

  it('an expiry of 0 is a row that says the refund is open at once and what the refunder keeps', () => {
    const b = built('create.bid', (r) => Object.assign(r.order.state, { expiryDaa: '0' }));
    const s = frame(b);
    expect(s.problems).toBe(0);
    const row = s.orders[0]!.rows.find((x) => x.id === 'expiry')!;
    expect(row.label).toBe('Expires');
    expect(row.value).toBe('none: anyone may refund it as soon as it is on chain and keep up to 0.038 KAS');
  });

  it('a set expiry is followed by what a refund leaves to the refunder, the time being unchecked', () => {
    const r = rows(built('create.bid', () => {}));
    const i = r.findIndex((x) => x.id === 'expiry');
    // a standing term of every order with an expiry: the frame folds it under Details
    expect(r[i + 1]).toEqual({
      id: 'refundOpen',
      tier: 'details',
      label: 'Refund by anyone',
      value: 'from the expiry above, keeping up to 0.038 KAS. This signer cannot check the time: if that expiry has passed, anyone may refund the order as soon as it is on chain.',
    });
  });

  it("an if-done exit's open expiry gets no refund row, and a set one does", () => {
    const open = frame(withExit('create.ifdBid', { expiryDaa: String(1n << 62n) }));
    expect(open.problems).toBe(0);
    expect(open.orders[0]!.exit!.rows.some((x) => x.id === 'refundOpen')).toBe(false);
    expect(frame(built('create.ifdBid', () => {})).orders[0]!.exit!.rows.some((x) => x.id === 'refundOpen')).toBe(true);
  });
});

describe('the amend line names every term that changes', () => {
  it('a changed minimum fill and start are named next to the price', () => {
    const b = built('amend.bid', (r) => Object.assign(r.amended.state, { minFill: '2000', activeFrom: '5' }));
    const line = frame(b).lines.find((l) => l.label === 'Changes order')!.value;
    expect(line).toContain('price 2.45 KAS per token → 2.4 KAS per token');
    expect(line).toContain('minFill 1000 → 2000');
    expect(line).toContain('activeFrom 0 → 5');
  });

  it('an honest amend names only what it changes', () => {
    const line = frame(built('amend.bid', () => {})).lines.find((l) => l.label === 'Changes order')!.value;
    expect(line).toMatch(/KobBid, buy; price [^;]*$/);
  });
});

describe('the refund tip row', () => {
  const row = (b: Bound) => frame(b).orders[0]!.rows.find((r) => r.id === 'refundTip')!;
  it('at the program\'s default refund tip it is under Details', () => {
    const b = built('create.ask', () => {});
    expect(row(b).tier).toBe('details');
  });

  it('above the default it is primary: anyone may keep it once the expiry has passed, and the frame cannot check the time', () => {
    const b = built('create.ask', (r) => Object.assign(r.order.state, { refundTip: '40000000' }));
    expect(row(b).value).toBe('0.4 KAS');
    expect(row(b).tier).toBeUndefined();
  });
});
