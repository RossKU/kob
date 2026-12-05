// What the app does after the node accepts a transaction. It remembers placement records, so
// orders can be recovered without the indexer. It tracks the wallet's new token UTXOs, such as
// change and issuance outputs, which wallets do not show. It drops what the transaction spent. A
// direct fill from the book (a take) is kept in the wallet's take store as accepted.
import type { RecordStore, PlacementRecord } from '../kob/records';
import { amendedRecords, recordsFromBuilt, sweptRecords } from '../kob/records';
import type { BuiltTx, Hex } from '../kob/types';
import type { Clock } from '../kob/plan-types';
import { takeAttemptOf, type TakeStore } from '../kob/takes';
import { pendingSpends } from './pending-spends';
import type { Services } from './services';

const ownTxListeners = new Set<() => void>();
/**
 * Calls `f` once the wallet's own transaction is accepted (a placement, an amend, a cancel), so the
 * order lists reload. Returns the unsubscribe.
 */
export function onOwnTxAccepted(f: () => void): () => void {
  ownTxListeners.add(f);
  return () => void ownTxListeners.delete(f);
}

/** What `commitAccepted` needs to know about an accepted transaction. */
export interface CommitArgs {
  services: Pick<Services, 'kob' | 'tracker' | 'config'>;
  records: RecordStore;
  built: BuiltTx;
  maker: Hex;
  txid: Hex;
  clock: Clock;
  label?: string;
  /** The wallet's direct fills. An accepted take is added as 'accepted'. */
  takes?: TakeStore | null;
}

/**
 * Remembers an accepted transaction. Storage problems never turn it into an error. Returns the
 * records saved.
 */
export async function commitAccepted(a: CommitArgs): Promise<PlacementRecord[]> {
  const saved: PlacementRecord[] = [];
  try {
    const recs = recordsFromBuilt(a.services.kob, a.built, {
      maker: a.maker, network: a.services.config.network, placedAtUnix: a.clock.unixSeconds, placedAtDaa: a.clock.daa, label: a.label,
    });
    for (const r of recs) {
      await a.records.put(r);
      saved.push(r);
    }
  } catch {
    /* recordsFromBuilt throws for transactions without order records (cancels). */
  }
  try {
    // An in-place amend. The order's record takes its new state. Its covenant id and custody stay.
    for (const r of await amendedRecords(a.services.kob, a.built, a.records, a.maker)) {
      await a.records.put(r);
      saved.push(r);
    }
  } catch {
    /* Best effort, like the placement records. */
  }
  try {
    // A sweep in place. The order lives on with the same state at a new outpoint, so its record
    // stays and points at the continuation.
    for (const r of await sweptRecords(a.services.kob, a.built, a.records, a.maker, a.clock.daa)) {
      await a.records.put(r);
      saved.push(r);
    }
  } catch {
    /* Best effort, like the placement records. */
  }
  if (a.takes) {
    try {
      const take = takeAttemptOf(a.services.kob, a.built, a.maker);
      if (take) a.takes.put({ version: 1, ...take, daa: String(a.clock.daa), atUnix: String(a.clock.unixSeconds), status: 'accepted', payer: a.maker.toLowerCase() });
    } catch {
      /* The take store is best effort, like the placement records. */
    }
  }
  try {
    const tracked = a.services.tracker.trackFromBuilt(a.services.kob, a.built, a.maker, a.txid);
    // The token reader lists only what the node verifies. Until a block holds them, these outputs
    // are the wallet's through the page's pending spends, so the next order can spend them.
    pendingSpends.addTokens(
      tracked.map((x) => ({
        utxo: { transactionId: x.transactionId, index: x.index, amount: x.carrier, covenantId: x.tokenCovId, state: x.state },
        scriptPublicKey: a.built.tx.outputs[x.index]!.scriptPublicKey,
      })),
      a.maker,
    );
  } catch {
    /* Tracking is a cache. The indexer or a re-import can rebuild it. */
  }
  for (const f of [...ownTxListeners]) {
    try {
      f();
    } catch {
      /* A listener must not break the commit. */
    }
  }
  return saved;
}
