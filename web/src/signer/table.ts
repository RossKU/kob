// The token table built into the signer frame. It holds the covenant id, ticker and decimals of
// every token of the registry the build ships.
//
// vite.config.ts reads it at build time from registry/tokens.json or the file `KOB_SIGNER_REGISTRY`
// names, and puts its rows into the signer bundle in the canonical order below. The frame reads a
// listed token's ticker and decimals from these rows only (trusted-hints.ts). The app sends no
// table the frame uses, so it can neither change nor withhold a row. The module is pure, because
// vite.config.ts reads the registry file with it.
import type { Hex } from '../kob/types';
import { isTokenDecimals } from '../kob/units';

/** One token of the table. */
export interface RegistryRow {
  covenantId: Hex;
  ticker: string;
  decimals: number;
}

/**
 * The canonical form of the table. It is the rows ordered by covenant id, each as
 * `[covenantId, ticker, decimals]`, in JSON.
 */
export function canonicalTable(rows: readonly RegistryRow[]): string {
  const sorted = [...rows].sort((a, b) => (a.covenantId < b.covenantId ? -1 : a.covenantId > b.covenantId ? 1 : 0));
  return JSON.stringify(sorted.map((r) => [r.covenantId, r.ticker, r.decimals]));
}

/**
 * The rows of the table in the canonical order, as the bundle holds them. It throws, and so fails
 * the build, on a row the frame could not show: an id that is not 64 lower-case hex or appears
 * twice, a ticker that is not 1 to 24 printable ASCII characters, or decimals out of range.
 */
export function canonicalRows(rows: readonly RegistryRow[]): RegistryRow[] {
  for (const r of rows) {
    if (!/^[0-9a-f]{64}$/.test(r.covenantId) || !/^[\x20-\x7e]{1,24}$/.test(r.ticker) || !isTokenDecimals(r.decimals)) throw new Error(`registry row ${r.covenantId} cannot be built into the signer`);
  }
  if (new Set(rows.map((r) => r.covenantId)).size !== rows.length) throw new Error('the registry lists a covenant id twice');
  return (JSON.parse(canonicalTable(rows)) as [Hex, string, number][]).map(([covenantId, ticker, decimals]) => ({ covenantId, ticker, decimals }));
}

/**
 * The table of a registry file (`registry/tokens.json`), as the covenant id, ticker and decimals of
 * each of its tokens.
 */
export function rowsOfRegistryJson(json: unknown): RegistryRow[] {
  const tokens = (json as { tokens?: unknown }).tokens;
  if (!Array.isArray(tokens)) throw new Error('the registry has no tokens array');
  return tokens.map((t: { covenant_id: Hex; ticker: string; decimals: number }) => ({ covenantId: t.covenant_id, ticker: t.ticker, decimals: t.decimals }));
}
