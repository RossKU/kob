// R10B-2: an if-done placement's exits are the `exitState` bytes of the entry's state. The pre-sign
// decoder (the confirmation screen and the private-key signing frame) reads that state from the
// signed output (the output script is the P2SH of the state), shows the exit decoded from those
// bytes, and blocks an exit that pays another key or that it cannot read.
import { describe, expect, it } from 'vitest';
import { decodeSigning } from './decode';
import { summarize } from '../signer/summary';
import { loadKobNode } from './wasm.node';
import type { BuiltTx, OrderState, PayloadRecord } from './types';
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
