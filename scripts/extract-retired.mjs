#!/usr/bin/env node
// Extracts the cancel-only table's bytes (docs/spec/template-retirement.md).
//
// These are the compiled bytecode of every retired order template, taken from the last commit that
// carried it and written to crates/kob-protocol/data/retired/<Kind>.<hash prefix>.bin.
//
//   node scripts/extract-retired.mjs           write the files (needs the git history below)
//   node scripts/extract-retired.mjs --check   exit 1 if a file differs from git history
//
// kob-protocol (src/retired.rs) embeds the files and recomputes each template hash from them, so
// the bytes need no history to be checked. This script only shows where they came from.
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const out = path.join(root, 'crates/kob-protocol/data/retired');
const check = process.argv.includes('--check');

// Each entry is [commit that last carried the templates, the kinds retired after it].
const GENERATIONS = [
  // Retired by acf39cf (a terminal bid fill returns the spare KAS to its maker). 59d9ea30 is the
  // last release carrying them.
  ['59d9ea30', ['KobBid', 'KobCondAsk', 'KobCondBid', 'KobIfdBid', 'KobIfdAsk', 'KobCondPair', 'KobIfdPair', 'KobBidKron', 'KobCondAskKron',
    'KobCondBidKron', 'KobIfdBidKron', 'KobIfdAskKron']],
  // Retired by da35841. 60a4d11 is the last commit carrying them (KobBid and KobBidKron are the
  // templates above).
  ['60a4d11', ['KobCondAsk', 'KobCondBid', 'KobIfdBid', 'KobIfdAsk', 'KobCondPair', 'KobIfdPair', 'KobCondAskKron', 'KobCondBidKron',
    'KobIfdBidKron', 'KobIfdAskKron']],
  // Retired by the bid delivery re-pin (docs/design/bid-delivery-spec.md: the delivery block of the
  // buy-side kinds). d12b28e1 is the last commit carrying them. Their state is the legacy layout
  // (no delivery block). The KRON kinds did not change.
  ['d12b28e1', ['KobBid', 'KobCondAsk', 'KobCondBid', 'KobIfdBid', 'KobIfdAsk', 'KobPair', 'KobCondPair', 'KobIfdPair']],
  // Retired by the bid minimum-fill rule (71a6c32: a fill below minFill takes all the buying
  // power). These are the KRON kinds of the TN10 generation 0506de663e7837a3 that changed with
  // KobBidKron. 1652c9ace is the last commit carrying them. Their KCC-20 twins are the delivery row
  // above. The delivery templates of 1652c9ace itself were never deployed.
  ['1652c9ace', ['KobBidKron', 'KobCondAskKron', 'KobCondBidKron', 'KobIfdBidKron', 'KobIfdAskKron']],
  // Retired by the pre-mainnet re-pin (TPLGEN, 2026-11-25: the native-lane pin, the state-span check, the zero borrow
  // guard, refund amountLeft > 0, the MAX_STOP trail). Every order kind changed. 428653bf3 is the last commit carrying
  // them; their state has the delivery block where the kind has one.
  ['428653bf3', ['KobAsk', 'KobBid', 'KobCondAsk', 'KobCondBid', 'KobIfdBid', 'KobIfdAsk', 'KobPair', 'KobCondPair', 'KobIfdPair', 'KobCurveAsk',
    'KobAskKron', 'KobBidKron', 'KobCondAskKron', 'KobCondBidKron', 'KobIfdBidKron', 'KobIfdAskKron']],
  // Retired by the refund-slot re-pin: the filler names the output that returns an ending bid's unspent KAS. The bids and
  // the kinds that embed them changed. 894af0b61 is the last commit carrying them.
  ['894af0b61', ['KobBid', 'KobCondAsk', 'KobCondBid', 'KobIfdBid', 'KobIfdAsk', 'KobCondPair', 'KobIfdPair', 'KobBidKron', 'KobCondAskKron',
    'KobCondBidKron', 'KobIfdBidKron', 'KobIfdAskKron']],
];

let bad = 0;
const seen = new Set();
for (const [rev, kinds] of GENERATIONS) {
  for (const kind of kinds) {
    const json = execFileSync('git', ['-C', root, 'show', `${rev}:contracts/artifacts/${kind}.json`], { maxBuffer: 1 << 26 }).toString();
    const c = Object.values(JSON.parse(json).contracts)[0];
    const hash = Buffer.from(c.compiled.template_hash).toString('hex');
    const file = path.join(out, `${kind}.${hash.slice(0, 8)}.bin`);
    if (seen.has(file)) continue;
    seen.add(file);
    const bytes = Buffer.from(c.compiled.bytecode);
    const span = c.compiled.state_span;
    console.log(`${rev} ${kind} ${hash} span ${span.offset}+${span.len} cancel ${c.entries.cancel?.dispatch_tag}`);
    if (check) {
      if (!fs.existsSync(file) || !fs.readFileSync(file).equals(bytes)) {
        console.error(`${path.relative(root, file)} differs from ${rev}:contracts/artifacts/${kind}.json`);
        bad++;
      }
    } else {
      fs.writeFileSync(file, bytes);
    }
  }
}
if (check) {
  for (const f of fs.readdirSync(out)) {
    if (!seen.has(path.join(out, f))) {
      console.error(`${f}: no retired template produces it`);
      bad++;
    }
  }
}
process.exit(bad ? 1 : 0);
