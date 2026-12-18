// Application configuration. The layers are applied in this order, and a later one wins:
// 1. Defaults: mainnet, no indexer, the SDK public Resolver node, the bundled registry and Kastle
//    off.
// 2. `./config.json`, optional and fetched next to the app. A failure is ignored.
// 3. `window.__KOB_CONFIG__`, injected by tests or the hosting page.
// 4. localStorage `kob.settings`, from the Settings screen.
// 5. The URL query `?indexer=&node=&network=&kastle=1`. It applies only when the merged config so
//    far has `allowQueryOverrides: true`. The default is false, so a link cannot silently repoint
//    the app at another indexer or node.
//
// The deployment layers (2 and 3) can also give each network its own servers (`networks`). They
// can choose the default network by host name (`hostNetworks`, see `deploymentNetwork`). The
// network in force is the first of these that is set:
// - A link, when allowed.
// - A stored setting.
// - `hostNetworks[location.hostname]`.
// - The deployment's `network`.
// - Mainnet.
//
// They can also close the app on some host names (`landingOnlyHosts`, see `landingOnly`): such a
// host shows only the landing page, on every route.
//
// `features.test` can only come from layer 3. It exposes the SDK to the test-only mock wallets, so
// a link, a file next to the app or a stored setting must never be able to switch it.
//
// `mergeConfig` is pure. `loadConfig` reads the environment through injectable dependencies, so
// the pure part has no DOM access.
import { normalizeNetwork } from './data/kaspa-sdk';
import { DEFAULT_FEES, FEE_MAX_KAS_MAX, FEE_MAX_RATE_MAX, FEE_MAX_RATE_MIN, parseMaxFeeKas, parseMaxRate, type FeeSettings } from './kob/fee-policy';

export type NetworkName = 'mainnet' | 'testnet-10';

export interface AppConfig {
  network: NetworkName;
  /**
   * REST and WebSocket base of the indexer, e.g. `https://kob.example/`. '' means no indexer, so
   * orders and the book are unavailable.
   */
  indexerUrl: string;
  /**
   * Further indexers against which the key facts of a token are cross-checked: its powers, market
   * price scale and best prices. They come from config.json or `__KOB_CONFIG__`, or from a stored
   * setting, which the bell then names on every page. A link must not add verifiers. Empty means a
   * single indexer, unverified.
   */
  extraIndexerUrls: string[];
  /**
   * wRPC (`ws://` or `wss://`) node. '' means a public node the SDK's resolvers name
   * (data/public-node.ts). A mock-server base (`http://` or `https://`) is for test and dev builds
   * only.
   */
  nodeUrl: string;
  /** Token registry JSON: a relative path (bundled) or an http(s) URL. */
  registryUrl: string;
  /**
   * `priorityFee`: pay the storage-inclusive fee instead of the node's relay floor (default off).
   */
  features: { kastle: boolean; test: boolean; priorityFee: boolean };
  /**
   * Dynamic priority fee (kob/fee-policy.ts). The rate each transaction pays comes from the node's
   * fee estimate and the urgency of the action, instead of the relay floor. `dynamic: false` means
   * always the floor. `maxRate` is the highest rate in sompi per gram (floor 100). `maxFeeKas` is
   * the most one transaction pays in total, in KAS, and 0 means no total cap.
   */
  fees: FeeSettings;
  /** Honour `?indexer=&node=...` (default false). */
  allowQueryOverrides: boolean;
  /**
   * Tokens that stand for a fiat currency (`{ "<covenant id>": "USD" }`). The first registry token
   * marked `USD` is the app's USD reference, for example the TN10 soak's TUSD, which tracks 1 USD
   * worth of KAS. It only sets the landing screen, and the market of that token opens as TUSD/KAS
   * like every other market. No ticker is ever renamed and there are no USD-only views. It comes
   * from config.json or `__KOB_CONFIG__` only, because a link or a stored setting must not mark a
   * token as a dollar. Empty means every market is TOKEN/KAS.
   */
  quoteTokens: Record<string, QuoteCurrency>;
  /**
   * The landing screen, for an empty hash. The values are:
   * - `landing`, the default. It is the landing page in src/ui/landing, which says what KOB is and
   *   has its own nav and an "Open the app" button to `#/market`. A visitor arriving from outside
   *   sees it.
   * - `auto`. It opens the market of the USD token, <ticker>/KAS, when a USD reference token is
   *   configured. Otherwise it opens the market of the first tradable registry token, and
   *   otherwise the market list.
   * - `list`.
   * - `kas-usd`, the market of the USD token.
   * - `usd:<covenant id>`, the pair page `<id>/<USD token>`.
   * - `market:<covenant id>`, the market page of that token.
   *
   * The market list stays at `#/market`, which the header navigation reaches.
   */
  home: HomeSetting;
  /**
   * Block explorer base URL for transaction links (recent trades, My orders). It is
   * `https://tn10.kaspa.stream` on testnet-10 and `https://kaspa.stream` on mainnet (see
   * `explorerTxUrl`). '' means that default for `network`. It comes from config.json or
   * `__KOB_CONFIG__` only, because a link or a stored setting must not repoint the links.
   */
  explorerUrl: string;
  /**
   * Where the market list gets token names and icons from (data/kascov.ts). It is the base of a
   * kascov.io-shaped data set, read as `<tokenNamesUrl>/<network>/tokens.json`. That file holds
   * the ticker, name and image hash that the creators claim, and KOB keeps no token list of its
   * own. https only. '' turns the feature off, so no request is made and the list is what the
   * registry and the indexer give. The default is `https://kascov.io/data`. It comes from
   * config.json or `__KOB_CONFIG__` only, because a link or a stored setting must not repoint it
   * (docs/ops/web-hosting.md).
   */
  tokenNamesUrl: string;
  /**
   * How far, in basis points, the start of a market or close order may be on the costly side of an
   * independent reference before the order cannot be placed. The start is the best price of the
   * indexer book. The reference is another indexer's best price (`extraIndexerUrls`). The range is
   * 10 to 5000 and the default is 1000, which is 10 %. It comes from config.json or
   * `__KOB_CONFIG__` only, because a link or a stored setting must not loosen it.
   */
  marketStartToleranceBps: number;
  /**
   * The token-logo blocklist the app reads (data/logo-blocklist.ts). `GET <logoBlocklistUrl>`
   * returns `{hidden: [covenant ids]}`, and a report is posted to the `logo-reports` route beside
   * it. '' is the default and means `<indexerUrl>/v1/logo-blocklist`. http(s) only. It comes from
   * config.json or `__KOB_CONFIG__` only, because a link or a stored setting must not repoint it.
   * An indexer without the route is read as an empty list, so logos show.
   */
  logoBlocklistUrl: string;
  /**
   * The IPFS gateway an `ipfs://` token logo is fetched through, as bytes (data/logos.ts), at
   * `<ipfsGatewayUrl>/<cid>`. https only. '' turns `ipfs://` logos off. The default is
   * `https://dweb.link/ipfs`. It comes from config.json or `__KOB_CONFIG__` only.
   */
  ipfsGatewayUrl: string;
  /**
   * Standalone mode (data/standalone.ts), the market from the node's blocks with no indexer. It
   * applies on any layer, the Settings screen included. The fields are:
   * - `manual`: on from the start, so the indexer is not asked for the market.
   * - `auto`: fall back to it when the indexer cannot be used (default on).
   * - `autoReturn`: go back to the indexer once it answers again (default on). When off, the bell
   *   offers to.
   */
  standalone: StandaloneSettings;
  /**
   * The network the deployment's top-level servers belong to. It is the `network` of config.json
   * or `__KOB_CONFIG__`, else the default. Its top-level `indexerUrl`, `nodeUrl`,
   * `extraIndexerUrls`, `registryUrl`, `explorerUrl`, `logoBlocklistUrl`, `quoteTokens` and a
   * market-bound `home` (the NETWORK_SERVER_FIELDS) are for that network. It is computed and never
   * read from a layer. It is also the default network, unless `hostNetworks` names one for the
   * host of the page.
   *
   * On another network X those fields come from `networks[X]` of the deployment. A field the
   * entry leaves out is the default, never the top-level value. Without `networks[X]` they are all
   * the defaults, so another network is never read through the servers of the first one. What a
   * stored setting or a link names itself still wins on any network.
   */
  deploymentNetwork: NetworkName;
  /**
   * The network this host defaults to: `hostNetworks` for the page's host, else
   * `deploymentNetwork`. Computed, never read from a layer. The header switch clears a stored
   * choice that equals it.
   */
  hostNetwork: NetworkName;
  /**
   * The page's host is one of the deployment's `landingOnlyHosts`. It shows the landing page on
   * every route, with no link into the app, and starts none of the app's services. Computed, never
   * read from a layer.
   */
  landingOnly: boolean;
  /**
   * The networks the deployment has servers for: `deploymentNetwork` and every network of
   * `networks`. Computed, never read from a layer.
   */
  serverNetworks: NetworkName[];
  /**
   * The deployment pins its network, so the header chip offers no switch and is a plain label. It
   * comes from config.json or `__KOB_CONFIG__` only, because a link or a stored setting must not
   * unlock or lock it. The default is false. It hides the header switch only, and the Settings
   * screen still saves a network.
   */
  lockNetwork: boolean;
  /**
   * An operator's notice of an incident (config.json `incident`), shown as one banner at the top.
   * It blocks nothing. Null without one, and for a malformed one.
   */
  incident: Incident | null;
}

export interface StandaloneSettings { manual: boolean; auto: boolean; autoReturn: boolean }

/** An incident notice: plain text, when it began (ISO) and an https link to more. */
export interface Incident { message: string; since: string | null; url: string | null }
/** The longest incident message shown. A longer one is cut with an ellipsis. */
export const INCIDENT_MAX_CHARS = 280;

export const MARKET_START_TOLERANCE_MIN = 10;
export const MARKET_START_TOLERANCE_MAX = 5_000;

export type QuoteCurrency = 'USD';
export type HomeSetting = 'landing' | 'auto' | 'list' | 'kas-usd' | `usd:${string}` | `market:${string}`;

export { DEFAULT_FEES, FEE_MAX_KAS_MAX, FEE_MAX_RATE_MAX, FEE_MAX_RATE_MIN, parseMaxFeeKas, parseMaxRate, type FeeSettings };

export const SETTINGS_KEY = 'kob.settings';
export const CONFIG_JSON_PATH = './config.json';

/** The token-names source of a deployment that sets none (`AppConfig.tokenNamesUrl`). */
export const DEFAULT_TOKEN_NAMES_URL = 'https://kascov.io/data';
/**
 * The IPFS gateway of a deployment that sets none (`AppConfig.ipfsGatewayUrl`; no trailing slash).
 */
export const DEFAULT_IPFS_GATEWAY_URL = 'https://dweb.link/ipfs';

export const DEFAULT_CONFIG: Readonly<AppConfig> = Object.freeze({
  network: 'mainnet' as NetworkName,
  indexerUrl: '',
  extraIndexerUrls: Object.freeze([]) as unknown as string[],
  nodeUrl: '',
  registryUrl: './registry/tokens.json',
  features: Object.freeze({ kastle: false, test: false, priorityFee: false }) as { kastle: boolean; test: boolean; priorityFee: boolean },
  fees: DEFAULT_FEES,
  allowQueryOverrides: false,
  quoteTokens: Object.freeze({}) as Record<string, QuoteCurrency>,
  home: 'landing' as HomeSetting,
  explorerUrl: '',
  tokenNamesUrl: DEFAULT_TOKEN_NAMES_URL,
  marketStartToleranceBps: 1_000,
  logoBlocklistUrl: '',
  ipfsGatewayUrl: DEFAULT_IPFS_GATEWAY_URL,
  standalone: Object.freeze({ manual: false, auto: true, autoReturn: true }) as StandaloneSettings,
  deploymentNetwork: 'mainnet' as NetworkName,
  hostNetwork: 'mainnet' as NetworkName,
  landingOnly: false,
  serverNetworks: Object.freeze(['mainnet']) as unknown as NetworkName[],
  lockNetwork: false,
  incident: null,
});

/** Default block explorer of each network (kaspa.stream: `<base>/transactions/<txid>`). */
export const DEFAULT_EXPLORERS: Readonly<Record<NetworkName, string>> = Object.freeze({ mainnet: 'https://kaspa.stream', 'testnet-10': 'https://tn10.kaspa.stream' });

/** The explorer base URL in force: the configured one, else the default of the network. */
export const explorerBase = (c: Pick<AppConfig, 'network' | 'explorerUrl'>): string => c.explorerUrl || DEFAULT_EXPLORERS[c.network];

/** Explorer page of a transaction, or null for anything that is not a 64-hex transaction id. */
export function explorerTxUrl(c: Pick<AppConfig, 'network' | 'explorerUrl'>, txid: string | null | undefined): string | null {
  if (typeof txid !== 'string' || !/^[0-9a-f]{64}$/i.test(txid)) return null;
  return `${explorerBase(c)}/transactions/${txid.toLowerCase()}`;
}

const HOME_RE = /^(landing|auto|list|kas-usd|(usd|market):[0-9a-f]{64})$/;
/** A valid landing-screen setting, or null. */
export function parseHome(v: unknown): HomeSetting | null {
  if (typeof v !== 'string') return null;
  const s = v.trim().toLowerCase();
  return HOME_RE.test(s) ? (s as HomeSetting) : null;
}

const MAX_EXTRA_INDEXERS = 4;
const RPC_SCHEMES = ['ws:', 'wss:', 'http:', 'https:'];
const HTTP_SCHEMES = ['http:', 'https:'];


/**
 * A config.json `incident`, or null when it is not one. The message is plain text: control and
 * invisible characters become spaces, runs of white space one space, and it is cut to
 * INCIDENT_MAX_CHARS. `since` must be a date, `url` an https link without credentials; a wrong
 * optional field makes the whole notice wrong, so nothing half-checked is shown.
 */
export function parseIncident(v: unknown): Incident | null {
  if (!isObj(v) || typeof v.message !== 'string') return null;
  if (Object.keys(v).some((k) => !['message', 'since', 'url'].includes(k))) return null;
  // eslint-disable-next-line no-control-regex
  const clean = v.message.replace(/[\u0000-\u001F\u007F-\u009F​-‏‪-‮⁦-⁩﻿]/g, ' ').replace(/\s+/g, ' ').trim();
  if (clean === '') return null;
  const chars = [...clean];
  const message = chars.length > INCIDENT_MAX_CHARS ? `${chars.slice(0, INCIDENT_MAX_CHARS - 1).join('')}…` : clean;
  let since: string | null = null;
  if (v.since !== undefined) {
    if (typeof v.since !== 'string' || v.since.length > 40 || !/^\d{4}-\d{2}-\d{2}/.test(v.since.trim()) || Number.isNaN(Date.parse(v.since))) return null;
    since = new Date(Date.parse(v.since)).toISOString();
  }
  let url: string | null = null;
  if (v.url !== undefined) {
    if (typeof v.url !== 'string' || v.url.length > 500) return null;
    let u: URL;
    try {
      u = new URL(v.url.trim());
    } catch {
      return null;
    }
    if (u.protocol !== 'https:' || !u.hostname || u.username || u.password) return null;
    url = u.href;
  }
  return { message, since, url };
}
/**
 * Trimmed absolute URL of an allowed scheme, without a trailing slash. It is null when invalid,
 * and '' is valid and means unset. A query string or a fragment is refused on every layer. The
 * reasons are that config.json is public and a secret in it would be served to everyone, that the
 * app appends paths to these URLs and a query would break them, and that one rule serves a stored
 * setting and a link too.
 */
export function validateUrl(value: unknown, schemes: readonly string[] = RPC_SCHEMES): string | null {
  if (typeof value !== 'string') return null;
  const v = value.trim();
  if (v === '') return '';
  let u: URL;
  try {
    u = new URL(v);
  } catch {
    return null;
  }
  if (!schemes.includes(u.protocol) || !u.hostname) return null;
  if (/[?#]/.test(v)) return null;
  if (u.username || u.password) return null; // credentials in a URL end up in logs and referrers
  return v.replace(/\/+$/, '');
}

/**
 * The form two spellings of one indexer share. The scheme and host are lower-cased, the default
 * port of the scheme is dropped and trailing slashes of the path are removed, so
 * `https://IDX.example:443/` and `https://idx.example` are one key. An unparsable value is its own
 * key.
 */
export function indexerKey(url: string): string {
  try {
    const u = new URL(url.trim());
    return `${u.protocol}//${u.host}${u.pathname.replace(/\/+$/, '')}${u.search}`;
  } catch {
    return url.trim();
  }
}

/** Registry location: a relative path (`./registry/tokens.json`, `/x.json`) or an http(s) URL. */
export function validateRegistryUrl(value: unknown): string | null {
  if (typeof value !== 'string') return null;
  const v = value.trim();
  if (v === '') return null;
  if (/^[a-z][a-z0-9+.-]*:/i.test(v)) return validateUrl(v, HTTP_SCHEMES) || null;
  if (v.startsWith('//') || /\s/.test(v) || /[?#]/.test(v)) return null;
  return v;
}

export function parseNetwork(value: unknown): NetworkName | null {
  const n = normalizeNetwork(value);
  return n === 'mainnet' || n === 'testnet-10' ? n : null;
}

export const NETWORK_NAMES: readonly NetworkName[] = ['mainnet', 'testnet-10'];
/** A network spelled exactly (the keys of `networks`, the values of `hostNetworks`), or null. */
const exactNetwork = (v: unknown): NetworkName | null => ((NETWORK_NAMES as readonly unknown[]).includes(v) ? (v as NetworkName) : null);

/**
 * The fields that belong to one network: the top-level ones are `deploymentNetwork`'s, an entry of
 * `networks` holds another network's.
 */
export const NETWORK_SERVER_FIELDS = ['indexerUrl', 'extraIndexerUrls', 'nodeUrl', 'registryUrl', 'explorerUrl', 'logoBlocklistUrl', 'quoteTokens', 'home'] as const;
const NETWORK_URL_FIELDS: readonly string[] = ['indexerUrl', 'extraIndexerUrls', 'nodeUrl', 'registryUrl', 'explorerUrl', 'logoBlocklistUrl'];
/**
 * One network's servers (an entry of `networks`): only fields that were present and valid are set.
 */
export type NetworkServers = Pick<ConfigPatch, (typeof NETWORK_SERVER_FIELDS)[number]>;

/** The NETWORK_SERVER_FIELDS that `src` sets. */
function pickServers(src: ConfigPatch | AppConfig): NetworkServers {
  const r = src as unknown as Record<string, unknown>;
  return Object.fromEntries(NETWORK_SERVER_FIELDS.filter((f) => r[f] !== undefined).map((f) => [f, r[f]])) as NetworkServers;
}

/**
 * A host name of `hostNetworks`: labels of lower-case letters, digits and dashes (no port, path or
 * wildcard).
 */
const HOST_RE = /^[a-z0-9]([a-z0-9-]*[a-z0-9])?(\.[a-z0-9]([a-z0-9-]*[a-z0-9])?)*$/;
/** The form a host name is compared in: trimmed, lower-cased, without a trailing dot. */
export const hostKey = (host: string): string => host.trim().toLowerCase().replace(/\.$/, '');


/**
 * `1` / `true` / `on` / `yes` -> true, `0` / `false` / `off` / `no` -> false, anything else -> null
 */
function parseFlag(v: unknown): boolean | null {
  if (typeof v === 'boolean') return v;
  if (typeof v !== 'string') return null;
  const s = v.trim().toLowerCase();
  if (['1', 'true', 'on', 'yes'].includes(s)) return true;
  if (['0', 'false', 'off', 'no'].includes(s)) return false;
  return null;
}

/** One config layer after validation; only fields that were present AND valid are set. */
export interface ConfigPatch {
  network?: NetworkName;
  indexerUrl?: string;
  extraIndexerUrls?: string[];
  nodeUrl?: string;
  registryUrl?: string;
  kastle?: boolean;
  test?: boolean;
  priorityFee?: boolean;
  feesDynamic?: boolean;
  feesMaxRate?: number;
  feesMaxFeeKas?: number;
  allowQueryOverrides?: boolean;
  quoteTokens?: Record<string, QuoteCurrency>;
  home?: HomeSetting;
  explorerUrl?: string;
  tokenNamesUrl?: string;
  marketStartToleranceBps?: number;
  logoBlocklistUrl?: string;
  ipfsGatewayUrl?: string;
  standaloneManual?: boolean;
  standaloneAuto?: boolean;
  standaloneAutoReturn?: boolean;
  lockNetwork?: boolean;
  /** deployment only: the servers of each network (`networks`) */
  networks?: Partial<Record<NetworkName, NetworkServers>>;
  /**
   * deployment only: the default network of a host name (`hostNetworks`, keys in `hostKey` form)
   */
  hostNetworks?: Record<string, NetworkName>;
  /**
   * deployment only: the host names that show only the landing page (`landingOnlyHosts`, in
   * `hostKey` form)
   */
  landingOnlyHosts?: string[];
  /** deployment only: an incident notice (`incident`) */
  incident?: Incident;
}

export interface ConfigWarning { layer: string; field: string; message: string }

const isObj = (v: unknown): v is Record<string, unknown> => typeof v === 'object' && v !== null && !Array.isArray(v);

/** Validates a JSON-ish layer into a patch. `allowTest` is true only for the injected layer. */
export function sanitizeLayer(layer: string, raw: unknown, allowTest: boolean, warnings: ConfigWarning[] = []): ConfigPatch {
  const out: ConfigPatch = {};
  if (raw === undefined || raw === null) return out;
  if (!isObj(raw)) {
    warnings.push({ layer, field: '*', message: 'not an object, ignored' });
    return out;
  }
  const bad = (field: string, what: string) => warnings.push({ layer, field, message: `invalid ${what}, ignored` });
  if ('network' in raw) {
    const n = parseNetwork(raw.network);
    if (n) out.network = n;
    else bad('network', 'network (use mainnet or testnet-10)');
  }
  for (const f of ['indexerUrl', 'nodeUrl'] as const) {
    if (f in raw) {
      const u = validateUrl(raw[f]);
      if (u !== null) out[f] = u;
      else bad(f, 'URL (use ws, wss, http or https; no query or fragment)');
    }
  }
  if ('extraIndexerUrls' in raw) {
    if (Array.isArray(raw.extraIndexerUrls)) {
      const urls = raw.extraIndexerUrls.map((u) => validateUrl(u)).filter((u): u is string => !!u);
      // one indexer spelled twice is one verifier
      if (urls.length === raw.extraIndexerUrls.length && urls.length <= MAX_EXTRA_INDEXERS) out.extraIndexerUrls = [...new Map(urls.map((u) => [indexerKey(u), u])).values()];
      else bad('extraIndexerUrls', `list of at most ${MAX_EXTRA_INDEXERS} URLs (use http or https; no query or fragment)`);
    } else bad('extraIndexerUrls', 'list of URLs');
  }
  if ('registryUrl' in raw) {
    const u = validateRegistryUrl(raw.registryUrl);
    if (u !== null) out.registryUrl = u;
    else bad('registryUrl', 'registry URL (no query or fragment)');
  }
  if ('allowQueryOverrides' in raw) {
    const f = parseFlag(raw.allowQueryOverrides);
    if (f !== null) out.allowQueryOverrides = f;
    else bad('allowQueryOverrides', 'flag');
  }
  if ('features' in raw) {
    if (isObj(raw.features)) {
      if ('kastle' in raw.features) {
        const f = parseFlag(raw.features.kastle);
        if (f !== null) out.kastle = f;
        else bad('features.kastle', 'flag');
      }
      if ('priorityFee' in raw.features) {
        const f = parseFlag(raw.features.priorityFee);
        if (f !== null) out.priorityFee = f;
        else bad('features.priorityFee', 'flag');
      }
      if ('test' in raw.features) {
        if (!allowTest) warnings.push({ layer, field: 'features.test', message: 'only honoured in window.__KOB_CONFIG__, ignored' });
        else {
          const f = parseFlag(raw.features.test);
          if (f !== null) out.test = f;
          else bad('features.test', 'flag');
        }
      }
    } else bad('features', 'features object');
  }
  // fiat labels: only from the deployment (config.json / __KOB_CONFIG__), never from a link or a
  // stored setting
  const deployment = layer === 'config.json' || layer === '__KOB_CONFIG__';
  if ('quoteTokens' in raw) {
    if (!deployment) warnings.push({ layer, field: 'quoteTokens', message: 'only honoured in config.json / window.__KOB_CONFIG__, ignored' });
    else if (isObj(raw.quoteTokens) && Object.entries(raw.quoteTokens).every(([k, v]) => /^[0-9a-f]{64}$/i.test(k) && v === 'USD')) {
      out.quoteTokens = Object.fromEntries(Object.keys(raw.quoteTokens).map((k) => [k.toLowerCase(), 'USD' as QuoteCurrency]));
    } else bad('quoteTokens', 'map of covenant id -> "USD"');
  }
  if ('explorerUrl' in raw) {
    if (!deployment) warnings.push({ layer, field: 'explorerUrl', message: 'only honoured in config.json / window.__KOB_CONFIG__, ignored' });
    else {
      const u = validateUrl(raw.explorerUrl, HTTP_SCHEMES);
      if (u !== null) out.explorerUrl = u;
      else bad('explorerUrl', 'URL (use http or https; no query or fragment)');
    }
  }
  if ('tokenNamesUrl' in raw) {
    if (!deployment) warnings.push({ layer, field: 'tokenNamesUrl', message: 'only honoured in config.json / window.__KOB_CONFIG__, ignored' });
    else {
      const u = validateUrl(raw.tokenNamesUrl, ['https:']);
      if (u !== null) out.tokenNamesUrl = u;
      else bad('tokenNamesUrl', 'URL (use https, no query or fragment; empty turns the token names off)');
    }
  }
  if ('logoBlocklistUrl' in raw) {
    if (!deployment) warnings.push({ layer, field: 'logoBlocklistUrl', message: 'only honoured in config.json / window.__KOB_CONFIG__, ignored' });
    else {
      const u = validateUrl(raw.logoBlocklistUrl, HTTP_SCHEMES);
      if (u !== null) out.logoBlocklistUrl = u;
      else bad('logoBlocklistUrl', 'URL (use http or https, no query or fragment; empty = the indexer base)');
    }
  }
  if ('ipfsGatewayUrl' in raw) {
    if (!deployment) warnings.push({ layer, field: 'ipfsGatewayUrl', message: 'only honoured in config.json / window.__KOB_CONFIG__, ignored' });
    else {
      const u = validateUrl(raw.ipfsGatewayUrl, ['https:']);
      if (u !== null) out.ipfsGatewayUrl = u;
      else bad('ipfsGatewayUrl', 'URL (use https, no query or fragment; empty turns ipfs:// logos off)');
    }
  }
  if ('lockNetwork' in raw) {
    if (!deployment) warnings.push({ layer, field: 'lockNetwork', message: 'only honoured in config.json / window.__KOB_CONFIG__, ignored' });
    else {
      const f = parseFlag(raw.lockNetwork);
      if (f !== null) out.lockNetwork = f;
      else bad('lockNetwork', 'flag');
    }
  }
  if ('networks' in raw) {
    if (!deployment) warnings.push({ layer, field: 'networks', message: 'only honoured in config.json / window.__KOB_CONFIG__, ignored' });
    else if (!isObj(raw.networks)) bad('networks', 'map of network -> servers');
    else {
      const networks: Partial<Record<NetworkName, NetworkServers>> = {};
      const query = (x: unknown) => typeof x === 'string' && /[?#]/.test(x);
      for (const [name, entry] of Object.entries(raw.networks)) {
        const field = `networks.${name}`;
        const n = exactNetwork(name);
        if (!n) { bad(field, 'network (use mainnet or testnet-10)'); continue; }
        if (!isObj(entry)) { bad(field, 'servers object'); continue; }
        const sub: Record<string, unknown> = {};
        for (const [k, v] of Object.entries(entry)) {
          if (!(NETWORK_SERVER_FIELDS as readonly string[]).includes(k)) warnings.push({ layer, field: `${field}.${k}`, message: 'not a per-network field, ignored' });
          else if (NETWORK_URL_FIELDS.includes(k) && (query(v) || (Array.isArray(v) && v.some(query)))) bad(`${field}.${k}`, 'URL (no query or fragment: config.json is public)');
          else sub[k] = v;
        }
        const w: ConfigWarning[] = [];
        networks[n] = pickServers(sanitizeLayer(layer, sub, false, w));
        warnings.push(...w.map((x) => ({ ...x, field: `${field}.${x.field}` })));
      }
      out.networks = networks;
    }
  }
  if ('incident' in raw) {
    if (!deployment) warnings.push({ layer, field: 'incident', message: 'only honoured in config.json / window.__KOB_CONFIG__, ignored' });
    else {
      const n = parseIncident(raw.incident);
      if (n) out.incident = n;
      else bad('incident', 'incident ({ "message": text, "since"?: ISO date, "url"?: https link })');
    }
  }
  if ('hostNetworks' in raw) {
    if (!deployment) warnings.push({ layer, field: 'hostNetworks', message: 'only honoured in config.json / window.__KOB_CONFIG__, ignored' });
    else if (!isObj(raw.hostNetworks)) bad('hostNetworks', 'map of host name -> network');
    else {
      const hosts: Record<string, NetworkName> = {};
      for (const [h, v] of Object.entries(raw.hostNetworks)) {
        const n = exactNetwork(v);
        if (!HOST_RE.test(hostKey(h))) bad(`hostNetworks.${h}`, 'host name (letters, digits, dots and dashes; no port, path or wildcard)');
        else if (!n) bad(`hostNetworks.${h}`, 'network (use mainnet or testnet-10)');
        else hosts[hostKey(h)] = n;
      }
      out.hostNetworks = hosts;
    }
  }
  if ('landingOnlyHosts' in raw) {
    if (!deployment) warnings.push({ layer, field: 'landingOnlyHosts', message: 'only honoured in config.json / window.__KOB_CONFIG__, ignored' });
    else if (!Array.isArray(raw.landingOnlyHosts)) bad('landingOnlyHosts', 'list of host names');
    else {
      const hosts: string[] = [];
      for (const h of raw.landingOnlyHosts) {
        if (typeof h !== 'string' || !HOST_RE.test(hostKey(h))) bad(`landingOnlyHosts.${String(h)}`, 'host name (letters, digits, dots and dashes; no port, path or wildcard)');
        else if (!hosts.includes(hostKey(h))) hosts.push(hostKey(h));
      }
      out.landingOnlyHosts = hosts;
    }
  }
  if ('standalone' in raw) {
    if (isObj(raw.standalone)) {
      for (const [k, field] of [['manual', 'standaloneManual'], ['auto', 'standaloneAuto'], ['autoReturn', 'standaloneAutoReturn']] as const) {
        if (!(k in raw.standalone)) continue;
        const f = parseFlag(raw.standalone[k]);
        if (f !== null) out[field] = f;
        else bad(`standalone.${k}`, 'flag');
      }
    } else bad('standalone', 'standalone object');
  }
  if ('marketStartToleranceBps' in raw) {
    const v = raw.marketStartToleranceBps;
    if (!deployment) warnings.push({ layer, field: 'marketStartToleranceBps', message: 'only honoured in config.json / window.__KOB_CONFIG__, ignored' });
    else if (typeof v === 'number' && Number.isInteger(v) && v >= MARKET_START_TOLERANCE_MIN && v <= MARKET_START_TOLERANCE_MAX) out.marketStartToleranceBps = v;
    else bad('marketStartToleranceBps', `basis points (a whole number, ${MARKET_START_TOLERANCE_MIN} to ${MARKET_START_TOLERANCE_MAX})`);
  }
  if ('home' in raw) {
    const h = parseHome(raw.home);
    if (h) out.home = h;
    else bad('home', 'landing screen (landing, auto, list, kas-usd, usd:<covenant id>, market:<covenant id>)');
  }
  if ('fees' in raw) {
    if (isObj(raw.fees)) {
      if ('dynamic' in raw.fees) {
        const f = parseFlag(raw.fees.dynamic);
        if (f !== null) out.feesDynamic = f;
        else bad('fees.dynamic', 'flag');
      }
      if ('maxRate' in raw.fees) {
        const r = parseMaxRate(raw.fees.maxRate);
        if (r !== null) out.feesMaxRate = r;
        else bad('fees.maxRate', `rate (a whole number of sompi per gram, ${FEE_MAX_RATE_MIN} to ${FEE_MAX_RATE_MAX})`);
      }
      if ('maxFeeKas' in raw.fees) {
        const k = parseMaxFeeKas(raw.fees.maxFeeKas);
        if (k !== null) out.feesMaxFeeKas = k;
        else bad('fees.maxFeeKas', `amount (KAS, 0 to ${FEE_MAX_KAS_MAX}, at most 8 decimals; 0 = no cap)`);
      }
    } else bad('fees', 'fees object');
  }
  return out;
}

/** Query-string layer: `?indexer=&node=&network=&kastle=1` (never `test`). */
export function queryLayer(search: string | URLSearchParams, warnings: ConfigWarning[] = []): ConfigPatch {
  const q = typeof search === 'string' ? new URLSearchParams(search) : search;
  const raw: Record<string, unknown> = {};
  if (q.has('indexer')) raw.indexerUrl = q.get('indexer');
  if (q.has('node')) raw.nodeUrl = q.get('node');
  if (q.has('network')) raw.network = q.get('network');
  if (q.has('kastle')) raw.features = { kastle: q.get('kastle') };
  const patch = sanitizeLayer('query', raw, false, warnings);
  delete patch.allowQueryOverrides; // a link must not unlock further overrides
  return patch;
}

export interface ConfigLayers {
  /** parsed `./config.json` */
  file?: unknown;
  /** `window.__KOB_CONFIG__` */
  injected?: unknown;
  /** parsed `kob.settings` */
  settings?: unknown;
  /** `location.search` (string with or without `?`) or URLSearchParams */
  query?: string | URLSearchParams;
  /**
   * `location.hostname`: picks the default network from `hostNetworks`, and closes the app on a
   * host of `landingOnlyHosts`
   */
  host?: string;
}

/**
 * A node, indexer or registry URL that this browser's stored settings (localStorage
 * `kob.settings`) put in force instead of the deployment's. It applies to every later visit, so
 * the app says so on every page. `deployment` is what config.json, `__KOB_CONFIG__` or the
 * defaults would have used.
 */
export interface StoredOverride {
  /**
   * `extraIndexerUrls`: the stored list of further indexers that the market start is checked
   * against. `value` and `deployment` are the URLs joined by ', '. `allowQueryOverrides`: a stored
   * `true` that lets links repoint the node and the indexer, with `value` 'true' and `deployment`
   * 'false'.
   */
  field: 'indexerUrl' | 'nodeUrl' | 'registryUrl' | 'extraIndexerUrls' | 'allowQueryOverrides';
  value: string;
  deployment: string;
}

export interface ResolvedConfig { config: AppConfig; warnings: ConfigWarning[]; storedOverrides: StoredOverride[] }

function apply(base: AppConfig, p: ConfigPatch): AppConfig {
  return {
    network: p.network ?? base.network,
    indexerUrl: p.indexerUrl ?? base.indexerUrl,
    extraIndexerUrls: p.extraIndexerUrls ?? base.extraIndexerUrls,
    nodeUrl: p.nodeUrl ?? base.nodeUrl,
    registryUrl: p.registryUrl ?? base.registryUrl,
    features: { kastle: p.kastle ?? base.features.kastle, test: p.test ?? base.features.test, priorityFee: p.priorityFee ?? base.features.priorityFee },
    fees: { dynamic: p.feesDynamic ?? base.fees.dynamic, maxRate: p.feesMaxRate ?? base.fees.maxRate, maxFeeKas: p.feesMaxFeeKas ?? base.fees.maxFeeKas },
    allowQueryOverrides: p.allowQueryOverrides ?? base.allowQueryOverrides,
    quoteTokens: p.quoteTokens ?? base.quoteTokens,
    home: p.home ?? base.home,
    explorerUrl: p.explorerUrl ?? base.explorerUrl,
    tokenNamesUrl: p.tokenNamesUrl ?? base.tokenNamesUrl,
    marketStartToleranceBps: p.marketStartToleranceBps ?? base.marketStartToleranceBps,
    logoBlocklistUrl: p.logoBlocklistUrl ?? base.logoBlocklistUrl,
    ipfsGatewayUrl: p.ipfsGatewayUrl ?? base.ipfsGatewayUrl,
    standalone: {
      manual: p.standaloneManual ?? base.standalone.manual,
      auto: p.standaloneAuto ?? base.standalone.auto,
      autoReturn: p.standaloneAutoReturn ?? base.standalone.autoReturn,
    },
    deploymentNetwork: base.deploymentNetwork,
    hostNetwork: base.hostNetwork,
    landingOnly: base.landingOnly,
    serverNetworks: base.serverNetworks,
    lockNetwork: p.lockNetwork ?? base.lockNetwork,
    incident: p.incident ?? base.incident,
  };
}

/**
 * `cfg` without the deployment's top-level servers, for another network than `deploymentNetwork`.
 * The indexer, further indexers, node, registry, explorer, logo blocklist, dollar token and a
 * market-bound landing screen go back to the defaults. That means no indexer, the SDK's public
 * node for the network, the bundled registry and the explorer of the network.
 */
function withoutDeploymentServers(cfg: AppConfig): AppConfig {
  const bound = cfg.home.startsWith('usd:') || cfg.home.startsWith('market:');
  return {
    ...cfg,
    indexerUrl: DEFAULT_CONFIG.indexerUrl,
    extraIndexerUrls: [...DEFAULT_CONFIG.extraIndexerUrls],
    nodeUrl: DEFAULT_CONFIG.nodeUrl,
    registryUrl: DEFAULT_CONFIG.registryUrl,
    explorerUrl: DEFAULT_CONFIG.explorerUrl,
    logoBlocklistUrl: DEFAULT_CONFIG.logoBlocklistUrl,
    quoteTokens: {},
    home: bound ? DEFAULT_CONFIG.home : cfg.home,
  };
}

/** Pure merge of all layers; invalid values are ignored and reported in `warnings`. */
export function resolveConfig(layers: ConfigLayers = {}): ResolvedConfig {
  const warnings: ConfigWarning[] = [];
  const file = sanitizeLayer('config.json', layers.file, false, warnings);
  const injected = sanitizeLayer('__KOB_CONFIG__', layers.injected, true, warnings);
  let top = apply({ ...DEFAULT_CONFIG, features: { ...DEFAULT_CONFIG.features }, fees: { ...DEFAULT_CONFIG.fees }, quoteTokens: { ...DEFAULT_CONFIG.quoteTokens }, standalone: { ...DEFAULT_CONFIG.standalone } }, {});
  top = apply(apply(top, file), injected);
  // The top-level servers are the deployment network's. `networks` holds the others', field by
  // field, with `__KOB_CONFIG__` over config.json.
  const deploymentNetwork = top.network;
  const networks: Partial<Record<NetworkName, NetworkServers>> = {};
  for (const n of NETWORK_NAMES) if (file.networks?.[n] || injected.networks?.[n]) networks[n] = { ...file.networks?.[n], ...injected.networks?.[n] };
  const hostNetworks = { ...file.hostNetworks, ...injected.hostNetworks };
  const host = layers.host ? hostKey(layers.host) : '';
  const hostNetwork = (host && Object.prototype.hasOwnProperty.call(hostNetworks, host) ? hostNetworks[host] : undefined) ?? deploymentNetwork;
  const landingOnly = !!host && [...(file.landingOnlyHosts ?? []), ...(injected.landingOnlyHosts ?? [])].includes(host);
  top = { ...top, deploymentNetwork, hostNetwork, landingOnly, serverNetworks: [deploymentNetwork, ...NETWORK_NAMES.filter((n) => n !== deploymentNetwork && networks[n])] };
  /**
   * The deployment's configuration on network `n`: the top-level servers on `deploymentNetwork`,
   * else the defaults; then `networks[n]`.
   */
  const forNetwork = (n: NetworkName): AppConfig => {
    const on = { ...top, network: n };
    return apply(n === deploymentNetwork ? on : withoutDeploymentServers(on), networks[n] ?? {});
  };
  // the default network: the one `hostNetworks` names for the page's host, else the deployment's
  let deployment = forNetwork(hostNetwork);
  const stored = sanitizeLayer('settings', layers.settings, false, warnings);
  let cfg = apply(deployment, stored);
  let queried: ConfigPatch = {};
  if (layers.query !== undefined && layers.query !== '') {
    if (cfg.allowQueryOverrides) {
      queried = queryLayer(layers.query, warnings);
      cfg = apply(cfg, queried);
    } else {
      const q = typeof layers.query === 'string' ? new URLSearchParams(layers.query) : layers.query;
      const used = ['indexer', 'node', 'network', 'kastle'].filter((k) => q.has(k));
      if (used.length) warnings.push({ layer: 'query', field: used.join(','), message: 'query overrides are disabled (allowQueryOverrides is false), ignored' });
    }
  }
  // A stored setting or a link chose another network than the default. Use the deployment's
  // servers of that network, never the default one's, and put on top what the stored setting or
  // the link names itself.
  if (cfg.network !== deployment.network) {
    deployment = forNetwork(cfg.network);
    cfg = apply(apply(cfg, pickServers(deployment)), pickServers({ ...stored, ...queried }));
  }
  // only a stored value that is still in force (a link did not replace it) and differs from the
  // deployment's
  const storedOverrides: StoredOverride[] = (['indexerUrl', 'nodeUrl', 'registryUrl'] as const)
    .filter((f) => stored[f] !== undefined && stored[f] === cfg[f] && cfg[f] !== deployment[f])
    .map((f): StoredOverride => ({ field: f, value: cfg[f], deployment: deployment[f] }));
  // the further indexers a stored setting names are the references of the market-start check: said
  // like a stored indexer
  const list = (xs: readonly string[]): string => xs.join(', ');
  if (stored.extraIndexerUrls !== undefined && list(cfg.extraIndexerUrls) !== list(deployment.extraIndexerUrls)) {
    storedOverrides.push({ field: 'extraIndexerUrls', value: list(cfg.extraIndexerUrls), deployment: list(deployment.extraIndexerUrls) });
  }
  if (stored.allowQueryOverrides === true && !deployment.allowQueryOverrides) {
    storedOverrides.push({ field: 'allowQueryOverrides', value: 'true', deployment: 'false' });
  }
  return { config: cfg, warnings, storedOverrides };
}

export const mergeConfig = (layers: ConfigLayers = {}): AppConfig => resolveConfig(layers).config;

// User settings (localStorage).

export interface StorageLike {
  getItem(key: string): string | null;
  setItem(key: string, value: string): void;
  removeItem?(key: string): void;
}

/**
 * The browser's localStorage, or null when unavailable or blocked (the accessor itself can throw).
 */
export function defaultStorage(): StorageLike | null {
  try {
    return typeof localStorage !== 'undefined' ? localStorage : null;
  } catch {
    return null;
  }
}

export function readSettings(storage: StorageLike | null = defaultStorage()): unknown {
  try {
    const raw = storage?.getItem(SETTINGS_KEY);
    return raw ? JSON.parse(raw) : undefined;
  } catch {
    return undefined;
  }
}

/** What the Settings screen can persist. Returns false when storage is unavailable. */
export interface UserSettings {
  network?: NetworkName;
  indexerUrl?: string;
  nodeUrl?: string;
  registryUrl?: string;
  features?: { kastle?: boolean; priorityFee?: boolean };
  fees?: { dynamic?: boolean; maxRate?: number; maxFeeKas?: number };
  allowQueryOverrides?: boolean;
  standalone?: { manual?: boolean; auto?: boolean; autoReturn?: boolean };
}

/**
 * Merges `patch` into the stored settings (validated: invalid fields are dropped). `null` values
 * remove a field.
 */
export function saveSettings(patch: Record<string, unknown>, storage: StorageLike | null = defaultStorage()): boolean {
  try {
    if (!storage) return false;
    const current = readSettings(storage);
    const merged: Record<string, unknown> = isObj(current) ? { ...current } : {};
    for (const [k, v] of Object.entries(patch)) {
      if (v === null) delete merged[k];
      else if (k === 'features' && isObj(v)) merged.features = { ...(isObj(merged.features) ? merged.features : {}), ...v };
      else if (k === 'fees' && isObj(v)) merged.fees = { ...(isObj(merged.fees) ? merged.fees : {}), ...v };
      else if (k === 'standalone' && isObj(v)) merged.standalone = { ...(isObj(merged.standalone) ? merged.standalone : {}), ...v };
      else merged[k] = v;
    }
    // never persist `features.test`, even if a caller passes it
    if (isObj(merged.features)) delete merged.features.test;
    const clean = sanitizeLayer('settings', merged, false);
    const out: UserSettings = {};
    if (clean.network) out.network = clean.network;
    if (clean.indexerUrl !== undefined) out.indexerUrl = clean.indexerUrl;
    if (clean.nodeUrl !== undefined) out.nodeUrl = clean.nodeUrl;
    if (clean.registryUrl !== undefined) out.registryUrl = clean.registryUrl;
    if (clean.kastle !== undefined || clean.priorityFee !== undefined) {
      out.features = { ...(clean.kastle !== undefined ? { kastle: clean.kastle } : {}), ...(clean.priorityFee !== undefined ? { priorityFee: clean.priorityFee } : {}) };
    }
    if (clean.feesDynamic !== undefined || clean.feesMaxRate !== undefined || clean.feesMaxFeeKas !== undefined) {
      out.fees = {
        ...(clean.feesDynamic !== undefined ? { dynamic: clean.feesDynamic } : {}),
        ...(clean.feesMaxRate !== undefined ? { maxRate: clean.feesMaxRate } : {}),
        ...(clean.feesMaxFeeKas !== undefined ? { maxFeeKas: clean.feesMaxFeeKas } : {}),
      };
    }
    if (clean.allowQueryOverrides !== undefined) out.allowQueryOverrides = clean.allowQueryOverrides;
    if (clean.standaloneManual !== undefined || clean.standaloneAuto !== undefined || clean.standaloneAutoReturn !== undefined) {
      out.standalone = {
        ...(clean.standaloneManual !== undefined ? { manual: clean.standaloneManual } : {}),
        ...(clean.standaloneAuto !== undefined ? { auto: clean.standaloneAuto } : {}),
        ...(clean.standaloneAutoReturn !== undefined ? { autoReturn: clean.standaloneAutoReturn } : {}),
      };
    }
    storage.setItem(SETTINGS_KEY, JSON.stringify(out));
    return true;
  } catch {
    return false;
  }
}

// loadConfig.

export interface LoadConfigDeps {
  fetch?: typeof fetch | null;
  /** `window.__KOB_CONFIG__` value (default: read from `globalThis`) */
  injected?: unknown;
  storage?: StorageLike | null;
  /** `location.search` (default: `globalThis.location`) */
  search?: string;
  /**
   * `location.hostname` (default: `globalThis.location`): the default network of `hostNetworks`,
   * and whether the host is one of `landingOnlyHosts`
   */
  hostname?: string;
  configUrl?: string;
  /** fetch timeout for config.json, ms */
  timeoutMs?: number;
}

async function fetchConfigJson(deps: LoadConfigDeps): Promise<unknown> {
  const f = deps.fetch === undefined ? (typeof fetch === 'function' ? fetch : null) : deps.fetch;
  if (!f) return undefined;
  const ctl = typeof AbortController !== 'undefined' ? new AbortController() : null;
  const timer = ctl ? setTimeout(() => ctl.abort(), deps.timeoutMs ?? 4000) : null;
  try {
    const res = await f(deps.configUrl ?? CONFIG_JSON_PATH, { cache: 'no-cache', signal: ctl?.signal });
    if (!res.ok) return undefined;
    return await res.json();
  } catch {
    return undefined; // optional file: a missing or malformed config.json must never stop the app
  } finally {
    if (timer) clearTimeout(timer);
  }
}

/**
 * Reads every layer from the environment (all injectable) and merges them; also reports what was
 * ignored.
 */
export async function loadConfigWithWarnings(deps: LoadConfigDeps = {}): Promise<ResolvedConfig> {
  const g = globalThis as { __KOB_CONFIG__?: unknown; location?: { search?: string; hostname?: string } };
  const layers: ConfigLayers = {
    file: await fetchConfigJson(deps),
    injected: 'injected' in deps ? deps.injected : g.__KOB_CONFIG__,
    settings: readSettings(deps.storage === undefined ? defaultStorage() : deps.storage),
    query: deps.search !== undefined ? deps.search : g.location?.search ?? '',
    host: deps.hostname !== undefined ? deps.hostname : g.location?.hostname ?? '',
  };
  return resolveConfig(layers);
}

/**
 * The merged application configuration. Invalid values are silently ignored, see
 * `loadConfigWithWarnings`.
 */
export const loadConfig = async (deps: LoadConfigDeps = {}): Promise<AppConfig> => (await loadConfigWithWarnings(deps)).config;
