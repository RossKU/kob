// What the signer frame does with the token labels of a request (table.ts, declarations.ts).
import { RAW_TOKEN_DECIMALS } from '../i18n';
import { normalizeTicker } from '../kob/registry';
import type { Hex } from '../kob/types';
import type { DeclaredFacts } from './declarations';
import type { TokenHint } from './protocol';
import type { RegistryRow } from './table';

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

/**
 * Turns the app's hints into the ones the frame may show. A token's amounts are scaled, and its
 * ticker is a unit, only from what the frame verified itself:
 * - a row of `table`, the token table built into the frame's bundle (table.ts): the hint takes the
 *   row's ticker and decimals and no source, whatever the app's hint says;
 * - else a declaration the frame verified from its launch proof (`declared`, declarations.ts) that
 *   states decimals: `source: 'declared'` with the declared ticker and decimals.
 *
 * Every other token becomes `assumed`: raw amounts, no ticker. That covers a token the table does
 * not list and every `source` the app names (`declared`, `issued`, `program`, `scale`), none of
 * which the frame can check. A source hint keeps the app's ticker or name as `appName` and its
 * decimals as `appDecimals`, which the frame says are the app's word and never applies to a
 * number. The app sends no table the frame uses, so nothing the app leaves out changes a figure.
 *
 * A row of the table is added for each listed token the app gave no hint for, and a verified
 * declaration of an unlisted token the same way.
 *
 * A declaration of a listed token that names other decimals than its row leaves the row in force,
 * and the hint carries the declared decimals as `declaredDecimals` for the frame to say. A
 * declared ticker that is the ticker of another listed token is no unit: the hint has no ticker and
 * carries it as `listedElsewhere`.
 */
export function trustedHints(hints: readonly TokenHint[], table: readonly RegistryRow[] | undefined, declared: ReadonlyMap<Hex, DeclaredFacts> = new Map()): TokenHint[] {
  const listed = new Map((table ?? []).map((r) => [r.covenantId, r]));
  const rowOf = (id: Hex, extra: object = {}): TokenHint => {
    const r = listed.get(id)!;
    const d = declared.get(id);
    return { covenantId: id, ticker: r.ticker, decimals: r.decimals, ...extra, ...(d && d.decimals !== null && d.decimals !== r.decimals ? { declaredDecimals: d.decimals } : {}) };
  };
  const declaredOf = (id: Hex, extra: object = {}): TokenHint | null => {
    const d = declared.get(id);
    if (!d || d.decimals === null) return null;
    const clash = d.ticker ? [...listed.values()].find((r) => r.covenantId !== id && normalizeTicker(r.ticker) === normalizeTicker(d.ticker)) : undefined;
    return { covenantId: id, ticker: clash ? '' : d.ticker, decimals: d.decimals, source: 'declared', ...extra, ...(clash ? { listedElsewhere: d.ticker } : {}) };
  };
  const out = hints.map((h): TokenHint => {
    const inverted = h.inverted ? { inverted: true } : {};
    if (listed.has(h.covenantId)) return rowOf(h.covenantId, inverted);
    const d = declaredOf(h.covenantId, inverted);
    if (d) return d;
    if (h.source) return appWord(h);
    return { covenantId: h.covenantId, ticker: '', decimals: RAW_TOKEN_DECIMALS, source: 'assumed', ...inverted };
  });
  const hinted = new Set(out.map((h) => h.covenantId));
  for (const id of listed.keys()) if (!hinted.has(id)) out.push(rowOf(id));
  for (const id of declared.keys()) {
    const d = declaredOf(id);
    if (d && !listed.has(id) && !hinted.has(id)) out.push(d);
  }
  return out;
}
