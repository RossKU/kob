#!/usr/bin/env node
// The template chain of the order constructors.
//
// A template that embeds another (the conditional kinds embed KobAsk / KobBid, the if-done kinds embed the conditional
// ones, the pair constructors embed KobAskKron / KobBidKron, ...) carries the other's template hash with its prefix and
// suffix lengths as three constructor arguments in its `.ctor.json`. After a template changes, the files that embed it
// must be rebuilt, until nothing changes: build, fix the chain, build again (in practice two or three rounds).
//
// Which template an argument must hold follows from the constructor parameter's name in the source (`BID_TPL` is KobBid,
// in a KRON twin KobBidKron), so any other value is stale: also the hash of a build between two rounds, which no
// deployment ever listed.
//
//   node scripts/check-chain.mjs          exit 1 if any constructor file embeds a stale template (build-contracts.sh --check)
//   node scripts/check-chain.mjs --fix    replace each stale triple by the current artifact's (then build again)
import fs from 'node:fs';
import path from 'node:path';

const root = path.resolve(path.dirname(new URL(import.meta.url).pathname.replace(/^\/(\w:)/, '$1')), '..');
const fix = process.argv.includes('--fix');

const art = {};
for (const f of fs.readdirSync(path.join(root, 'contracts', 'artifacts'))) {
  if (!f.endsWith('.json')) continue;
  const a = JSON.parse(fs.readFileSync(path.join(root, 'contracts', 'artifacts', f), 'utf8'));
  for (const [name, c] of Object.entries(a.contracts || {})) {
    const comp = c.compiled;
    if (!comp?.template_hash || !comp.state_span) continue;
    const { offset, len } = comp.state_span;
    art[name] = { hash: Buffer.from(comp.template_hash).toString('hex'), pre: offset, suf: comp.bytecode.length - offset - len };
  }
}

// The template a `*_TPL` / `*_TPL_KRON` parameter of source `kind` names.
function embedded(kind, param) {
  const m = /^(ASK|BID|PAIR|COND|COND_BID)_TPL(_KRON)?$/.exec(param);
  const base = {
    ASK: 'KobAsk',
    BID: 'KobBid',
    PAIR: 'KobPair',
    COND_BID: 'KobCondBid',
    COND: kind.startsWith('KobIfdPair') ? 'KobCondPair' : 'KobCondAsk',
  }[m?.[1]];
  if (!base) throw new Error(`${kind}: which template does the parameter ${param} hold? Add it to scripts/check-chain.mjs`);
  return base + (m[2] || kind.endsWith('Kron') ? 'Kron' : '');
}

/** The constructor parameter names of a source, in order. */
function params(src, file) {
  const m = /^contract \w+\(([\s\S]*?)^\) \{/m.exec(src);
  if (!m) throw new Error(`${file}: no constructor`);
  return m[1]
    .replace(/\/\/.*$/gm, '')
    .split(',')
    .map((p) => p.trim())
    .filter(Boolean)
    .map((p) => p.split(/\s+/).at(-1));
}

function ctors(dir, acc = []) {
  for (const e of fs.readdirSync(dir, { withFileTypes: true })) {
    const p = path.join(dir, e.name);
    if (e.isDirectory()) ctors(p, acc);
    else if (e.name.endsWith('.ctor.json')) acc.push(p);
  }
  return acc;
}

let stale = 0;
for (const p of ctors(path.join(root, 'contracts', 'orders'))) {
  const kind = path.basename(p, '.ctor.json');
  const source = p.replace(/\.ctor\.json$/, '.sil');
  const names = params(fs.readFileSync(source, 'utf8').replace(/\r\n/g, '\n'), path.relative(root, source));
  const args = JSON.parse(fs.readFileSync(p, 'utf8'));
  if (names.length !== args.length) throw new Error(`${path.relative(root, p)}: ${args.length} arguments for ${names.length} parameters`);
  let changed = false;
  for (let i = 0; i < args.length; i++) {
    if (!names[i].includes('_TPL')) continue;
    const name = embedded(kind, names[i]);
    const want = art[name];
    if (!want) throw new Error(`${path.relative(root, p)}: no artifact ${name}`);
    const hex = Buffer.from(args[i].value).toString('hex');
    const lens = [args[i + 1]?.value, args[i + 2]?.value];
    if (hex === want.hash && lens[0] === want.pre && lens[1] === want.suf) continue;
    console.error(
      `${path.relative(root, p)}: ${names[i]} ${hex.slice(0, 8)} (${lens}) is not the current ${name} ${want.hash.slice(0, 8)} (${want.pre},${want.suf})`,
    );
    stale++;
    if (fix) {
      args[i].value = [...Buffer.from(want.hash, 'hex')];
      args[i + 1].value = want.pre;
      args[i + 2].value = want.suf;
      changed = true;
    }
  }
  if (changed) {
    const text = '[\n' + args.map((x) => '  ' + JSON.stringify(x).replace(/":/g, '": ').replace(/,"/g, ', "').replace(/,(\d)/g, ', $1')).join(',\n') + '\n]\n';
    fs.writeFileSync(p, text);
  }
}
if (stale && !fix) {
  console.error(`${stale} stale chain entr${stale === 1 ? 'y' : 'ies'}: run node scripts/check-chain.mjs --fix, then build again`);
  process.exit(1);
}
