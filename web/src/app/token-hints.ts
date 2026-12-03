// The labels the app gives the private-key signer frame for the tokens of a signing request
// (`signer/protocol.ts` TokenHint). They are the registry's ticker and decimals of every token the
// transaction names, and whether the app shows the token's KAS market inverted (KAS/TOKEN), the
// orientation the user chose on its page, so the frame words an order the way the ticket did.
// They are labels only. The frame decodes the transaction itself and shows each token by its
// covenant id next to the label.
import { decodeSigning } from '../kob/decode';
import { displayToken } from './token-display';
import type { TokenRegistry } from '../kob/registry';
import type { BuiltTx, Hex } from '../kob/types';
import type { KobWasm } from '../kob/wasm';
import { declarationProof } from '../data/token-declarations';
import { MAX_DECLARATIONS, MAX_DECLARATIONS_JSON, type LaunchProofs, type TokenHint } from '../signer/protocol';
import type { RegistryRow } from '../signer/table';
import { tokensOf } from '../ui/confirm/confirm-model';
import { marketKey, isMarketInverted } from '../ui/market/orientation';

/**
 * The token hints of a transaction. The tokens are those it moves (its token inputs and outputs)
 * and those of the orders it creates, amends or spends, decoded for `maker` as the frame decodes
 * them. A buy holds none of its token, and a pair order names two. A transaction the decoder
 * refuses keeps the moved tokens only.
 */
export function signerTokenHints(kob: KobWasm, built: BuiltTx, maker: Hex | null, registry: TokenRegistry, network?: string): TokenHint[] {
  const { ids, tokens } = tokenIdsOf(kob, built, maker);
  return [...ids].flatMap((id): TokenHint[] => {
    const inverted = isMarketInverted(id) ? { inverted: true } : {};
    const tk = registry.byCovenantId.get(id);
    if (tk) return /^[\x20-\x7e]{1,24}$/.test(tk.ticker) ? [{ covenantId: id, ticker: tk.ticker, decimals: tk.decimals, ...inverted }] : [];
    if (!network || !tokens.has(id)) return [];
    // A token is shown on its KCC-23 declaration, its program's default decimals (the KaspaRocket
    // convention), its market's scale or this browser's issuance of it. Otherwise nothing states
    // its decimals. The hint has no ticker for a program's token, a scale's token or an unstated
    // one, because the frame names the token by its covenant id, and an order of the transaction
    // names its own scale (signer/summary.ts `withOrderScales`).
    const shown = displayToken(registry, network, id)!;
    // the name this app shows for it, passed as the app's name only (the frame never takes it as a unit)
    const appName = /^[\x20-\x7e]{1,24}$/.test(shown.ticker) && !/^[0-9a-f]{8}…[0-9a-f]{8}$/.test(shown.ticker) ? { appName: shown.ticker } : {};
    if (shown.decimalsSource === 'program' && shown.decimalsConvention && /^[\x20-\x7e]{1,40}$/.test(shown.decimalsConvention)) {
      return [{ covenantId: id, ticker: '', decimals: shown.decimals, source: 'program', convention: shown.decimalsConvention, ...appName, ...inverted }];
    }
    if (shown.decimalsSource === 'scale') return [{ covenantId: id, ticker: '', decimals: shown.decimals, source: 'scale', ...appName, ...inverted }];
    const source = shown.decimalsSource === 'declared' || shown.decimalsSource === 'issued' ? shown.decimalsSource : null;
    return source && /^[\x20-\x7e]{1,24}$/.test(shown.ticker)
      ? [{ covenantId: id, ticker: shown.ticker, decimals: shown.decimals, source, ...inverted }]
      : [{ covenantId: id, ticker: '', decimals: shown.decimals, source: 'assumed', ...appName, ...inverted }];
  });
}

/**
 * The covenant ids a transaction names (`ids`: its inputs, its outputs and the tokens the decoder
 * names) and, of them, the tokens the decoder names for `maker` (`tokens`), not the order covenants
 * among the outputs. A transaction the decoder refuses keeps the moved ids only.
 */
function tokenIdsOf(kob: KobWasm, built: BuiltTx, maker: Hex | null): { ids: Set<string>; tokens: Set<string> } {
  const ids = new Set<string>();
  const tokens = new Set<string>();
  for (const i of built.tx.inputs) if (i.utxo.covenantId) ids.add(i.utxo.covenantId.toLowerCase());
  for (const o of built.tx.outputs) if (o.covenant) ids.add(o.covenant.covenantId.toLowerCase());
  if (maker) {
    try {
      for (const id of tokensOf(decodeSigning({ kob, built, maker, registry: null }))) {
        ids.add(id.toLowerCase());
        tokens.add(id.toLowerCase());
      }
    } catch {
      // The frame shows what it can decode itself. The hints are labels.
    }
  }
  return { ids, tokens };
}

/**
 * The launch proofs this page already verified for the tokens of a transaction (data/token-
 * declarations.ts), for the signer frame to verify again itself and take the declared ticker and
 * decimals from (signer/declarations.ts). Nothing is asked of the index here: a token whose proof
 * the page does not hold is shown in the frame in raw units. At most MAX_DECLARATIONS proofs and
 * MAX_DECLARATIONS_JSON characters are sent, so the frame never drops the request for its size; a
 * proof that does not fit is left out.
 */
export function signerLaunchProofs(kob: KobWasm, built: BuiltTx, maker: Hex | null, network: string): LaunchProofs | undefined {
  const out: LaunchProofs = {};
  let size = 2;
  for (const id of tokenIdsOf(kob, built, maker).ids) {
    const proof = declarationProof(network, id);
    if (proof === null || typeof proof !== 'object' || Object.keys(out).length >= MAX_DECLARATIONS) continue;
    let n: number;
    try {
      n = JSON.stringify(proof).length + id.length + 4;
    } catch {
      continue;
    }
    if (size + n > MAX_DECLARATIONS_JSON) continue;
    out[id] = proof;
    size += n;
  }
  return Object.keys(out).length > 0 ? out : undefined;
}

/**
 * The registry table sent to the signer frame with each request. It holds the tokens of the
 * registry file and not the open-list tokens the app adds at run time. The frame does not read
 * it: a listed token's ticker and decimals come from the table built into its bundle
 * (signer/table.ts).
 */
export function signerRegistryTable(registry: TokenRegistry): RegistryRow[] {
  return registry.tokens.filter((t) => !t.openList).map((t) => ({ covenantId: t.covenantId, ticker: t.ticker, decimals: t.decimals }));
}
