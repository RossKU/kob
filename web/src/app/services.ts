// Composition root. It builds every service the UI needs from an `AppConfig`. The UI never
// constructs data-layer objects itself. It receives `Services` through the Preact context in
// app/context.tsx, so tests can substitute any part.
import { indexerKey, type AppConfig } from '../config';
import { createFeeService, type FeeService } from '../kob/fee-policy';
import { FEE_FLOOR_OK } from '../kob/decode';
import type { WalletId } from '../wallet/types';
import { HttpIndexer, IndexerFeed, type IndexerApi } from '../data/indexer';
import { IndexerFailover, failoverIndexer, pinnedIndexer } from '../data/indexer-failover';
import { loadKaspaSdk, spkStringToAddress, type KaspaSdk } from '../data/kaspa-sdk';
import { ENTER_CHECK_FAILOVER_MS, StandaloneController, modeIndexer, standaloneUnavailable } from '../data/standalone';
import type { NodeApi } from '../data/node';
import { createNode, publicNodePicker } from '../data/node-factory';
import { TokenTracker } from '../data/token-tracker';
import { createUtxoService, type UtxoService } from '../data/utxos';
import { parseRegistry, type TokenRegistry } from '../kob/registry';
import type { KobWasm } from '../kob/wasm';
import { loadKob } from '../kob/wasm.browser';

/** Everything the UI reads from the data layer. */
export interface Services {
  config: AppConfig;
  kob: KobWasm;
  sdk: KaspaSdk;
  node: NodeApi;
  /**
   * Null when `config.indexerUrl` is empty, and then the market and order views degrade to
   * node-only features. With `extraIndexerUrls` this is the active indexer: the primary while it
   * is healthy, else a healthy backup (see `failover`). One call goes to one indexer.
   */
  indexer: IndexerApi | null;
  feed: IndexerFeed | null;
  /** An empty registry, with no tokens, when loading failed (see `registryError`). */
  registry: TokenRegistry;
  registryError: string | null;
  /**
   * The indexers that key facts are cross-checked against. While the primary is active these are
   * the further indexers (config `extraIndexerUrls`). On a backup they are the other backups and
   * the primary while it answers. Empty means a single indexer, unverified. With failover this is
   * a getter, so read it when it is used.
   */
  verifiers: { label: string; api: IndexerApi }[];
  /**
   * The failover between the primary indexer and the further ones. Null for a single indexer, or
   * one given by the caller.
   */
  failover: IndexerFailover | null;
  /**
   * `indexer` as it is now, not the proxy. A read of several parts that must come from one
   * indexer pins it first.
   */
  pinnedIndexer(): IndexerApi | null;
  utxos: UtxoService;
  tracker: TokenTracker;
  /** The fee policy (from `config.fees`) and the oracle that reads the node's fee estimate. */
  fees: FeeService;
  /**
   * Standalone mode (data/standalone.ts) builds the market from the node's blocks while the
   * indexer cannot be used, or always (`config.standalone`). While it is active, `indexer` answers
   * from it. Null when the node cannot follow blocks or the caller supplied its own indexer.
   */
  standalone?: StandaloneController | null;
}

/** Parts a caller may supply instead of the ones `createServices` builds, mostly for tests. */
export interface CreateServicesOverrides {
  kob?: KobWasm;
  sdk?: KaspaSdk;
  node?: NodeApi;
  indexer?: IndexerApi | null;
  feed?: IndexerFeed | null;
  verifiers?: { label: string; api: IndexerApi }[];
  fees?: FeeService;
  fetch?: typeof fetch;
  standalone?: StandaloneController | null;
}

async function loadRegistry(
  config: AppConfig,
  kob: KobWasm,
  fetchFn: typeof fetch,
): Promise<{ registry: TokenRegistry; error: string | null }> {
  const empty = (network: string): TokenRegistry => ({ network, templates: [], templateChecks: [], tokens: [], byCovenantId: new Map() });
  try {
    const res = await fetchFn(config.registryUrl, { cache: 'no-cache' });
    if (!res.ok) throw new Error(`HTTP ${res.status}`);
    return { registry: parseRegistry(await res.text(), { kob, network: config.network }), error: null };
  } catch (e) {
    return { registry: empty(config.network), error: e instanceof Error ? e.message : String(e) };
  }
}

/**
 * The fee policy of `config.fees` and, when it is dynamic, an oracle over the node's
 * `getFeeEstimate`. A node without it answers null, and then the floor applies.
 */
export function feeServiceFor(config: Pick<AppConfig, 'fees'>, node: Pick<NodeApi, 'getFeeEstimate'>): FeeService {
  return createFeeService(config.fees, node);
}

/**
 * The most a wallet signs as one transaction's fee in sompi, or null for no limit of its own.
 *
 * The private-key signer frame decodes without the app's fee policy, so it refuses a fee above
 * `FEE_FLOOR_OK` (0.1 KAS) that is more than 1% of the KAS the transaction moves (kob/decode.ts).
 * Plans for it are capped there (`FeeService.signerCap`, `withSignerCap`), so the total-cap
 * rebuild lowers the rate of any transaction that would pay more. Extension wallets have no limit
 * of their own.
 */
export const signerFeeCapOf = (id: WalletId | null | undefined): bigint | null => (id === 'local-key' ? FEE_FLOOR_OK : null);

/** The further indexers that are not the primary one under another spelling (`indexerKey`). */
export function independentIndexers(config: Pick<AppConfig, 'indexerUrl' | 'extraIndexerUrls'>): string[] {
  const primary = config.indexerUrl ? indexerKey(config.indexerUrl) : null;
  return config.extraIndexerUrls.filter((u) => indexerKey(u) !== primary);
}

/** The indexer of an app without one, when Settings turn standalone mode on. Reads all say so. */
function noIndexer(): IndexerApi {
  return new Proxy({} as IndexerApi, {
    get: () => async () => {
      throw standaloneUnavailable('no indexer is configured: this');
    },
  });
}

/**
 * Loads kob-wasm and the kaspa SDK, connects the node and reads the registry. The node connects
 * lazily, so a failing node does not block the UI.
 */
export async function createServices(config: AppConfig, o: CreateServicesOverrides = {}): Promise<Services> {
  const fetchFn = o.fetch ?? ((...a: Parameters<typeof fetch>) => fetch(...a));
  // Without a node URL, the resolvers are asked for a public node while the wasm modules load.
  if (!o.node && config.nodeUrl.trim() === '') void publicNodePicker().pick(config.network);
  const [kob, sdk] = await Promise.all([
    o.kob ? Promise.resolve(o.kob) : loadKob(),
    o.sdk ? Promise.resolve(o.sdk) : loadKaspaSdk({ exposeForTests: config.features.test }),
  ]);
  // The offline mock node, an http(s) node URL, only in a test build or on the vite dev server.
  const node = o.node ?? createNode({ network: config.network, nodeUrl: config.nodeUrl, allowMock: config.features.test || import.meta.env.DEV === true }, sdk);
  // The primary indexer in another spelling (case, default port, trailing slash) is not an
  // independent verifier.
  const extras = independentIndexers(config);
  // Failover (data/indexer-failover.ts) applies only to the indexers the configuration names. A
  // caller that supplies its own indexer, feed or verifiers keeps them.
  const withFailover = !!config.indexerUrl && extras.length > 0 && o.indexer === undefined && o.feed === undefined && o.verifiers === undefined;
  const primaryApi: IndexerApi | null = config.indexerUrl ? new HttpIndexer({ baseUrl: config.indexerUrl }) : null;
  const extraApis = extras.map((u) => ({ label: u, api: new HttpIndexer({ baseUrl: u }) as IndexerApi }));
  let indexer: IndexerApi | null = o.indexer !== undefined ? o.indexer : primaryApi;
  const feed = o.feed !== undefined ? o.feed : config.indexerUrl ? new IndexerFeed({ url: config.indexerUrl }) : null;
  let failover: IndexerFailover | null = null;
  const verifiers: { label: string; api: IndexerApi }[] = o.verifiers ?? extraApis;
  let verifiersOf = (): { label: string; api: IndexerApi }[] => verifiers;
  let pinned = (): IndexerApi | null => indexer;
  if (withFailover && primaryApi && feed) {
    const apis = [primaryApi, ...extraApis.map((e) => e.api)];
    const labels = [config.indexerUrl, ...extraApis.map((e) => e.label)];
    const f = new IndexerFailover({ members: labels.map((label, i) => ({ label, api: apis[i]! })), network: config.network });
    failover = f;
    indexer = failoverIndexer(f, apis);
    pinned = () => pinnedIndexer(f, apis);
    // The feed follows the active indexer. Its first open there is a reconnect with a resync, so
    // every live view reads again.
    f.subscribe((st) => feed.retarget(labels[st.active]!));
    // One array per set of verifiers, so a view's dependency list sees a change only when the set
    // changes.
    let cache: { key: string; list: { label: string; api: IndexerApi }[] } = { key: '', list: [] };
    verifiersOf = () => {
      const idx = f.state.verifiers;
      const key = idx.join(',');
      if (cache.key !== key || cache.list.length !== idx.length) cache = { key, list: idx.map((i) => ({ label: labels[i]!, api: apis[i]! })) };
      return cache.list;
    };
  }
  const { registry, error } = await loadRegistry(config, kob, fetchFn);
  const utxos = createUtxoService({ node, sdk, network: config.network });
  // Standalone mode over the configured indexer, or over none, in which case it applies only when
  // it is switched on in Settings.
  let standalone: StandaloneController | null = null;
  if (o.standalone !== undefined) standalone = o.standalone;
  else if (o.indexer === undefined && typeof node.subscribeBlocks === 'function' && (indexer || config.standalone.manual)) {
    standalone = new StandaloneController({
      kob, node, network: config.network, prefs: config.standalone, ...(failover ? { enterCheckMs: ENTER_CHECK_FAILOVER_MS, fastFallback: false } : {}),
      toAddress: (spk) => spkStringToAddress(sdk, spk, config.network),
      indexer: indexer ?? { health: async () => Promise.reject(standaloneUnavailable('no indexer is configured: this')) },
      registry: (token) => {
        const t = registry.byCovenantId.get(token);
        if (!t) return null;
        let scale: bigint | null = null;
        try {
          scale = kob.defaultScale(t.decimals);
        } catch {
          scale = null;
        }
        return { templateHash: t.templateHash, extensionCommitment: t.extensionCommitment, scale };
      },
    });
  }
  if (standalone) {
    const sa = standalone;
    indexer = modeIndexer(indexer ?? noIndexer(), sa);
    const inner = pinned;
    pinned = () => (sa.state.active ? sa.indexer : inner());
    const baseVerifiers = verifiersOf;
    // The book is the node's, so no indexer is asked to cross-check it. One shared empty list
    // means a view's dependency list sees no change.
    const none: { label: string; api: IndexerApi }[] = [];
    verifiersOf = () => (sa.state.active ? none : baseVerifiers());
    // Switched on in Settings: no indexer connection for the market, the feed included.
    const quiet = () => {
      if (sa.manual) feed?.close();
    };
    quiet();
    sa.subscribe(quiet);
  }
  const tracker = new TokenTracker({ kob, node, sdk, network: config.network, indexer });
  return {
    config, kob, sdk, node, indexer, feed, registry, registryError: error,
    get verifiers() {
      return verifiersOf();
    },
    failover, pinnedIndexer: pinned, utxos, tracker, fees: o.fees ?? feeServiceFor(config, node), standalone,
  };
}
