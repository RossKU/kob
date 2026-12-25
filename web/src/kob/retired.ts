// The cancel-only table of retired order templates (kob-wasm `retiredTemplates`).
import type { Hex, RetiredTemplateInfo } from './types';
import type { KobWasm } from './wasm';

const cache = new WeakMap<KobWasm, RetiredTemplateInfo[]>();

/**
 * The cancel-only table of this build (kob-wasm `retiredTemplates`); empty when the module has
 * none.
 */
export function retiredTemplates(kob: KobWasm): RetiredTemplateInfo[] {
  let t = cache.get(kob);
  if (!t) {
    try {
      t = typeof kob.retiredTemplates === 'function' ? kob.retiredTemplates() : [];
    } catch {
      t = [];
    }
    cache.set(kob, t);
  }
  return t;
}

/**
 * Whether the retired template `hash` takes a custody with a borrow guard in its cancel. The older
 * generations do. The later ones and every template this build pins want a zero guard.
 */
export const ignoresGuard = (kob: KobWasm, hash: Hex | null | undefined): boolean =>
  !!hash && retiredTemplates(kob).some((x) => x.hash === hash && x.ignoresGuard);
