// Recover: export and import of the maker's placement records. It is the fallback that keeps cancel
// working when the indexer disappears. There are two formats, both re-validated with kob-wasm on
// import (kob/records.ts): the indexer's maker-recovery file and the fuller KOB backup.
//
// The app does not store the placing transactions, only records. The KOB backup written here
// therefore carries records without their tx (`txid` and `output` null). `importBackup` then
// applies the same semantic checks as for an indexer file: template, canonical state and maker.
import {
  exportBackup, exportIndexerRecovery, importBackup, importIndexerRecovery, type ImportResult, type PlacementRecord, type RecordStore,
} from '../../kob/records';
import type { TakeEntry, TakeStore } from '../../kob/takes';
import type { Hex } from '../../kob/types';
import type { KobWasm } from '../../kob/wasm';
import { jsonText } from '../kit/download';

export type ImportKind = 'kob-backup' | 'indexer-recovery';

/** The indexer's maker-recovery format (docs/ops/indexer.md, Part B 7.5) as JSON text. */
export function recoveryFileText(records: readonly PlacementRecord[], network: string): string {
  return jsonText(exportIndexerRecovery([...records], network));
}

/**
 * KOB backup text with every record of the network, without placing txs (see file header), and the
 * wallet's direct fill attempts.
 */
export function backupFileText(records: readonly PlacementRecord[], network: string, now: Date | number = new Date(), takes: readonly TakeEntry[] = []): string {
  const bare = records.map((r) => ({ ...r, txid: null, output: null }));
  return jsonText(exportBackup(bare, {}, network, now, takes));
}

const isObj = (v: unknown): v is Record<string, unknown> => typeof v === 'object' && v !== null && !Array.isArray(v);

/** Which format a parsed file is, by its marker fields, or null. */
export function detectImportKind(json: unknown): ImportKind | null {
  if (!isObj(json)) return null;
  if (json.format === 'kob-backup') return 'kob-backup';
  if ((json.version === 1 || json.version === 2) && Array.isArray(json.orders)) return 'indexer-recovery';
  return null;
}

export type ParsedImport = { ok: true; kind: ImportKind; result: ImportResult } | { ok: false; reason: 'not-json' | 'unknown-format' };

/** Parses and validates an import file for one maker on one network. Nothing is stored here. */
export function parseImport(text: string, kob: KobWasm, o: { network: string; maker: Hex }): ParsedImport {
  let json: unknown;
  try {
    json = JSON.parse(text);
  } catch {
    return { ok: false, reason: 'not-json' };
  }
  const kind = detectImportKind(json);
  if (!kind) return { ok: false, reason: 'unknown-format' };
  const result = kind === 'kob-backup' ? importBackup(json, kob, { network: o.network, maker: o.maker }) : importIndexerRecovery(json, kob, { network: o.network, maker: o.maker });
  return { ok: true, kind, result };
}

export interface ApplyResult {
  added: number;
  /**
   * Already stored, with the same covenant id. The stored record wins, because it may carry more
   * facts, such as the placing tx and label.
   */
  kept: number;
  /** Direct fill attempts added to the take store (an attempt already kept stays as it is). */
  takes?: number;
  /** Direct fill attempts of the backup that another key sent, or that name no key: not imported. */
  takesSkipped?: number;
}

/**
 * Stores the accepted records. An existing record of the same order is kept as it is. A backup's
 * direct fill attempts go to `takes`, where an attempt already kept stays as it is.
 */
export async function applyImport(store: RecordStore, result: ImportResult, takes?: TakeStore | null): Promise<ApplyResult> {
  const have = new Set((await store.list()).map((r) => r.covenantId));
  let added = 0;
  let kept = 0;
  for (const r of result.records) {
    if (have.has(r.covenantId)) {
      kept++;
      continue;
    }
    await store.put(r);
    have.add(r.covenantId);
    added++;
  }
  let m = { added: 0, skipped: 0 };
  if (takes && result.takes?.length) {
    try {
      m = takes.merge(result.takes);
    } catch {
      /* The take store is best effort. */
    }
  }
  return { added, kept, ...(takes && result.takes ? { takes: m.added, takesSkipped: m.skipped } : {}) };
}
