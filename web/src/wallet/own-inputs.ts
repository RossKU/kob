// Which inputs of a transaction spend the key's own orders and holdings, for the store of previous
// transactions (wallet/prev-txs.ts, wallet/prev-tx-store.ts).
//
// The answer only decides what this browser keeps across a reload. Nothing is signed or shown on
// it, so a wrong answer can cost a stored copy, never funds. It reads the inputs as the decoder
// does (kob/decode.ts) from the transaction's own signing plans.
import { decodeSigning, type DecodedInput } from '../kob/decode';
import type { BuiltTx, Hex } from '../kob/types';
import type { KobWasm } from '../kob/wasm';

/**
 * The inputs of `built` that spend an output of `key`'s: an order it made, the custody or strays of
 * such an order, a token it owns, or a coin of its creator lock. Empty without a key, or when the
 * transaction cannot be decoded.
 */
export function ownInputs(kob: KobWasm, built: BuiltTx, key: Hex | null): Set<number> {
  const out = new Set<number>();
  if (!key) return out;
  let inputs: DecodedInput[];
  try {
    inputs = decodeSigning({ kob, built, maker: key, registry: null }).inputs;
  } catch {
    return out;
  }
  const orders = new Set(inputs.flatMap((d) => (d.order?.makerIsWallet && d.order.covenantId ? [d.order.covenantId.toLowerCase()] : [])));
  for (const d of inputs) {
    const mine = d.order
      ? d.order.makerIsWallet
      : d.token
        ? d.ownedBy === 'maker' || (d.token.escrowOf !== null && orders.has(d.token.escrowOf.toLowerCase()))
        : d.ownedBy === 'maker';
    if (mine) out.add(d.index);
  }
  return out;
}
