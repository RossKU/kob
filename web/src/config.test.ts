import { describe, expect, it } from 'vitest';
import {
  DEFAULT_CONFIG, SETTINGS_KEY, explorerBase, explorerTxUrl, loadConfig, loadConfigWithWarnings, mergeConfig, queryLayer, readSettings, resolveConfig, saveSettings,
  parseMaxFeeKas, parseMaxRate, validateRegistryUrl, validateUrl, type StorageLike,
} from './config';

class MemStorage implements StorageLike {
  m = new Map<string, string>();
  getItem(k: string) { return this.m.get(k) ?? null; }
  setItem(k: string, v: string) { this.m.set(k, v); }
  removeItem(k: string) { this.m.delete(k); }
}
const throwing: StorageLike = {
  getItem() { throw new Error('blocked'); },
  setItem() { throw new Error('blocked'); },
};

describe('validateUrl', () => {
  it('accepts ws/wss/http/https, trims and drops the trailing slash', () => {
    expect(validateUrl(' ws://127.0.0.1:18210/ ')).toBe('ws://127.0.0.1:18210');
    expect(validateUrl('https://kob.example/api//')).toBe('https://kob.example/api');
    expect(validateUrl('')).toBe('');
  });
  it('rejects other schemes, garbage, credentials and non-strings', () => {
    for (const bad of ['ftp://x.example', 'javascript:alert(1)', 'not a url', 'https://u:p@x.example', 42, null, undefined, 'file:///etc/passwd']) {
      expect(validateUrl(bad), String(bad)).toBeNull();
    }
  });
  it('registry urls: relative paths or http(s) only', () => {
    expect(validateRegistryUrl('./registry/tokens.json')).toBe('./registry/tokens.json');
    expect(validateRegistryUrl('https://r.example/t.json')).toBe('https://r.example/t.json');
    expect(validateRegistryUrl('//evil.example/t.json')).toBeNull();
    expect(validateRegistryUrl('ws://r.example/t.json')).toBeNull();
    expect(validateRegistryUrl('')).toBeNull();
  });
});

describe('mergeConfig', () => {
  it('defaults: mainnet, empty indexer/node (public resolver), bundled registry, kastle off, no query overrides', () => {
    expect(mergeConfig()).toEqual({
      network: 'mainnet', indexerUrl: '', extraIndexerUrls: [], nodeUrl: '', registryUrl: './registry/tokens.json',
      features: { kastle: false, test: false, priorityFee: false }, fees: { dynamic: true, maxRate: 10_000, maxFeeKas: 1 }, allowQueryOverrides: false,
      quoteTokens: {}, home: 'landing', explorerUrl: '', tokenNamesUrl: 'https://kascov.io/data', marketStartToleranceBps: 1000,
      logoBlocklistUrl: '', ipfsGatewayUrl: 'https://dweb.link/ipfs', standalone: { manual: false, auto: true, autoReturn: true },
      deploymentNetwork: 'mainnet', hostNetwork: 'mainnet', landingOnly: false, serverNetworks: ['mainnet'], lockNetwork: false, incident: null,
    });
    expect(DEFAULT_CONFIG.features.kastle).toBe(false);
  });

  it('standalone mode settings: from any layer, flags only (an invalid one is reported and ignored)', () => {
    const w: { field: string }[] = [];
    const r = resolveConfig({ file: { standalone: { auto: false } }, settings: { standalone: { manual: true, autoReturn: 'yes please' } } });
    expect(r.config.standalone).toEqual({ manual: true, auto: false, autoReturn: true });
    w.push(...r.warnings);
    expect(w.map((x) => x.field)).toEqual(['standalone.autoReturn']);
    expect(resolveConfig({ injected: { standalone: true } }).warnings.map((x) => x.field)).toEqual(['standalone']);
  });

  it('later layers win: file < injected < settings', () => {
    const c = mergeConfig({
      file: { network: 'testnet-10', indexerUrl: 'https://file.example', nodeUrl: 'ws://file:1' },
      injected: { indexerUrl: 'https://injected.example' },
      settings: { indexerUrl: 'https://settings.example/' },
    });
    expect(c.network).toBe('testnet-10');
    expect(c.nodeUrl).toBe('ws://file:1');
    expect(c.indexerUrl).toBe('https://settings.example');
  });

  it('accepts wallet-style network spellings', () => {
    expect(mergeConfig({ injected: { network: 'kaspa_testnet_10' } }).network).toBe('testnet-10');
    expect(mergeConfig({ injected: { network: 'Mainnet' } }).network).toBe('mainnet');
  });

  it('ignores invalid values and reports them, keeping the lower layer', () => {
    const r = resolveConfig({
      file: { indexerUrl: 'https://ok.example' },
      injected: { indexerUrl: 'ftp://bad', network: 'testnet-11', registryUrl: '//x.example/a.json', features: { kastle: 'maybe' } },
    });
    expect(r.config.indexerUrl).toBe('https://ok.example');
    expect(r.config.network).toBe('mainnet');
    expect(r.config.registryUrl).toBe('./registry/tokens.json');
    expect(r.config.features.kastle).toBe(false);
    expect(r.warnings.map((w) => w.field).sort()).toEqual(['features.kastle', 'indexerUrl', 'network', 'registryUrl']);
  });

  it('non-object layers are ignored', () => {
    const r = resolveConfig({ file: 'text', injected: [1, 2], settings: 5 });
    expect(r.config).toEqual(mergeConfig());
    expect(r.warnings).toHaveLength(3);
  });

  it('features.test comes from __KOB_CONFIG__ ONLY', () => {
    const t = { features: { test: true } };
    expect(mergeConfig({ injected: t }).features.test).toBe(true);
    expect(mergeConfig({ file: t }).features.test).toBe(false);
    expect(mergeConfig({ settings: t }).features.test).toBe(false);
    expect(mergeConfig({ injected: { allowQueryOverrides: true }, query: '?test=1&features.test=1' }).features.test).toBe(false);
  });

  it('kastle can be enabled by file, injected or settings', () => {
    expect(mergeConfig({ file: { features: { kastle: true } } }).features.kastle).toBe(true);
    expect(mergeConfig({ injected: { features: { kastle: true } }, settings: { features: { kastle: false } } }).features.kastle).toBe(false);
  });
});

describe('query overrides', () => {
  const q = '?indexer=https://evil.example&node=wss://evil.example:1&network=testnet-10&kastle=1';

  it('are ignored by default (a link must not repoint the app) and reported', () => {
    const r = resolveConfig({ injected: { indexerUrl: 'https://good.example' }, query: q });
    expect(r.config.indexerUrl).toBe('https://good.example');
    expect(r.config.nodeUrl).toBe('');
    expect(r.config.network).toBe('mainnet');
    expect(r.config.features.kastle).toBe(false);
    expect(r.warnings.some((w) => w.layer === 'query' && /disabled/.test(w.message))).toBe(true);
  });

  it('apply last, over everything, when allowQueryOverrides is true', () => {
    const r = resolveConfig({ injected: { allowQueryOverrides: true, indexerUrl: 'https://good.example' }, settings: { registryUrl: './settings.json' }, query: q });
    expect(r.config).toMatchObject({
      indexerUrl: 'https://evil.example', nodeUrl: 'wss://evil.example:1', network: 'testnet-10', registryUrl: './settings.json', features: { kastle: true, test: false },
    });
  });

  it('can be enabled by the file layer too, and a link cannot unlock or set other keys', () => {
    expect(mergeConfig({ file: { allowQueryOverrides: true }, query: '?kastle=1' }).features.kastle).toBe(true);
    const c = mergeConfig({ injected: { allowQueryOverrides: true }, query: '?allowQueryOverrides=0&registry=x&registryUrl=https://x.example/a.json' });
    expect(c.allowQueryOverrides).toBe(true);
    expect(c.registryUrl).toBe('./registry/tokens.json');
  });

  it('validates query values (bad ones are dropped)', () => {
    const c = mergeConfig({ injected: { allowQueryOverrides: true, nodeUrl: 'ws://n:1' }, query: 'node=javascript:1&kastle=perhaps&network=mainnet' });
    expect(c.nodeUrl).toBe('ws://n:1');
    expect(c.features.kastle).toBe(false);
    expect(queryLayer(new URLSearchParams('kastle=0&network=kaspa_mainnet'))).toEqual({ kastle: false, network: 'mainnet' });
  });
});

describe('user settings storage', () => {
  it('round-trips through localStorage key kob.settings and merges over the injected layer', async () => {
    const st = new MemStorage();
    expect(saveSettings({ indexerUrl: 'https://mine.example/', network: 'testnet-10', features: { kastle: true } }, st)).toBe(true);
    expect(JSON.parse(st.getItem(SETTINGS_KEY)!)).toEqual({ indexerUrl: 'https://mine.example', network: 'testnet-10', features: { kastle: true } });
    const cfg = await loadConfig({ fetch: null, injected: { indexerUrl: 'https://host.example' }, storage: st, search: '' });
    expect(cfg.indexerUrl).toBe('https://mine.example');
    expect(cfg.network).toBe('testnet-10');
    expect(cfg.features.kastle).toBe(true);
  });

  it('saveSettings merges, removes on null, drops invalid fields and never persists features.test', () => {
    const st = new MemStorage();
    saveSettings({ nodeUrl: 'ws://a:1', network: 'testnet-10' }, st);
    saveSettings({ nodeUrl: null, indexerUrl: 'ftp://x', features: { test: true, kastle: false } }, st);
    expect(JSON.parse(st.getItem(SETTINGS_KEY)!)).toEqual({ network: 'testnet-10', features: { kastle: false } });
  });

  it('every storage access is guarded (blocked storage, corrupt JSON, no storage)', async () => {
    expect(saveSettings({ network: 'mainnet' }, throwing)).toBe(false);
    expect(saveSettings({ network: 'mainnet' }, null)).toBe(false);
    expect(readSettings(throwing)).toBeUndefined();
    const st = new MemStorage();
    st.setItem(SETTINGS_KEY, '{not json');
    expect(readSettings(st)).toBeUndefined();
    expect((await loadConfig({ fetch: null, injected: undefined, storage: throwing, search: '' })).network).toBe('mainnet');
  });
});

describe('loadConfig', () => {
  const okFetch = (body: unknown, status = 200) =>
    (async () => ({ ok: status >= 200 && status < 300, status, json: async () => body })) as unknown as typeof fetch;

  it('fetches config.json (layer 2), then injected, settings, query', async () => {
    const st = new MemStorage();
    saveSettings({ registryUrl: './settings.json' }, st);
    const cfg = await loadConfig({
      fetch: okFetch({ network: 'testnet-10', nodeUrl: 'ws://from-file:1', allowQueryOverrides: true }),
      injected: { nodeUrl: 'ws://injected:2' },
      storage: st,
      search: '?indexer=https://q.example',
    });
    expect(cfg).toMatchObject({ network: 'testnet-10', nodeUrl: 'ws://injected:2', registryUrl: './settings.json', indexerUrl: 'https://q.example' });
  });

  it('a missing, failing or malformed config.json is ignored', async () => {
    const boom = (async () => { throw new Error('offline'); }) as unknown as typeof fetch;
    const badJson = (async () => ({ ok: true, json: async () => { throw new SyntaxError('x'); } })) as unknown as typeof fetch;
    for (const f of [okFetch({}, 404), boom, badJson, null]) {
      const r = await loadConfigWithWarnings({ fetch: f, injected: undefined, storage: null, search: '' });
      expect(r.config).toEqual(mergeConfig());
      expect(r.warnings).toEqual([]);
    }
  });

  it('reads window.__KOB_CONFIG__ and location.search from globalThis by default', async () => {
    const g = globalThis as Record<string, unknown>;
    g.__KOB_CONFIG__ = { nodeUrl: 'http://127.0.0.1:9999', features: { test: true } };
    try {
      const cfg = await loadConfig({ fetch: null, storage: null });
      expect(cfg.nodeUrl).toBe('http://127.0.0.1:9999');
      expect(cfg.features.test).toBe(true);
    } finally {
      delete g.__KOB_CONFIG__;
    }
  });
});

describe('extraIndexerUrls (cross-check indexers)', () => {
  it('default none; taken from config.json / injected / settings, validated, de-duplicated, capped; never from the query', () => {
    expect(mergeConfig().extraIndexerUrls).toEqual([]);
    const c = mergeConfig({ file: { extraIndexerUrls: ['https://b.example/', 'https://b.example', 'http://c.example:8080'] } });
    expect(c.extraIndexerUrls).toEqual(['https://b.example', 'http://c.example:8080']);
    expect(mergeConfig({ file: { extraIndexerUrls: ['ftp://x'] } }).extraIndexerUrls).toEqual([]);
    expect(mergeConfig({ file: { extraIndexerUrls: 'https://b.example' } }).extraIndexerUrls).toEqual([]);
    expect(mergeConfig({ file: { extraIndexerUrls: ['https://1', 'https://2', 'https://3', 'https://4', 'https://5'] } }).extraIndexerUrls).toEqual([]);
    expect(mergeConfig({ injected: { allowQueryOverrides: true }, query: '?extraIndexerUrls=https://evil.example' }).extraIndexerUrls).toEqual([]);
  });
});

describe('fees (dynamic priority fee)', () => {
  it('default: dynamic on, maxRate 10000 sompi per gram, 1 KAS per transaction', () => {
    expect(mergeConfig().fees).toEqual({ dynamic: true, maxRate: 10_000, maxFeeKas: 1 });
    expect(DEFAULT_CONFIG.fees).toEqual({ dynamic: true, maxRate: 10_000, maxFeeKas: 1 });
  });

  it('every key can be set by file, injected and settings (later wins); keys are independent', () => {
    expect(mergeConfig({ file: { fees: { dynamic: false } } }).fees).toEqual({ dynamic: false, maxRate: 10_000, maxFeeKas: 1 });
    expect(mergeConfig({ file: { fees: { maxRate: 400, maxFeeKas: 0.25 } }, injected: { fees: { maxRate: 600 } }, settings: { fees: { dynamic: 'off' } } }).fees)
      .toEqual({ dynamic: false, maxRate: 600, maxFeeKas: 0.25 });
    expect(mergeConfig({ injected: { fees: { maxRate: '250', maxFeeKas: '0' } } }).fees).toEqual({ dynamic: true, maxRate: 250, maxFeeKas: 0 });
  });

  it('invalid values are ignored with a warning, the lower layer stays', () => {
    const r = resolveConfig({
      file: { fees: { maxRate: 300, maxFeeKas: 2 } },
      injected: { fees: { dynamic: 'maybe', maxRate: 50, maxFeeKas: -1 } },
      settings: { fees: 'high' },
    });
    expect(r.config.fees).toEqual({ dynamic: true, maxRate: 300, maxFeeKas: 2 });
    expect(r.warnings.map((w) => w.field).sort()).toEqual(['fees', 'fees.dynamic', 'fees.maxFeeKas', 'fees.maxRate']);
  });

  it('maxRate: whole sompi per gram from the relay floor 100 up to 1,000,000', () => {
    for (const ok of [100, 1000, 1_000_000, '100', ' 250 ']) expect(parseMaxRate(ok), String(ok)).not.toBeNull();
    for (const bad of [99, 99.5, 100.5, 1_000_001, -5, Number.NaN, Infinity, '1e3', '12.5', '', null, undefined, true, {}]) expect(parseMaxRate(bad), String(bad)).toBeNull();
  });

  it('maxFeeKas: 0 (no cap) to 1000 KAS, at most 8 decimals', () => {
    for (const ok of [0, 1, 0.5, 0.00000001, 1000, '2.5', '0']) expect(parseMaxFeeKas(ok), String(ok)).not.toBeNull();
    for (const bad of [-0.1, 1000.01, 0.000000001, Number.NaN, Infinity, '1e2', 'abc', '', null, undefined, false]) expect(parseMaxFeeKas(bad), String(bad)).toBeNull();
  });

  it('a link cannot change the fee policy (no query key)', () => {
    expect(queryLayer('?fees=off&maxRate=100')).toEqual({});
  });

  it('saveSettings stores a valid fees object (merging keys) and drops invalid ones', () => {
    const st = new MemStorage();
    expect(saveSettings({ fees: { dynamic: false } }, st)).toBe(true);
    expect(saveSettings({ fees: { maxRate: 500, maxFeeKas: 3 } }, st)).toBe(true);
    expect(readSettings(st)).toEqual({ fees: { dynamic: false, maxRate: 500, maxFeeKas: 3 } });
    expect(saveSettings({ fees: { maxRate: 5 } }, st)).toBe(true);
    expect(readSettings(st)).toEqual({ fees: { dynamic: false, maxFeeKas: 3 } });
    expect(mergeConfig({ settings: readSettings(st) }).fees).toEqual({ dynamic: false, maxRate: 10_000, maxFeeKas: 3 });
  });
});

describe('USD quote tokens and the landing screen', () => {
  const ID = 'ab'.repeat(32);
  it('quoteTokens come from config.json / __KOB_CONFIG__ only', () => {
    expect(resolveConfig({}).config.quoteTokens).toEqual({});
    expect(resolveConfig({ file: { quoteTokens: { [ID.toUpperCase()]: 'USD' } } }).config.quoteTokens).toEqual({ [ID]: 'USD' });
    const r = resolveConfig({ settings: { quoteTokens: { [ID]: 'USD' } } });
    expect(r.config.quoteTokens).toEqual({});
    expect(r.warnings.some((w) => w.field === 'quoteTokens')).toBe(true);
    const bad = resolveConfig({ file: { quoteTokens: { [ID]: 'EUR' } } });
    expect(bad.config.quoteTokens).toEqual({});
    expect(bad.warnings.some((w) => w.field === 'quoteTokens')).toBe(true);
  });
  it('home: the landing page by default, validated', () => {
    expect(resolveConfig({}).config.home).toBe('landing');
    expect(resolveConfig({ file: { home: 'auto' } }).config.home).toBe('auto');
    expect(resolveConfig({ file: { home: 'landing' } }).config.home).toBe('landing');
    expect(resolveConfig({ file: { home: 'list' } }).config.home).toBe('list');
    expect(resolveConfig({ file: { home: `usd:${ID}` } }).config.home).toBe(`usd:${ID}`);
    expect(resolveConfig({ settings: { home: 'kas-usd' } }).config.home).toBe('kas-usd');
    const r = resolveConfig({ file: { home: 'usd:nope' } });
    expect(r.config.home).toBe('landing');
    expect(r.warnings.some((w) => w.field === 'home')).toBe(true);
  });
});

describe('block explorer links (kaspa.stream)', () => {
  const TX = 'ab'.repeat(32);
  it('the default follows the network: tn10.kaspa.stream on testnet-10, kaspa.stream on mainnet', () => {
    expect(explorerTxUrl(resolveConfig({ file: { network: 'testnet-10' } }).config, TX)).toBe(`https://tn10.kaspa.stream/transactions/${TX}`);
    expect(explorerTxUrl(resolveConfig({ file: { network: 'mainnet' } }).config, TX)).toBe(`https://kaspa.stream/transactions/${TX}`);
    expect(explorerBase(resolveConfig({}).config)).toBe('https://kaspa.stream');
  });
  it('explorerUrl overrides the base (config.json / __KOB_CONFIG__ only) and bad ids give no link', () => {
    const c = resolveConfig({ file: { network: 'testnet-10', explorerUrl: 'https://explorer.example/' } }).config;
    expect(explorerTxUrl(c, TX.toUpperCase())).toBe(`https://explorer.example/transactions/${TX}`);
    const r = resolveConfig({ settings: { explorerUrl: 'https://evil.example' } });
    expect(r.config.explorerUrl).toBe('');
    expect(r.warnings.some((w) => w.field === 'explorerUrl')).toBe(true);
    expect(resolveConfig({ file: { explorerUrl: 'ws://x' } }).warnings.some((w) => w.field === 'explorerUrl')).toBe(true);
    expect(explorerTxUrl(c, 'xyz')).toBeNull();
    expect(explorerTxUrl(c, null)).toBeNull();
  });
});

describe('tokenNamesUrl: where the market list reads token names and icons from', () => {
  it('defaults to the kascov.io data set', () => {
    expect(resolveConfig({}).config.tokenNamesUrl).toBe('https://kascov.io/data');
  });
  it('config.json / __KOB_CONFIG__ set it (https only, a trailing slash dropped); an empty value turns the feature off', () => {
    expect(resolveConfig({ file: { tokenNamesUrl: 'https://names.example.org/data/' } }).config.tokenNamesUrl).toBe('https://names.example.org/data');
    expect(resolveConfig({ injected: { tokenNamesUrl: 'https://names.example.org/data' } }).config.tokenNamesUrl).toBe('https://names.example.org/data');
    const off = resolveConfig({ file: { tokenNamesUrl: '' } });
    expect(off.config.tokenNamesUrl).toBe('');
    expect(off.warnings).toEqual([]);
  });
  it('http, other schemes, credentials and junk are refused with a warning and leave the default', () => {
    for (const bad of ['http://names.example.org/data', 'ws://x', 'ftp://x', 'https://u:p@names.example.org', 'names.example.org', 42]) {
      const r = resolveConfig({ file: { tokenNamesUrl: bad } });
      expect(r.config.tokenNamesUrl, String(bad)).toBe('https://kascov.io/data');
      expect(r.warnings.some((w) => w.field === 'tokenNamesUrl'), String(bad)).toBe(true);
    }
  });
  it('a stored setting or a link must not repoint it', () => {
    const r = resolveConfig({ settings: { tokenNamesUrl: 'https://evil.example/data' } });
    expect(r.config.tokenNamesUrl).toBe('https://kascov.io/data');
    expect(r.warnings.some((w) => w.field === 'tokenNamesUrl')).toBe(true);
  });
});

describe('logoBlocklistUrl and ipfsGatewayUrl: where the token-logo blocklist and the IPFS gateway are', () => {
  it('default to the indexer blocklist (empty = beside the indexer) and dweb.link', () => {
    const c = resolveConfig({}).config;
    expect([c.logoBlocklistUrl, c.ipfsGatewayUrl]).toEqual(['', 'https://dweb.link/ipfs']);
  });
  it('config.json / __KOB_CONFIG__ set them (a trailing slash dropped); an empty gateway turns ipfs:// logos off', () => {
    const r = resolveConfig({ file: { logoBlocklistUrl: 'https://lists.example.org/v1/logo-blocklist/', ipfsGatewayUrl: 'https://gw.example.org/ipfs/' } });
    expect([r.config.logoBlocklistUrl, r.config.ipfsGatewayUrl, r.warnings]).toEqual(['https://lists.example.org/v1/logo-blocklist', 'https://gw.example.org/ipfs', []]);
    expect(resolveConfig({ injected: { ipfsGatewayUrl: '' } }).config.ipfsGatewayUrl).toBe('');
  });
  it('junk, credentials and (for the gateway) http are refused with a warning', () => {
    for (const bad of ['ftp://x', 'https://u:p@x.example', 'lists.example.org', 42]) {
      const r = resolveConfig({ file: { logoBlocklistUrl: bad } });
      expect(r.config.logoBlocklistUrl, String(bad)).toBe('');
      expect(r.warnings.some((w) => w.field === 'logoBlocklistUrl'), String(bad)).toBe(true);
    }
    const r = resolveConfig({ file: { ipfsGatewayUrl: 'http://gw.example.org/ipfs' } });
    expect(r.config.ipfsGatewayUrl).toBe('https://dweb.link/ipfs');
    expect(r.warnings.some((w) => w.field === 'ipfsGatewayUrl')).toBe(true);
  });
  it('a stored setting or a link must not repoint either', () => {
    const r = resolveConfig({ settings: { logoBlocklistUrl: 'https://evil.example/v1/logo-blocklist', ipfsGatewayUrl: 'https://evil.example/ipfs' } });
    expect([r.config.logoBlocklistUrl, r.config.ipfsGatewayUrl]).toEqual(['', 'https://dweb.link/ipfs']);
    expect(r.warnings.map((w) => w.field).sort()).toEqual(['ipfsGatewayUrl', 'logoBlocklistUrl']);
  });
});

describe('stored node / indexer overrides', () => {
  it('a registry URL saved in this browser that differs from the deployment is reported; the same one is not', () => {
    const r = resolveConfig({ settings: { registryUrl: 'https://reg.example/tokens.json' } });
    expect(r.storedOverrides).toEqual([{ field: 'registryUrl', value: 'https://reg.example/tokens.json', deployment: './registry/tokens.json' }]);
    expect(resolveConfig({ settings: { registryUrl: './registry/tokens.json' } }).storedOverrides).toEqual([]);
  });

  it('a node or indexer saved in this browser that differs from the deployment is reported', () => {
    const r = resolveConfig({ file: { indexerUrl: 'https://idx.example' }, settings: { indexerUrl: 'https://other.example', nodeUrl: 'wss://node.example' } });
    expect(r.storedOverrides).toEqual([
      { field: 'indexerUrl', value: 'https://other.example', deployment: 'https://idx.example' },
      { field: 'nodeUrl', value: 'wss://node.example', deployment: '' },
    ]);
  });

  it('nothing is reported for the same value, no stored value, or a value a link replaced', () => {
    expect(resolveConfig({ file: { indexerUrl: 'https://idx.example' }, settings: { indexerUrl: 'https://idx.example' } }).storedOverrides).toEqual([]);
    expect(resolveConfig({ file: { indexerUrl: 'https://idx.example' } }).storedOverrides).toEqual([]);
    const linked = resolveConfig({ file: { allowQueryOverrides: true }, settings: { indexerUrl: 'https://other.example' }, query: '?indexer=https://q.example' });
    expect(linked.config.indexerUrl).toBe('https://q.example');
    expect(linked.storedOverrides).toEqual([]);
  });
});

describe("the deployment's servers belong to the deployment's network", () => {
  const file = {
    network: 'testnet-10', indexerUrl: 'https://tn.example', nodeUrl: 'wss://tn.example/wrpc', extraIndexerUrls: ['https://tn2.example'], registryUrl: 'https://tn.example/registry.json',
    explorerUrl: 'https://explorer.tn.example', logoBlocklistUrl: 'https://tn.example/blocklist', home: `market:${'a'.repeat(64)}`, quoteTokens: { ['b'.repeat(64)]: 'USD' },
  };

  it("the deployment's own network keeps them, and says which network that is", () => {
    const c = resolveConfig({ file }).config;
    expect(c).toMatchObject({ network: 'testnet-10', deploymentNetwork: 'testnet-10', indexerUrl: 'https://tn.example', nodeUrl: 'wss://tn.example/wrpc', registryUrl: 'https://tn.example/registry.json' });
    // a stored network equal to the deployment's changes nothing
    expect(resolveConfig({ file, settings: { network: 'testnet-10' } }).config).toEqual(c);
  });

  it('a stored network of the other one drops the indexer, further indexers, node, registry, explorer, blocklist, dollar token and market-bound landing screen', () => {
    const r = resolveConfig({ file, settings: { network: 'mainnet' } });
    expect(r.config).toMatchObject({
      network: 'mainnet', deploymentNetwork: 'testnet-10', indexerUrl: '', nodeUrl: '', extraIndexerUrls: [], registryUrl: './registry/tokens.json', explorerUrl: '',
      logoBlocklistUrl: '', quoteTokens: {}, home: 'landing',
    });
    expect(explorerBase(r.config)).toBe('https://kaspa.stream');
    expect(r.storedOverrides).toEqual([]);
  });

  it('what the stored setting names itself stays (it chose those servers for that network); a landing screen that is not market-bound stays', () => {
    const r = resolveConfig({ file: { ...file, home: 'list' }, settings: { network: 'mainnet', indexerUrl: 'https://main.example', registryUrl: './mine.json' } });
    expect(r.config).toMatchObject({ network: 'mainnet', indexerUrl: 'https://main.example', nodeUrl: '', registryUrl: './mine.json', home: 'list' });
    expect(r.storedOverrides.map((o) => o.field)).toEqual(['indexerUrl', 'registryUrl']);
  });

  it('a link that changes the network (allowQueryOverrides) drops them too, but keeps the servers it names', () => {
    const r = resolveConfig({ file: { ...file, allowQueryOverrides: true }, query: '?network=mainnet&node=wss://q.example/wrpc' });
    expect(r.config).toMatchObject({ network: 'mainnet', indexerUrl: '', nodeUrl: 'wss://q.example/wrpc' });
  });

  it('lockNetwork: from the deployment only, a flag', () => {
    expect(resolveConfig({ file: { lockNetwork: true } }).config.lockNetwork).toBe(true);
    expect(resolveConfig({ injected: { lockNetwork: 'yes' } }).config.lockNetwork).toBe(true);
    const r = resolveConfig({ settings: { lockNetwork: true } });
    expect(r.config.lockNetwork).toBe(false);
    expect(r.warnings.map((w) => w.field)).toEqual(['lockNetwork']);
    expect(resolveConfig({ file: { lockNetwork: 'maybe' } }).warnings.map((w) => w.field)).toEqual(['lockNetwork']);
  });
});

describe('per-network servers (`networks`) and the default network by host name (`hostNetworks`)', () => {
  const tusd = 'b'.repeat(64);
  // the launch config: one deployment for both hosts, mainnet servers at the top level,
  // testnet-10's in `networks`
  const launch = {
    network: 'mainnet', indexerUrl: 'https://kob-api.example', extraIndexerUrls: ['https://kob-api2.example'], nodeUrl: 'wss://node.example/kaspa/mainnet/wrpc/json',
    explorerUrl: 'https://explorer.example', home: `market:${'a'.repeat(64)}`,
    networks: {
      'testnet-10': {
        indexerUrl: 'https://kob-api-tn10.example', extraIndexerUrls: [], registryUrl: './registry/testnet-10/tokens.json', quoteTokens: { [tusd]: 'USD' }, home: 'kas-usd',
      },
    },
    hostNetworks: { 'kob.example': 'mainnet', 'kob-tn10.example': 'testnet-10' },
  };
  const tn10 = {
    network: 'testnet-10', deploymentNetwork: 'mainnet', serverNetworks: ['mainnet', 'testnet-10'], indexerUrl: 'https://kob-api-tn10.example', extraIndexerUrls: [], nodeUrl: '',
    registryUrl: './registry/testnet-10/tokens.json', explorerUrl: '', logoBlocklistUrl: '', quoteTokens: { [tusd]: 'USD' }, home: 'kas-usd',
  };
  const main = {
    network: 'mainnet', deploymentNetwork: 'mainnet', indexerUrl: 'https://kob-api.example', extraIndexerUrls: ['https://kob-api2.example'], nodeUrl: 'wss://node.example/kaspa/mainnet/wrpc/json',
    registryUrl: './registry/tokens.json', explorerUrl: 'https://explorer.example', quoteTokens: {}, home: `market:${'a'.repeat(64)}`,
  };

  it('an old config.json (no `networks`, no `hostNetworks`) resolves as before, whatever the host', () => {
    const old = { network: 'testnet-10', indexerUrl: 'https://tn.example', nodeUrl: 'wss://tn.example/wrpc', lockNetwork: true };
    const r = resolveConfig({ file: old });
    expect(r.warnings).toEqual([]);
    expect(r.config).toMatchObject({ network: 'testnet-10', deploymentNetwork: 'testnet-10', serverNetworks: ['testnet-10'], indexerUrl: 'https://tn.example', nodeUrl: 'wss://tn.example/wrpc' });
    expect(resolveConfig({ file: old, host: 'kob-tn10.kaspa.ag' })).toEqual(r);
    expect(resolveConfig({ file: old, settings: { network: 'mainnet' }, host: 'kob.kaspa.ag' }).config).toMatchObject({ network: 'mainnet', indexerUrl: '', nodeUrl: '', serverNetworks: ['testnet-10'] });
  });

  it('the host picks the default network and its servers; the top-level ones never leak onto testnet-10 (a field the entry leaves out is the default)', () => {
    const r = resolveConfig({ file: launch, host: 'kob-tn10.example' });
    expect(r.warnings).toEqual([]);
    expect(r.config).toMatchObject(tn10);
    expect(r.storedOverrides).toEqual([]);
    expect(resolveConfig({ file: launch, host: 'kob.example' }).config).toMatchObject(main);
    // exact match (case and a trailing dot aside); another host gets the deployment's network
    expect(resolveConfig({ file: launch, host: 'KOB-TN10.example.' }).config.network).toBe('testnet-10');
    expect(resolveConfig({ file: launch, host: 'www.kob-tn10.example' }).config).toMatchObject(main);
    expect(resolveConfig({ file: launch, host: 'localhost' }).config).toMatchObject(main);
    expect(resolveConfig({ file: launch }).config).toMatchObject(main);
  });

  it('a network without an entry falls back to the defaults (no indexer, the public node, the bundled registry)', () => {
    const { networks: _n, ...noMap } = launch;
    expect(resolveConfig({ file: noMap, host: 'kob-tn10.example' }).config).toMatchObject({
      network: 'testnet-10', serverNetworks: ['mainnet'], indexerUrl: '', extraIndexerUrls: [], nodeUrl: '', registryUrl: './registry/tokens.json', explorerUrl: '', quoteTokens: {}, home: 'landing',
    });
  });

  it("an entry for the deployment's own network overrides the top-level fields it names", () => {
    const c = resolveConfig({ file: { ...launch, networks: { mainnet: { nodeUrl: 'wss://other.example/wrpc' } } } }).config;
    expect(c).toMatchObject({ ...main, nodeUrl: 'wss://other.example/wrpc', serverNetworks: ['mainnet'] });
  });

  it('a stored choice of network beats the host on that browser, both ways', () => {
    expect(resolveConfig({ file: launch, host: 'kob-tn10.example', settings: { network: 'mainnet' } }).config).toMatchObject(main);
    expect(resolveConfig({ file: launch, host: 'kob.example', settings: { network: 'testnet-10' } }).config).toMatchObject(tn10);
    // a stored network equal to the host's changes nothing
    expect(resolveConfig({ file: launch, host: 'kob-tn10.example', settings: { network: 'testnet-10' } }).config).toEqual(resolveConfig({ file: launch, host: 'kob-tn10.example' }).config);
  });

  it('a server the stored setting or a link names still wins, on a network of the map too', () => {
    const r = resolveConfig({ file: launch, host: 'kob-tn10.example', settings: { indexerUrl: 'https://mine.example' } });
    expect(r.config).toMatchObject({ ...tn10, indexerUrl: 'https://mine.example' });
    expect(r.storedOverrides).toEqual([{ field: 'indexerUrl', value: 'https://mine.example', deployment: 'https://kob-api-tn10.example' }]);
    const s = resolveConfig({ file: launch, host: 'kob.example', settings: { network: 'testnet-10', nodeUrl: 'wss://mynode.example/wrpc', home: 'list' } });
    expect(s.config).toMatchObject({ ...tn10, nodeUrl: 'wss://mynode.example/wrpc', home: 'list' });
    expect(s.storedOverrides).toEqual([{ field: 'nodeUrl', value: 'wss://mynode.example/wrpc', deployment: '' }]);
    const q = resolveConfig({ file: { ...launch, allowQueryOverrides: true }, host: 'kob.example', query: '?network=testnet-10&indexer=https://q.example' });
    expect(q.config).toMatchObject({ ...tn10, indexerUrl: 'https://q.example' });
  });

  it('__KOB_CONFIG__ overrides config.json entry by entry, field by field', () => {
    const c = resolveConfig({ file: launch, injected: { networks: { 'testnet-10': { nodeUrl: 'wss://inj.example/wrpc' } }, hostNetworks: { 'kob.example': 'testnet-10' } }, host: 'kob.example' }).config;
    expect(c).toMatchObject({ ...tn10, nodeUrl: 'wss://inj.example/wrpc' });
  });

  it('a server URL with a query string or a fragment is ignored with a warning, on every layer and in every field', () => {
    const q = (u: string) => resolveConfig({ file: { indexerUrl: u, nodeUrl: u.replace('https', 'wss'), extraIndexerUrls: [u], registryUrl: u, explorerUrl: u, logoBlocklistUrl: u, tokenNamesUrl: u, ipfsGatewayUrl: u } });
    for (const u of ['https://a.example?key=1', 'https://a.example/x#f', 'https://a.example/?']) {
      const r = q(u);
      expect(r.warnings.map((w) => w.field).sort(), u).toEqual(['explorerUrl', 'extraIndexerUrls', 'indexerUrl', 'ipfsGatewayUrl', 'logoBlocklistUrl', 'nodeUrl', 'registryUrl', 'tokenNamesUrl']);
      expect(r.config).toMatchObject({ indexerUrl: '', nodeUrl: '', extraIndexerUrls: [], registryUrl: './registry/tokens.json', explorerUrl: '', logoBlocklistUrl: '' });
    }
    expect(resolveConfig({ file: { indexerUrl: 'https://a.example/v1' } }).warnings).toEqual([]);
    // a stored setting and a link: the same rule
    expect(resolveConfig({ settings: { indexerUrl: 'https://a.example?k=1' } }).config.indexerUrl).toBe('');
    expect(resolveConfig({ file: { allowQueryOverrides: true }, query: 'indexer=' + encodeURIComponent('https://a.example?k=1') }).config.indexerUrl).toBe('');
  });

  it('invalid entries are reported and ignored; both maps are deployment-only', () => {
    const r = resolveConfig({
      file: {
        network: 'mainnet',
        networks: {
          testnet: { indexerUrl: 'https://x.example' },
          'testnet-10': { indexerUrl: 'https://tn.example?key=1', nodeUrl: 'ftp://n.example', extraIndexerUrls: ['https://a.example#x'], registryUrl: './r.json', lockNetwork: true, network: 'mainnet' },
          mainnet: 'https://m.example',
        },
        hostNetworks: { '*.kaspa.ag': 'mainnet', 'kob.kaspa.ag:443': 'mainnet', 'a.example/x': 'mainnet', 'b.example': 'testnet', 'C.example': 'testnet-10' },
      },
      host: 'c.example',
    });
    expect(r.warnings.map((w) => w.field)).toEqual([
      'networks.testnet', 'networks.testnet-10.indexerUrl', 'networks.testnet-10.extraIndexerUrls', 'networks.testnet-10.lockNetwork', 'networks.testnet-10.network',
      'networks.testnet-10.nodeUrl', 'networks.mainnet', 'hostNetworks.*.kaspa.ag', 'hostNetworks.kob.kaspa.ag:443', 'hostNetworks.a.example/x', 'hostNetworks.b.example',
    ]);
    expect(r.config).toMatchObject({ network: 'testnet-10', serverNetworks: ['mainnet', 'testnet-10'], indexerUrl: '', nodeUrl: '', extraIndexerUrls: [], registryUrl: './r.json' });
    expect(resolveConfig({ file: { networks: [] } }).warnings.map((w) => w.field)).toEqual(['networks']);
    expect(resolveConfig({ file: { hostNetworks: 'kob.example=mainnet' } }).warnings.map((w) => w.field)).toEqual(['hostNetworks']);
    const stored = resolveConfig({ file: { network: 'mainnet' }, settings: { networks: { mainnet: { indexerUrl: 'https://s.example' } }, hostNetworks: { 'x.example': 'testnet-10' } }, host: 'x.example' });
    expect(stored.warnings.map((w) => w.field)).toEqual(['networks', 'hostNetworks']);
    expect(stored.config).toMatchObject({ network: 'mainnet', indexerUrl: '' });
  });

  it('loadConfig reads the host from location (or deps.hostname)', async () => {
    const fetchJson = (async () => new Response(JSON.stringify(launch))) as unknown as typeof fetch;
    const c = await loadConfig({ fetch: fetchJson, injected: undefined, storage: new MemStorage(), search: '', hostname: 'kob-tn10.example' });
    expect(c).toMatchObject(tn10);
  });
});

describe('host names that show only the landing page (`landingOnlyHosts`)', () => {
  const file = { network: 'testnet-10', indexerUrl: 'https://kob-api.example', landingOnlyHosts: ['kob.example'] };

  it('is on for a listed host only (case and a trailing dot aside), and off by default', () => {
    expect(DEFAULT_CONFIG.landingOnly).toBe(false);
    const r = resolveConfig({ file, host: 'kob.example' });
    expect(r.warnings).toEqual([]);
    expect(r.config).toMatchObject({ landingOnly: true, network: 'testnet-10', indexerUrl: 'https://kob-api.example' });
    expect(resolveConfig({ file, host: 'KOB.example.' }).config.landingOnly).toBe(true);
    for (const host of ['kob-tn10.example', 'www.kob.example', 'localhost', '']) expect(resolveConfig({ file, host }).config.landingOnly, host).toBe(false);
    expect(resolveConfig({ file }).config.landingOnly).toBe(false);
    expect(resolveConfig({ host: 'kob.example' }).config.landingOnly).toBe(false);
  });

  it('config.json and __KOB_CONFIG__ both add hosts; a stored setting or a network switch does not change it', () => {
    expect(resolveConfig({ file, injected: { landingOnlyHosts: ['other.example'] }, host: 'kob.example' }).config.landingOnly).toBe(true);
    expect(resolveConfig({ file, injected: { landingOnlyHosts: ['other.example'] }, host: 'other.example' }).config.landingOnly).toBe(true);
    const launch = { ...file, network: 'mainnet', networks: { 'testnet-10': { indexerUrl: 'https://tn.example' } }, hostNetworks: { 'kob.example': 'testnet-10' } };
    expect(resolveConfig({ file: launch, settings: { network: 'mainnet' }, host: 'kob.example' }).config).toMatchObject({ landingOnly: true, network: 'mainnet' });
  });

  it('invalid entries are reported and ignored; it is deployment-only', () => {
    const r = resolveConfig({ file: { landingOnlyHosts: ['*.example', 'kob.example:443', 'a.example/x', 'https://b.example', 7, 'C.example', 'c.example'] }, host: 'c.example' });
    expect(r.warnings.map((w) => w.field)).toEqual(['landingOnlyHosts.*.example', 'landingOnlyHosts.kob.example:443', 'landingOnlyHosts.a.example/x', 'landingOnlyHosts.https://b.example', 'landingOnlyHosts.7']);
    expect(r.config.landingOnly).toBe(true);
    expect(resolveConfig({ file: { landingOnlyHosts: 'kob.example' }, host: 'kob.example' })).toMatchObject({ config: { landingOnly: false }, warnings: [{ field: 'landingOnlyHosts' }] });
    const stored = resolveConfig({ settings: { landingOnlyHosts: ['x.example'] }, host: 'x.example' });
    expect(stored.warnings).toEqual([{ layer: 'settings', field: 'landingOnlyHosts', message: 'only honoured in config.json / window.__KOB_CONFIG__, ignored' }]);
    expect(stored.config.landingOnly).toBe(false);
  });

  it('loadConfig reads the host from location (or deps.hostname)', async () => {
    const fetchJson = (async () => new Response(JSON.stringify(file))) as unknown as typeof fetch;
    expect(await loadConfig({ fetch: fetchJson, injected: undefined, storage: new MemStorage(), search: '', hostname: 'kob.example' })).toMatchObject({ landingOnly: true });
    expect(await loadConfig({ fetch: fetchJson, injected: undefined, storage: new MemStorage(), search: '', hostname: 'kob-tn10.example' })).toMatchObject({ landingOnly: false });
  });
});

describe('incident: an operator notice from the deployment (a banner only)', () => {
  it('is read from config.json only, as plain text, with an optional date and https link', () => {
    const r = resolveConfig({ file: { incident: { message: '  Indexer  maintenance:\nbooks may lag.  ', since: '2026-11-23T10:00:00Z', url: 'https://status.example/incident/1?x=1' } } });
    expect(r.warnings).toEqual([]);
    expect(r.config.incident).toEqual({ message: 'Indexer maintenance: books may lag.', since: '2026-11-23T10:00:00.000Z', url: 'https://status.example/incident/1?x=1' });
    expect(resolveConfig({ file: { incident: { message: 'Down' } } }).config.incident).toEqual({ message: 'Down', since: null, url: null });
    // a link or a stored setting cannot set one
    const s = resolveConfig({ settings: { incident: { message: 'fake' } } });
    expect(s.config.incident).toBeNull();
    expect(s.warnings.map((w) => w.field)).toEqual(['incident']);
    expect(mergeConfig().incident).toBeNull();
  });

  it('a malformed one is ignored with a warning, never breaks the config', () => {
    for (const bad of [
      'text', null, {}, { message: '' }, { message: '   ' }, { message: 5 }, { message: 'x', url: 'http://status.example' }, { message: 'x', url: 'javascript:alert(1)' },
      { message: 'x', url: 'https://u:p@status.example' }, { message: 'x', since: 'yesterday' }, { message: 'x', since: 5 }, { message: 'x', html: '<b>' },
    ]) {
      const r = resolveConfig({ file: { indexerUrl: 'https://idx.example', incident: bad } });
      expect(r.config.incident, JSON.stringify(bad)).toBeNull();
      expect(r.config.indexerUrl).toBe('https://idx.example');
      expect(r.warnings.map((w) => w.field)).toContain('incident');
    }
  });

  it('markup stays text, invisible and control characters go, and a long message is cut', () => {
    expect(resolveConfig({ file: { incident: { message: '<img src=x onerror=alert(1)>‮evil\u0007' } } }).config.incident!.message).toBe('<img src=x onerror=alert(1)> evil');
    const long = resolveConfig({ file: { incident: { message: 'a'.repeat(1000) } } }).config.incident!.message;
    expect([...long]).toHaveLength(280);
    expect(long.endsWith('…')).toBe(true);
  });
});
