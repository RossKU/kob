// R10B-2: an if-done placement's exits are the `exitState` bytes of the entry's state. The pre-sign
// decoder (the confirmation screen and the private-key signing frame) reads that state from the
// signed output (the output script is the P2SH of the state), shows the exit decoded from those
// bytes, and blocks an exit that pays another key or that it cannot read.
import { describe, expect, it } from 'vitest';
import { decodeSigning } from './decode';
import { summarize } from '../signer/summary';
import { loadKobNode } from './wasm.node';
import type { BuiltTx, OrderState, PayloadRecord } from './types';
import { describeOrder, type OrderDescription } from './order-facts';
import type { KobWasm } from './wasm';
import { MAKER, OTHER, nodeFactsOf, placeGolden } from '../testing/chain-fixtures';

const kob = loadKobNode();
const clone = <T>(v: T): T => JSON.parse(JSON.stringify(v)) as T;
const codes = (xs: { code: string }[]) => xs.map((x) => x.code);

/** The placement with its order replaced by `next`: the output is the P2SH of `next` and its record carries it (see decode-audit.test.ts). */
function withOrder(built: BuiltTx, next: OrderState): { built: BuiltTx; kob: KobWasm } {
  const b = clone(built);
  const p = kob.decodePayload(b.tx.payload)!;
  try {
    b.tx.payload = kob.encodePayload(p.records.map((r: PayloadRecord) => (r.type === 'order' && r.output === 0 ? { ...r, state: kob.encodeState(next) } : r)));
  } catch {
    // kob-wasm will not write a record it cannot read back: the record recovery below stands in
    // for a hand-made payload
  }
  try {
    b.tx.outputs[0]!.scriptPublicKey = kob.scriptPublicKey(next);
  } catch {
    // a state kob-wasm cannot hash keeps the honest output script
  }
  const recovered = kob.recoverOrders(built.tx).map((r) => (r.output === 0 ? { ...r, order: next } : r));
  return { built: b, kob: { ...kob, recoverOrders: () => clone(recovered) } };
}

/** A u64 as the 8 little-endian bytes of its state push, in hex. */
const le64 = (n: bigint): string => (n.toString(16).padStart(16, '0').match(/../g) ?? []).reverse().join('');

/**
 * The exit decoded straight from the signed bytes: the order record of the payload, checked
 * against the output script it must hash to, then its committed exit. It does not use the
 * decoder under test or anything the planner kept.
 */
function exitOfSignedBytes(built: BuiltTx, kind: OrderState['kind']): OrderDescription {
  const rec = kob.decodePayload(built.tx.payload)!.records.find((r: PayloadRecord) => r.type === 'order' && r.output === 0) as PayloadRecord & { state: string };
  const entry = kob.decodeState(kind, rec.state) as OrderState;
  expect(kob.scriptPublicKey(entry)).toEqual(built.tx.outputs[0]!.scriptPublicKey);
  const exit = describeOrder(entry, kob).entry?.exit;
  expect(exit).toBeTruthy();
  return exit!;
}

const NAMES = [
  ['create.ifdBid', 'order-terms-invalid'],
  ['create.ifdAsk', 'order-terms-invalid'],
  ['pair.create.ifdBid', 'pair-terms-invalid'],
  ['pair.create.ifdAsk', 'pair-terms-invalid'],
] as const;

describe('an if-done placement: the exits shown are the bytes signed', () => {
  for (const [name, code] of NAMES) {
    const placed = placeGolden(kob, name);
    const entry = placed.recovered[0]!.order as OrderState;
    const st = entry.state as unknown as { exitState: string; maker: string };
    const dec = (b: BuiltTx, k: KobWasm = kob) => decodeSigning({ kob: k, built: b, maker: MAKER.pk, registry: null, nodeInputs: nodeFactsOf(b) });

    it(`${name}: the honest placement is clean and its exit is decoded from the entry's exitState`, () => {
      const s = dec(placed.built);
      expect(s.blocking).toEqual([]);
      const o = s.orders[0]!;
      expect(o.verified).toBe(true);
      expect(o.state).toEqual(entry);
      expect(o.description.entry?.exit).toBeTruthy();
      // the signing frame shows that exit under the entry, with no problem
      const f = summarize(kob, placed.built, MAKER.pk, []);
      expect(f.problems).toBe(0);
      expect(f.orders[0]!.exit).not.toBeNull();
    });

    it(`${name}: the exit's price, amount and maker shown are the ones decoded from the signed bytes`, () => {
      const fromBytes = exitOfSignedBytes(placed.built, entry.kind);
      expect(fromBytes.maker).toBe(MAKER.pk);
      const shown = dec(placed.built).orders[0]!.description.entry!.exit!;
      expect(shown).toEqual(fromBytes);
      expect([shown.price, shown.amountLeft, shown.maker]).toEqual([fromBytes.price, fromBytes.amountLeft, fromBytes.maker]);
    });

    it(`${name}: a take-profit changed in the signed bytes (same maker) is the one shown`, () => {
      const honest = exitOfSignedBytes(placed.built, entry.kind);
      const changed = honest.price + honest.price / 20n;
      const before = '08' + le64(honest.price);
      // the exit's take-profit is one 8-byte push of the span
      expect(st.exitState.split(before)).toHaveLength(2);
      const next = { ...entry, state: { ...entry.state, exitState: st.exitState.replace(before, '08' + le64(changed)) } } as OrderState;
      // the payload and the output script carry the changed state. The order's covenant id is
      // bound to its genesis, so the recovery is stubbed with the state those bytes hold.
      const forged = withOrder(placed.built, next);
      const b = forged.built;
      const fromBytes = exitOfSignedBytes(b, entry.kind);
      expect(fromBytes.price).toBe(changed);
      expect(fromBytes.maker).toBe(MAKER.pk);
      const shown = dec(b, forged.kob).orders[0]!.description.entry!.exit!;
      expect(shown.price).toBe(changed);
      expect(shown).toEqual(fromBytes);
      // the signing frame's exit take-profit row follows the bytes, not the honest placement
      const row = (k: KobWasm, x: BuiltTx, id: string) => summarize(k, x, MAKER.pk, []).orders[0]!.exit!.rows.find((r) => r.id === id)!.value;
      expect(row(forged.kob, b, 'price')).not.toBe(row(kob, placed.built, 'price'));
      expect(row(forged.kob, b, 'amount')).toBe(row(kob, placed.built, 'amount'));
    });

    it(`${name}: an exit that pays another key is blocking (${code})`, () => {
      expect(st.maker).toBe(MAKER.pk);
      expect(st.exitState.split(MAKER.pk)).toHaveLength(2);
      const forged = withOrder(placed.built, { ...entry, state: { ...entry.state, exitState: st.exitState.replace(MAKER.pk, OTHER.pk) } } as OrderState);
      const s = dec(forged.built, forged.kob);
      expect(codes(s.blocking)).toContain(code);
      expect(s.ok).toBe(false);
      // the signing frame counts it as a problem, so its Approve is off and core.ts never signs it
      expect(summarize(forged.kob, forged.built, MAKER.pk, []).problems).toBeGreaterThan(0);
    });

    it(`${name}: an exit the decoder cannot read (non-canonical push) is blocking`, () => {
      // the span opens with the 32-byte maker push (0x20); OP_PUSHDATA1 there misaligns every push after it
      expect(st.exitState.startsWith('20')).toBe(true);
      const next = { ...entry, state: { ...entry.state, exitState: '4c' + st.exitState.slice(0, -2) } } as OrderState;
      const forged = withOrder(placed.built, next);
      const s = dec(forged.built, forged.kob);
      expect(s.ok).toBe(false);
      // the new-order rules cannot read the exit; a KAS entry's state cannot even be hashed into
      // the output script it claims
      expect(codes(s.blocking).some((c) => c === code || c === 'order-spk-mismatch')).toBe(true);
    });
  }
});
