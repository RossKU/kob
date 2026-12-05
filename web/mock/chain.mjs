// The in-memory "chain + indexer" behind the mock server: a fake Kaspa node (UTXO set, DAA clock,
// submit with FULL script validation through kob-wasm) and the indexer state derived from what gets
// submitted (orders recovered from KOB1 placement records, custody / stray token UTXOs, lifecycle
// events). Simulated fills / arming (control API) perform REAL UTXO transitions with correct redeem
// scripts, so an order that was partially filled can still be cancelled by the app and validates in
// the script engine. Pair orders (KobPair, KobCondPair, KobIfdPair) are filled, armed and trailed
// by REAL transactions: a batch built by kob-wasm (inventory, netting or a route through the KAS
// books; trigger evidence in either mode), signed by the mock's filler key and accepted through
// `submit` like any other transaction (pair-fill.mjs).
import { addressOfSpk, addressPrefix, p2pkSpk, spkOfAddress } from './address.mjs';
import { KINDS, auctionOf, baseKind, bidBuyingPower, custodiesOf, custodyAmount, isPairKind, pairTokensOf, quoteOf, sideOf, termsOf } from './model.mjs';
import { simulatePairArm, simulatePairFill } from './pair-fill.mjs';
import { genesisStates, leaderNextStates, revealOf } from './script.mjs';
import { TEST_PUBKEYS } from './keys.mjs';
import { ApiError, HEX64, Rejection, badRequest, notFound, sha256hex, syntheticId } from './util.mjs';

/**
 * A realistic KCC-20 borrow guard for `scheme` (as a TN10 holding carries one): 1 an amount
 * threshold (8 bytes LE, here half the holding), 2 somebody else's guard key (carol's), 3 a
 * hash-chain head. Never all zeros, so a change that drops or alters it shows.
 */
export function borrowGuardOf(scheme, amount, seq = 0) {
  if (scheme === 1) {
    const b = Buffer.alloc(32);
    b.writeBigUInt64LE(BigInt(amount) / 2n);
    return b.toString('hex');
  }
  if (scheme === 2) return TEST_PUBKEYS.carol;
  return sha256hex(`kob-mock-borrow-chain:${seq}`);
}

const TEMPLATE_ID_OF_PROGRAM = { KCC20Ref: 'kcc20-ref-3x3', KCC20Ref_8x8: 'kcc20-ref-8x8', KCC20KaspaCom_0_2_5: 'kcc20-kaspacom-0-2-5', KCC20PublicMint: 'kcc20-ref-public-mint' };
const ZERO_FEE = { fee: '0', minFee: '0', feeRate: '0', mass: { size: 0, compute: 0, transient: 0, transientNormalized: 0, storage: 0, feeMass: 0 }, changeOutput: null };
const KOB1 = '4b4f4231';
export const DEFAULT_CARRIER = 1_000_000_000n; // 10 KAS per covenant UTXO
const outKey = (txid, index) => `${txid}:${index}`;
/**
 * A transaction of kaspa safe JSON in the fields its version 1 id commits to (kob-protocol
 * `ProofTx`, the web's kob/prev-tx.ts `proofTxOf`): what `GET /v1/txs` serves.
 */
export function proofTxOf(tx) {
  return {
    version: tx.version,
    inputs: tx.inputs.map((i) => ({ transactionId: i.transactionId, index: i.index, sequence: String(i.sequence) })),
    outputs: tx.outputs.map((o) => ({
      value: String(o.value),
      scriptPublicKey: { version: parseInt(o.scriptPublicKey.slice(0, 4), 16), script: o.scriptPublicKey.slice(4) },
      covenant: o.covenant ? { authorizingInput: o.covenant.authorizingInput, covenantId: o.covenant.covenantId } : null,
    })),
    lockTime: String(tx.lockTime),
    subnetworkId: tx.subnetworkId,
    gas: String(tx.gas),
    payload: tx.payload,
  };
}
/**
 * Tokens whose book an order touches: its own, and a pair order's quote token B (`book:<A>` and
 * `book:<B>` fire).
 */
const bookTokens = (o) => [o.token, o.quote ?? null].filter(Boolean);
/**
 * The order's state as base units / sompi (bigint) of a numeric spec value (number, decimal string
 * or bigint).
 */
const big = (v, what) => {
  try {
    return BigInt(v);
  } catch {
    throw badRequest(`${what} must be an integer`);
  }
};

// The exit order an if-done entry commits to is stored as a prefix (kind code, first N state
// bytes); the covenant appends the repeat fields. Zero tails of the plain (unbooked) exit: `0x20
// parent(32) 0x08 rptPrice(8) [0x08 rptPre(8)] 0x08 rptUntil(8)`.
const EXIT_TAIL = { KobCondAsk: '20' + '00'.repeat(32) + '08' + '00'.repeat(8) + '08' + '00'.repeat(8), KobCondBid: '20' + '00'.repeat(32) + '08' + '00'.repeat(8) + '08' + '00'.repeat(8) + '08' + '00'.repeat(8) };

/** The public key of a transaction's first P2PK input (x-only Schnorr or compressed ECDSA), or null. */
function payerOfTx(tx) {
  for (const inp of tx.inputs ?? []) {
    const spk = String(inp.utxo?.scriptPublicKey ?? '').toLowerCase();
    const m = /^0000(?:20([0-9a-f]{64})ac|21([0-9a-f]{66})ab)$/.exec(spk);
    if (m) return m[1] ?? m[2];
  }
  return null;
}

export class MockChain {
  /**
   * @param {import('../src/kob/wasm').KobWasm} kob @param {{network?: string, settleDepthDaa?:
   * number, daaPerSecond?: number, startDaa?: number}} [opts]
   */
  constructor(kob, opts = {}) {
    this.kob = kob;
    this.network = opts.network ?? 'testnet-10';
    this.prefix = addressPrefix(this.network);
    this.settleDepthDaa = opts.settleDepthDaa ?? 100;
    this.daaPerSecond = opts.daaPerSecond ?? 10;
    this.startDaa = opts.startDaa ?? 150_000_000;
    this.templates = new Map(kob.templates().map((t) => [t.name, t]));
    this.tokenPrograms = kob.templates().filter((t) => t.tokenSlots).map((t) => t.name);
    this.transferTag = this.templates.get('KCC20Ref').entries.transfer;
    /** @type {Set<(ev: object) => void>} */
    this.listeners = new Set();
    /**
     * every accepted transaction, as it was submitted (the mock node's blocks, mock/blocks.mjs)
     * @type {Set<(tx: object, daa: number, tsMs: number) => void>}
     */
    this.txListeners = new Set();
    this.reset();
  }

  reset() {
    this.t0 = Date.now();
    this.daaOffset = 0;
    this.blockSeq = 0;
    this.eventId = 0;
    this.tokenUtxoSeq = 0;
    this.synth = 0;
    /** @type {Map<string, object>} outpoint -> UTXO */
    this.utxos = new Map();
    /** @type {Map<string, Set<string>>} script public key -> outpoints */
    this.bySpk = new Map();
    this.tokens = new Map();
    this.orders = new Map();
    this.tokenUtxos = [];
    this.events = [];
    this.tokenEvents = [];
    this.rejects = [];
    /** fill event id -> the order's row before that fill (what `revertLastFill` puts back) */
    this.fillUndo = new Map();
    this.txs = new Set();
    /**
     * txid -> the transaction that created outputs of the chain, in the fields its id commits to
     * (`GET /v1/txs`): every accepted one, and one made for each seeded or simulated output, so
     * that every outpoint names a transaction whose id recomputes
     */
    this.proofTxs = new Map();
    /** txid -> wall time in ms the chain accepted it (the index lag of `GET /v1/txs`, server.mjs) */
    this.proofTxAt = new Map();
    /** accepted transactions whose fields did not hash to their id, so not kept */
    this.proofTxsRefused = 0;
    this.submissions = [];
    this.failNext = { remaining: 0, message: 'mock: injected submit failure' };
    // the executor's `min_order_value_sompi` (crates/kobd/src/tokens.rs ListingRules; the real
    // default is 1 KAS = 100000000). OFF (0) by default so the seeded books and the specs' small
    // orders stay listed; `POST /mock/min-order-value` turns the rule on
    this.minOrderValue = 0n;
    // KCC-23 (the executor's indexer::kcc23): candidate preparations by txid (their id-relevant
    // fields), and the verified launch proof of every covenant id whose genesis spent one
    this.kcc23Candidates = new Map();
    this.declarations = new Map();
    this.health = { state: 'following', lagDaa: 0 };
    /** pair fills (`pair_fills` rows: volume only, never a price) */
    this.pairFills = [];
    this.pairFillSeq = 0;
    /**
     * txid -> what a batch the mock built itself does to the orders it spends (pair-fill.mjs): the
     * states the indexer would splice
     */
    this.pending = new Map();
  }

  // -----------------------------------------------------------------------------------------------
  // clock

  daa() {
    return this.startDaa + this.daaOffset + Math.floor(((Date.now() - this.t0) * this.daaPerSecond) / 1000);
  }
  /**
   * Wall clock in ms; advancing the DAA by `n` moves it by `n / 10` seconds so day orders stay
   * consistent with the DAA.
   */
  nowMs() {
    return Date.now() + Math.floor(this.daaOffset * 100);
  }
  nowUnix() {
    return Math.floor(this.nowMs() / 1000);
  }
  advanceDaa(n) {
    if (!Number.isFinite(n) || n < 0) throw badRequest('daa must be a non-negative number');
    this.daaOffset += Math.floor(n);
    this.emit({ orders: [], tokens: [], fills: [], added: 1, reverted: 0 });
    return this.daa();
  }

  // -----------------------------------------------------------------------------------------------
  // listeners / events

  /** Emits one "committed batch" (drives the WebSocket frames). */
  emit(ev) {
    const full = { cursorHash: syntheticId('cursor', this.blockSeq), cursorDaa: this.daa(), ...ev };
    for (const l of this.listeners) l(full);
  }

  /** The scale of an order the mock knows, as a number, or null. */
  scaleOfOrder(cov) {
    const o = this.orders.get(cov);
    try {
      const sc = o ? termsOf(o.state).scale : null;
      return sc == null ? null : Number(sc);
    } catch {
      return null;
    }
  }

  pushEvent(e) {
    const ev = {
      id: ++this.eventId,
      covenant_id: e.cov,
      block_seq: e.seq,
      daa: e.daa,
      ts: this.nowMs(),
      txid: e.txid,
      tx_pos: 0,
      kind: e.kind,
      token: e.token ?? null,
      side: e.side ?? null,
      // base units filled (decimal string), like the indexer's `amount`
      amount: e.amount == null ? null : String(e.amount),
      price: e.price ?? null,
      payout: e.payout ?? null,
      closes: !!e.closes,
      detail: e.detail ?? null,
      // a fill: the key that funded its transaction (kobd `payer`), null when not recorded (a fill
      // the mock simulates)
      payer: e.kind === 'fill' ? (this.txPayers?.get(e.txid) ?? null) : null,
      // a fill: the filled order's scale (kobd `scale`), null when unknown
      scale: e.kind === 'fill' ? this.scaleOfOrder(e.cov) : null,
    };
    this.events.push(ev);
    return ev;
  }

  // -----------------------------------------------------------------------------------------------
  // UTXO primitives

  /**
   * The transaction a seeded or simulated batch of outputs comes from: version 1, one input at a
   * fresh synthetic outpoint (`label`), the `outputs` (`{ amount, spk, covenantId }`) in index
   * order. It is kept for `GET /v1/txs`, and its true id, recomputed by kob-wasm, is returned: the
   * txid of those outputs.
   */
  seedTx(label, outputs) {
    const tx = {
      version: 1,
      inputs: [{ transactionId: syntheticId(`${label}-in`, ++this.synth), index: 0, sequence: '0' }],
      outputs: outputs.map((o) => ({
        value: String(o.amount),
        scriptPublicKey: { version: parseInt(o.spk.slice(0, 4), 16), script: o.spk.slice(4) },
        covenant: o.covenantId ? { authorizingInput: 0, covenantId: o.covenantId } : null,
      })),
      lockTime: '0', subnetworkId: '00'.repeat(20), gas: '0', payload: '',
    };
    const id = this.kob.prevOutput(tx, 0).transactionId;
    this.proofTxs.set(id, tx);
    return id;
  }

  /** The output a token UTXO of `tok` in `state` on a `value` KAS carrier is. */
  tokenOutput(tok, state, value) {
    return { amount: BigInt(value), spk: this.kob.tokenScriptPublicKey(tok.program, state), covenantId: tok.covenant_id };
  }

  /**
   * `GET /v1/txs/{txid}` as kobd answers it: `{ tx }`, or `{ code, message }` with `not_found`
   * (no output of it tracked), `spent` (every tracked output spent and final). The mock keeps every
   * transaction it knows, so it never answers `not_kept` on its own.
   */
  prevTxLookup(txid) {
    const tx = this.proofTxs.get(txid);
    const tracked = [];
    if (tx) for (let i = 0; i < tx.outputs.length; i++) {
      const u = this.utxos.get(outKey(txid, i));
      if (u && u.kind !== 'p2pk' && u.kind !== 'other') tracked.push(u);
    }
    if (!tx || tracked.length === 0) return { code: 'not_found', message: 'the index tracks no output of this transaction' };
    const final = (u) => u.spentBy && u.spentDaa !== undefined && this.daa() - u.spentDaa > this.settleDepthDaa;
    if (tracked.every(final)) return { code: 'spent', message: 'every tracked output of this transaction is spent and final' };
    return { tx };
  }

  addUtxo({ txid, index, amount, spk, covenantId = null, daa, kind = 'other' }) {
    // createdMs: wall time the node learned the output (the mock wallets' own node sees it `lag_ms`
    // later: server.mjs /mock/wallet-node)
    const u = { txid, index, amount: BigInt(amount), spk, covenantId, daa, kind, spentBy: null, orderCov: null, tokenRec: null, createdMs: Date.now() };
    const key = outKey(txid, index);
    this.utxos.set(key, u);
    let set = this.bySpk.get(spk);
    if (!set) this.bySpk.set(spk, (set = new Set()));
    set.add(key);
    return u;
  }

  spendUtxo(u, byTxid) {
    u.spentBy = byTxid;
    u.spentDaa = this.daa();
    if (u.tokenRec) {
      u.tokenRec.spent = true;
      u.tokenRec.spent_txid = byTxid;
    }
  }

  pkSpk(pubkey) {
    if (!HEX64.test(pubkey ?? '')) throw badRequest('pubkey must be 64 hex characters (x-only)');
    return p2pkSpk(pubkey);
  }

  addToken(t) {
    if (!HEX64.test(t.covenant_id)) throw badRequest('token covenant_id must be 64 hex characters');
    const program = t.program ?? 'KCC20Ref_8x8';
    const tpl = this.templates.get(program);
    if (!tpl || !tpl.tokenSlots) throw badRequest(`unknown token program ${program}`);
    const rec = {
      ticker: t.ticker,
      name: t.name ?? t.ticker,
      covenant_id: t.covenant_id,
      template_hash: t.template_hash ?? tpl.hash,
      extension_commitment: t.extension_commitment ?? null,
      decimals: t.decimals ?? null,
      // the token's standard scale (`10^decimals`, at most 10^9): an order is listed only at this
      // scale (`/v1/tokens` `scale`); a token without decimals (open list, no registry entry) has
      // none and its orders are listed whatever their scale
      scale: t.decimals == null ? null : 10 ** Math.min(Number(t.decimals), 9),
      // the scale seeded orders of a token WITHOUT decimals use (mock seeding only, not served)
      order_scale: t.order_scale ?? null,
      // price step of the seeded books, sompi per whole token (mock seeding only)
      tick: t.tick ?? null,
      program,
      // `GET /v1/tokens`: powers of the program template; the strict-list template id; the ticker
      // is '' for tokens outside the registry (the executor serves no per-token standing: KOB makes
      // no listing judgement)
      powers: t.powers ?? [],
      // like the executor: the id of the strict-list template of the program (null only when a test
      // says so: a program off the list)
      template_id: 'template_id' in t ? (t.template_id ?? null) : (TEMPLATE_ID_OF_PROGRAM[program] ?? null),
      family: t.family ?? 'kcc20',
      // a token the indexer tracks only as foreign strays: not listed by `/v1/tokens`
      hidden: !!t.hidden,
    };
    this.tokens.set(rec.covenant_id, rec);
    this.tokenEvents.push({
      token: rec.covenant_id,
      template_hash: rec.template_hash,
      extension_commitment: rec.extension_commitment,
      kind: 'seen',
      txid: syntheticId('token', rec.covenant_id),
      daa: this.daa(),
    });
    return rec;
  }

  tokenRef(ref) {
    const t = this.tokens.get(ref) ?? [...this.tokens.values()].find((x) => x.ticker === ref);
    if (!t) throw badRequest(`unknown token ${ref}`);
    return t;
  }

  /** Creates a token UTXO (KCC-20 state) with its on-chain output and indexer record. */
  addTokenUtxo({ txid, index, token, state, value, role, daa, seq }) {
    const tok = typeof token === 'string' ? this.tokenRef(token) : token;
    // the output may already exist (submitted tx): then only its role changes
    let utxo = this.utxos.get(outKey(txid, index));
    if (utxo) utxo.kind = 'token';
    else {
      const spk = this.kob.tokenScriptPublicKey(tok.program, state);
      utxo = this.addUtxo({ txid, index, amount: value, spk, covenantId: tok.covenant_id, daa, kind: 'token' });
    }
    const rec = {
      seq: ++this.tokenUtxoSeq,
      txid,
      index,
      token: tok.covenant_id,
      owner: state.owner,
      amount: BigInt(state.amount),
      value: BigInt(value),
      role,
      created_daa: daa,
      created_seq: seq,
      spent: false,
      spent_txid: null,
      state,
    };
    utxo.tokenRec = rec;
    this.tokenUtxos.push(rec);
    return rec;
  }

  tokenState(tok, owner, scheme, amount) {
    // KRON (46-byte state): id_type 2 = covenant id (custody), 3 = address presence (a key's
    // holdings)
    if (tok.family === 'kron') return { amount: String(amount), owner, id_type: scheme === 4 ? 2 : 3, is_minter: 0 };
    return {
      amount: String(amount),
      owner,
      owner_scheme: scheme,
      borrow_scheme: 0,
      borrow_guard: '0'.repeat(64),
      extension_commitment: tok.extension_commitment ?? '0'.repeat(64),
    };
  }

  liveTokenUtxos(owner, role) {
    return this.tokenUtxos.filter((t) => t.owner === owner && t.role === role && !t.spent);
  }

  // -----------------------------------------------------------------------------------------------
  // control: fund keys

  /** Gives a key KAS (one P2PK UTXO of `sompi`). */
  giveKas(pubkey, sompi) {
    const spk = this.pkSpk(pubkey);
    const txid = this.seedTx('kas', [{ amount: BigInt(sompi), spk }]);
    const u = this.addUtxo({ txid, index: 0, amount: BigInt(sompi), spk, daa: this.daa(), kind: 'p2pk' });
    this.blockSeq++;
    return { transactionId: txid, index: 0, amount: u.amount.toString() };
  }

  /** Gives a key one P2PK-owned token UTXO (`amount` base units, on a `carrier` KAS output). */
  giveTokens(pubkey, tokenRef, amount, carrier = DEFAULT_CARRIER, borrowScheme = 0, borrowGuard = null) {
    const tok = this.tokenRef(tokenRef);
    const seq = ++this.blockSeq;
    const state = { ...this.tokenState(tok, pubkey, 0, amount), ...(borrowScheme ? { borrow_scheme: borrowScheme, borrow_guard: borrowGuard ?? borrowGuardOf(borrowScheme, amount, seq) } : {}) };
    const txid = this.seedTx('tok', [this.tokenOutput(tok, state, carrier)]);
    const rec = this.addTokenUtxo({ txid, index: 0, token: tok, state, value: carrier, role: 'owned', daa: this.daa(), seq });
    return { transactionId: txid, index: 0, token: tok.covenant_id, amount: rec.amount.toString(), value: rec.value.toString() };
  }

  /**
   * A token UTXO sent to an order's covenant id from outside the protocol (owner scheme 4 without a
   * custody role): inert, never liquidity. `token` (optional): another token than the order's own,
   * a FOREIGN stray (matcher.md 1.2): a known token (ticker or covenant id), or a new covenant id
   * that is registered as an unlisted token (kept out of `/v1/tokens`) with `program` (default
   * KCC20Ref_8x8) and `ticker`.
   */
  seedStray(cov, amount, carrier = DEFAULT_CARRIER, token = null) {
    const o = this.orders.get(cov);
    if (!o) throw notFound('unknown covenant id');
    let tok;
    if (token && typeof token === 'object') {
      tok = this.tokens.get(token.covenant_id) ?? this.addToken({ covenant_id: token.covenant_id, ticker: token.ticker ?? `X${token.covenant_id.slice(0, 4).toUpperCase()}`, program: token.program, decimals: token.decimals ?? null, extension_commitment: token.extension_commitment ?? null, hidden: true });
    } else tok = this.tokenRef(token ?? o.token);
    const state = this.tokenState(tok, cov, 4, amount);
    const txid = this.seedTx('stray', [this.tokenOutput(tok, state, carrier)]);
    const seq = ++this.blockSeq;
    const rec = this.addTokenUtxo({ txid, index: 0, token: tok, state, value: carrier, role: 'stray', daa: this.daa(), seq });
    o.lastSeq = seq;
    this.emit({ orders: [cov], tokens: [o.token], fills: [], added: 1, reverted: 0 });
    return { transactionId: txid, index: 0, token: tok.covenant_id, amount: rec.amount.toString(), value: rec.value.toString() };
  }

  kasBalance(pubkey) {
    let sum = 0n;
    for (const k of this.bySpk.get(this.pkSpk(pubkey)) ?? []) {
      const u = this.utxos.get(k);
      if (!u.spentBy) sum += u.amount;
    }
    return sum;
  }

  tokenBalance(pubkey, tokenRef) {
    const tok = this.tokenRef(tokenRef);
    return this.tokenUtxos.filter((t) => t.token === tok.covenant_id && t.owner === pubkey && t.role === 'owned' && !t.spent).reduce((a, t) => a + t.amount, 0n);
  }

  // -----------------------------------------------------------------------------------------------
  // node API

  nodeInfo() {
    return {
      network: this.network,
      virtualDaaScore: String(this.daa()),
      serverVersion: 'kob-mock-node/1.0',
      daaRateMilli: this.daaPerSecond * 1000,
      unixSeconds: String(this.nowUnix()),
    };
  }

  utxosByAddresses(addresses) {
    if (!Array.isArray(addresses)) throw badRequest('addresses must be an array');
    const out = [];
    for (const address of addresses) {
      let spk;
      try {
        spk = spkOfAddress(address);
      } catch (e) {
        throw badRequest(String(e.message));
      }
      for (const k of this.bySpk.get(spk) ?? []) {
        const u = this.utxos.get(k);
        if (u.spentBy) continue;
        out.push({ address, transactionId: u.txid, index: u.index, amount: u.amount.toString(), scriptPublicKey: u.spk, blockDaaScore: String(u.daa), isCoinbase: false, covenantId: u.covenantId });
      }
    }
    return out;
  }

  // -----------------------------------------------------------------------------------------------
  // KCC-23 declarations

  /**
   * What the executor's indexer does (indexer::kcc23): a transaction whose payload is a KCC-23
   * declaration is a candidate preparation; a covenant output whose authorising input spends a
   * candidate gets a launch proof, kept only when kob-wasm verifies it for that covenant id.
   */
  captureDeclarations(tx) {
    const proofTx = (t) => ({
      version: t.version,
      inputs: t.inputs.map((i) => ({ transactionId: i.transactionId, index: i.index, sequence: String(i.sequence ?? '0') })),
      outputs: t.outputs.map((o) => ({
        value: String(o.value),
        scriptPublicKey: { version: parseInt(o.scriptPublicKey.slice(0, 4), 16), script: o.scriptPublicKey.slice(4) },
        covenant: o.covenant ? { authorizingInput: o.covenant.authorizingInput, covenantId: o.covenant.covenantId } : null,
      })),
      lockTime: String(t.lockTime ?? '0'),
      subnetworkId: t.subnetworkId,
      gas: String(t.gas ?? '0'),
      payload: t.payload ?? '',
    });
    const raw = this.kob.raw;
    if (typeof raw.kcc23Verify !== 'function') return;
    for (const o of tx.outputs) {
      const cov = o.covenant;
      if (!cov || this.declarations.has(cov.covenantId)) continue;
      const input = tx.inputs[cov.authorizingInput];
      const prep = input ? this.kcc23Candidates.get(input.transactionId) : null;
      if (!prep) continue;
      const proof = { format: 'kob-kcc23-proof/1', covenantId: cov.covenantId, preparation: prep, genesis: proofTx(tx) };
      try {
        raw.kcc23Verify(JSON.stringify(proof));
        this.declarations.set(cov.covenantId, proof);
      } catch {
        /* not a binding: no declaration */
      }
    }
    if (tx.version === 1 && typeof tx.payload === 'string' && tx.payload.startsWith('00')) {
      try {
        raw.kcc23Decode(tx.payload);
        this.kcc23Candidates.set(tx.id, proofTx(tx));
      } catch {
        /* not a declaration */
      }
    }
  }

  // -----------------------------------------------------------------------------------------------
  // submit

  /**
   * Consensus-style acceptance of a fully signed tx (kaspa safe JSON): every input known, unspent
   * and matching its embedded entry, then the whole tx through the script engine (`kob.validate`:
   * scripts with enforced budgets, storage mass, fee floor, block limits). On success spends /
   * creates UTXOs and updates the indexer view. Throws `Rejection` with the reason otherwise.
   */
  submit(tx) {
    const fail = (m) => {
      throw new Rejection(m);
    };
    if (this.failNext.remaining > 0) {
      this.failNext.remaining--;
      fail(this.failNext.message);
    }
    if (!tx || typeof tx !== 'object' || !Array.isArray(tx.inputs) || !Array.isArray(tx.outputs)) fail('malformed transaction');
    if (!HEX64.test(tx.id ?? '')) fail('malformed transaction id');
    if (this.txs.has(tx.id)) fail(`transaction ${tx.id} is already accepted`);
    if (tx.inputs.length === 0) fail('transaction has no inputs');
    const seen = new Set();
    const spent = [];
    let inSum = 0n;
    tx.inputs.forEach((input, i) => {
      const key = outKey(input.transactionId, input.index);
      if (seen.has(key)) fail(`input ${i}: outpoint ${key} is used twice`);
      seen.add(key);
      const u = this.utxos.get(key);
      if (!u) fail(`input ${i}: outpoint ${key} is not in the UTXO set`);
      if (u.spentBy) fail(`input ${i}: outpoint ${key} is already spent by ${u.spentBy} (double spend)`);
      const e = input.utxo;
      if (!e) fail(`input ${i}: the transaction carries no UTXO entry`);
      if (BigInt(e.amount) !== u.amount || e.scriptPublicKey !== u.spk || (e.covenantId ?? null) !== u.covenantId) {
        fail(`input ${i}: the embedded UTXO entry does not match the node's UTXO ${key}`);
      }
      if (!input.signatureScript) fail(`input ${i}: empty signature script`);
      inSum += u.amount;
      spent.push({ u, index: i, sigscript: input.signatureScript });
    });
    let outSum = 0n;
    for (const o of tx.outputs) outSum += BigInt(o.value);
    if (outSum > inSum) fail(`outputs (${outSum}) exceed inputs (${inSum})`);
    try {
      this.kob.validate({ tx, fee: ZERO_FEE });
    } catch (e) {
      fail(String(e?.message ?? e).replace(/^kob-wasm validate: /, ''));
    }
    return this.applyTx(tx, spent, inSum - outSum);
  }

  applyTx(tx, spent, fee) {
    const txid = tx.id;
    // the payer of its fills: the key of its first plain P2PK input (kobd `reads::payer_script`)
    this.txPayers ??= new Map();
    const payer = payerOfTx(tx);
    if (payer) this.txPayers.set(txid, payer);
    const daa = this.daa();
    const seq = ++this.blockSeq;
    this.txs.add(txid);
    // kept for `GET /v1/txs` only when its fields hash to its id, as kobd keeps it
    let proof = null;
    try {
      proof = proofTxOf(tx);
      if (this.kob.prevOutput(proof, 0).transactionId !== txid) proof = null;
    } catch {
      proof = null;
    }
    if (proof) {
      this.proofTxs.set(txid, proof);
      this.proofTxAt.set(txid, Date.now());
    } else this.proofTxsRefused++;
    for (const l of this.txListeners) l(tx, daa, this.nowMs());
    this.captureDeclarations(tx);

    // 1. inputs
    const spentOrders = [];
    const spentCovs = new Set();
    for (const s of spent) {
      const cov = s.u.orderCov;
      this.spendUtxo(s.u, txid);
      if (cov) {
        spentOrders.push({ cov, order: this.orders.get(cov), input: s.index, reveal: revealOf(s.sigscript), spk: s.u.spk });
        spentCovs.add(cov);
      }
    }

    // 2. outputs
    const outs = tx.outputs.map((o, j) => this.addUtxo({ txid, index: j, amount: BigInt(o.value), spk: o.scriptPublicKey, covenantId: o.covenant?.covenantId ?? null, daa, kind: o.covenant ? 'covenant' : 'p2pk' }));

    // 3. token outputs: states come from the leader input's signature script (this is how the real
    //    indexer learns them)
    const tokenMatches = new Map(); // output index -> Kcc20State
    const leaders = new Map();
    const used = new Set();
    // A token genesis has no leader: it names the states of its outputs in its payload (`KOBG`),
    // believed only where their P2SH is the output's script (the indexer does the same: record.rs
    // `genesis_leaders`), and the token is tracked from then on, listed or not. a genesis that
    // places a sell curve carries them in its KOB1 payload, as the optional GENESIS record (0x85,
    // the same KOBG bytes)
    const genesis = genesisStates(tx.payload) ?? genesisStates(this.genesisRecord(tx.payload));
    tx.outputs.forEach((o, j) => {
      if (!o.covenant) return;
      let tok = this.tokens.get(o.covenant.covenantId);
      if (!tok && !genesis) return;
      const auth = o.covenant.authorizingInput;
      if (!leaders.has(auth)) leaders.set(auth, leaderNextStates(tx.inputs[auth]?.signatureScript ?? '', this.transferTag));
      const states = leaders.get(auth) ?? genesis;
      if (!states) return;
      states.forEach((st, k) => {
        if (tokenMatches.has(j) || used.has(`${auth}:${k}`)) return;
        const programs = tok ? [tok.program, ...this.tokenPrograms.filter((p) => p !== tok.program)] : this.tokenPrograms;
        for (const p of programs) {
          let spk;
          try {
            spk = this.kob.tokenScriptPublicKey(p, st);
          } catch {
            continue;
          }
          if (spk === o.scriptPublicKey) {
            used.add(`${auth}:${k}`);
            tokenMatches.set(j, st);
            // a token only its holdings show: tracked, not listed (`/v1/tokens` names the tokens an
            // order placement named)
            tok ??= this.addToken({ covenant_id: o.covenant.covenantId, ticker: '', program: p, extension_commitment: st.extension_commitment, hidden: true });
            break;
          }
        }
      });
    });

    // 4. placement records -> new orders
    const created = new Set();
    const createdInfo = [];
    if (typeof tx.payload === 'string' && tx.payload.startsWith(KOB1)) {
      let recovered = [];
      try {
        recovered = this.kob.recoverOrders(tx);
      } catch (e) {
        this.rejects.push({ txid, reason: String(e?.message ?? e) });
      }
      for (const r of recovered) {
        if (this.orders.has(r.covenantId)) {
          this.rejects.push({ txid, reason: 'duplicate_covenant' });
          continue;
        }
        const u = outs[r.output];
        u.orderCov = r.covenantId;
        u.kind = 'order';
        if (r.custody && !tokenMatches.has(r.custody.output)) tokenMatches.set(r.custody.output, r.custody.state);
        if (r.prefund && !tokenMatches.has(r.prefund.output)) tokenMatches.set(r.prefund.output, r.prefund.state);
        this.registerOrder({ covenantId: r.covenantId, any: r.order, txid, out: r.output, value: BigInt(r.value), daa, seq, custodyState: r.custody?.state ?? null, deadline: r.deadline != null ? Number(r.deadline) : null, origin: 'chain', custodyToken: r.custody ? outs[r.custody.output]?.covenantId ?? null : null });
        created.add(r.covenantId);
        createdInfo.push({ covenantId: r.covenantId, kind: r.order.kind, output: r.output });
      }
    }

    // 4b. the exits a known batch creates (an if-done pair entry's fill): fresh covenants without a
    // placement record
    const pend = this.pending.get(txid) ?? null;
    for (const x of pend?.exits ?? []) {
      const u = outs[x.output];
      if (!u || this.orders.has(x.cov)) continue;
      u.orderCov = x.cov;
      u.kind = 'order';
      this.registerOrder({ covenantId: x.cov, any: x.any, txid, out: x.output, value: u.amount, daa, seq, custodyState: null, origin: 'chain', parent: x.parent });
      this.orders.get(x.parent)?.children.push(x.cov);
      created.add(x.cov);
      createdInfo.push({ covenantId: x.cov, kind: x.any.kind, output: x.output });
    }

    // 5. register token UTXOs (custody / stray / owned) now that the orders exist
    const tokenOutputs = [];
    for (const [j, st] of tokenMatches) {
      const tok = this.tokens.get(tx.outputs[j].covenant.covenantId);
      let role = 'owned';
      if (st.owner_scheme === 4) {
        if (!this.orders.has(st.owner)) role = null;
        else role = created.has(st.owner) || spentCovs.has(st.owner) ? 'custody' : 'stray';
      }
      if (role === null) continue; // owned by an order the mock does not know: not indexed (like the real indexer)
      const rec = this.addTokenUtxo({ txid, index: j, token: tok, state: st, value: BigInt(tx.outputs[j].value), role, daa, seq });
      tokenOutputs.push({ output: j, owner: st.owner, ownerScheme: st.owner_scheme, amount: st.amount, role: rec.role });
      if (role === 'stray') {
        this.orders.get(st.owner).lastSeq = seq;
      }
    }

    // 6. spends of tracked orders
    const closed = [];
    const touched = new Set(created);
    const fills = [];
    // in-place amends (AMEND records, plain asks and bids): the maker's cancel continues the
    // order's covenant id with the recorded state, verified by kob-wasm against the state the input
    // reveals (as the real indexer does); anything else continuing a cancel stays unproven
    let amends = [];
    if (typeof tx.payload === 'string' && tx.payload.startsWith(KOB1)) {
      try {
        amends = this.kob.recoverAmends(tx);
      } catch (e) {
        this.rejects.push({ txid, reason: `amend:${String(e?.message ?? e)}` });
      }
    }
    // sweeps in place (SWEEP records, payload.rs `verify_sweep`): the maker's cancel continues the
    // order under the SAME script; only strays move
    const sweepRecords = this.decodeRecords(tx.payload).filter((r) => r.type === 'sweep');
    for (const so of spentOrders) {
      const o = so.order;
      const entry = so.reveal ? this.entryName(o.state.kind, so.reveal.tag) : null;
      const cont = outs.find((u) => u.covenantId === so.cov);
      const sw = entry === 'cancel' && cont ? this.verifySweep(tx, sweepRecords, so, cont) : null;
      if (sw) {
        cont.orderCov = so.cov;
        cont.kind = 'order';
        o.current = { txid, index: cont.index, value: cont.amount };
        o.currentDaa = daa;
        o.lastSeq = seq;
        o.lastDaa = daa;
        this.pushEvent({ cov: so.cov, kind: 'sweep', seq, daa, txid, token: o.token, side: o.side, closes: false, detail: { input: so.input, output: cont.index, entry } });
        touched.add(so.cov);
        continue;
      }
      if (entry === 'cancel' && cont && sweepRecords.length) this.rejects.push({ txid, reason: 'sweep:record does not continue the same script' });
      // a spend of a batch the mock built itself: the new state (and the fill, arm or trail) is
      // known, as the real indexer splices it
      const known = pend?.orders.get(so.cov);
      if (known) {
        this.applyKnownSpend(o, so, known, { txid, daa, seq, cont, closed, fills });
        touched.add(so.cov);
        continue;
      }
      const claimed = entry === 'cancel' && cont && !known && String(o.state.state.mode ?? '0') === '1' && BigInt(o.state.state.bought ?? 0) > 0n
        ? { kind: o.state.kind, state: { ...o.state.state, bought: '0' } } : null;
      if (claimed && this.kob.scriptPublicKey(claimed) === cont.spk) {
        cont.orderCov = so.cov;
        cont.kind = 'order';
        const n = BigInt(o.state.state.bought);
        o.state = claimed;
        o.stateKnown = true;
        o.current = { txid, index: cont.index, value: cont.amount };
        o.currentDaa = daa;
        if (baseKind(claimed.kind) === 'KobBid') o.amountLeft = bidBuyingPower(this.kob, claimed, BigInt(cont.amount));
        o.lastSeq = seq;
        o.lastDaa = daa;
        this.pushEvent({ cov: so.cov, kind: 'claim', seq, daa, txid, token: o.token, side: o.side, amount: n, closes: false, detail: { input: so.input, entry } });
        touched.add(so.cov);
        continue;
      }
      const am = entry === 'cancel' && cont ? amends.find((a) => a.covenantId === so.cov && a.output === cont.index) : undefined;
      if (am) {
        const before = termsOf(o.state);
        cont.orderCov = so.cov;
        cont.kind = 'order';
        o.state = am.order;
        o.stateKnown = true;
        o.tif = termsOf(am.order).tif;
        o.current = { txid, index: cont.index, value: cont.amount };
        o.currentDaa = daa;
        if (am.deadline != null) o.deadline = Number(am.deadline);
        if (baseKind(am.order.kind) === 'KobBid') o.amountLeft = bidBuyingPower(this.kob, am.order, BigInt(cont.amount));
        o.lastSeq = seq;
        o.lastDaa = daa;
        const previous = { price: String(before.price), tip: String(before.tip ?? 0n), tif: String(before.tif), expiryDaa: String(before.expiryDaa), activeFrom: String(before.activeFrom ?? 0n) };
        this.pushEvent({ cov: so.cov, kind: 'amend', seq, daa, txid, token: o.token, side: o.side, closes: false, detail: { input: so.input, entry, previous } });
        touched.add(so.cov);
        continue;
      }
      // a fill the mock did not build (a wallet's direct take): the new state proven against the
      // continuation's script (processor.rs `derive_after`)
      const derived = (entry === 'fill' || entry === 'settle') && cont ? this.deriveFill(o, so, cont) : null;
      if (derived) {
        const { next, n } = derived;
        const t = termsOf(o.state);
        const curvePaid = o.state.kind === 'KobCurveAsk' ? this.kob.raw.curveProceeds(JSON.stringify(o.state), String(n)) : null;
        const price = curvePaid != null ? (BigInt(curvePaid) * t.scale) / n + t.tip : BigInt(auctionOf(o.state, o.currentDaa, daa)?.current_price ?? t.price);
        cont.orderCov = so.cov;
        cont.kind = 'order';
        o.state = next;
        o.stateKnown = true;
        o.current = { txid, index: cont.index, value: cont.amount };
        o.currentDaa = daa;
        const left = baseKind(next.kind) === 'KobBid' ? bidBuyingPower(this.kob, next, BigInt(cont.amount)) : next.state.amountLeft !== undefined ? BigInt(next.state.amountLeft) : o.amountLeft;
        if (o.amountExact || baseKind(next.kind) === 'KobBid') o.amountLeft = left;
        o.filledAmount += n;
        o.status = 'partial';
        o.lastSeq = seq;
        o.lastDaa = daa;
        const payout = o.side === 1 && outs[so.input] ? outs[so.input].amount.toString() : null;
        const ev = this.pushEvent({ cov: so.cov, kind: 'fill', seq, daa, txid, token: o.token, side: o.side, amount: n, price: price.toString(), payout, closes: false, detail: { input: so.input, entry } });
        fills.push(this.fillNotice(o, ev, txid, n, payout));
        touched.add(so.cov);
        continue;
      }
      const ioc = o.tif === 1n || o.tif === 2n;
      let kind = entry ?? 'unknown';
      let status;
      // `settle(0)` is the refund of a token-holding order (docs/spec/order-types.md): its first
      // argument, the fill amount `n`, is an 8-byte little-endian zero (build.rs `nb(0)`)
      const refundsAsSettle = entry === 'settle' && so.reveal.pushes.length >= 3 && so.reveal.pushes[0].length === 8 && so.reveal.pushes[0].every((b) => b === 0);
      if (entry === 'cancel') status = 'cancelled';
      else if (entry === 'refund' || refundsAsSettle) {
        if (refundsAsSettle) kind = 'refund';
        status = 'refunded';
        if (ioc) kind = 'kill';
      } else if (entry === 'fill' || entry === 'settle') {
        kind = 'fill';
        status = 'filled';
      } else status = 'closed';
      const closes = !cont;
      const token = o.token;
      const ev = this.pushEvent({ cov: so.cov, kind, seq, daa, txid, token, side: o.side, closes, detail: { input: so.input, entry, verified: false } });
      if (cont) {
        cont.orderCov = so.cov;
        cont.kind = 'order';
        o.current = { txid, index: cont.index, value: cont.amount };
        o.currentDaa = daa;
        o.stateKnown = false; // a continuation whose new state the mock cannot derive from the chain alone
      } else {
        o.status = status;
        o.current = null;
        closed.push({ covenantId: so.cov, entry: refundsAsSettle ? 'refund' : entry, status });
      }
      o.lastSeq = seq;
      o.lastDaa = daa;
      touched.add(so.cov);
      if (kind === 'fill') fills.push(this.fillNotice(o, ev, txid, 0, null));
    }

    const submission = {
      txid,
      daa,
      block_seq: seq,
      at: new Date(this.nowMs()).toISOString(),
      fee: fee.toString(),
      inputs: tx.inputs.length,
      outputs: tx.outputs.length,
      created: createdInfo,
      closed,
      token_outputs: tokenOutputs,
      spent: spent.map((s) => ({ outpoint: outKey(s.u.txid, s.u.index), kind: s.u.kind, covenantId: s.u.covenantId })),
      records: this.decodeRecords(tx.payload),
      tx,
    };
    this.submissions.push(submission);
    const tokens = new Set([...touched].flatMap((c) => (this.orders.get(c) ? bookTokens(this.orders.get(c)) : [])));
    this.emit({ orders: [...touched], tokens: [...tokens], fills, added: 1, reverted: 0 });
    return { transactionId: txid };
  }

  /**
   * The value (hex) of a KOB1 payload's GENESIS record (0x85): the token states of a genesis that
   * places a curve; null when there is none.
   */
  genesisRecord(payload) {
    if (typeof payload !== 'string' || !payload.startsWith(KOB1)) return null;
    const r = this.decodeRecords(payload).find((x) => x.type === 'unknown' && x.recordType === 0x85);
    return r ? r.value : null;
  }

  decodeRecords(payload) {
    if (!payload) return [];
    try {
      return this.kob.decodePayload(payload)?.records ?? [];
    } catch {
      return [];
    }
  }

  /**
   * The SWEEP record continuing order input `so` at `cont`, verified as the real indexer does
   * (payload.rs `verify_sweep`): the record names this output and input, the output carries the
   * SAME script as the spent order UTXO, it is bound to the order's covenant id from that input,
   * and no other input or output carries the id. Null when there is none or it does not verify (the
   * continuation then stays unproven).
   */
  verifySweep(tx, records, so, cont) {
    const rec = records.find((r) => r.output === cont.index && r.input === so.input);
    if (!rec) return null;
    const out = tx.outputs[cont.index];
    if (out.scriptPublicKey !== so.spk) return null;
    if (out.covenant?.authorizingInput !== so.input || out.covenant?.covenantId !== so.cov) return null;
    if (tx.outputs.filter((x) => x.covenant?.covenantId === so.cov).length !== 1) return null;
    if (tx.inputs.filter((x) => (x.utxo?.covenantId ?? null) === so.cov).length !== 1) return null;
    return rec;
  }

  /**
   * The state a fill of `n` (the reveal's first argument, 8 bytes sign-magnitude LE) leaves at
   * `cont`, or null: the unchanged state, `amountLeft - n` (a curve bound to its order's token) or
   * a Collected bid's `bought + n`, whichever script is the continuation's.
   */
  deriveFill(o, so, cont) {
    const p = so.reveal?.pushes?.[0];
    if (!p || p.length !== 8 || (p[7] & 0x80) !== 0) return null;
    const n = p.readBigUInt64LE(0);
    if (n <= 0n) return null;
    const any = o.state;
    const s = any.state;
    const cands = [any];
    if (s.amountLeft !== undefined && BigInt(s.amountLeft) > n) {
      const bind = any.kind === 'KobCurveAsk' && /^0{64}$/.test(s.tokenCovId) ? { tokenCovId: o.token } : {};
      cands.push({ kind: any.kind, state: { ...s, amountLeft: String(BigInt(s.amountLeft) - n), ...bind } });
    }
    if (s.bought !== undefined) cands.push({ kind: any.kind, state: { ...s, bought: String(BigInt(s.bought) + n) } });
    for (const next of cands) {
      try {
        if (this.kob.scriptPublicKey(next) === cont.spk) return { next, n };
      } catch {
        /* not a state kob-wasm accepts */
      }
    }
    return null;
  }

  entryName(kind, tagHex) {
    const entries = this.templates.get(kind)?.entries ?? {};
    return Object.keys(entries).find((n) => entries[n] === tagHex) ?? null;
  }

  /**
   * A spend of a batch the mock built itself (pair-fill.mjs): the order's new state is known (as
   * the real indexer splices it from the reveal), so the order row, its event (`fill` with the pair
   * fields and NO price for a pair order; `arm` / `trail` with the evidence; `rearm` on a merged
   * entry) and the `pair_fills` row follow from it.
   */
  applyKnownSpend(o, so, k, { txid, daa, seq, cont, closed, fills }) {
    const cov = so.cov;
    const pair = isPairKind(o.kind);
    if (cont && k.next) {
      cont.orderCov = cov;
      cont.kind = 'order';
      o.state = k.next;
      o.stateKnown = true;
      o.current = { txid, index: cont.index, value: cont.amount };
      o.currentDaa = daa;
      if (baseKind(o.kind) === 'KobBid') o.amountLeft = bidBuyingPower(this.kob, k.next, cont.amount);
      else if (k.next.state.amountLeft !== undefined) o.amountLeft = BigInt(k.next.state.amountLeft);
    } else if (cont) {
      cont.orderCov = cov;
      cont.kind = 'order';
      o.current = { txid, index: cont.index, value: cont.amount };
      o.currentDaa = daa;
      o.stateKnown = false;
    } else {
      o.status = k.kind === 'fill' ? 'filled' : 'closed';
      // closed: nothing is left to trade (an IOC's unfilled rest went back to its maker)
      if (o.amountLeft !== null) o.amountLeft = 0n;
      o.current = null;
      closed.push({ covenantId: cov, entry: k.entry, status: o.status });
    }
    o.lastSeq = seq;
    o.lastDaa = daa;
    if (k.kind === 'fill') {
      o.filledAmount += k.n;
      if (cont) o.status = 'partial';
      const detail = { input: so.input, entry: k.entry, simulated: true, ...(k.pair ? { pair: k.pair } : {}), ...(k.evidence ? { evidence: k.evidence } : {}), ...(k.exit ? { exit: k.exit } : {}) };
      // a pair fill is never a price: its event carries `price` null and
      // `detail.pair` (volume, counterparty, price_source none)
      const ev = this.pushEvent({ cov, kind: 'fill', seq, daa, txid, token: o.token, side: o.side, amount: k.n, price: pair ? null : (k.price === null ? null : k.price.toString()), closes: !cont, detail });
      fills.push(this.fillNotice(o, ev, txid, k.n, null));
      if (pair && k.pair) {
        this.pairFills.push({
          id: ++this.pairFillSeq, txid, ts: ev.ts, daa, order: cov, contract: o.kind, side: k.pair.side, base: k.pair.base, quote: k.pair.quote, amount_a: k.n,
          amount_b: k.pair.amount_b === null ? null : BigInt(k.pair.amount_b), price: k.pair.price === null ? null : BigInt(k.pair.price), a_scale: BigInt(k.pair.a_scale),
          tip_kas: k.pair.tip_kas === null ? null : BigInt(k.pair.tip_kas), counterparty: k.pair.counterparty,
        });
      }
    } else {
      this.pushEvent({ cov, kind: k.kind, seq, daa, txid, token: o.token, side: o.side, amount: k.kind === 'rearm' ? k.n : null, closes: !cont, detail: { input: so.input, entry: k.entry, simulated: true, ...(k.evidence ? { evidence: k.evidence } : {}), ...(k.trail ? { trail: k.trail } : {}) } });
    }
  }

  /**
   * The WebSocket `fill` notice (`FillNotice` of the indexer): integers are JSON numbers there
   * (`amount` base units, `price`, `payout`).
   */
  fillNotice(o, ev, txid, amount, payout) {
    const num = (v) => (v === null || v === undefined ? null : Number(v));
    return { order: o.covenantId, token: o.token, side: o.side, price: num(ev.price), amount: Number(amount || ev.amount || 0), payout: num(payout), txid, block: syntheticId('block', this.blockSeq), daa: ev.daa };
  }

  // -----------------------------------------------------------------------------------------------
  // orders

  /**
   * Registers an order the way the indexer does after recovering a placement record: the order row,
   * its `create` event and the token registry sighting. The order UTXO / custody UTXO themselves
   * are created by the caller.
   */
  registerOrder({ covenantId, any, txid, out, value, daa, seq, custodyState, deadline = null, origin = 'chain', parent = null, custodyToken = null }) {
    const info = KINDS[any.kind];
    const s = any.state;
    const t = termsOf(any);
    // a pair order: its token is A, its quote B (both must pass the listing rules; B's refusal is
    // `quote_<reason>`)
    const pt = pairTokensOf(any);
    // an unbound curve (made in its token's genesis) names no token: it is its custody's
    const tokenId = pt ? pt.a.covId : any.kind === 'KobCurveAsk' && /^0{64}$/.test(s.tokenCovId) && custodyToken ? custodyToken : s.tokenCovId;
    const tplHash = pt ? pt.a.tplHash : s.tokenTplHash;
    const tok = this.tokens.get(tokenId) ?? null;
    const listing = (tk, hash, scale) =>
      !tk ? 'token_not_allowlisted'
        : tk.template_hash && hash && tk.template_hash !== hash ? 'template_mismatch'
          : scale <= 0n ? 'bad_state:scale:not positive'
            // every listed order of a token quotes the same whole token (kobd tokens.rs
            // ListingRules)
            : tk.scale != null && scale !== BigInt(tk.scale) ? 'non_standard_scale' : null;
    let reason = listing(tok, tplHash, t.scale);
    if (!reason && pt) {
      const q = listing(this.tokens.get(pt.b.covId) ?? null, pt.b.tplHash, pt.b.scale);
      if (q) reason = `quote_${q}`;
    }
    // the order's value (ListingRules::evaluate): a plain ask / bid's amount at its quote rounded
    // down, a bid's escrow (the KAS of its output); the other kinds (conditional, if-done, pair)
    // are not measured here
    if (!reason && this.minOrderValue > 0n && !pt) {
      const base = baseKind(any.kind);
      const val = base === 'KobAsk' ? quoteOf(t.amountLeft, t.price, t.scale, 'down') : base === 'KobBid' ? BigInt(value) : null;
      if (val !== null && val < this.minOrderValue) reason = 'order_value_below_minimum';
    }
    const listed = reason === null;
    const ext = s.extensionCommitment ?? custodyState?.extension_commitment ?? (pt ? (pt.side === 1 ? null : pt.b.ext) : null) ?? tok?.extension_commitment ?? null;
    const o = {
      covenantId,
      kind: any.kind,
      state: any,
      stateKnown: true,
      side: sideOf(any),
      inBook: info.inBook,
      token: tokenId,
      quote: pt ? pt.b.covId : null,
      ext,
      tif: t.tif,
      genesis: { txid, out, seq, daa },
      status: 'open',
      // base units (bigint): filled so far, left (`amountLeft`; a bid's buying power, an upper
      // bound), at creation (null for a bid)
      filledAmount: 0n,
      amountLeft: t.amountLeft,
      amountExact: t.amountLeft !== null,
      initialAmount: t.amountLeft,
      current: { txid, index: out, value: BigInt(value) },
      currentDaa: daa,
      deadline,
      lastSeq: seq,
      lastDaa: daa,
      listed,
      unlistedReason: reason,
      // the executor's pre-simulation of the next fill failed (a frozen / blacklisted token state):
      // omitted from the book, flagged on the order
      possiblyFrozen: false,
      origin,
      parent,
      children: [],
    };
    if (baseKind(any.kind) === 'KobBid') {
      o.amountLeft = bidBuyingPower(this.kob, any, BigInt(value));
      o.amountExact = false;
    }
    this.orders.set(covenantId, o);
    this.pushEvent({
      cov: covenantId,
      kind: 'create',
      seq,
      daa,
      txid,
      token: o.token,
      side: o.side,
      amount: o.initialAmount,
      price: info.inBook ? t.price.toString() : null,
      detail: { contract: any.kind, parent, origin, deadline, booked: parent !== null, ...(pt ? { pair: { base: pt.a.covId, quote: pt.b.covId, side: pt.side === 1 ? 'ask' : 'bid' } } : {}) },
    });
    if (tok && !this.tokenEvents.some((e) => e.token === o.token && e.template_hash === tplHash && e.extension_commitment === ext)) {
      this.tokenEvents.push({ token: o.token, template_hash: tplHash ?? null, extension_commitment: ext, kind: 'seen', txid, daa });
    }
    return o;
  }

  /**
   * Seeds a complete, real order: order UTXO with the correct P2SH script for its state, plus the
   * custody token UTXO of ask kinds. `any` is a full `AnyState`; the maker can cancel it with the
   * matching secret key.
   */
  seedOrder(any, { value, custodyCarrier = DEFAULT_CARRIER, covenantId, deadline = null, parent = null, daa: at } = {}) {
    const info = KINDS[any.kind];
    if (!info) throw badRequest(`not an order kind: ${any.kind}`);
    const n = ++this.synth;
    const cov = covenantId ?? syntheticId('order-cov', n);
    // `daa`: an order placed earlier (it has rested: trigger evidence must have rested minRestDaa)
    const daa = at ?? this.daa();
    const seq = ++this.blockSeq;
    const val = BigInt(value ?? DEFAULT_CARRIER);
    const spk = this.kob.scriptPublicKey(any);
    // the custodies: an ask's token; a pair order's custodies of A and / or B (kob-wasm
    // `custodies`, record order)
    const parts = [];
    if (isPairKind(any.kind)) {
      const pt = pairTokensOf(any);
      for (const c of custodiesOf(this.kob, any)) {
        if (c.amount <= 0n) continue;
        const tok = this.tokens.get(c.token);
        if (!tok) throw badRequest('pair orders need known tokens');
        const ext = c.token === pt.a.covId ? (pt.a.family === 'kron' ? null : (pt.side === 1 && any.kind !== 'KobIfdPair' ? tok.extension_commitment : pt.a.ext)) : (pt.b.family === 'kron' ? null : (pt.side === 2 && any.kind !== 'KobIfdPair' ? tok.extension_commitment : pt.b.ext));
        parts.push({ tok, state: this.tokenState({ ...tok, extension_commitment: ext ?? tok.extension_commitment }, cov, 4, c.amount) });
      }
    } else if (info.side === 1) {
      const tok = this.tokens.get(any.state.tokenCovId);
      if (!tok) throw badRequest('ask orders need a known token');
      parts.push({ tok, state: this.tokenState(tok, cov, 4, custodyAmount(any)) });
    }
    // the order and its custodies are the outputs of one transaction
    const txid = this.seedTx('order-tx', [{ amount: val, spk, covenantId: cov }, ...parts.map((c) => this.tokenOutput(c.tok, c.state, custodyCarrier))]);
    const u = this.addUtxo({ txid, index: 0, amount: val, spk, covenantId: cov, daa, kind: 'order' });
    u.orderCov = cov;
    const o = this.registerOrder({ covenantId: cov, any, txid, out: 0, value: val, daa, seq, custodyState: parts[0]?.state ?? null, deadline, origin: 'seed', parent });
    parts.forEach((c, k) => this.addTokenUtxo({ txid, index: 1 + k, token: c.tok, state: c.state, value: custodyCarrier, role: 'custody', daa, seq }));
    this.emit({ orders: [cov], tokens: bookTokens(o), fills: [], added: 1, reverted: 0 });
    return o;
  }

  /**
   * An order placed by an older build under a RETIRED template of the cancel-only table (`retired`:
   * its hash, kob-wasm `retiredTemplates`): its UTXO at that template's script with its covenant
   * id, and the placement record the wallet of that build kept. The indexer here does not know it
   * (like an indexer that never recorded it: `/v1/orders/{id}` answers 404), so the wallet resolves
   * it from that record; its maker's cancel spends it like any covenant UTXO (validated in the
   * engine).
   */
  seedRetiredOrder(any, retired, { value } = {}) {
    if (!this.kob.retiredTemplates().some((r) => r.hash === retired && r.kind === any.kind)) throw badRequest(`${retired} is not a retired ${any.kind} template`);
    const n = ++this.synth;
    const cov = syntheticId('retired-cov', n);
    const val = BigInt(value ?? DEFAULT_CARRIER);
    const spk = this.kob.retiredScriptPublicKey(retired, any);
    const txid = this.seedTx('retired-tx', [{ amount: val, spk, covenantId: cov }]);
    this.addUtxo({ txid, index: 0, amount: val, spk, covenantId: cov, daa: this.daa(), kind: 'covenant' });
    const record = {
      version: 1, network: this.network, maker: any.state.maker, txid: null, output: null, covenantId: cov, kind: any.kind, templateHash: retired,
      state: this.kob.encodeState(any), amount: 'amountLeft' in any.state ? String(any.state.amountLeft) : null, custody: null, value: val.toString(),
      deadline: null, placedAtUnix: String(this.nowUnix()), placedAtDaa: String(this.daa()),
    };
    return { covenant_id: cov, txid, value: val.toString(), record };
  }

  /**
   * A finished order (filled or cancelled) with its events: history for the trades list. No UTXOs.
   * `genesisDaa` / `genesisTs` and a fill's `daa` / `ts` / `txid` override the defaults (market
   * history: explicit times, two orders filled in one transaction).
   */
  seedHistory(any, { status = 'filled', fills = [], agoDaa = 1000, genesisDaa, genesisTs } = {}) {
    const n = ++this.synth;
    const cov = syntheticId('hist-cov', n);
    const daa = genesisDaa ?? Math.max(1, this.daa() - agoDaa);
    const seq = ++this.blockSeq;
    const o = this.registerOrder({ covenantId: cov, any, txid: syntheticId('hist-tx', n), out: 0, value: DEFAULT_CARRIER, daa, seq, custodyState: null, origin: 'seed' });
    if (genesisTs !== undefined) this.events[this.events.length - 1].ts = genesisTs;
    let filled = 0n;
    const t = termsOf(any);
    fills.forEach((f, i) => {
      const amount = big(f.amount, 'fill amount');
      filled += amount;
      const last = i === fills.length - 1;
      const ev = this.pushEvent({
        cov,
        kind: 'fill',
        seq: ++this.blockSeq,
        daa: f.daa ?? daa + 10 * (i + 1),
        txid: f.txid ?? syntheticId('hist-fill', `${n}:${i}`),
        token: o.token,
        side: o.side,
        amount,
        price: String(f.price),
        // an ask's maker is paid ceil(n * (price - tip) / scale)
        payout: o.side === 1 ? String(quoteOf(amount, big(f.price, 'fill price') - t.tip, t.scale, 'up')) : null,
        closes: last && status === 'filled',
      });
      ev.ts = f.ts ?? this.nowMs() - agoDaa * 100 + 1000 * (i + 1);
    });
    o.status = status;
    o.filledAmount = filled;
    o.amountLeft = 0n;
    o.current = null;
    return o;
  }

  // -----------------------------------------------------------------------------------------------
  // control: simulate fills / arming

  /** Splits a stored order into what a fill needs (current UTXO, custody). */
  fillContext(cov) {
    const o = this.orders.get(cov);
    if (!o) throw notFound('unknown covenant id');
    if (o.status !== 'open' && o.status !== 'partial') throw badRequest(`order is ${o.status}, not open`);
    const cur = o.current && this.utxos.get(outKey(o.current.txid, o.current.index));
    if (!cur || cur.spentBy) throw badRequest('order has no live UTXO in the mock node');
    return { o, cur };
  }

  /**
   * Simulates a fill of `amount` base units (default: one whole token or the minimum fill if
   * larger, at most everything left) at `price` (sompi per whole token; default: the current
   * quote): performs the real transition (order UTXO -> continuation with the new state and script,
   * custody replaced, maker payout / delivery outputs), records the event and emits the WebSocket
   * frames. IFD entries also create their exit order as a child. Nothing is signed: the transition
   * is synthetic, but the amounts follow the covenants' quote rule (an ask's maker is paid `ceil(n
   * * (price - tip) / scale)`, a bid pays `floor(n * (price + tip) / scale)` and a continuing plain
   * bid consumes `ceil(n * (pMax + tip) / scale)` of its escrow; the fill must satisfy the order's
   * minimum fill, kob-wasm `fillOk`). A PAIR order is filled by a real batch instead (pair-fill.mjs
   * `simulatePairFill`: `via` inventory / netting / route, `leg`, evidence `mode`).
   */
  simulateFill(cov, opts = {}) {
    const { amount, price, taker } = opts;
    const { o, cur } = this.fillContext(cov);
    if (isPairKind(o.kind)) return simulatePairFill(this, cov, opts);
    const undo = { status: o.status, filledAmount: o.filledAmount, amountLeft: o.amountLeft, state: o.state };
    const any = o.state;
    const s = any.state;
    const t = termsOf(any);
    const kind = baseKind(any.kind);
    const left = t.amountLeft ?? o.amountLeft ?? 0n;
    // default: one whole token (`scale` base units), at least the minimum fill, at most everything
    // left
    const one = t.scale > t.minFill ? t.scale : t.minFill;
    const n = amount === undefined || amount === null ? (one < left ? one : left) : big(amount, 'amount');
    if (n <= 0n) throw badRequest('amount must be positive');
    if (n > left) throw badRequest(`only ${left} base units left`);
    if (!this.kob.raw.fillOk(JSON.stringify(any), String(n), String(cur.amount))) throw badRequest(`a fill of ${n} base units breaks the order's minimum fill (${t.minFill})`);
    const daa = this.daa();
    const nowQuote = auctionOf(any, o.currentDaa, daa)?.current_price;
    // a curve is paid level by level (kob-wasm `curveProceeds`, at most 8 levels); its fill price
    // is the mean level price
    const curvePaid = any.kind === 'KobCurveAsk' ? this.kob.raw.curveProceeds(JSON.stringify(any), String(n)) : null;
    if (any.kind === 'KobCurveAsk' && curvePaid == null) throw badRequest('a curve fill touches at most 8 levels');
    const p = price !== undefined ? big(price, 'price') : curvePaid != null ? (BigInt(curvePaid) * t.scale) / n + t.tip : BigInt(nowQuote ?? t.price);
    const seq = ++this.blockSeq;
    const tok = this.tokens.get(o.token);
    // The fill's outputs, in index order, each with what creates it once the transaction's id is
    // known, and the UTXOs it spends.
    const plan = [];
    const spends = [];
    const order = (amount, spk) => plan.push({ out: { amount, spk, covenantId: cov }, make: (txid, index) => (this.addUtxo({ txid, index, amount, spk, covenantId: cov, daa, kind: 'order' }).orderCov = cov) });
    const pay = (amount, pubkey) => {
      const spk = this.pkSpk(pubkey);
      plan.push({ out: { amount, spk }, make: (txid, index) => this.addUtxo({ txid, index, amount, spk, daa, kind: 'p2pk' }) });
    };
    const token = (state, value, role) => plan.push({ out: this.tokenOutput(tok, state, value), make: (txid, index) => this.addTokenUtxo({ txid, index, token: tok, state, value, role, daa, seq }) });
    const exit = (n, value, delivery) => {
      const x = this.exitOf(o, n, value, delivery);
      x.outputs.forEach((out, k) => plan.push({ out, make: k === 0 ? (txid, index) => x.make(txid, index, daa, seq) : () => undefined }));
      return x.cov;
    };
    const children = [];
    let payout = null;
    let newLeft;
    let newAny = null;
    let newValue = cur.amount;

    if (o.side === 1) {
      // ask kinds: custody shrinks, the maker is paid
      const custody = this.liveTokenUtxos(cov, 'custody')[0];
      if (!custody) throw badRequest('order has no live custody UTXO');
      newLeft = left - n;
      payout = curvePaid != null ? BigInt(curvePaid) : (quoteOf(n, p - t.tip > 0n ? p - t.tip : 0n, t.scale, 'up') ?? 0n);
      spends.push(this.utxos.get(outKey(custody.txid, custody.index)));
      let childValue = 0n;
      if (kind === 'KobIfdAsk') {
        // the exit's buy-back budget: its carrier and the prefund of n, ceil(n * prefund / scale)
        childValue = BigInt(s.exitCarrier) + quoteOf(n, s.prefund, t.scale, 'up');
        if (childValue > cur.amount) childValue = cur.amount;
      }
      newValue = cur.amount - childValue;
      if (newLeft > 0n) newAny = { kind: any.kind, state: { ...s, amountLeft: String(newLeft) } };
      spends.push(cur);
      if (newAny) {
        order(newValue, this.kob.scriptPublicKey(newAny));
        token(this.tokenState(tok, cov, 4, newLeft), custody.value, 'custody');
      } else {
        pay(newValue + custody.value, s.maker);
      }
      if (payout > 0n) pay(payout, s.maker);
      if (taker) token(this.tokenState(tok, taker, 0, n), custody.value, 'owned');
      if (kind === 'KobIfdAsk') {
        children.push(exit(n, childValue, null));
      }
    } else {
      // bid kinds: escrow shrinks, the maker receives tokens
      const spend = quoteOf(n, p + t.tip, t.scale, 'down');
      const delivery = BigInt(s.deliveryCarrier);
      const exitCarrier = kind === 'KobIfdBid' ? BigInt(s.exitCarrier) : 0n;
      let deliveryValue = delivery;
      // a Collected (mode 1) KCC-20 bid keeps what it bought in its bought-custody
      // (bid-delivery-spec §1, §4): the first fill funds its carrier
      const collects = any.kind === 'KobBid' && String(s.mode ?? '0') === '1';
      const priorBought = collects ? BigInt(s.bought ?? 0) : 0n;
      const priorCustody = collects && priorBought > 0n ? this.liveTokenUtxos(cov, 'bought')[0] ?? null : null;
      if (kind === 'KobBid') {
        // a plain bid consumes its budget ceil(n * (pMax + tip) / scale); the difference to what it
        // paid rides on the delivery
        const used = BigInt(this.kob.raw.bidUsed(JSON.stringify(any), String(n)));
        const rest = cur.amount - used;
        const cont = BigInt(s.tif) === 0n && this.kob.raw.bidCanContinue(JSON.stringify(any), String(rest));
        if (cont) {
          newValue = priorCustody ? rest : rest - delivery;
          deliveryValue = (priorCustody ? priorCustody.value : delivery) + used - spend;
          newAny = collects ? { kind: any.kind, state: { ...s, bought: String(priorBought + n) } } : any;
        } else newValue = cur.amount - spend - (priorCustody ? 0n : delivery);
        if (!cont && priorCustody) deliveryValue = priorCustody.value;
      } else {
        newValue = cur.amount - spend - delivery - exitCarrier;
        if (left - n > 0n) newAny = { kind: any.kind, state: { ...s, amountLeft: String(left - n) } };
      }
      if (newValue < 0n) throw badRequest('the bid escrow cannot pay for that fill');
      spends.push(cur);
      if (newAny) {
        order(newValue, this.kob.scriptPublicKey(newAny));
      } else if (newValue > 0n) {
        pay(newValue, s.maker);
      }
      if (priorCustody) spends.push(this.utxos.get(outKey(priorCustody.txid, priorCustody.index)));
      if (kind === 'KobIfdBid') {
        children.push(exit(n, exitCarrier, { carrier: delivery, amount: n }));
      } else if (collects && newAny) {
        token(this.tokenState(tok, cov, 4, priorBought + n), deliveryValue, 'bought');
      } else {
        // an ending Collected fill releases the whole bought-custody as one UTXO
        token(this.tokenState(tok, s.maker, 0, priorBought + n), deliveryValue, 'owned');
      }
      if (taker) pay(quoteOf(n, p, t.scale, 'down'), taker);
      newLeft = kind === 'KobBid' ? (newAny ? bidBuyingPower(this.kob, newAny, newValue) : 0n) : left - n;
    }
    // the fill's transaction: its id is that of its outputs
    const txid = this.seedTx('fill-tx', plan.map((x) => x.out));
    for (const u of spends) this.spendUtxo(u, txid);
    plan.forEach((x, index) => x.make(txid, index));

    o.filledAmount += n;
    o.amountLeft = o.amountExact || kind === 'KobBid' ? newLeft : o.amountLeft;
    o.lastSeq = seq;
    o.lastDaa = daa;
    const closes = !newAny;
    if (newAny) {
      o.state = newAny;
      o.status = 'partial';
      const cu = [...this.utxos.values()].find((u) => u.txid === txid && u.orderCov === cov);
      o.current = { txid, index: cu.index, value: cu.amount };
      o.currentDaa = daa;
    } else {
      o.status = 'filled';
      o.current = null;
    }
    const ev = this.pushEvent({ cov, kind: 'fill', seq, daa, txid, token: o.token, side: o.side, amount: n, price: p.toString(), payout: payout === null ? null : payout.toString(), closes, detail: { simulated: true, exit: children[0] ?? null } });
    if (!closes && children.length === 0) this.fillUndo.set(ev.id, undo);
    const notice = this.fillNotice(o, ev, txid, n, ev.payout);
    this.emit({ orders: [cov, ...children], tokens: bookTokens(o), fills: [notice], added: 1, reverted: 0 });
    return { transactionId: txid, covenant_id: cov, status: o.status, filled_amount: o.filledAmount.toString(), amount_left: o.amountLeft === null ? null : o.amountLeft.toString(), children, event_id: ev.id };
  }

  /**
   * The exit order an if-done entry spawns on a fill: its covenant id, its outputs (the order and,
   * for sells, its custody tokens next to it) and `make`, which creates them as outputs `index` on
   * of `txid` and registers the child.
   */
  exitOf(entry, n, value, delivery) {
    const es = entry.state.state;
    const exitBase = baseKind(entry.kind) === 'KobIfdBid' ? 'KobCondAsk' : 'KobCondBid';
    const exitKind = entry.kind.endsWith('Kron') ? exitBase + 'Kron' : exitBase;
    // a KCC-20 buy-first entry writes its own extensionCommitment behind the repeat fields of its
    // KobCondAsk exit
    const extTail = exitKind === 'KobCondAsk' ? '20' + es.extensionCommitment : '';
    const exit = this.kob.decodeState(exitKind, es.exitState + EXIT_TAIL[exitBase] + extTail);
    exit.state.amountLeft = String(n);
    const cov = syntheticId('exit-cov', ++this.synth);
    const spk = this.kob.scriptPublicKey(exit);
    const tok = this.tokens.get(entry.token);
    const custodyState = delivery ? this.tokenState(tok, cov, 4, delivery.amount) : null;
    const outputs = [{ amount: value, spk, covenantId: cov }, ...(custodyState ? [this.tokenOutput(tok, custodyState, delivery.carrier)] : [])];
    const make = (txid, index, daa, seq) => {
      this.addUtxo({ txid, index, amount: value, spk, covenantId: cov, daa, kind: 'order' }).orderCov = cov;
      if (custodyState) this.addTokenUtxo({ txid, index: index + 1, token: tok, state: custodyState, value: delivery.carrier, role: 'custody', daa, seq });
      this.registerOrder({ covenantId: cov, any: exit, txid, out: index, value, daa, seq, custodyState, origin: 'chain', parent: entry.covenantId });
      entry.children.push(cov);
    };
    return { cov, outputs, make };
  }

  /**
   * Arms a stop / stop-entry: performs the `armed` transition of the state (new UTXO, new script),
   * emits an `arm` event.
   */
  /**
   * Marks / unmarks an order as possibly frozen (the executor's pre-simulation of its next fill
   * failed).
   */
  setPossiblyFrozen(cov, frozen) {
    const o = this.orders.get(cov);
    if (!o) throw badRequest(`unknown order ${cov}`);
    o.possiblyFrozen = !!frozen;
    this.emit({ orders: [cov], tokens: [o.token], fills: [], added: 0, reverted: 0 });
    return { covenant_id: cov, possibly_frozen: o.possiblyFrozen };
  }

  armOrder(cov, opts = {}) {
    const { o, cur } = this.fillContext(cov);
    if (isPairKind(o.kind)) return simulatePairArm(this, cov, opts);
    const s = o.state.state;
    if (s.armed === undefined) throw badRequest(`${o.kind} has no armed state`);
    const daa = this.daa();
    if (BigInt(s.armed) !== 0n) throw badRequest('order is already armed');
    const isIfd = baseKind(o.kind) === 'KobIfdBid' || baseKind(o.kind) === 'KobIfdAsk';
    if (isIfd && BigInt(s.entryStop ?? 0) <= 0n) throw badRequest('the entry has no stop to arm');
    const armed = BigInt(s.bandDaa ?? 0) > 0n ? String(daa) : '1';
    const newAny = { kind: o.kind, state: { ...s, armed } };
    const spk = this.kob.scriptPublicKey(newAny);
    const txid = this.seedTx('arm-tx', [{ amount: cur.amount, spk, covenantId: cov }]);
    const seq = ++this.blockSeq;
    this.spendUtxo(cur, txid);
    const u = this.addUtxo({ txid, index: 0, amount: cur.amount, spk, covenantId: cov, daa, kind: 'order' });
    u.orderCov = cov;
    // an ask-side order keeps its custody UTXO untouched (arming does not move tokens)
    o.state = newAny;
    o.current = { txid, index: 0, value: cur.amount };
    o.currentDaa = daa;
    o.lastSeq = seq;
    o.lastDaa = daa;
    this.pushEvent({ cov, kind: 'arm', seq, daa, txid, token: o.token, side: o.side, detail: { simulated: true } });
    this.emit({ orders: [cov], tokens: [o.token], fills: [], added: 1, reverted: 0 });
    return { transactionId: txid, covenant_id: cov, armed };
  }

  reorg(blocks = 1) {
    this.emit({ orders: [], tokens: [], fills: [], added: blocks, reverted: blocks });
  }

  /**
   * A re-org that takes the LAST simulated fill of an order back out (the indexer's view of the
   * order: its fill event, amounts, status and state; the mock's UTXOs are not rolled back, so the
   * order should not be traded or cancelled afterwards). Only a partial fill of a plain order can
   * be undone (a fill that closed the order or spawned an exit cannot). Emits the order notice and
   * a `reorg` frame of `blocks` blocks.
   */
  revertLastFill(cov, blocks = 1) {
    const o = this.orders.get(cov);
    if (!o) throw notFound('unknown covenant id');
    let at = -1;
    for (let i = this.events.length - 1; i >= 0; i--) if (this.events[i].covenant_id === cov && this.events[i].kind === 'fill') { at = i; break; }
    const ev = at >= 0 ? this.events[at] : null;
    const undo = ev ? this.fillUndo.get(ev.id) : null;
    if (!ev || !undo) throw badRequest('the last fill of this order cannot be reverted (none, or it closed the order)');
    this.events.splice(at, 1);
    this.fillUndo.delete(ev.id);
    Object.assign(o, undo);
    this.emit({ orders: [cov], tokens: bookTokens(o), fills: [], added: blocks, reverted: blocks });
    return { covenant_id: cov, status: o.status, filled_amount: o.filledAmount.toString(), reverted_amount: ev.amount };
  }
}
