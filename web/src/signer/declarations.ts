// The KCC-23 declarations of a signing request, verified in the signer frame.
//
// The app sends launch proofs (`kob-kcc23-proof/1`) keyed by covenant id. The frame verifies each
// one with kob-wasm `kcc23Verify`: both transaction ids and the covenant id are recomputed and the
// declaration is parsed. Only then does it take the declared ticker and decimals of that covenant
// id. A proof that does not verify, or verifies for another covenant id than its key, refuses the
// whole request: the frame never falls back to another reading that the sender could choose.
import { tickerNeedsId } from '../kob/registry';
import { verifyLaunchProof } from '../kob/kcc23';
import type { Hex } from '../kob/types';
import { isTokenDecimals } from '../kob/units';
import type { KobWasm } from '../kob/wasm';
import type { LaunchProofs } from './protocol';

/**
 * What a verified declaration gives a token in the frame.
 * - `decimals`: the declared decimals, or null when the declaration states none (the amounts then
 *   stay raw).
 * - `ticker`: the declared symbol when it is a plain printable ticker that does not read as KAS,
 *   else empty (the unit is then the word "token").
 */
export interface DeclaredFacts {
  ticker: string;
  decimals: number | null;
}

/** A launch proof that does not bind its key's declaration. */
export class DeclarationError extends Error {
  constructor(readonly covenantId: Hex) {
    super(`the launch proof given for ${covenantId} does not verify`);
    this.name = 'DeclarationError';
  }
}

const TICKER = /^[\x20-\x7e]{1,24}$/;

/** Verifies every launch proof of a request. Throws DeclarationError for the first that fails. */
export function verifiedDeclarations(kob: KobWasm, proofs: LaunchProofs | undefined): Map<Hex, DeclaredFacts> {
  const out = new Map<Hex, DeclaredFacts>();
  for (const [id, proof] of Object.entries(proofs ?? {})) {
    let v: ReturnType<typeof verifyLaunchProof>;
    try {
      v = verifyLaunchProof(kob, proof);
    } catch {
      throw new DeclarationError(id);
    }
    if (v.covenantId !== id) throw new DeclarationError(id);
    const symbol = v.token.symbol;
    out.set(id, {
      ticker: symbol !== null && TICKER.test(symbol) && !tickerNeedsId(symbol) ? symbol : '',
      decimals: isTokenDecimals(v.token.decimals) ? v.token.decimals : null,
    });
  }
  return out;
}
