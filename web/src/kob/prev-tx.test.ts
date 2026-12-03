// kob-wasm `prevOutput` through the built bindings: the ids of real transactions a node and an
// explorer reported, and of the golden transactions, recomputed from the fields the id commits to.
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { describe, expect, it } from 'vitest';
import { golden } from '../testing/chain-fixtures';
import { proofTxOf } from './prev-tx';
import type { ProofTx } from './types';
import { loadKobNode } from './wasm.node';

const kob = loadKobNode();
const repo = (rel: string) => JSON.parse(readFileSync(fileURLToPath(new URL(`../../../${rel}`, import.meta.url)), 'utf8'));
const spk = (h: string) => ({ version: parseInt(h.slice(0, 4), 16), script: h.slice(4) });

interface NodeTx {
  version: number; lockTime: number; subnetworkId: string; gas: number; payload: string;
  inputs: { previousOutpoint: { transactionId: string; index: number }; sequence: number; signatureScript: string }[];
  outputs: { value: number; scriptPublicKey: string; covenant: { authorizingInput: number; covenantId: string } | null }[];
  verboseData: { transactionId: string };
}
/** The transactions of a recorded `Full` window of a node. */
const nodeTxs = (file: string): NodeTx[] =>
  (repo(`crates/kobd/src/rpc/testdata/${file}`).vspc.chainBlockAcceptedTransactions as { acceptedTransactions: NodeTx[] }[]).flatMap((b) => b.acceptedTransactions);
// the node writes these numbers as JSON numbers: none of them passes 2^53 in the recording
const proofOfNode = (t: NodeTx): ProofTx => ({
  version: t.version,
  inputs: t.inputs.map((i) => ({ transactionId: i.previousOutpoint.transactionId, index: i.previousOutpoint.index, sequence: String(i.sequence) })),
  outputs: t.outputs.map((o) => ({ value: String(o.value), scriptPublicKey: spk(o.scriptPublicKey), covenant: o.covenant })),
  lockTime: String(t.lockTime), subnetworkId: t.subnetworkId, gas: String(t.gas), payload: t.payload,
});

describe('prevOutput recomputes the ids a node reported', () => {
  for (const file of ['proof_tn10.json', 'proof_mainnet.json']) {
    it(`every version 1 transaction of ${file}, and each output as its UTXO entry`, () => {
      let checked = 0;
      for (const t of nodeTxs(file)) {
        if (t.version !== 1) {
          expect(() => kob.prevOutput(proofOfNode(t), 0)).toThrow(/version 0/);
          continue;
        }
        t.outputs.forEach((o, index) => {
          expect(kob.prevOutput(proofOfNode(t), index)).toEqual({ transactionId: t.verboseData.transactionId, value: String(o.value), scriptPublicKey: o.scriptPublicKey, covenantId: o.covenant?.covenantId ?? null });
        });
        checked++;
      }
      expect(checked).toBeGreaterThan(file === 'proof_tn10.json' ? 30 : 0);
    });
  }

  it('the covenant outputs of the TN10 window carry their covenant ids', () => {
    const outs = nodeTxs('proof_tn10.json').flatMap((t) => t.outputs.map((o, i) => ({ t, o, i }))).filter((x) => x.o.covenant);
    expect(outs.length).toBeGreaterThanOrEqual(3);
    for (const { t, o, i } of outs) expect(kob.prevOutput(proofOfNode(t), i).covenantId).toBe(o.covenant!.covenantId);
  });
});

describe('prevOutput recomputes the ids an explorer reported', () => {
  interface ExplorerTx {
    transaction_id: string; version: number; subnetwork_id: string; payload: string | null;
    inputs: { previous_outpoint_hash: string; previous_outpoint_index: string }[];
    outputs: { amount: number; script_public_key: string; covenant_id: string | null; covenant_authorizing_input: number | null }[];
  }
  // The explorer gives no sequence, lock time or gas: the defaults are assumed.
  const proofOfExplorer = (t: ExplorerTx): ProofTx => ({
    version: t.version,
    inputs: t.inputs.map((i) => ({ transactionId: i.previous_outpoint_hash, index: Number(i.previous_outpoint_index), sequence: '0' })),
    outputs: t.outputs.map((o) => ({ value: String(o.amount), scriptPublicKey: { version: 0, script: o.script_public_key }, covenant: o.covenant_id ? { authorizingInput: o.covenant_authorizing_input!, covenantId: o.covenant_id } : null })),
    lockTime: '0', subnetworkId: t.subnetwork_id, gas: '0', payload: t.payload ?? '',
  });

  it('six recorded geneses, and the one whose record leaves out a field gives another id', () => {
    const cases = (repo('web/src/testing/genesis-chain.json').cases as { name: string; covenantId: string; explorerTx: ExplorerTx | null }[]).filter((c) => c.explorerTx);
    const matched = cases.filter((c) => kob.prevOutput(proofOfExplorer(c.explorerTx!), 0).transactionId === c.explorerTx!.transaction_id);
    expect(matched.map((c) => c.name)).toEqual(cases.map((c) => c.name).filter((n) => n !== 'brw'));
    for (const c of matched) expect(kob.prevOutput(proofOfExplorer(c.explorerTx!), 0).covenantId).toBe(c.covenantId);
  });
});

describe('prevOutput of the golden transactions', () => {
  it('the id of every golden transaction, from its fields alone', () => {
    const txs = golden().transactions;
    for (const g of txs) expect(kob.prevOutput(proofTxOf(g.signed.tx), 0).transactionId, g.name).toBe(g.signed.tx.id);
    expect(txs.length).toBeGreaterThan(100);
  });

  it('refuses a missing output, another version and a malformed transaction', () => {
    const p = proofTxOf(golden().transactions[0]!.signed.tx);
    expect(() => kob.prevOutput(p, p.outputs.length)).toThrow(/no output/);
    expect(() => kob.prevOutput({ ...p, version: 0 }, 0)).toThrow(/version 0/);
    expect(() => kob.prevOutput({ ...p, version: 2 }, 0)).toThrow(/version 2/);
    for (const bad of [{ ...p, mass: '1' }, { ...p, payload: 'abc' }, { ...p, subnetworkId: '00' }, { ...p, inputs: [{ ...p.inputs[0]!, transactionId: '00' }] }, { ...p, outputs: [{ ...p.outputs[0]!, value: '-1' }] }]) {
      expect(() => kob.prevOutput(bad as ProofTx, 0)).toThrow();
    }
  });

  it('every field under the id changes it, and the signature scripts are not under it', () => {
    const g = golden().transactions.find((t) => t.signed.tx.outputs.some((o) => o.covenant) && t.signed.tx.inputs.length > 0)!;
    const tx = g.signed.tx;
    const id = (t: typeof tx) => kob.prevOutput(proofTxOf(t), 0).transactionId;
    const c = (f: (t: typeof tx) => void) => {
      const t = JSON.parse(JSON.stringify(tx)) as typeof tx;
      f(t);
      return t;
    };
    const k = tx.outputs.findIndex((o) => o.covenant);
    expect(id(tx)).toBe(tx.id);
    expect(id(c((t) => (t.inputs[0]!.signatureScript = '51')))).toBe(tx.id);
    for (const flip of [
      (t: typeof tx) => (t.outputs[k]!.value = String(BigInt(t.outputs[k]!.value) + 1n)),
      (t: typeof tx) => (t.outputs[k]!.scriptPublicKey = t.outputs[k]!.scriptPublicKey.slice(0, -2) + '00'),
      (t: typeof tx) => (t.outputs[k]!.covenant = { ...t.outputs[k]!.covenant!, covenantId: '00'.repeat(32) }),
      (t: typeof tx) => (t.outputs[k]!.covenant = null),
      (t: typeof tx) => (t.inputs[0]!.index += 1),
      (t: typeof tx) => (t.inputs[0]!.sequence = '1'),
      (t: typeof tx) => (t.lockTime = String(BigInt(t.lockTime) + 1n)),
      (t: typeof tx) => (t.gas = '1'),
      (t: typeof tx) => (t.payload += '00'),
    ]) expect(id(c(flip))).not.toBe(tx.id);
  });
});
