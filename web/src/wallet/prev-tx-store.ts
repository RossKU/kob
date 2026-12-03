// The previous transactions this browser keeps across a reload (wallet/prev-txs.ts).
//
// The private-key signer needs, for every input it does not sign, the transaction that created it.
// The page holds the transactions it signed and those it collected, but only while it is open. This
// store keeps them in localStorage, per network, so that a cancel, claim, refund, sweep or unlock
// of the wallet's own outputs works after a reload while the index does not have them or cannot
// be reached.
//
// - What is kept: transactions with at least one output that is not a plain P2PK payment. Only
//   such an output (an order, a custody, a token, a lock coin) is ever spent without a signature.
//   A plain payment is spent with the key, which needs no previous transaction.
// - Bounds: at most STORE_MAX_TXS entries and STORE_MAX_CHARS characters of JSON in all, and no
//   entry above STORE_MAX_ENTRY_CHARS. The oldest go first.
// - Pruning: an entry goes once every such output is known spent. An output is known spent when a
//   transaction this page signed spends it, or when the index reports the transaction spent.
// - Trust: the stored text is anyone's who can write this origin's storage. An entry is only
//   shape-checked here. Its id is recomputed when it is used (wallet/prev-txs.ts) and again in
//   the frame (signer/input-facts.ts), so a planted or damaged entry can withhold a transaction
//   but never misstate what an input holds.
//
// These are public transactions. The store holds no key and nothing secret. A reader of it learns
// which transactions this browser signed or collected, and so which orders and coins it acts on.
import { defaultStorage, type StorageLike } from '../config';
import { unsignedOutputs } from '../kob/prev-tx';
import type { Hex, ProofTx } from '../kob/types';

/** The localStorage key prefix. The network follows it. */
export const STORE_KEY_PREFIX = 'kob.prev-txs.v1:';

/** How many transactions the store keeps at most. */
export const STORE_MAX_TXS = 256;

/** How many characters of JSON the store keeps at most, about 1 MB. */
export const STORE_MAX_CHARS = 1_000_000;

/** The largest entry the store keeps, in characters of JSON. */
export const STORE_MAX_ENTRY_CHARS = 100_000;

/** The previous transactions kept across a reload. */
export interface PrevTxStore {
  /**
   * The kept transactions with their ids, oldest first. Each is the store's word until its id is
   * recomputed.
   */
  list(): [Hex, ProofTx][];
  /** Keeps `tx` under `id`, the newest. One with no output spent without a signature is not kept. */
  keep(id: Hex, tx: ProofTx): void;
  /** Notes the outputs `outpoints` as spent. An entry with no unspent such output goes. */
  spent(outpoints: readonly { transactionId: Hex; index: number }[]): void;
  /** Forgets the transaction `id`. */
  drop(id: Hex): void;
}

interface Entry {
  id: Hex;
  tx: ProofTx;
  /** The indices of its outputs known spent. */
  spent: number[];
}

const HEX32 = /^[0-9a-f]{64}$/;
const HEX = /^(?:[0-9a-f]{2})*$/;
const U64 = /^[0-9]{1,20}$/;
const MAX_IO = 1024;

const obj = (v: unknown): v is Record<string, unknown> => !!v && typeof v === 'object' && !Array.isArray(v);
const int = (v: unknown, max: number): v is number => typeof v === 'number' && Number.isInteger(v) && v >= 0 && v <= max;
const u64 = (v: unknown): boolean => typeof v === 'string' && U64.test(v);
const hex = (v: unknown): boolean => typeof v === 'string' && HEX.test(v);

const isInput = (i: unknown): boolean => obj(i) && typeof i.transactionId === 'string' && HEX32.test(i.transactionId) && int(i.index, 0xffffffff) && u64(i.sequence);
const isOutput = (o: unknown): boolean =>
  obj(o) && u64(o.value) && obj(o.scriptPublicKey) && int(o.scriptPublicKey.version, 0xffff) && hex(o.scriptPublicKey.script) &&
  (o.covenant === null || o.covenant === undefined || (obj(o.covenant) && int(o.covenant.authorizingInput, 0xffffffff) && typeof o.covenant.covenantId === 'string' && HEX32.test(o.covenant.covenantId)));

/** Whether `v` has the shape of a `ProofTx`. Its id is not checked here. */
export function isProofTxShape(v: unknown): v is ProofTx {
  return (
    obj(v) && int(v.version, 0xffff) && Array.isArray(v.inputs) && v.inputs.length <= MAX_IO && v.inputs.every(isInput) &&
    Array.isArray(v.outputs) && v.outputs.length >= 1 && v.outputs.length <= MAX_IO && v.outputs.every(isOutput) &&
    u64(v.lockTime) && hex(v.subnetworkId) && u64(v.gas) && hex(v.payload)
  );
}

const live = (e: Entry): boolean => unsignedOutputs(e.tx).some((i) => !e.spent.includes(i));

function parse(raw: string | null | undefined): Entry[] {
  try {
    if (!raw || raw.length > STORE_MAX_CHARS) return [];
    const v: unknown = JSON.parse(raw);
    if (!Array.isArray(v)) return [];
    const out: Entry[] = [];
    for (const e of v.slice(-STORE_MAX_TXS)) {
      if (!Array.isArray(e) || e.length !== 3) continue;
      const [id, tx, spent] = e as unknown[];
      if (typeof id !== 'string' || !HEX32.test(id) || !isProofTxShape(tx) || !Array.isArray(spent) || !spent.every((i) => int(i, MAX_IO))) continue;
      if (out.some((x) => x.id === id)) continue;
      out.push({ id, tx, spent: spent as number[] });
    }
    return out;
  } catch {
    return [];
  }
}

/** The newest of `all` within the bounds, oldest first. */
function bounded(all: Entry[]): Entry[] {
  const kept: Entry[] = [];
  let chars = 2;
  for (let i = all.length - 1; i >= 0 && kept.length < STORE_MAX_TXS; i--) {
    const e = all[i]!;
    const size = JSON.stringify([e.id, e.tx, e.spent]).length + 1;
    if (size > STORE_MAX_ENTRY_CHARS) continue;
    if (chars + size > STORE_MAX_CHARS) break;
    chars += size;
    kept.push(e);
  }
  return kept.reverse();
}

/**
 * The store of `network` in `storage`, by default this browser's localStorage. Without storage, or
 * when it throws, it keeps nothing and lists nothing.
 */
export function createPrevTxStore(network: string, storage: StorageLike | null = defaultStorage()): PrevTxStore {
  const key = `${STORE_KEY_PREFIX}${network}`;
  const read = (): Entry[] => {
    try {
      return parse(storage?.getItem(key));
    } catch {
      return [];
    }
  };
  const write = (all: Entry[]): void => {
    if (!storage) return;
    try {
      const kept = bounded(all);
      if (kept.length) storage.setItem(key, JSON.stringify(kept.map((e) => [e.id, e.tx, e.spent])));
      else storage.removeItem?.(key);
    } catch {
      /* Blocked or full: the page still holds what it has. */
    }
  };
  return {
    list: () => read().map((e) => [e.id, e.tx]),
    keep(id, tx) {
      const lower = id.toLowerCase();
      if (!HEX32.test(lower) || !isProofTxShape(tx) || unsignedOutputs(tx).length === 0) return;
      const all = read();
      const old = all.find((e) => e.id === lower);
      write([...all.filter((e) => e.id !== lower), { id: lower, tx, spent: old?.spent ?? [] }]);
    },
    spent(outpoints) {
      const by = new Map<Hex, number[]>();
      for (const o of outpoints) by.set(o.transactionId.toLowerCase(), [...(by.get(o.transactionId.toLowerCase()) ?? []), o.index]);
      const all = read();
      if (!all.some((e) => by.has(e.id))) return;
      write(all.map((e) => (by.has(e.id) ? { ...e, spent: [...new Set([...e.spent, ...by.get(e.id)!])] } : e)).filter(live));
    },
    drop(id) {
      const lower = id.toLowerCase();
      const all = read();
      if (all.some((e) => e.id === lower)) write(all.filter((e) => e.id !== lower));
    },
  };
}
