// Mock KOB indexer read API + mock Kaspa node in ONE process, with deterministic control endpoints
// for tests.
//   node mock/server.mjs [--port 8790] [--host 127.0.0.1] [--fund] [--no-seed] [--history] [--pair]
// Importable: `startMockServer({port}) -> {url, close, chain, ...}`. See e2e/README.md for the
// endpoint list.
import http from 'node:http';
import { once } from 'node:events';
import { readFileSync } from 'node:fs';
import { pathToFileURL } from 'node:url';
import { WebSocketServer } from 'ws';
import { MockChain, DEFAULT_CARRIER } from './chain.mjs';
import { loadKobMock } from './kob.mjs';
import { TEST_PUBKEYS } from './keys.mjs';
import { applyDefaultSeed, applySeed, buildOrderState, giveSpec, resolveKey, seedHistory, summary } from './seed.mjs';
import { ApiError, HEX64, Rejection, badRequest, notFound, sleep } from './util.mjs';
import * as V from './views.mjs';
import * as M from './market.mjs';
import * as P from './pairs.mjs';
import { BlockLog, placeReal, takeReal } from './blocks.mjs';
import { MockLogoVotes } from './logo-votes.mjs';

const CORS = {
  'access-control-allow-origin': '*',
  'access-control-allow-methods': 'GET, POST, OPTIONS',
  'access-control-allow-headers': 'content-type',
  'access-control-max-age': '600',
};
const registryPath = new URL('../../registry/tokens.example.json', import.meta.url);
const MAX_WS_MESSAGE = 4096;
const MAX_WS_SUBSCRIPTIONS = 64;

// ------------------------------------------------------------------------------------------------
// WebSocket protocol (api/ws.rs)

/** Canonical channel name, or throws with the indexer's error text. */
export function parseChannel(s) {
  const idErr = () => new Error(`invalid channel \`${s}\`: id must be 64 hex characters`);
  const i = s.indexOf(':');
  if (i < 0) {
    if (s === 'health' || s === 'reorg' || s === 'fills') return s;
    throw new Error(`unknown channel \`${s}\``);
  }
  const kind = s.slice(0, i);
  const id = s.slice(i + 1).toLowerCase();
  if (kind !== 'fills' && kind !== 'book' && kind !== 'order') throw new Error(`unknown channel \`${s}\``);
  if (!HEX64.test(id)) throw idErr();
  return `${kind}:${id}`;
}

/** Applies one client frame to a subscription set and returns the reply (`handle_op`). */
export function handleOp(text, subs) {
  let msg;
  try {
    msg = JSON.parse(text);
  } catch {
    return { type: 'error', data: { message: 'invalid json' } };
  }
  const names = Array.isArray(msg?.channels) ? msg.channels.filter((x) => typeof x === 'string') : [];
  switch (msg?.op) {
    case 'ping':
      return { type: 'pong' };
    case 'subscribe': {
      const errors = [];
      for (const n of names) {
        try {
          const c = parseChannel(n);
          if (!subs.has(c) && subs.size >= MAX_WS_SUBSCRIPTIONS) {
            errors.push(`subscription limit of ${MAX_WS_SUBSCRIPTIONS} reached`);
            break;
          }
          subs.add(c);
        } catch (e) {
          errors.push(e.message);
        }
      }
      return { type: 'subscribed', data: { channels: [...subs].sort(), errors } };
    }
    case 'unsubscribe':
      for (const n of names) {
        try {
          subs.delete(parseChannel(n));
        } catch {
          /* ignored, like the indexer */
        }
      }
      return { type: 'unsubscribed', data: { channels: [...subs].sort() } };
    default:
      return { type: 'error', data: { message: 'unknown op' } };
  }
}

/** The frames one committed batch produces for a set of subscriptions (`frames_for`). */
export function framesFor(ev, subs) {
  const out = [];
  for (const ch of [...subs].sort()) {
    if (ch === 'health') {
      out.push({ channel: ch, type: 'cursor', data: { cursor_hash: ev.cursorHash, cursor_daa: ev.cursorDaa, added_blocks: ev.added, reverted_blocks: ev.reverted } });
    } else if (ch === 'reorg') {
      if (ev.reverted > 0) out.push({ channel: ch, type: 'reorg', data: { reverted_blocks: ev.reverted, added_blocks: ev.added, cursor_daa: ev.cursorDaa } });
    } else if (ch === 'fills' || ch.startsWith('fills:')) {
      const t = ch === 'fills' ? null : ch.slice(6);
      for (const f of ev.fills) if (t === null || f.token === t) out.push({ channel: ch, type: 'fill', data: f });
    } else if (ch.startsWith('book:')) {
      const t = ch.slice(5);
      if (ev.tokens.includes(t)) out.push({ channel: ch, type: 'book', data: { token: t, cursor_daa: ev.cursorDaa } });
    } else if (ch.startsWith('order:')) {
      const c = ch.slice(6);
      if (ev.orders.includes(c)) out.push({ channel: ch, type: 'order', data: { covenant_id: c, cursor_daa: ev.cursorDaa } });
    }
  }
  return out;
}

// ------------------------------------------------------------------------------------------------
// server

async function readJson(req) {
  const chunks = [];
  for await (const c of req) chunks.push(c);
  if (chunks.length === 0) return {};
  try {
    return JSON.parse(Buffer.concat(chunks).toString('utf8'));
  } catch {
    throw badRequest('invalid JSON body');
  }
}

/**
 * The KAS/USD price the mock indexer serves (`GET /v1/price/kas-usd`, an opt-in route of kobd)
 * until `POST /mock/kas-price` changes it.
 */
export const DEFAULT_KAS_PRICE = Object.freeze({ usd: 0.03, source: 'coingecko' });

/**
 * The node's fee estimate the mock answers by default: a quiet network, every bucket at the relay
 * floor (100 sompi per gram: fees stay the minimum).
 */
export const DEFAULT_FEE_ESTIMATE = Object.freeze({ priority: 100, normal: 100, low: 100 });

/**
 * @param {{port?: number, host?: string, seed?: boolean, fund?: boolean, history?: boolean |
 * object, settleDepthDaa?: number, daaPerSecond?: number,
 *          startDaa?: number, network?: string, healthEveryMs?: number, log?: (line: string) =>
 *          void, feeEstimate?: {priority: number, normal: number, low: number} | null}} [opts]
 */
export async function startMockServer(opts = {}) {
  const { port = 8790, host = '127.0.0.1', seed = true, fund = false, history = false, pair = false, healthEveryMs = 15_000, log = () => {} } = opts;
  const kob = loadKobMock();
  const chain = new MockChain(kob, { network: opts.network, settleDepthDaa: opts.settleDepthDaa, daaPerSecond: opts.daaPerSecond, startDaa: opts.startDaa });
  // artificial latency of every API answer (`/mock/*` never waits): `latencyMs` plus a uniform
  // `jitterMs`, on every route or only the indexer's (`/v1/*`) `indexerDown`: every indexer route
  // (`/v1/*`, the WebSocket included) answers 503 while the node stays up (standalone mode)
  // mempoolMs: the node lists an output of a submitted transaction only this long after it took it
  // (a real node lists it once a block holds it)
  const ctl = { latencyMs: 0, jitterMs: 0, scope: 'all', indexerDown: false, mempoolMs: 0, pastMedianMs: null };
  // `GET /v1/txs`: codes forced over what the chain holds (`POST /mock/prev-txs`): `all` for every
  // id, `ids` per id; `calls` counts the requests of either route; `lagMs`: a transaction the chain
  // accepted is `not_found` for this long, as a real index learns it some seconds after the node
  const prevTxCtl = { all: null, ids: new Map(), calls: 0, lagMs: 0 };
  /** One id of `GET /v1/txs`: `{ tx }` or `{ code, message }`, as kobd answers it. */
  const prevTxOf = (id) => {
    const forced = prevTxCtl.ids.get(id) ?? prevTxCtl.all;
    if (forced) return { code: forced, message: `mock: ${forced}` };
    const at = chain.proofTxAt.get(id);
    if (prevTxCtl.lagMs > 0 && at !== undefined && Date.now() - at < prevTxCtl.lagMs) return { code: 'not_found', message: 'mock: the index has not learned this transaction yet' };
    return chain.prevTxLookup(id);
  };
  /**
   * transactions pushed to the mock wallets' own node (`/mock/wallet-node/push`): seen there at
   * once, whatever `lag_ms`
   */
  const walletPushed = new Set();
  // the node's blocks: one per accepted transaction (mock/blocks.mjs)
  const blockLog = new BlockLog();
  chain.txListeners.add((tx, daa, ts) => blockLog.record(tx, daa, ts));
  // `GET /node/fee-estimate` answers this (null: the route is missing, 404, as on a node without
  // getFeeEstimate)
  let feeEstimate = opts.feeEstimate === undefined ? { ...DEFAULT_FEE_ESTIMATE } : opts.feeEstimate;
  const sessions = new Set();
  // the KAS/USD price: `mode` ok | off (404, an indexer without `usd_price`) | down (503, no price
  // yet); `ageS`: how old its `at` is (0 = taken now); `reads` counts the reads
  let kasPrice = { ...DEFAULT_KAS_PRICE, mode: 'ok', ageS: 0, reads: 0 };
  // what `GET /v1/stats` serves of the executors' side (`POST /mock/activity-stats`; `/mock/reset`
  // restores the default)
  let activityKnobs = { ...M.DEFAULT_ACTIVITY_KNOBS };
  // the token-logo votes (mock/logo-votes.mjs): `POST /mock/logo-votes` sets a token's totals, `/mock/reset` clears them
  const logoVotes = new MockLogoVotes();

  const seedAll = (withSeed, withFund, withHistory = false, withPair = false) => {
    if (withSeed) applyDefaultSeed(chain);
    // opt-in token/token pair (EXKCC/EXUSD with resting pair orders of every kind and a KAS book
    // for EXUSD); never part of the default seed
    if (withPair && chain.tokens.size) P.seedPair(chain, withPair === true ? {} : withPair);
    if (withFund) fundDevKeys(chain);
    // opt-in market history (48 h of seeded trades) for charts in dev mode; never part of the
    // default seed the e2e specs count on
    if (withHistory) seedHistory(chain, withHistory === true ? {} : withHistory);
  };
  seedAll(seed, fund, history, pair);

  chain.listeners.add((ev) => {
    for (const s of sessions) {
      for (const f of framesFor(ev, s.subs)) send(s.ws, f);
    }
  });

  const send = (ws, obj) => {
    if (ws.readyState === 1) ws.send(JSON.stringify(obj));
  };

  const wss = new WebSocketServer({ noServer: true, maxPayload: MAX_WS_MESSAGE });
  wss.on('connection', (ws) => {
    const session = { ws, subs: new Set() };
    sessions.add(session);
    ws.on('message', (data) => send(ws, handleOp(data.toString('utf8'), session.subs)));
    ws.on('close', () => sessions.delete(session));
    ws.on('error', () => sessions.delete(session));
  });
  const healthTimer = setInterval(() => {
    const h = V.healthView(chain);
    for (const s of sessions) {
      if (s.subs.has('health')) send(s.ws, { channel: 'health', type: 'health', data: { state: h.state, cursor_daa: h.cursor_daa, node_daa: h.node_daa, lag_daa: h.lag_daa } });
    }
  }, healthEveryMs);
  healthTimer.unref();

  const server = http.createServer(async (req, res) => {
    const reply = (status, body) => {
      const text = JSON.stringify(body);
      res.writeHead(status, { ...CORS, 'content-type': 'application/json', 'content-length': Buffer.byteLength(text) });
      res.end(text);
    };
    if (req.method === 'OPTIONS') {
      res.writeHead(204, CORS);
      res.end();
      return;
    }
    const url = new URL(req.url ?? '/', 'http://mock');
    const path = url.pathname.replace(/\/+$/, '') || '/';
    const isNode = path.startsWith('/node/');
    try {
      // `all`: every answer; `indexer`: the indexer's only; `node`: the node's only (a node behind
      // a slow tunnel)
      const delayed = !path.startsWith('/mock/') && (ctl.scope === 'all' || (ctl.scope === 'indexer' && path.startsWith('/v1/')) || (ctl.scope === 'node' && isNode));
      if (delayed && ctl.latencyMs + ctl.jitterMs > 0) await sleep(ctl.latencyMs + Math.floor(Math.random() * ctl.jitterMs));
      const out = await route(req.method ?? 'GET', path, url.searchParams, req);
      reply(out.status ?? 200, out.body);
    } catch (e) {
      if (e instanceof Rejection) reply(400, { error: e.message });
      else if (e instanceof ApiError) reply(e.status, isNode ? { error: e.message } : { error: { code: e.code, message: e.message } });
      else {
        log(`internal error on ${req.method} ${path}: ${e?.stack ?? e}`);
        reply(500, isNode ? { error: String(e?.message ?? e) } : { error: { code: 'internal', message: String(e?.message ?? e) } });
      }
    }
  });
  server.on('upgrade', (req, socket, head) => {
    if (new URL(req.url ?? '/', 'http://mock').pathname !== '/v1/ws' || ctl.indexerDown) {
      socket.destroy();
      return;
    }
    wss.handleUpgrade(req, socket, head, (ws) => wss.emit('connection', ws, req));
  });

  const key = (v) => resolveKey(v);

  async function route(method, path, q, req) {
    const get = method === 'GET';
    const post = method === 'POST';
    const ok = (body) => ({ body });
    let m;
    if (ctl.indexerDown && path.startsWith('/v1/')) throw new ApiError(503, 'unavailable', 'mock: the indexer is down');
    // ---- indexer read API
    if (get && path === '/v1/health') return ok(V.healthView(chain));
    if (get && path === '/v1/health/ready') return V.readyView(chain);
    if (get && path === '/v1/tokens') return ok(V.tokensView(chain));
    // the token-logo blocklist of an executor with [logo_reports] enabled (docs/api.md 3.20):
    // nothing is hidden
    if (get && path === '/v1/logo-blocklist') return ok({ hidden: [], updated_ms: 0 });
    // the token-logo votes of an indexer with [logo_votes] enabled (docs/api-reference.md 3.19b)
    if (get && path === '/v1/logo-votes') return ok(logoVotes.body());
    if (post && path === '/v1/logo-votes') return ok(logoVotes.cast(await readJson(req)));
    // creator locks (docs/api-reference.md 3.24): a hint only, the web verifies each declaration
    // itself
    if (get && path === '/v1/creator-locks') {
      const items = [];
      for (const [id, proof] of chain.declarations) if (JSON.stringify(proof).includes('"lock"')) items.push({ covenant_id: id });
      return ok({ items });
    }
    if (get && (m = /^\/v1\/tokens\/([^/]+)\/declaration$/.exec(path))) {
      const id = V.parseHash('covenant_id', m[1]);
      const proof = chain.declarations.get(id);
      if (!proof) throw notFound('no KCC-23 declaration for this covenant id');
      return ok(proof);
    }
    if (get && (m = /^\/v1\/books\/([^/]+)$/.exec(path))) return ok(V.bookView(chain, m[1], q));
    if (get && path === '/v1/orders') return ok(V.ordersPage(chain, q));
    if (get && (m = /^\/v1\/orders\/([^/]+)$/.exec(path))) {
      const id = V.parseHash('covenant_id', m[1]);
      const o = chain.orders.get(id);
      if (!o) throw notFound('unknown covenant id');
      return ok(V.orderView(chain, o, V.ctxOf(chain), true));
    }
    if (get && (m = /^\/v1\/orders\/([^/]+)\/events$/.exec(path))) {
      const id = V.parseHash('covenant_id', m[1]);
      if (!chain.orders.has(id)) throw notFound('unknown covenant id');
      return ok(V.orderEventsPage(chain, id, q));
    }
    if (get && path === '/v1/fills') return ok(V.fillsPage(chain, q));
    if (get && path === '/v1/strays') return ok(V.straysView(chain, q));
    if (get && path === '/v1/token-events') return ok(V.tokenEventsView(chain, q));
    if (get && path === '/v1/token-utxos') return ok(V.tokenUtxosPage(chain, q));
    // the transactions that created tracked outputs (docs/api-reference.md 3.25)
    if (get && (m = /^\/v1\/txs\/([^/]+)$/.exec(path))) {
      prevTxCtl.calls++;
      const id = V.parseHash('txid', m[1]).toLowerCase();
      const r = prevTxOf(id);
      if (r.tx) return ok(r.tx);
      throw new ApiError(404, r.code === 'deferred' ? 'not_found' : r.code, r.message);
    }
    if (get && path === '/v1/txs') {
      prevTxCtl.calls++;
      const raw = q.get('ids') ?? '';
      if (!raw) throw badRequest('ids is required');
      const ids = [];
      for (const s of raw.split(',')) {
        const id = V.parseHash('each id', s).toLowerCase();
        if (!ids.includes(id)) ids.push(id);
        if (ids.length > 64) throw badRequest('at most 64 ids');
      }
      // once the answer holds 1 MiB, a further kept one is deferred (the first is always sent)
      const txs = {};
      const missing = {};
      let bytes = 0;
      for (const id of ids) {
        const r = prevTxOf(id);
        if (!r.tx) {
          missing[id] = { code: r.code, message: r.message };
          continue;
        }
        const size = JSON.stringify(r.tx).length / 2;
        if (bytes > 0 && bytes + size > 1024 * 1024) {
          missing[id] = { code: 'deferred', message: "past this answer's size: ask for it again" };
          continue;
        }
        bytes += size;
        txs[id] = r.tx;
      }
      return ok({ txs, missing });
    }
    // the KAS price in USD (docs/api-reference.md): kobd serves it with `[api] usd_price`; without
    // it the route is 404, before its first price 503
    if (get && path === '/v1/price/kas-usd') {
      kasPrice.reads += 1;
      if (kasPrice.mode === 'off') throw notFound('no such route');
      if (kasPrice.mode === 'down') throw new ApiError(503, 'price_unavailable', 'no KAS price yet');
      return ok({ usd: kasPrice.usd, at: Math.floor(Date.now() / 1000) - kasPrice.ageS, source: kasPrice.source });
    }
    // ---- market data: trades, candles, 24 h stats, depth
    if (get && (m = /^\/v1\/trades\/([^/]+)$/.exec(path))) return ok(M.tradesPage(chain, m[1], q));
    if (get && (m = /^\/v1\/candles\/([^/]+)$/.exec(path))) return ok(M.candlesView(chain, m[1], q));
    if (get && (m = /^\/v1\/quotes\/([^/]+)$/.exec(path))) return ok(M.quotesView(chain, m[1], q));
    if (get && path === '/v1/stats') return ok(M.activityView(chain, q, activityKnobs));
    if (get && (m = /^\/v1\/stats\/([^/]+)$/.exec(path))) return ok(M.statsView(chain, m[1]));
    if (get && (m = /^\/v1\/depth\/([^/]+)$/.exec(path))) return ok(M.depthView(chain, m[1], q));
    // ---- token/token pairs (pair orders): the pair book, the pair list, candles derived from the
    // two KAS series, pair fills (pairs.mjs)
    if (get && (m = /^\/v1\/pairs\/([^/]+)\/([^/]+)\/book$/.exec(path))) return ok(P.pairBookView(chain, m[1], m[2], q));
    if (get && (m = /^\/v1\/pairs\/([^/]+)\/([^/]+)\/candles$/.exec(path))) return ok(P.pairCandlesView(chain, m[1], m[2], q));
    if (get && (m = /^\/v1\/pairs\/([^/]+)\/([^/]+)\/fills$/.exec(path))) return ok(P.pairFillsView(chain, m[1], m[2], q));
    if (get && path === '/v1/pairs') return ok(P.pairsView(chain, q));

    // ---- token registry (the app's registryUrl points here in e2e runs)
    if (get && path === '/registry/tokens.json') return ok(JSON.parse(readFileSync(registryPath, 'utf8')));

    // ---- mock node
    if (get && path === '/node/info') {
      if (chain.health.state === 'node_unavailable') throw new ApiError(503, 'node_unavailable', 'mock: node unavailable');
      return ok({ ...chain.nodeInfo(), ...(ctl.pastMedianMs !== null ? { pastMedianTime: String(ctl.pastMedianMs) } : {}) });
    }
    // the node's getFeeEstimate (the wallet's fee policy reads it): DEFAULT_FEE_ESTIMATE until
    // `POST /mock/fee-estimate` { priority, normal, low } sets it; { off: true } removes the route
    // (a node without the method: the wallet pays the floor and says so); `/mock/reset` restores
    // the default
    if (get && path === '/node/fee-estimate') {
      if (!feeEstimate) throw notFound('no such route');
      return ok({ estimate: { priorityBucket: { feerate: feeEstimate.priority, estimatedSeconds: 1 }, normalBuckets: [{ feerate: feeEstimate.normal, estimatedSeconds: 30 }], lowBuckets: [{ feerate: feeEstimate.low, estimatedSeconds: 1800 }] } });
    }
    // the blocks after `after` (standalone mode follows them); the tip only without it
    if (get && path === '/node/blocks') {
      if (chain.health.state === 'node_unavailable') throw new ApiError(503, 'node_unavailable', 'mock: node unavailable');
      const after = q.get('after');
      return ok(blockLog.view(after === null ? null : Number(after)));
    }
    if (post && path === '/node/utxos') {
      const body = await readJson(req);
      const entries = chain.utxosByAddresses(body.addresses);
      if (ctl.mempoolMs <= 0) return ok({ entries });
      const now = Date.now();
      return ok({ entries: entries.filter((e) => !(chain.txs.has(e.transactionId) && now - (chain.utxos.get(`${e.transactionId}:${e.index}`)?.createdMs ?? 0) < ctl.mempoolMs)) });
    }
    if (post && path === '/node/submit') {
      const body = await readJson(req);
      return ok(chain.submit(body.transaction));
    }

    // ---- control API
    if (path.startsWith('/mock/')) return control(method, path, q, req);
    throw notFound('no such route');
  }

  async function control(method, path, q, req) {
    const get = method === 'GET';
    const post = method === 'POST';
    const ok = (body) => ({ body });
    const body = post ? await readJson(req) : {};
    if (post && path === '/mock/reset') {
      chain.reset();
      ctl.latencyMs = 0;
      ctl.jitterMs = 0;
      ctl.scope = 'all';
      ctl.indexerDown = false;
      ctl.mempoolMs = 0;
      ctl.pastMedianMs = null;
      prevTxCtl.all = null;
      prevTxCtl.ids.clear();
      prevTxCtl.calls = 0;
      prevTxCtl.lagMs = 0;
      walletPushed.clear();
      blockLog.reset();
      feeEstimate = { ...DEFAULT_FEE_ESTIMATE };
      kasPrice = { ...DEFAULT_KAS_PRICE, mode: 'ok', ageS: 0, reads: 0 };
      activityKnobs = { ...M.DEFAULT_ACTIVITY_KNOBS };
      logoVotes.reset();
      seedAll(body.seed !== false, body.fund === true, body.history ?? false, body.pair ?? false);
      return ok(summary(chain));
    }
    // the executor's minimum order value (sompi, 0 = off): orders registered from now on that are
    // worth less are indexed with `listed: false, unlisted_reason: "order_value_below_minimum"`, as
    // the real executor does with its `min_order_value_sompi` (default 1 KAS); `/mock/reset` turns
    // it off again
    if (post && path === '/mock/min-order-value') {
      let n;
      try {
        n = body.sompi === undefined || body.sompi === null ? 0n : BigInt(body.sompi);
      } catch {
        throw badRequest('sompi must be an integer');
      }
      if (n < 0n) throw badRequest('sompi must be non-negative');
      chain.minOrderValue = n;
      return ok({ min_order_value_sompi: n.toString() });
    }
    // the indexer goes down (or comes back) while the node stays up: `{ down: true | false }`
    if (post && path === '/mock/indexer') {
      ctl.indexerDown = body.down !== false;
      if (ctl.indexerDown) {
        for (const s of sessions) s.ws.terminate();
        sessions.clear();
      }
      return ok({ down: ctl.indexerDown });
    }
    // an order placed with a real transaction (a block the node announces): { key, side: 'ask' |
    // 'bid', price, amount, token? }
    // `GET /v1/txs` answers `code` (`not_found`, `not_kept`, `spent`, `deferred`) for `txids`, or
    // for every id without them; `code: null` answers from the chain again. `lagMs` alone sets the
    // index lag and leaves the codes. GET reads the knobs and how many requests the routes had.
    if (post && path === '/mock/prev-txs') {
      if (body.lagMs !== undefined) {
        if (!Number.isSafeInteger(body.lagMs) || body.lagMs < 0) throw badRequest('lagMs must be a non-negative integer');
        prevTxCtl.lagMs = body.lagMs;
        if (body.code === undefined && body.txids === undefined) return ok({ all: prevTxCtl.all, ids: Object.fromEntries(prevTxCtl.ids), calls: prevTxCtl.calls, lagMs: prevTxCtl.lagMs });
      }
      const code = body.code ?? null;
      if (code !== null && !['not_found', 'not_kept', 'spent', 'deferred'].includes(code)) throw badRequest('code must be not_found, not_kept, spent, deferred or null');
      const ids = Array.isArray(body.txids) ? body.txids : null;
      if (ids) for (const id of ids) {
        if (!HEX64.test(id ?? '')) throw badRequest('each txid must be 64 hex characters');
        if (code) prevTxCtl.ids.set(id.toLowerCase(), code);
        else prevTxCtl.ids.delete(id.toLowerCase());
      }
      else prevTxCtl.all = code;
      return ok({ all: prevTxCtl.all, ids: Object.fromEntries(prevTxCtl.ids), calls: prevTxCtl.calls });
    }
    if (get && path === '/mock/prev-txs') return ok({ all: prevTxCtl.all, ids: Object.fromEntries(prevTxCtl.ids), calls: prevTxCtl.calls, lagMs: prevTxCtl.lagMs, kept: chain.proofTxs.size, refused: chain.proofTxsRefused });
    if (post && path === '/mock/logo-votes') return ok(logoVotes.seed(body));
    if (get && path === '/mock/logo-votes') return ok({ votes: logoVotes.votes });
    if (post && path === '/mock/place') return ok(placeReal(chain, body));
    // a plain ask or bid filled by a real batch of the mock's filler: { covenant_id, amount? }
    if (post && path === '/mock/take') {
      if (!HEX64.test(body.covenant_id ?? '')) throw badRequest('covenant_id must be 64 hex characters');
      return ok(takeReal(chain, body.covenant_id, body.amount));
    }
    // the KAS price the indexer serves: `{ usd?, source?, ageS?, mode?: 'ok' | 'off' | 'down' }` (a
    // field left out is kept); GET reads it with the number of reads so far
    if (get && path === '/mock/kas-price') return ok(kasPrice);
    if (post && path === '/mock/kas-price') {
      if (body.usd !== undefined) {
        if (typeof body.usd !== 'number' || !(body.usd > 0)) throw badRequest('usd must be a positive number');
        kasPrice.usd = body.usd;
      }
      if (body.source !== undefined) kasPrice.source = String(body.source);
      if (body.ageS !== undefined) kasPrice.ageS = Math.max(0, Math.floor(Number(body.ageS)) || 0);
      if (body.mode !== undefined) {
        if (!['ok', 'off', 'down'].includes(body.mode)) throw badRequest('mode must be ok, off or down');
        kasPrice.mode = body.mode;
      }
      return ok(kasPrice);
    }
    // the executors' side of `GET /v1/stats`: `{ legacy?, incomeUnknownTxs?, minerFeeUnknownTxs?,
    // negativeIncome? }` (a field left out is kept): `legacy` serves an older indexer without the
    // new fields, the unknown counts are the transactions it could not price, `negativeIncome`
    // negates the income
    if (post && path === '/mock/activity-stats') {
      for (const k of ['incomeUnknownTxs', 'minerFeeUnknownTxs']) {
        if (body[k] === undefined) continue;
        if (!Number.isSafeInteger(body[k]) || body[k] < 0) throw badRequest(`${k} must be a non-negative integer`);
        activityKnobs[k] = body[k];
      }
      for (const k of ['legacy', 'negativeIncome']) if (body[k] !== undefined) activityKnobs[k] = body[k] === true;
      return ok(activityKnobs);
    }
    if (post && path === '/mock/fee-estimate') {
      feeEstimate = body.off ? null : { priority: Number(body.priority ?? 100), normal: Number(body.normal ?? 100), low: Number(body.low ?? 100) };
      return ok({ feeEstimate });
    }
    if (post && path === '/mock/seed') {
      const out = applySeed(chain, body);
      return ok(body.pair ? { ...out, pair: P.seedPair(chain, body.pair === true ? {} : body.pair) } : out);
    }
    if (post && path === '/mock/retired-order') {
      // a plain bid of the first token placed by an older build under a retired template (`label`,
      // e.g. "KobBid b995661f"): only its maker's cancel can spend it
      const r = chain.kob.retiredTemplates().find((x) => x.label === (body.label ?? 'KobBid b995661f'));
      if (!r) throw badRequest(`no retired template ${body.label}`);
      const any = buildOrderState(chain, { side: 'bid', maker: body.maker ?? 'alice', price: body.price, amount: body.amount });
      return ok(chain.seedRetiredOrder(any, r.hash, { value: body.value ?? '1000000000' }));
    }
    if (post && path === '/mock/utxo') {
      const spec = { ...body };
      if (spec.token !== undefined && spec.amount !== undefined) spec.tokens = [{ token: spec.token, amount: spec.amount, count: spec.count, carrier: spec.carrier }];
      return ok(giveSpec(chain, spec));
    }
    if (post && path === '/mock/fill') {
      if (!HEX64.test(body.covenant_id ?? '')) throw badRequest('covenant_id must be 64 hex characters');
      // `amount`: base units (default: one whole token or the minimum fill if larger, at most
      // everything left); `price`: sompi per whole token. A pair order is filled by a real batch:
      // `via` inventory | netting | route, `against` (netting), `leg` (a conditional), `mode`
      // (evidence 0 | 1)
      return ok(chain.simulateFill(body.covenant_id, {
        amount: body.amount, price: body.price, taker: body.taker ? key(body.taker) : undefined, via: body.via, against: body.against, leg: body.leg, mode: body.mode, merge: body.merge,
      }));
    }
    if (post && path === '/mock/stray') {
      if (!HEX64.test(body.covenant_id ?? '')) throw badRequest('covenant_id must be 64 hex characters');
      // `token` (optional): a FOREIGN stray of another token: a known ticker / covenant id, or a
      // new covenant id (registered unlisted, `program`, `ticker`)
      let token = body.token ?? null;
      if (typeof token === 'string' && HEX64.test(token) && !chain.tokens.has(token)) token = { covenant_id: token, program: body.program, ticker: body.ticker, decimals: body.decimals };
      if (token && typeof token === 'object' && !HEX64.test(token.covenant_id ?? '')) throw badRequest('token.covenant_id must be 64 hex characters');
      return ok(chain.seedStray(body.covenant_id, BigInt(body.amount), body.carrier === undefined ? undefined : BigInt(body.carrier), token));
    }
    if (post && path === '/mock/arm') {
      if (!HEX64.test(body.covenant_id ?? '')) throw badRequest('covenant_id must be 64 hex characters');
      // a pair stop: `mode` 0 (two KAS-book fills) or 1 (a resting pair order, default) of
      // evidence, in a real update batch
      return ok(chain.armOrder(body.covenant_id, { mode: body.mode }));
    }
    if (post && path === '/mock/trail') {
      if (!HEX64.test(body.covenant_id ?? '')) throw badRequest('covenant_id must be 64 hex characters');
      // a pair trailing stop ratchets one step on evidence beyond its stop (`mode` as /mock/arm)
      return ok(chain.armOrder(body.covenant_id, { mode: body.mode, trail: true }));
    }
    if (post && path === '/mock/frozen') {
      if (!HEX64.test(body.covenant_id ?? '')) throw badRequest('covenant_id must be 64 hex characters');
      return ok(chain.setPossiblyFrozen(body.covenant_id, body.frozen !== false));
    }
    // `{ hold_ms }`: the node's UTXO lists leave out an output of a submitted transaction for its
    // first `hold_ms` (still in the mempool); the node still takes a transaction that spends it, as
    // a real node does
    if (post && path === '/mock/node-mempool') {
      ctl.mempoolMs = Math.max(0, Number(body.hold_ms ?? 0) || 0);
      return ok({ hold_ms: ctl.mempoolMs });
    }
    if (post && path === '/mock/advance-daa') {
      const n = body.daa !== undefined ? Number(body.daa) : body.seconds !== undefined ? Number(body.seconds) * 10 : NaN;
      return ok({ daa: chain.advanceDaa(n) });
    }
    // the mock wallets' OWN node (src/testing/mock-wallets.ts): what a wallet that looks its inputs
    // up before signing (KasWare 0.11.5) sees. `{ outpoints: [{ transactionId, index }], lag_ms }`
    // -> `{ entries: [{ transactionId, index, state }] }`, state `unspent` | `spent` | `unknown` |
    // `unseen` (an output of a submitted transaction younger than `lag_ms`: not relayed to the
    // wallet's node yet, unless its transaction was pushed to it)
    if (post && path === '/mock/wallet-node/outpoints') {
      const lag = Math.max(0, Number(body.lag_ms ?? 0) || 0);
      const list = Array.isArray(body.outpoints) ? body.outpoints : [];
      const entries = list.map((o) => {
        const u = chain.utxos.get(`${o?.transactionId}:${o?.index}`);
        // the lag is a relay delay: it applies to outputs of transactions submitted to the node,
        // not to seeded coins (older than any lag)
        const relayed = chain.txs.has(u?.txid);
        const state = !u ? 'unknown' : u.spentBy ? 'spent' : lag > 0 && relayed && !walletPushed.has(u.txid) && Date.now() - (u.createdMs ?? 0) < lag ? 'unseen' : 'unspent';
        return { transactionId: o?.transactionId, index: o?.index, state };
      });
      return ok({ entries });
    }
    // KasWare `pushTx`: the wallet's node takes a signed transaction (`{ transaction }`); one the
    // node does not have yet is submitted (a refusal is the node's 400), one it has is only marked
    // as seen by the wallet's node
    if (post && path === '/mock/wallet-node/push') {
      const tx = body.transaction;
      if (!tx || typeof tx !== 'object' || !HEX64.test(tx.id ?? '')) throw badRequest('transaction must be a transaction object with an id');
      if (!chain.txs.has(tx.id)) chain.submit(tx);
      walletPushed.add(tx.id);
      return ok({ transactionId: tx.id });
    }
    // the node's past median time (unix ms) in /node/info, which a creator lock's unlock is checked
    // against: { ms } sets it, { ms: null } removes it
    if (post && path === '/mock/median') {
      ctl.pastMedianMs = body.ms === null || body.ms === undefined ? null : Number(body.ms);
      return ok({ ms: ctl.pastMedianMs });
    }
    if (post && path === '/mock/fail-next-submit') {
      chain.failNext = { remaining: Number(body.count ?? 1), message: String(body.message ?? 'mock: injected submit failure') };
      return ok({ remaining: chain.failNext.remaining });
    }
    if (post && path === '/mock/latency') {
      ctl.latencyMs = Math.max(0, Number(body.ms ?? 0));
      ctl.jitterMs = Math.max(0, Number(body.jitter_ms ?? 0));
      ctl.scope = body.scope === 'indexer' || body.scope === 'node' ? body.scope : 'all';
      return ok({ ms: ctl.latencyMs, jitter_ms: ctl.jitterMs, scope: ctl.scope });
    }
    if (post && path === '/mock/health') {
      chain.health = {
        state: String(body.state ?? 'following'),
        lagDaa: Number(body.lag_daa ?? 0),
        // optional: a store that began late (book_complete false, history_from_daa) and a build
        // with another payload version
        ...(body.book_complete === undefined ? {} : { bookComplete: !!body.book_complete }),
        ...(body.history_from_daa === undefined ? {} : { historyFromDaa: Number(body.history_from_daa) }),
        ...(body.payload_version === undefined ? {} : { payloadVersion: Number(body.payload_version) }),
      };
      chain.emit({ orders: [], tokens: [], fills: [], added: 0, reverted: 0 });
      return ok(V.healthView(chain));
    }
    if (post && path === '/mock/reorg') {
      chain.reorg(Number(body.blocks ?? 1));
      return ok({ reverted: Number(body.blocks ?? 1) });
    }
    if (post && path === '/mock/revert-fill') {
      if (!HEX64.test(body.covenant_id ?? '')) throw badRequest('covenant_id must be 64 hex characters');
      return ok(chain.revertLastFill(body.covenant_id, Number(body.blocks ?? 1)));
    }
    if (post && path === '/mock/resync') {
      for (const s of sessions) send(s.ws, { type: 'resync', data: { missed_events: Number(body.missed ?? 1) } });
      return ok({ sessions: sessions.size });
    }
    if (post && path === '/mock/ws-close') {
      const n = sessions.size;
      for (const s of sessions) s.ws.terminate();
      sessions.clear();
      return ok({ closed: n });
    }
    if (get && path === '/mock/submitted') {
      const full = q.get('full') !== '0';
      return ok({ items: chain.submissions.map((s) => (full ? s : { ...s, tx: undefined })) });
    }
    // the indexer view of an order whatever the indexer's state (`/mock/indexer` down included)
    if (get && path === '/mock/order') {
      const o = chain.orders.get(String(q.get('id') ?? '').toLowerCase());
      if (!o) throw notFound('unknown covenant id');
      return ok(V.orderView(chain, o, V.ctxOf(chain), true));
    }
    if (get && path === '/mock/state') {
      return ok({ ...summary(chain), unix: chain.nowUnix(), ws_clients: sessions.size, latency_ms: ctl.latencyMs, health: chain.health, rejects: chain.rejects });
    }
    if (get && path === '/mock/balance') {
      const pk = key(q.get('key') ?? q.get('pubkey'));
      const tokens = {};
      for (const t of chain.tokens.values()) tokens[t.ticker] = chain.tokenBalance(pk, t.covenant_id).toString();
      return ok({ pubkey: pk, kas: chain.kasBalance(pk).toString(), tokens });
    }
    throw notFound('no such mock route');
  }

  server.listen(port, host);
  await once(server, 'listening');
  const addr = server.address();
  const actualPort = typeof addr === 'object' && addr ? addr.port : port;
  const url = `http://${host}:${actualPort}`;

  return {
    url,
    port: actualPort,
    chain,
    /** live state (alias of `chain`, kept for callers that want the brief's name) */
    state: chain,
    wsClients: () => sessions.size,
    async close() {
      clearInterval(healthTimer);
      for (const s of sessions) s.ws.terminate();
      wss.close();
      server.closeAllConnections?.();
      await new Promise((r) => server.close(() => r(undefined)));
    },
  };
}

/**
 * Dev convenience (`--fund`): alice and bob get 1000 KAS and 100 whole tokens of the first token
 * each (two UTXOs of 50).
 */
export function fundDevKeys(chain) {
  const first = [...chain.tokens.keys()][0];
  for (const name of ['alice', 'bob']) {
    giveSpec(chain, { key: name, kas: 500_00000000n, count: 2 });
    if (first) giveSpec(chain, { key: name, tokens: [{ token: first, amount: 50n * BigInt(chain.tokens.get(first).scale ?? 100_000_000), count: 2 }] });
  }
}

// ------------------------------------------------------------------------------------------------
// CLI

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const args = process.argv.slice(2);
  const arg = (name, dflt) => {
    const i = args.indexOf(name);
    return i >= 0 ? args[i + 1] : dflt;
  };
  const srv = await startMockServer({
    port: Number(arg('--port', process.env.MOCK_PORT ?? 8790)),
    host: arg('--host', '127.0.0.1'),
    seed: !args.includes('--no-seed'),
    fund: args.includes('--fund'),
    history: args.includes('--history'),
    pair: args.includes('--pair'),
    log: (l) => console.error(l),
  });
  console.log(`kob mock server (indexer + node) listening on ${srv.url}`);
  console.log(`  indexer REST  ${srv.url}/v1/health   WebSocket ${srv.url.replace('http', 'ws')}/v1/ws`);
  console.log(`  mock node     ${srv.url}/node/info   control ${srv.url}/mock/state`);
  console.log(`  test keys (x-only pubkeys): ${Object.entries(TEST_PUBKEYS).map(([k, v]) => `${k}=${v}`).join(' ')}`);
  console.log(`  default carrier ${DEFAULT_CARRIER} sompi`);
  const stop = () => srv.close().then(() => process.exit(0));
  process.on('SIGINT', stop);
  process.on('SIGTERM', stop);
}
