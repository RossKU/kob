// The previous transactions this browser keeps across a reload (wallet/prev-txs.ts).
//
// The private-key signer needs, for every input it does not sign, the transaction that created it.
// The page holds the transactions it signed and those it collected, but only while it is open. This
// store keeps them in localStorage, per network, so that a cancel, claim, refund, sweep or unlock
// of the wallet's own outputs works after a reload while the index does not have them or cannot
// be reached.
//
// - What is kept: what the user needs to withdraw their own funds. That is the transactions this
//   browser's key signed (`signed`) and those that created an output of the key's own orders and
//   holdings (`own`). Another key's transaction, such as the order a take spends, is held by the
//   page only (wallet/prev-txs.ts), so nobody else's traffic takes room here.
// - Only a transaction with at least one output that is not a plain P2PK payment is kept. Only
//   such an output (an order, a custody, a token, a lock coin) is ever spent without a signature.
//   A plain payment is spent with the key, which needs no previous transaction.
// - Bounds: at most STORE_MAX_TXS entries and STORE_MAX_CHARS characters of JSON in all, and no
//   entry above STORE_MAX_ENTRY_CHARS. Over a bound, `own` entries go before `signed` ones, and
//   the oldest go first within each.
// - Pruning: an entry goes once every such output is known spent. An output is known spent when
//   the node accepted a transaction this page sent that spends it, or when the index reports the
//   transaction spent. A signature alone marks nothing.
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

/**
 * The largest entry the store keeps, in characters of JSON. The largest golden vector is 4,429
 * (9 inputs, 14 outputs). An input is about 130 and a bound output about 254, so 88 inputs, 24
 * bound outputs and a 4 KB payload are about 25,800.
 */
export const STORE_MAX_ENTRY_CHARS = 32_000;

/**
 * Why a transaction is kept. `signed`: this browser's key signed it. `own`: it created an output of
 * the key's own orders or holdings. Over a bound `own` entries go first.
 */
export type StoreTier = 'own' | 'signed';

/** The previous transactions kept across a reload. */
export interface PrevTxStore {
  /**
   * The kept transactions with their ids, oldest first. Each is the store's word until its id is
   * recomputed.
   */
  list(): [Hex, ProofTx][];
  /**
   * Keeps `tx` under `id` in `tier`, the newest of it. One with no output spent without a signature
   * is not kept. A kept one keeps the higher of its tiers.
   */
  keep(id: Hex, tx: ProofTx, tier: StoreTier): void;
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
  /** 1 when this browser's key signed it, 0 when it created an output of the key's own. */
  rank: 0 | 1;
}

const RANK: Record<StoreTier, 0 | 1> = { own: 0, signed: 1 };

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
      // An entry without a rank counts as `own`, the first to go.
      if (!Array.isArray(e) || (e.length !== 3 && e.length !== 4)) continue;
      const [id, tx, spent, rank = 0] = e as unknown[];
      if (typeof id !== 'string' || !HEX32.test(id) || !isProofTxShape(tx) || !Array.isArray(spent) || !spent.every((i) => int(i, MAX_IO)) || (rank !== 0 && rank !== 1)) continue;
      if (out.some((x) => x.id === id)) continue;
      out.push({ id, tx, spent: spent as number[], rank });
    }
    return out;
  } catch {
    return [];
  }
}

const row = (e: Entry): unknown[] => [e.id, e.tx, e.spent, e.rank];

/**
 * What of `all` (oldest first) fits the bounds, in its order. The `signed` entries are taken first,
 * newest first, then the `own` ones, so an `own` entry never pushes out a `signed` one.
 */
function bounded(all: Entry[]): Entry[] {
  const taken = new Set<Entry>();
  let chars = 2;
  for (const rank of [1, 0]) {
    for (let i = all.length - 1; i >= 0 && taken.size < STORE_MAX_TXS; i--) {
      const e = all[i]!;
      if (e.rank !== rank) continue;
      const size = JSON.stringify(row(e)).length + 1;
      if (size > STORE_MAX_ENTRY_CHARS || chars + size > STORE_MAX_CHARS) continue;
      chars += size;
      taken.add(e);
    }
  }
  return all.filter((e) => taken.has(e));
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
      if (kept.length) storage.setItem(key, JSON.stringify(kept.map(row)));
      else storage.removeItem?.(key);
    } catch {
      /* Blocked or full: the page still holds what it has. */
    }
  };
  return {
    list: () => read().map((e) => [e.id, e.tx]),
    keep(id, tx, tier) {
      const lower = id.toLowerCase();
      if (!HEX32.test(lower) || !isProofTxShape(tx) || unsignedOutputs(tx).length === 0) return;
      const all = read();
      const old = all.find((e) => e.id === lower);
      const rank = Math.max(RANK[tier], old?.rank ?? 0) as 0 | 1;
      write([...all.filter((e) => e.id !== lower), { id: lower, tx, spent: old?.spent ?? [], rank }]);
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
