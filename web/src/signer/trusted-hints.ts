// What the signer frame does with the token labels of a request (table.ts, declarations.ts).
import { RAW_TOKEN_DECIMALS } from '../i18n';
import type { Hex } from '../kob/types';
import type { DeclaredFacts } from './declarations';
import type { TokenHint } from './protocol';
import { tableHash, type RegistryRow } from './table';

/**
 * A hint with a source as the app's word: an `assumed` hint (raw amounts, no ticker) that keeps the
 * app's ticker or name as `appName` and the decimals it names as `appDecimals`, for the frame to
 * say as the app's.
 */
export function appWord(h: TokenHint): TokenHint {
  const named = h.appName ?? (h.ticker || undefined);
  const stated = h.source && h.source !== 'assumed' ? h.decimals : undefined;
  return {
    covenantId: h.covenantId, ticker: '', decimals: RAW_TOKEN_DECIMALS, source: 'assumed',
    ...(h.inverted ? { inverted: true } : {}), ...(named ? { appName: named } : {}), ...(stated !== undefined ? { appDecimals: stated } : {}),
  };
}

/** A verified declaration and the pinned table name other decimals for one token. */
export class TableDeclarationConflict extends Error {
  constructor(readonly covenantId: Hex) {
    super(`the pinned table and the verified declaration of ${covenantId} name other decimals`);
    this.name = 'TableDeclarationConflict';
  }
}

/**
 * Turns the app's hints into the ones the frame may show. A token's amounts are scaled, and its
 * ticker is a unit, only from what the frame verified itself:
 * - a row of the pinned table (the rows the app sent hash to `pinned`): the hint takes the row's
 *   ticker and decimals and no source, whatever the app's hint says;
 * - else a declaration the frame verified from its launch proof (`declared`, declarations.ts) that
 *   states decimals: `source: 'declared'` with the declared ticker and decimals.
 *
 * Every other token becomes `assumed`: raw amounts, no ticker. That covers a missing or tampered
 * table, a token the table does not list and every `source` the app names (`declared`, `issued`,
 * `program`, `scale`), none of which the frame can check. A source hint keeps the app's ticker or
 * name as `appName` and its decimals as `appDecimals`, which the frame says are the app's word and
 * never applies to a number. A registry hint the table does not confirm keeps nothing of its own.
 * An order of the transaction can still state its token's scale (summary.ts `withOrderScales`).
 *
 * A verified declaration of a token the app gave no hint for is added. A declaration and a table
 * row that name other decimals throw TableDeclarationConflict, so the request is refused.
 */
export function trustedHints(hints: readonly TokenHint[], rows: readonly RegistryRow[] | undefined, pinned: string | undefined, declared: ReadonlyMap<Hex, DeclaredFacts> = new Map()): TokenHint[] {
  const listed = rows && pinned && tableHash(rows) === pinned ? new Map(rows.map((r) => [r.covenantId, r])) : null;
  const usable = (id: Hex): DeclaredFacts | null => {
    const d = declared.get(id);
    return d && d.decimals !== null ? d : null;
  };
  for (const [id, d] of declared) {
    const r = listed?.get(id);
    if (r && d.decimals !== null && d.decimals !== r.decimals) throw new TableDeclarationConflict(id);
  }
  const out = hints.map((h): TokenHint => {
    const inverted = h.inverted ? { inverted: true } : {};
    const r = listed?.get(h.covenantId);
    if (r) return { covenantId: h.covenantId, ticker: r.ticker, decimals: r.decimals, ...inverted };
    const d = usable(h.covenantId);
    if (d) return { covenantId: h.covenantId, ticker: d.ticker, decimals: d.decimals!, source: 'declared', ...inverted };
    if (h.source) return appWord(h);
    return { covenantId: h.covenantId, ticker: '', decimals: RAW_TOKEN_DECIMALS, source: 'assumed', ...inverted };
  });
  for (const [id] of declared) {
    const d = usable(id);
    if (d && !listed?.has(id) && !out.some((h) => h.covenantId === id)) out.push({ covenantId: id, ticker: d.ticker, decimals: d.decimals!, source: 'declared' });
  }
  return out;
}
