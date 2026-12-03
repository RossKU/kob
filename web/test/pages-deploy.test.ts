// The public deployment's helpers (.github/workflows/deploy-pages.yml): config.json from the KOB_PAGES_* variables (scripts/pages-config.mjs)
// and the post-deploy check (scripts/check-pages.mjs) with its hourly repeat (scripts/site-drift.mjs), run against a local host that applies public/_headers the way Cloudflare Pages does.
import { afterAll, beforeAll, describe, expect, it } from 'vitest';
import { spawn, spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { createServer, type Server } from 'node:http';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { noindexDist, pagesConfig, programRegistry, writeDeployment } from '../scripts/pages-config.mjs';
import { checkPages, checkProtected, parseHashes } from '../scripts/check-pages.mjs';
import { checkSites, driftReport, findLiveDeploy, GRACE_MS, ISSUE_TITLE, PRODUCTION_STEP, UPLOAD_STEP } from '../scripts/site-drift.mjs';
import { ensureDomain, hostOf, pagesDevHost, zoneCandidates } from '../scripts/pages-domain.mjs';
import { DEFAULT_REGISTRY_PATH } from '../registry-pin.mjs';
import { resolveConfig, sanitizeLayer, type ConfigWarning } from '../src/config';
import { parseRegistry } from '../src/kob/registry';
import { loadKobNode } from '../src/kob/wasm.node';

const IDX = 'https://idx.example.org';

describe('pages-config: config.json from the repository variables', () => {
  it('defaults to testnet-10 and the public resolver, and the app takes the file without a warning', () => {
    const { config, errors, notes } = pagesConfig({ KOB_PAGES_INDEXER_URL: `${IDX}/`, KOB_PAGES_EXTRA_INDEXER_URLS: ' https://b.example.net, https://c.example.com/kob ' });
    expect(errors).toEqual([]);
    expect(config).toEqual({ network: 'testnet-10', indexerUrl: IDX, extraIndexerUrls: ['https://b.example.net', 'https://c.example.com/kob'], nodeUrl: '', lockNetwork: true });
    expect(notes.join(' ')).toContain('resolver');
    const warnings: ConfigWarning[] = [];
    const patch = sanitizeLayer('config.json', JSON.parse(JSON.stringify(config)), false, warnings);
    expect(warnings).toEqual([]);
    expect(patch).toMatchObject({ network: 'testnet-10', indexerUrl: IDX, nodeUrl: '', extraIndexerUrls: config!.extraIndexerUrls });
  });

  it('KOB_PAGES_INCIDENT_*: an incident banner the app takes without a warning; a wrong one is an error', () => {
    const { config, errors } = pagesConfig({ KOB_PAGES_INDEXER_URL: IDX, KOB_PAGES_INCIDENT_MESSAGE: ' Indexer maintenance:\n books may lag. ', KOB_PAGES_INCIDENT_SINCE: '2026-11-23T10:00Z', KOB_PAGES_INCIDENT_URL: 'https://status.example.org/1' });
    expect(errors).toEqual([]);
    expect(config!.incident).toEqual({ message: 'Indexer maintenance: books may lag.', since: '2026-11-23T10:00Z', url: 'https://status.example.org/1' });
    const warnings: ConfigWarning[] = [];
    const patch = sanitizeLayer('config.json', JSON.parse(JSON.stringify(config)), false, warnings);
    expect(warnings).toEqual([]);
    expect(patch.incident).toEqual({ message: 'Indexer maintenance: books may lag.', since: '2026-11-23T10:00:00.000Z', url: 'https://status.example.org/1' });
    // unset: no incident
    expect(pagesConfig({ KOB_PAGES_INDEXER_URL: IDX }).config).not.toHaveProperty('incident');
    for (const env of [
      { KOB_PAGES_INCIDENT_URL: 'https://status.example.org' },
      { KOB_PAGES_INCIDENT_MESSAGE: 'x', KOB_PAGES_INCIDENT_URL: 'http://status.example.org' },
      { KOB_PAGES_INCIDENT_MESSAGE: 'x', KOB_PAGES_INCIDENT_SINCE: 'yesterday' },
      { KOB_PAGES_INCIDENT_MESSAGE: 'x'.repeat(281) },
    ]) expect(pagesConfig({ KOB_PAGES_INDEXER_URL: IDX, ...env }).errors.join(' '), JSON.stringify(env)).toContain('KOB_PAGES_INCIDENT');
  });

  it('a node URL without its wRPC path gets a note (a bare public host answers 404 at the handshake); with the path none', () => {
    const note = (nodeUrl: string) => pagesConfig({ KOB_PAGES_INDEXER_URL: IDX, KOB_PAGES_NODE_URL: nodeUrl }).notes.filter((n) => n.startsWith('KOB_PAGES_NODE_URL'));
    expect(note('wss://node.example.org')).toEqual([expect.stringContaining('has no /wrpc/ path; a public node needs the whole endpoint, e.g. wss://<host>/kaspa/testnet-10/wrpc/json')]);
    expect(note('wss://node.example.org/kaspa/testnet-10/wrpc/json')).toEqual([]);
    // an empty value: the resolver note, no error
    const empty = pagesConfig({ KOB_PAGES_INDEXER_URL: IDX });
    expect(empty.errors).toEqual([]);
    expect(empty.notes.join(' ')).toContain('SDK resolver names');
  });

  it('takes mainnet, a second indexer, a wss node and an explorer', () => {
    const { config, errors } = pagesConfig({ KOB_PAGES_NETWORK: 'mainnet', KOB_PAGES_INDEXER_URL: IDX, KOB_PAGES_EXTRA_INDEXER_URLS: 'https://b.example.net', KOB_PAGES_NODE_URL: 'wss://node.example.org/kaspa', KOB_PAGES_EXPLORER_URL: 'https://explorer.example.org/' });
    expect(errors).toEqual([]);
    expect(config).toEqual({ network: 'mainnet', indexerUrl: IDX, extraIndexerUrls: ['https://b.example.net'], nodeUrl: 'wss://node.example.org/kaspa', explorerUrl: 'https://explorer.example.org', lockNetwork: true });
    const warnings: ConfigWarning[] = [];
    sanitizeLayer('config.json', config, false, warnings);
    expect(warnings).toEqual([]);
  });

  it('KOB_PAGES_TOKEN_NAMES_URL: unset or blank is the default of the app (no key), a public https URL is taken, `off` turns the names off (an empty string in config.json)', () => {
    expect(pagesConfig({ KOB_PAGES_INDEXER_URL: IDX }).config).not.toHaveProperty('tokenNamesUrl');
    expect(pagesConfig({ KOB_PAGES_INDEXER_URL: IDX, KOB_PAGES_TOKEN_NAMES_URL: '  ' }).config).not.toHaveProperty('tokenNamesUrl');
    const own = pagesConfig({ KOB_PAGES_INDEXER_URL: IDX, KOB_PAGES_TOKEN_NAMES_URL: 'https://names.example.org/data/' });
    expect(own.errors).toEqual([]);
    expect(own.config).toMatchObject({ tokenNamesUrl: 'https://names.example.org/data' });
    const off = pagesConfig({ KOB_PAGES_INDEXER_URL: IDX, KOB_PAGES_TOKEN_NAMES_URL: 'off' });
    expect(off.config).toMatchObject({ tokenNamesUrl: '' });
    expect(off.notes.join(' ')).toContain('no token names');
    // and the app accepts every one of them
    for (const c of [own.config, off.config]) {
      const warnings: ConfigWarning[] = [];
      sanitizeLayer('config.json', c, false, warnings);
      expect(warnings).toEqual([]);
    }
  });

  it.each([
    [{}, 'KOB_PAGES_INDEXER_URL is empty'],
    [{ KOB_PAGES_INDEXER_URL: IDX, KOB_PAGES_TOKEN_NAMES_URL: 'http://names.example.org/data' }, 'must use https'],
    [{ KOB_PAGES_INDEXER_URL: IDX, KOB_PAGES_TOKEN_NAMES_URL: 'https://localhost/data' }, 'not a public host'],
    [{ KOB_PAGES_INDEXER_URL: IDX, KOB_PAGES_TOKEN_NAMES_URL: 'https://names.example.org/data?key=1' }, 'query'],
    [{ KOB_PAGES_INDEXER_URL: IDX, KOB_PAGES_TOKEN_NAMES_URL: 'names.example.org' }, 'not a URL'],
    [{ KOB_PAGES_INDEXER_URL: '   ' }, 'KOB_PAGES_INDEXER_URL is empty'],
    [{ KOB_PAGES_INDEXER_URL: 'http://idx.example.org' }, 'must use https'],
    [{ KOB_PAGES_INDEXER_URL: 'wss://idx.example.org' }, 'must use https'],
    [{ KOB_PAGES_INDEXER_URL: 'https://localhost:8090' }, 'not a public host'],
    [{ KOB_PAGES_INDEXER_URL: 'https://127.0.0.1:8090' }, 'not a public host'],
    [{ KOB_PAGES_INDEXER_URL: 'https://192.168.1.10' }, 'not a public host'],
    [{ KOB_PAGES_INDEXER_URL: 'https://[::1]:8090' }, 'not a public host'],
    [{ KOB_PAGES_INDEXER_URL: 'https://idx.example.org/?apikey=1' }, 'query'],
    [{ KOB_PAGES_INDEXER_URL: 'https://u:p@idx.example.org' }, 'password'],
    [{ KOB_PAGES_INDEXER_URL: 'idx.example.org' }, 'not a URL'],
    [{ KOB_PAGES_INDEXER_URL: IDX, KOB_PAGES_NODE_URL: 'ws://node.example.org:17210' }, 'must use wss'],
    [{ KOB_PAGES_INDEXER_URL: IDX, KOB_PAGES_NODE_URL: 'https://node.example.org' }, 'must use wss'],
    [{ KOB_PAGES_INDEXER_URL: IDX, KOB_PAGES_EXTRA_INDEXER_URLS: 'https://IDX.example.org:443/' }, 'already listed'],
    [{ KOB_PAGES_INDEXER_URL: IDX, KOB_PAGES_EXTRA_INDEXER_URLS: 'https://a.example,https://b.example,https://c.example,https://d.example,https://e.example' }, 'at most 4'],
    [{ KOB_PAGES_INDEXER_URL: IDX, KOB_PAGES_EXPLORER_URL: 'http://explorer.example.org' }, 'must use https'],
    [{ KOB_PAGES_INDEXER_URL: IDX, KOB_PAGES_NETWORK: 'testnet-11' }, 'testnet-10 or mainnet'],
  ])('refuses %j', (env, message) => {
    const { config, errors } = pagesConfig(env);
    expect(config).toBeNull();
    expect(errors.join('\n')).toContain(message);
  });

  it('testnet-10 ships the supported programs with no token entries; the app accepts the file for testnet-10', () => {
    const shipped = JSON.parse(readFileSync(DEFAULT_REGISTRY_PATH, 'utf8'));
    const text = programRegistry(JSON.stringify(shipped), 'testnet-10');
    const doc = JSON.parse(text);
    expect(doc.network).toBe('testnet-10');
    expect(doc.tokens).toEqual([]);
    expect(doc.$schema).toBeUndefined();
    expect(doc.templates).toEqual(shipped.templates);
    const reg = parseRegistry(text, { kob: loadKobNode(), network: 'testnet-10' });
    expect(reg.templateChecks.length).toBe(shipped.templates.length);
    expect(() => parseRegistry(text, { kob: loadKobNode(), network: 'mainnet' })).toThrow();
  });

  it('a single indexer is allowed on both networks (the start price of a market order rests on the node check; a second indexer is an optional extra)', () => {
    expect(pagesConfig({ KOB_PAGES_NETWORK: 'mainnet', KOB_PAGES_INDEXER_URL: IDX }).errors).toEqual([]);
    expect(pagesConfig({ KOB_PAGES_NETWORK: 'testnet-10', KOB_PAGES_INDEXER_URL: IDX }).errors).toEqual([]);
    // the primary listed again is still no second indexer
    expect(pagesConfig({ KOB_PAGES_NETWORK: 'mainnet', KOB_PAGES_INDEXER_URL: IDX, KOB_PAGES_EXTRA_INDEXER_URLS: IDX }).config).toBeNull();
  });

  it('pins the site to its network unless KOB_PAGES_NETWORK_SWITCH asks for the header switch (no mainnet switch on a public site before the launch)', () => {
    const base = { KOB_PAGES_NETWORK: 'testnet-10', KOB_PAGES_INDEXER_URL: IDX };
    expect(pagesConfig(base).config?.lockNetwork).toBe(true);
    for (const v of ['1', 'true', ' TRUE ']) expect(pagesConfig({ ...base, KOB_PAGES_NETWORK_SWITCH: v }).config).not.toHaveProperty('lockNetwork');
    expect(pagesConfig({ ...base, KOB_PAGES_NETWORK_SWITCH: '0' }).config?.lockNetwork).toBe(true);
  });

  it('writes config.json, and the program list only on testnet-10 (mainnet keeps the pinned registry of build:release)', () => {
    const dir = mkdtempSync(join(tmpdir(), 'kob-pages-'));
    try {
      const tn = writeDeployment(dir, { network: 'testnet-10', indexerUrl: IDX, extraIndexerUrls: [], nodeUrl: '' });
      expect(tn.map((f) => f.path)).toEqual(['config.json', 'registry/tokens.json']);
      expect(JSON.parse(readFileSync(join(dir, 'config.json'), 'utf8')).indexerUrl).toBe(IDX);
      writeFileSync(join(dir, 'registry', 'tokens.json'), 'pinned');
      const main = writeDeployment(dir, { network: 'mainnet', indexerUrl: IDX, extraIndexerUrls: [], nodeUrl: '' });
      expect(main.map((f) => f.path)).toEqual(['config.json']);
      expect(readFileSync(join(dir, 'registry', 'tokens.json'), 'utf8')).toBe('pinned');
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  describe('one site for both networks: KOB_PAGES_NETWORKS and KOB_PAGES_HOST_NETWORKS (config.json `networks`, `hostNetworks`)', () => {
    const TN = 'https://tn.example.org';
    const launch = {
      KOB_PAGES_NETWORK: 'mainnet', KOB_PAGES_INDEXER_URL: IDX, KOB_PAGES_NETWORK_SWITCH: '1',
      KOB_PAGES_NETWORKS: JSON.stringify({ 'testnet-10': { indexerUrl: `${TN}/`, extraIndexerUrls: ['https://tn2.example.org'], nodeUrl: 'wss://n.example.org/kaspa/testnet-10/wrpc/json' } }),
      KOB_PAGES_HOST_NETWORKS: JSON.stringify({ 'KOB.example.org': 'mainnet', 'kob-tn10.example.org': 'testnet-10' }),
    };

    it('unset or empty: config.json is exactly what it was without them', () => {
      const base = { KOB_PAGES_NETWORK: 'testnet-10', KOB_PAGES_INDEXER_URL: IDX };
      expect(pagesConfig({ ...base, KOB_PAGES_NETWORKS: '', KOB_PAGES_HOST_NETWORKS: ' ' })).toEqual(pagesConfig(base));
      expect(JSON.stringify(pagesConfig(base).config)).toBe(JSON.stringify({ network: 'testnet-10', indexerUrl: IDX, extraIndexerUrls: [], nodeUrl: '', lockNetwork: true }));
    });

    it('a mainnet site with a testnet-10 entry and the host map; the app takes the file without a warning and opens each host on its network', () => {
      const { config, errors } = pagesConfig(launch);
      expect(errors).toEqual([]);
      expect(config).toEqual({
        network: 'mainnet', indexerUrl: IDX, extraIndexerUrls: [], nodeUrl: '',
        networks: { 'testnet-10': { indexerUrl: TN, extraIndexerUrls: ['https://tn2.example.org'], nodeUrl: 'wss://n.example.org/kaspa/testnet-10/wrpc/json', registryUrl: './registry/testnet-10/tokens.json' } },
        hostNetworks: { 'kob.example.org': 'mainnet', 'kob-tn10.example.org': 'testnet-10' },
      });
      const file = JSON.parse(JSON.stringify(config));
      const tn = resolveConfig({ file, host: 'kob-tn10.example.org' });
      expect(tn.warnings).toEqual([]);
      expect(tn.config).toMatchObject({ network: 'testnet-10', indexerUrl: TN, registryUrl: './registry/testnet-10/tokens.json' });
      expect(resolveConfig({ file, host: 'kob.example.org' }).config).toMatchObject({ network: 'mainnet', indexerUrl: IDX, registryUrl: './registry/tokens.json' });
    });

    it('writes the testnet-10 entry its program list beside the pinned mainnet registry', () => {
      const dir = mkdtempSync(join(tmpdir(), 'kob-pages-'));
      try {
        mkdirSync(join(dir, 'registry'));
        writeFileSync(join(dir, 'registry', 'tokens.json'), 'pinned');
        const out = writeDeployment(dir, pagesConfig(launch).config!);
        expect(out.map((f) => f.path)).toEqual(['config.json', 'registry/testnet-10/tokens.json']);
        expect(readFileSync(join(dir, 'registry', 'tokens.json'), 'utf8')).toBe('pinned');
        const text = readFileSync(join(dir, 'registry', 'testnet-10', 'tokens.json'), 'utf8');
        expect(parseRegistry(text, { kob: loadKobNode(), network: 'testnet-10' }).templateChecks.length).toBeGreaterThan(0);
      } finally {
        rmSync(dir, { recursive: true, force: true });
      }
    });

    it('refuses what the app would refuse or misread: bad JSON, the own network, mainnet on a testnet-10 site, bad servers, unknown fields, bad hosts', () => {
      const errs = (env: Record<string, string>) => pagesConfig({ KOB_PAGES_NETWORK: 'mainnet', KOB_PAGES_INDEXER_URL: IDX, ...env }).errors;
      expect(errs({ KOB_PAGES_NETWORKS: '{testnet-10: {}}' })[0]).toContain('KOB_PAGES_NETWORKS: not JSON');
      expect(errs({ KOB_PAGES_NETWORKS: '[]' })).toEqual(['KOB_PAGES_NETWORKS: must be a JSON object']);
      expect(errs({ KOB_PAGES_NETWORKS: '{"mainnet": {"indexerUrl": "https://m.example.org"}}' })[0]).toContain("the site's own network");
      expect(pagesConfig({ KOB_PAGES_NETWORK: 'testnet-10', KOB_PAGES_INDEXER_URL: IDX, KOB_PAGES_NETWORKS: '{"mainnet": {"indexerUrl": "https://m.example.org"}}' }).errors[0]).toContain('replaces the shipped mainnet registry');
      expect(errs({ KOB_PAGES_NETWORKS: '{"testnet": {}}' })[0]).toContain('is not a network');
      expect(errs({ KOB_PAGES_NETWORKS: '{"testnet-10": {}}' })).toEqual(['KOB_PAGES_NETWORKS.testnet-10.indexerUrl is empty: the app needs an indexer for the book, the charts and the orders']);
      expect(errs({ KOB_PAGES_NETWORKS: '{"testnet-10": {"indexerUrl": "https://tn.example.org?key=1"}}' })[0]).toContain('carries a query or fragment');
      expect(errs({ KOB_PAGES_NETWORKS: '{"testnet-10": {"indexerUrl": "http://localhost:8491"}}' })[0]).toContain('must use https');
      expect(errs({ KOB_PAGES_NETWORKS: '{"testnet-10": {"indexerUrl": "https://tn.example.org", "nodeUrl": "ws://n.example.org"}}' })[0]).toContain('must use wss');
      expect(errs({ KOB_PAGES_NETWORKS: '{"testnet-10": {"indexerUrl": "https://tn.example.org", "registryUrl": "./x.json", "lockNetwork": true}}' })).toEqual([
        'KOB_PAGES_NETWORKS.testnet-10: unknown field(s) registryUrl, lockNetwork (use indexerUrl, extraIndexerUrls, nodeUrl, explorerUrl)',
      ]);
      expect(errs({ KOB_PAGES_NETWORKS: '{"testnet-10": {"indexerUrl": "https://tn.example.org", "extraIndexerUrls": "https://b.example.org"}}' })[0]).toContain('must be a list of URLs');
      expect(errs({ KOB_PAGES_HOST_NETWORKS: '{"*.example.org": "mainnet", "kob.example.org:443": "mainnet", "https://kob.example.org": "mainnet", "localhost": "mainnet", "kob.local": "mainnet", "kob.example.org": "testnet"}' })).toHaveLength(6);
      // a host on a network the site has no servers for is allowed, with a note
      const r = pagesConfig({ KOB_PAGES_NETWORK: 'mainnet', KOB_PAGES_INDEXER_URL: IDX, KOB_PAGES_HOST_NETWORKS: '{"kob-tn10.example.org": "testnet-10"}' });
      expect(r.errors).toEqual([]);
      expect(r.notes.join(' ')).toContain('opens on testnet-10, which the site has no servers for');
      // the header switch off: the note says how the other network is reached
      expect(pagesConfig({ ...launch, KOB_PAGES_NETWORK_SWITCH: '' }).notes.join(' ')).toContain('the header switch is off');
    });

    it('the workflow passes them (optional repository variables) from the matrix to the check and to config.json', () => {
      const wf = readFileSync(fileURLToPath(new URL('../../.github/workflows/deploy-pages.yml', import.meta.url)), 'utf8');
      for (const name of ['KOB_PAGES_NETWORKS', 'KOB_PAGES_HOST_NETWORKS', 'KOB_PAGES_MAINNET_NETWORKS', 'KOB_PAGES_MAINNET_HOST_NETWORKS']) expect(wf).toContain(`vars.${name} }}`);
      expect(wf.match(/networks: \$m?nw, hosts: \$m?hn,/g)).toHaveLength(2);
      expect(wf).toContain('KOB_PAGES_NETWORKS=$(jq -r .networks <<< "$site") KOB_PAGES_HOST_NETWORKS=$(jq -r .hosts <<< "$site")');
      expect(wf).toContain('KOB_PAGES_NETWORKS: ${{ matrix.networks }}');
      expect(wf).toContain('KOB_PAGES_HOST_NETWORKS: ${{ matrix.hosts }}');
    });

    it('the workflow passes KOB_PAGES_NETWORK_SWITCH to the public site only (the launch turns the header switch on; the internal app stays pinned)', () => {
      const wf = readFileSync(fileURLToPath(new URL('../../.github/workflows/deploy-pages.yml', import.meta.url)), 'utf8');
      expect(wf).toContain('SWITCH: ${{ vars.KOB_PAGES_NETWORK_SWITCH }}');
      expect(wf).toContain('hosts: $hn, netswitch: $sw,');
      expect(wf).toContain('hosts: $mhn, netswitch: "",');
      expect(wf).toContain('KOB_PAGES_NETWORK_SWITCH=$(jq -r .netswitch <<< "$site")');
      expect(wf).toContain('KOB_PAGES_NETWORK_SWITCH: ${{ matrix.netswitch }}');
      // a value that is not 1 / true / 0 fails the run instead of pinning the site silently
      expect(wf).toContain('"$SWITCH" =~ ^(0|1|[Tt][Rr][Uu][Ee])$');
    });
  });
});

// ------------------------------------------------------------------------------------------------ the post-deploy check

type Rule = { pattern: string; set: [string, string][]; detach: string[] };

/** public/_headers as rules (Cloudflare Pages format: a path line, then indented `Name: value` or `! Name` lines). */
function parseHeaders(text: string): Rule[] {
  const rules: Rule[] = [];
  for (const line of text.split(/\r?\n/)) {
    if (!line.trim() || line.trim().startsWith('#')) continue;
    if (!/^\s/.test(line)) rules.push({ pattern: line.trim(), set: [], detach: [] });
    else if (line.trim().startsWith('!')) rules.at(-1)!.detach.push(line.trim().slice(1).trim().toLowerCase());
    else {
      const [name, ...rest] = line.trim().split(':');
      rules.at(-1)!.set.push([name!.trim().toLowerCase(), rest.join(':').trim()]);
    }
  }
  return rules;
}

const matches = (pattern: string, path: string) => (pattern.endsWith('*') ? path.startsWith(pattern.slice(0, -1)) : path === pattern);

/** A static host like Cloudflare Pages: pretty URLs (`/index.html` -> `/`, `/signer.html` -> `/signer`), `_headers` applied (`detach: false`: a host that ignores `! Name`). */
function pagesHost(dist: string, headers: string, o: { detach?: boolean; tamper?: string } = {}): Server {
  const rules = parseHeaders(headers);
  return createServer((req, res) => {
    const path = new URL(req.url ?? '/', 'http://x').pathname;
    if (path === '/index.html') return void res.writeHead(308, { location: '/' }).end();
    if (path === '/signer.html') return void res.writeHead(308, { location: '/signer' }).end();
    const file = path === '/' ? 'index.html' : path === '/signer' ? 'signer.html' : path.slice(1);
    let body: Buffer;
    try {
      body = readFileSync(join(dist, file));
    } catch {
      return void res.writeHead(404).end();
    }
    if (o.tamper === file) body = Buffer.concat([body, Buffer.from('<script src="https://analytics.example/beacon.js"></script>')]);
    const h = new Map<string, string>();
    for (const r of rules.filter((r) => matches(r.pattern, path))) {
      if (o.detach !== false) for (const d of r.detach) h.delete(d);
      for (const [k, v] of r.set) h.set(k, h.has(k) ? `${h.get(k)}, ${v}` : v);
    }
    res.writeHead(200, Object.fromEntries(h)).end(body);
  });
}

describe('pages-domain: the custom domain of a Pages site', () => {
  type Route = { status?: number; body: unknown };
  /** A fake Cloudflare API: `routes` maps "METHOD path" to the answer; `calls` records what was asked. */
  const api = (routes: Record<string, Route>) => {
    const calls: string[] = [];
    const fetchFn = (async (url: string, init?: RequestInit) => {
      const key = `${init?.method ?? 'GET'} ${String(url).replace('https://api.cloudflare.com/client/v4', '')}`;
      calls.push(key);
      const r = routes[key] ?? { status: 403, body: { success: false, errors: [{ code: 10000, message: 'Authentication error' }] } };
      return { ok: (r.status ?? 200) < 400, status: r.status ?? 200, json: async () => r.body };
    }) as unknown as typeof fetch;
    return { fetchFn, calls };
  };
  const opts = { token: 't', account: 'acc', project: 'kob-web', host: 'kob-tn10.kaspa.ag' };
  const domains = '/accounts/acc/pages/projects/kob-web/domains';

  it('reads the host of the public URL (https only) and the candidate zones, longest first', () => {
    expect(hostOf('https://kob-tn10.kaspa.ag/')).toBe('kob-tn10.kaspa.ag');
    expect(hostOf('http://kob-tn10.kaspa.ag')).toBeNull();
    expect(hostOf('nonsense')).toBeNull();
    expect(zoneCandidates('a.b.kaspa.ag')).toEqual(['a.b.kaspa.ag', 'b.kaspa.ag', 'kaspa.ag']);
  });

  it('a domain that is attached with its CNAME needs nothing', async () => {
    const { fetchFn, calls } = api({
      [`GET ${domains}`]: { body: { success: true, result: [{ name: 'kob-tn10.kaspa.ag', status: 'active' }] } },
      'GET /zones?name=kob-tn10.kaspa.ag&account.id=acc': { body: { success: true, result: [] } },
      'GET /zones?name=kaspa.ag&account.id=acc': { body: { success: true, result: [{ id: 'z1', name: 'kaspa.ag' }] } },
      'GET /zones/z1/dns_records?name=kob-tn10.kaspa.ag': { body: { success: true, result: [{ type: 'CNAME', content: 'kob-web.pages.dev' }] } },
    });
    const r = await ensureDomain({ ...opts, fetchFn });
    expect(r.ok).toBe(true);
    expect(calls.some((c) => c.startsWith('POST'))).toBe(false);
  });

  it('attaches a missing domain and, with a token that may edit DNS, creates the proxied CNAME', async () => {
    const { fetchFn, calls } = api({
      [`GET ${domains}`]: { body: { success: true, result: [] } },
      [`POST ${domains}`]: { body: { success: true, result: { status: 'pending' } } },
      'GET /zones?name=kob-tn10.kaspa.ag&account.id=acc': { body: { success: true, result: [{ id: 'z1', name: 'kob-tn10.kaspa.ag' }] } },
      'GET /zones/z1/dns_records?name=kob-tn10.kaspa.ag': { body: { success: true, result: [] } },
      'POST /zones/z1/dns_records': { body: { success: true, result: {} } },
    });
    const r = await ensureDomain({ ...opts, fetchFn });
    expect(r.ok).toBe(true);
    expect(calls).toContain(`POST ${domains}`);
    expect(calls).toContain('POST /zones/z1/dns_records');
  });

  it('a token limited to Pages: the domain is attached and the step says which CNAME to add (still a success)', async () => {
    const { fetchFn } = api({
      [`GET ${domains}`]: { body: { success: true, result: [] } },
      [`POST ${domains}`]: { body: { success: true, result: { status: 'pending' } } },
    });
    const r = await ensureDomain({ ...opts, fetchFn });
    expect(r.ok).toBe(true);
    expect(r.lines.join('\n')).toContain('`CNAME kob-tn10.kaspa.ag -> kob-web.pages.dev`');
  });

  describe('a project whose plain <project>.pages.dev name is taken (its address carries a suffix)', () => {
    const project = '/accounts/acc/pages/projects/kob-web';
    const info = { [`GET ${project}`]: { body: { success: true, result: { name: 'kob-web', subdomain: 'kob-web-bs6.pages.dev' } } } };

    it('reads the address from the API: a suffixed subdomain, a bare label, or nothing usable', () => {
      expect(pagesDevHost('kob-web-bs6.pages.dev')).toBe('kob-web-bs6.pages.dev');
      expect(pagesDevHost(' KOB-Web-BS6.pages.dev. ')).toBe('kob-web-bs6.pages.dev');
      expect(pagesDevHost('kob-web-bs6')).toBe('kob-web-bs6.pages.dev');
      for (const bad of [undefined, null, '', 'evil.example.com', 'a b.pages.dev']) expect(pagesDevHost(bad), String(bad)).toBeNull();
    });

    it('creates the CNAME to the real address, never to the plain name (which another party holds: Cloudflare error 1014)', async () => {
      const { fetchFn, calls } = api({
        ...info,
        [`GET ${domains}`]: { body: { success: true, result: [] } },
        [`POST ${domains}`]: { body: { success: true, result: { status: 'pending' } } },
        'GET /zones?name=kob-tn10.kaspa.ag&account.id=acc': { body: { success: true, result: [{ id: 'z1', name: 'kob-tn10.kaspa.ag' }] } },
        'GET /zones/z1/dns_records?name=kob-tn10.kaspa.ag': { body: { success: true, result: [] } },
        'POST /zones/z1/dns_records': { body: { success: true, result: {} } },
      });
      const bodies: unknown[] = [];
      const wrapped = (async (url: string, init?: RequestInit) => {
        if (init?.method === 'POST' && String(url).endsWith('/dns_records')) bodies.push(JSON.parse(String(init.body)));
        return fetchFn(url, init);
      }) as unknown as typeof fetch;
      const r = await ensureDomain({ ...opts, fetchFn: wrapped });
      expect(r.ok).toBe(true);
      expect(calls).toContain(`GET ${project}`);
      expect(bodies).toEqual([{ type: 'CNAME', name: 'kob-tn10.kaspa.ag', content: 'kob-web-bs6.pages.dev', proxied: true, ttl: 1 }]);
      expect(r.lines.join('\n')).toContain('created `CNAME kob-tn10.kaspa.ag -> kob-web-bs6.pages.dev`');
      expect(r.lines.join('\n')).not.toContain('could not be read');
    });

    it('a token limited to Pages: the printed dashboard record names the real address', async () => {
      const { fetchFn } = api({ ...info, [`GET ${domains}`]: { body: { success: true, result: [] } }, [`POST ${domains}`]: { body: { success: true, result: { status: 'pending' } } } });
      const r = await ensureDomain({ ...opts, fetchFn });
      expect(r.ok).toBe(true);
      expect(r.lines.join('\n')).toContain('`CNAME kob-tn10.kaspa.ag -> kob-web-bs6.pages.dev`');
      expect(r.lines.join('\n')).not.toContain('-> kob-web.pages.dev');
    });

    it('an existing CNAME to the plain name is wrong (it fails the step), one to the real address is right', async () => {
      const routes = (content: string) => ({
        ...info,
        [`GET ${domains}`]: { body: { success: true, result: [{ name: 'kob-tn10.kaspa.ag', status: 'active' }] } },
        'GET /zones?name=kob-tn10.kaspa.ag&account.id=acc': { body: { success: true, result: [{ id: 'z1', name: 'kob-tn10.kaspa.ag' }] } },
        'GET /zones/z1/dns_records?name=kob-tn10.kaspa.ag': { body: { success: true, result: [{ type: 'CNAME', content }] } },
      });
      const wrong = await ensureDomain({ ...opts, fetchFn: api(routes('kob-web.pages.dev')).fetchFn });
      expect(wrong.ok).toBe(false);
      expect(wrong.lines.join('\n')).toContain('not kob-web-bs6.pages.dev');
      const right = await ensureDomain({ ...opts, fetchFn: api(routes('kob-web-bs6.pages.dev')).fetchFn });
      expect(right.ok).toBe(true);
      expect(right.lines.join('\n')).toContain('`CNAME kob-tn10.kaspa.ag -> kob-web-bs6.pages.dev` exists');
    });

    it('when the API cannot say, the plain name is assumed and the summary says to copy the real one', async () => {
      const { fetchFn } = api({ [`GET ${domains}`]: { body: { success: true, result: [] } }, [`POST ${domains}`]: { body: { success: true, result: { status: 'pending' } } } });
      const r = await ensureDomain({ ...opts, fetchFn });
      expect(r.lines.join('\n')).toContain('address could not be read from the API');
      expect(r.lines.join('\n')).toContain('copy the real one from the project page');
    });
  });

  it('a domain held by another project is not moved: the step fails and says to remove it there first', async () => {
    const { fetchFn, calls } = api({
      [`GET ${domains}`]: { body: { success: true, result: [] } },
      [`POST ${domains}`]: { status: 409, body: { success: false, errors: [{ code: 8000018, message: 'domain already in use' }] } },
    });
    const r = await ensureDomain({ ...opts, fetchFn });
    expect(r.ok).toBe(false);
    expect(r.lines.join('\n')).toContain('remove it there first');
    expect(calls.some((c) => c.startsWith('DELETE'))).toBe(false);
  });
});

describe('check-pages: the deployed headers and files', () => {
  const HEADERS = readFileSync(fileURLToPath(new URL('../public/_headers', import.meta.url)), 'utf8');
  let dist: string;
  const servers: Server[] = [];
  const serve = async (s: Server): Promise<string> => {
    servers.push(s);
    await new Promise<void>((r) => s.listen(0, '127.0.0.1', () => r()));
    const a = s.address();
    return `http://127.0.0.1:${typeof a === 'object' && a ? a.port : 0}/`;
  };

  beforeAll(() => {
    dist = mkdtempSync(join(tmpdir(), 'kob-pages-dist-'));
    mkdirSync(join(dist, 'assets'));
    writeFileSync(join(dist, 'index.html'), '<!doctype html><script type="module" src="./assets/main-1.js"></script>');
    writeFileSync(join(dist, 'signer.html'), '<!doctype html><title>signer</title>');
    writeFileSync(join(dist, 'assets', 'main-1.js'), 'console.log(1)');
    writeFileSync(join(dist, 'config.json'), '{}\n');
    writeFileSync(join(dist, '_headers'), HEADERS);
  });
  afterAll(async () => {
    await Promise.all(servers.map((s) => new Promise((r) => s.close(r))));
    rmSync(dist, { recursive: true, force: true });
  });

  it('passes on a host that applies public/_headers and serves the build unchanged', async () => {
    const base = await serve(pagesHost(dist, HEADERS));
    const { ok, lines } = await checkPages(base, { dist, attempts: 1 });
    expect(lines.filter((l) => l.startsWith('FAIL'))).toEqual([]);
    expect(ok).toBe(true);
    expect(lines.join('\n')).toContain('all 4 built files are served byte for byte');
  });

  it('fails when the signer page keeps the app policy (a host that ignores `! Header`)', async () => {
    const base = await serve(pagesHost(dist, HEADERS, { detach: false }));
    const { ok, lines } = await checkPages(base, { dist, attempts: 1 });
    expect(ok).toBe(false);
    expect(lines.join('\n')).toContain("/signer.html carries the app's frame-ancestors 'none'");
  });

  it("fails without frame-ancestors 'none' / X-Frame-Options DENY on the app", async () => {
    const weak = HEADERS.replace("; frame-ancestors 'none'", '').replace('  X-Frame-Options: DENY\n', '');
    const base = await serve(pagesHost(dist, weak));
    const { ok, lines } = await checkPages(base, { attempts: 1 });
    expect(ok).toBe(false);
    expect(lines.filter((l) => l.startsWith('FAIL')).map((l) => l.split(':')[0])).toEqual(['FAIL  / content-security-policy', 'FAIL  / x-frame-options']);
  });

  it('fails when a served file differs from the build (an injected script)', async () => {
    const base = await serve(pagesHost(dist, HEADERS, { tamper: 'index.html' }));
    const { ok, lines } = await checkPages(base, { dist, attempts: 1 });
    expect(ok).toBe(false);
    expect(lines.join('\n')).toContain('/index.html served bytes differ from the build');
  });

  it('checks the files against recorded hashes, not against the directory as it is later', async () => {
    const { createHash } = await import('node:crypto');
    const sum = (f: string) => createHash('sha256').update(readFileSync(join(dist, f))).digest('hex');
    const list = ['index.html', 'signer.html', 'assets/main-1.js', 'config.json'].map((f) => `${sum(f)}  web/dist/${f}`).join('\n');
    const base = await serve(pagesHost(dist, HEADERS));
    const good = await checkPages(base, { hashes: parseHashes(list), attempts: 1 });
    expect(good.lines.filter((l) => l.startsWith('FAIL'))).toEqual([]);
    expect(good.lines.join('\n')).toContain('all 4 built files are served byte for byte');
    // the recorded hash of index.html is another one: what the host serves is not what was built
    const bad = await checkPages(base, { hashes: parseHashes(list.replace(sum('index.html'), '0'.repeat(64))), attempts: 1 });
    expect(bad.ok).toBe(false);
    expect(bad.lines.join('\n')).toContain('/index.html served bytes differ from the build');
  });

  it('fails when the host is unreachable', async () => {
    const { ok, lines } = await checkPages('http://127.0.0.1:9/', { attempts: 1 });
    expect(ok).toBe(false);
    expect(lines[0]).toContain('unreachable');
  });
});

describe('the deploy workflow gate (the signer page it ships takes private keys)', () => {
  const wf = readFileSync(fileURLToPath(new URL('../../.github/workflows/deploy-pages.yml', import.meta.url)), 'utf8');
  const job = (name: string): string => {
    const start = wf.indexOf(`\n  ${name}:\n`);
    expect(start, `job ${name}`).toBeGreaterThan(0);
    const next = wf.slice(start + 1).search(/\n  [a-z][a-z-]*:\n/);
    return next < 0 ? wf.slice(start) : wf.slice(start, start + 1 + next);
  };

  it('deploys only from master: a run of another ref fails first, and the deploy job checks the ref too', () => {
    expect(job('config')).toMatch(/- name: Production deploys only from master\n\s+if: github\.ref != 'refs\/heads\/master'/);
    expect(job('deploy')).toContain("github.ref == 'refs/heads/master'");
  });

  it('the deploy job runs in the environment production (a required reviewer approves there); the secret and variable names are unchanged', () => {
    expect(job('deploy')).toMatch(/\n    environment: production\n/);
    // no other job runs in an environment: build (npm ci, the build scripts, the tests) never gets the environment's secrets
    for (const name of ['config', 'secret-scope', 'build', 'verify']) expect(job(name), name).not.toMatch(/^ +environment:/m);
    expect(wf.match(/^ +environment:/gm)).toHaveLength(1);
    // the Cloudflare secrets are environment secrets: only deploy reads them. The one other mention is secret-scope's question
    // whether a repository-level copy exists (a job with no environment sees nothing else); config does not mention them at all
    for (const name of ['CLOUDFLARE_API_TOKEN', 'CLOUDFLARE_ACCOUNT_ID']) {
      const uses = (text: string) => text.split(`secrets.${name}`).length - 1;
      expect(job('deploy')).toContain(`${name}: \${{ secrets.${name} }}`);
      expect(job('secret-scope').match(new RegExp(`secrets\\.${name}[^\\n]*`, 'g'))).toEqual([`secrets.${name} != '' }}`]);
      expect(uses(wf)).toBe(uses(job('deploy')) + 1);
    }
    expect(job('config')).not.toMatch(/secrets\.|CLOUDFLARE_/);
    expect(job('secret-scope').match(/secrets\.[A-Z_]+/g)).toEqual(['secrets.CLOUDFLARE_API_TOKEN', 'secrets.CLOUDFLARE_ACCOUNT_ID']);
    expect(job('build')).not.toContain('secrets.');
    expect(job('verify')).not.toContain('secrets.');
    for (const name of ['KOB_PAGES_PROJECT', 'KOB_PAGES_INDEXER_URL', 'KOB_PAGES_BRANCH', 'KOB_PAGES_NETWORK', 'KOB_PAGES_EXTRA_INDEXER_URLS', 'KOB_PAGES_NODE_URL', 'KOB_PAGES_EXPLORER_URL', 'KOB_PAGES_TOKEN_NAMES_URL']) expect(wf).toContain(`vars.${name}`);
  });

  it('there is no public mainnet site: the mainnet project is only the internal app, so a project without KOB_PAGES_MAINNET_INTERNAL=1 (or an indexer without a project) fails the run', () => {
    expect(job('deploy')).toContain('matrix: ${{ fromJSON(needs.config.outputs.matrix) }}');
    expect(job('config')).toContain('if [ -z "$MAIN_PROJECT" ] && [ -n "$MAIN_INDEXER" ]; then');
    expect(job('config')).toContain('if [ -n "$MAIN_PROJECT" ] && [ "$MAIN_INTERNAL" != 1 ]; then');
    expect(job('config')).not.toContain('site: "mainnet",');
    for (const name of ['KOB_PAGES_MAINNET_PROJECT', 'KOB_PAGES_MAINNET_INDEXER_URL']) expect(wf).toContain(`vars.${name}`);
    expect(wf).not.toContain('KOB_PAGES_MAINNET_PUBLIC_URL');
    // the wrangler commands keep their options apart (an earlier edit glued the project name to `--branch`); every value reaches them through env:
    const create = job('deploy').slice(job('deploy').indexOf('- name: Create the Pages project if it does not exist yet'));
    expect(create).toMatch(/^- name: Create the Pages project if it does not exist yet\n\s+continue-on-error: true\n/);
    expect(create).toContain('PROJECT: ${{ matrix.project }}\n          PRODUCTION_BRANCH: ${{ needs.config.outputs.branch }}\n');
    expect(create).toContain('"$WRANGLER" pages project create "$PROJECT" --production-branch="$PRODUCTION_BRANCH"\n');
    expect(job('deploy')).toContain('"$WRANGLER" pages deploy web/dist --project-name="$PROJECT" --branch="$PAGES_BRANCH" --commit-hash="$GITHUB_SHA" --commit-dirty=true');
    expect(job('deploy')).not.toMatch(/^ *(run: )?"\$WRANGLER"[^\n]*\$\{\{/m);
    // the wrangler is the one of scripts/deploy/package-lock.json, installed without its install scripts
    expect(job('deploy')).toContain('WRANGLER: ${{ github.workspace }}/scripts/deploy/node_modules/.bin/wrangler');
    expect(job('deploy')).toMatch(/working-directory: scripts\/deploy\n\s+run: \|\n\s+npm ci --ignore-scripts /);
    expect(job('deploy')).not.toMatch(/wrangler-action|npx /);
    const lock = JSON.parse(readFileSync(fileURLToPath(new URL('../../scripts/deploy/package-lock.json', import.meta.url)), 'utf8')) as { packages: Record<string, { version?: string; integrity?: string }> };
    const wrangler = lock.packages['node_modules/wrangler']!;
    expect(wrangler.version).toMatch(/^\d+\.\d+\.\d+$/);
    expect(wrangler.integrity).toMatch(/^sha512-/);
    // no deploy step reads a site's value from a variable directly: the matrix carries it
    expect(job('deploy')).not.toContain('vars.');
  });

  it('builds the deployed bundle from source: no build cache is restored in the build or the deploy job', () => {
    for (const name of ['build', 'deploy']) expect(job(name), name).not.toMatch(/rust-cache|actions\/cache@/);
    // the deploy job builds nothing: it uploads the build job's dist
    expect(job('deploy')).not.toMatch(/npm run|npm test|build-wasm|vite/);
  });

  it('the hashes are recorded in the build job, which never sees the Cloudflare token; deploy checks its dist against them before the token, and a job with no secret checks the deployment', () => {
    const build = job('build');
    // the hashes cover config.json (and the internal app's robots.txt and _headers): taken after that step, they leave as an artifact
    const config = build.indexOf('run: node scripts/pages-config.mjs --dist dist');
    const hashed = build.indexOf('xargs sha256sum > "$RUNNER_TEMP/deployed.sha256"');
    const uploaded = build.search(/upload-artifact@[0-9a-f]{40} # v[\d.]+\n\s+with:\n\s+name: deployed-sha256-\$\{\{ matrix\.site \}\}/);
    const dist = build.search(/upload-artifact@[0-9a-f]{40} # v[\d.]+\n\s+with:\n\s+name: web-dist-\$\{\{ matrix\.site \}\}\n\s+path: web\/dist\n/);
    expect(config).toBeGreaterThan(0);
    expect(hashed).toBeGreaterThan(config);
    expect(uploaded).toBeGreaterThan(hashed);
    expect(dist).toBeGreaterThan(hashed);
    // only build writes the hashes and the dist (an artifact name is written once per run)
    expect(wf.match(/name: deployed-sha256-\$\{\{ matrix\.site \}\}/g)).toHaveLength(4);
    // attest (finding F-04): build provenance of the hashed dist, in a job with no secret, no environment and no app code
    const attest = job('attest');
    expect(attest).toContain('needs: [config, build]');
    expect(attest).not.toMatch(/secrets\.|environment:|npm |node /);
    expect(attest).toMatch(/\n      id-token: write\n      attestations: write\n/);
    expect(attest.indexOf('sha256sum --check --strict')).toBeLessThan(attest.indexOf('actions/attest-build-provenance@'));
    for (const name of ['build', 'deploy', 'verify', 'config', 'secret-scope']) expect(job(name), name).not.toContain('id-token');
    const deploy = job('deploy');
    expect(deploy).toContain('needs: [config, secret-scope, build]');
    expect(deploy).not.toMatch(/upload-artifact@[0-9a-f]{40} # v[\d.]+\n\s+with:\n\s+name: (deployed-sha256|web-dist)-/);
    // deploy: the downloaded dist is exactly what build hashed (every file, nothing more), checked before the first step with the token
    const fetched = deploy.search(/download-artifact@[0-9a-f]{40} # v[\d.]+\n\s+with:\n\s+name: deployed-sha256-\$\{\{ matrix\.site \}\}/);
    const checked = deploy.indexOf('sha256sum --check --strict --quiet "$RUNNER_TEMP/handover/deployed.sha256"');
    const counted = deploy.indexOf('[ "$files" = "$hashed" ] ||');
    const token = deploy.indexOf('secrets.CLOUDFLARE_API_TOKEN');
    expect(fetched).toBeGreaterThan(0);
    expect(checked).toBeGreaterThan(fetched);
    expect(counted).toBeGreaterThan(checked);
    expect(token).toBeGreaterThan(counted);
    // the checker does not run beside the token
    expect(deploy).not.toContain('node scripts/check-pages.mjs');
    const verify = job('verify');
    expect(verify).toContain('needs: [config, build, deploy]');
    expect(verify).toContain("github.ref == 'refs/heads/master'");
    expect(verify).toMatch(/\n    permissions:\n      contents: read\n/);
    expect(verify).not.toMatch(/secrets\.|environment:|GH_TOKEN|github\.token/);
    expect(verify).toMatch(/download-artifact@[0-9a-f]{40} # v[\d.]+\n\s+with:\n\s+name: deployed-sha256-\$\{\{ matrix\.site \}\}/);
    expect(verify).toContain('node scripts/check-pages.mjs "$URL" --hashes "$RUNNER_TEMP/handover/deployed.sha256"');
    expect(verify).toContain('node scripts/check-pages.mjs --protected "${urls[@]}"');
    expect(verify).toContain('persist-credentials: false');
  });
});

describe('the gate scripts, run (repository-level secrets, the network value, the refused read)', () => {
  const wf = readFileSync(fileURLToPath(new URL('../../.github/workflows/deploy-pages.yml', import.meta.url)), 'utf8');
  // GitHub runs `shell: bash` as bash --noprofile --norc -eo pipefail; on Windows only Git's bash (System32's is WSL)
  const gitBash = 'C:/Program Files/Git/bin/bash.exe';
  const bash = process.platform === 'win32' ? (existsSync(gitBash) ? gitBash : null) : 'bash';
  const job = (name: string): string => {
    const start = wf.indexOf(`\n  ${name}:\n`);
    const next = wf.slice(start + 1).search(/\n  [a-z][a-z-]*:\n/);
    return next < 0 ? wf.slice(start) : wf.slice(start, start + 1 + next);
  };
  /** The `run: |` block of the step named `name` (a prefix of it) in the job. */
  const stepRun = (jobName: string, name: string): string => {
    const text = job(jobName);
    const at = text.indexOf(`- name: ${name}`);
    expect(at, name).toBeGreaterThan(0);
    const rest = text.slice(at);
    const m = rest.match(/\n( +)run: \|\n/)!;
    const indent = m[1]!.length + 2;
    const body: string[] = [];
    for (const line of rest.slice(m.index! + m[0].length).split('\n')) {
      if (line.trim() !== '' && line.length - line.trimStart().length < indent) break;
      body.push(line.slice(indent));
    }
    return body.join('\n');
  };
  /** Runs a step script with env (and optional bash prelude, e.g. a fake gh); returns the exit code and the output. */
  const run = (script: string, env: Record<string, string>, prelude = '') => {
    const dir = mkdtempSync(join(tmpdir(), 'kob-gate-')).replace(/\\/g, '/');
    try {
      const r = spawnSync(bash!, ['--noprofile', '--norc', '-eo', 'pipefail', '-c', `${prelude}\n${script}`], {
        env: { ...process.env, GITHUB_OUTPUT: `${dir}/out`, GITHUB_STEP_SUMMARY: `${dir}/summary`, RUNNER_TEMP: dir, GITHUB_REPOSITORY: 'o/r', ...env },
        encoding: 'utf8',
      });
      return { code: r.status, out: `${r.stdout}${r.stderr}` };
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  };

  it('secret-scope runs in no environment, before deploy, and asks only whether a repository copy exists', () => {
    expect(job('secret-scope')).toContain('needs: config\n');
    expect(job('secret-scope')).toContain('permissions: {}');
    expect(job('deploy')).toMatch(/needs: \[[^\]]*secret-scope/);
    expect(job('secret-scope')).toContain('[ "$NETWORK" != mainnet ] && [ "$INTERNAL" != true ]');
  });

  it.skipIf(!bash)('a mainnet run fails while a repository-level copy of the token (or the account id) exists; testnet-10 only warns', () => {
    const script = stepRun('secret-scope', 'No repository-level copy of the Cloudflare secrets');
    const none = { REPO_TOKEN: 'false', REPO_ACCOUNT: 'false', INTERNAL: 'false' };
    expect(run(script, { ...none, NETWORK: 'mainnet' }).code).toBe(0);
    const main = run(script, { ...none, REPO_TOKEN: 'true', NETWORK: 'mainnet' });
    expect(main.code).toBe(1);
    expect(main.out).toContain('::error title=deploy-pages secret scope::repository-level secret(s) CLOUDFLARE_API_TOKEN');
    expect(run(script, { ...none, REPO_ACCOUNT: 'true', NETWORK: 'mainnet' }).code).toBe(1);
    // the internal mainnet app is uploaded with the same token
    expect(run(script, { ...none, REPO_TOKEN: 'true', NETWORK: 'testnet-10', INTERNAL: 'true' }).code).toBe(1);
    const tn = run(script, { ...none, REPO_TOKEN: 'true', NETWORK: 'testnet-10' });
    expect(tn.code).toBe(0);
    expect(tn.out).toContain('::warning title=deploy-pages secret scope::');
  });

  it.skipIf(!bash)('KOB_PAGES_NETWORK must be exactly testnet-10 or mainnet: white space fails job config instead of skipping the gate', () => {
    const script = stepRun('config', 'Pages variables (missing = the deploy is skipped)');
    for (const network of ['mainnet ', ' mainnet', 'mainnet\n', 'Mainnet', 'testnet-10 ', 'tn10']) {
      const r = run(script, { PROJECT: 'kob-web', INDEXER: 'https://idx.example.org', NETWORK: network });
      expect(r.code, JSON.stringify(network)).toBe(1);
      expect(r.out).toContain('KOB_PAGES_NETWORK must be exactly testnet-10 or mainnet');
    }
    // the gate step takes the checked value from this step, never the raw variable
    expect(job('config')).toContain('NETWORK: ${{ steps.gate.outputs.network }}');
    expect(job('config')).toContain('echo "network=$NETWORK"');
    expect(job('config').match(/vars\.KOB_PAGES_NETWORK }}/g)).toHaveLength(1);
  });

  it.skipIf(!bash)('the production gate: only a refused read (HTTP 403) may rely on KOB_PAGES_PRODUCTION_GATE_CONFIRMED=1; a 404 or any other error fails', () => {
    const script = stepRun('config', 'The production environment gates a mainnet deploy');
    const gh = (err: string) => `gh() { echo "${err}" >&2; return 1; }`;
    expect(run(script, { NETWORK: 'testnet-10', CONFIRMED: '' }, gh('unused')).code).toBe(0);
    expect(run(script, { NETWORK: 'mainnet ', CONFIRMED: '1' }, gh('gh: Resource not accessible by integration (HTTP 403)')).code).toBe(1);
    expect(run(script, { NETWORK: 'mainnet', CONFIRMED: '1' }, gh('gh: Resource not accessible by integration (HTTP 403)')).code).toBe(0);
    expect(run(script, { NETWORK: 'mainnet', CONFIRMED: '' }, gh('gh: Resource not accessible by integration (HTTP 403)')).code).toBe(1);
    const missing = run(script, { NETWORK: 'mainnet', CONFIRMED: '1' }, gh('gh: Not Found (HTTP 404)'));
    expect(missing.code).toBe(1);
    expect(missing.out).toContain('only a refused read (HTTP 403) may rely on KOB_PAGES_PRODUCTION_GATE_CONFIRMED');
    expect(run(script, { NETWORK: 'mainnet', CONFIRMED: '1' }, gh('gh: HTTP 502: Bad Gateway')).code).toBe(1);
  });
});

describe('the Android release key is an environment secret too (release.yml, android.yml)', () => {
  const read = (f: string) => readFileSync(fileURLToPath(new URL(`../../.github/workflows/${f}`, import.meta.url)), 'utf8');
  const release = read('release.yml');
  const android = read('android.yml');

  it('release.yml passes no secret to android.yml, allows a manual run from master or a tag only, fails a tag while a repository copy exists, and waits for ci', () => {
    expect(release).not.toMatch(/^ +secrets: *inherit/m);
    expect(release.slice(release.indexOf('\n  android:\n'), release.indexOf('\n  release:\n'))).not.toMatch(/^ +secrets:/m);
    expect(release).toContain("if: github.event_name == 'workflow_dispatch' && github.ref != 'refs/heads/master' && github.ref_type != 'tag'");
    expect(release).toContain('if [ "$REF_TYPE" != tag ]; then echo "::warning title=release::$msg. A tag run fails while they exist."; exit 0; fi');
    expect(release).toContain('actions/workflows/ci.yml/runs?head_sha=$GITHUB_SHA&branch=master&event=push');
  });

  it('android.yml declares no secrets, and only the signing job, only on master or a v* tag, runs in the environment android-release', () => {
    const call = android.slice(android.indexOf('workflow_call:'), android.indexOf('\n  push:'));
    expect(call).not.toMatch(/^ +secrets:/m);
    expect(android.match(/^ +environment:[^\n]*/gm)).toEqual([
      "    environment: ${{ (github.ref == 'refs/heads/master' || startsWith(github.ref, 'refs/tags/v')) && 'android-release' || '' }}",
    ]);
    // the values are read only in job apk; secret-scope only asks whether a repository copy exists
    const scope = android.slice(android.indexOf('\n  secret-scope:\n'), android.indexOf('\n  apk:\n'));
    expect(scope.match(/secrets\.[A-Z_]+[^\n]*/g)?.every((s) => s.endsWith("!= '' }}"))).toBe(true);
  });
});

describe('"ci passed for this commit" means every job ran and passed on it (finding R3F-1)', () => {
  const root = fileURLToPath(new URL('../../', import.meta.url));
  const read = (f: string) => readFileSync(join(root, f), 'utf8').replace(/\r/g, '');
  const ci = read('.github/workflows/ci.yml');
  const gitBash = 'C:/Program Files/Git/bin/bash.exe';
  const bash = process.platform === 'win32' ? (existsSync(gitBash) ? gitBash : null) : 'bash';
  // ci-ok's script uses jq, which the runner has and Git's bash on Windows may not
  const jq = !!bash && spawnSync(bash, ['--noprofile', '--norc', '-c', 'command -v jq']).status === 0;
  const job = (text: string, name: string): string => {
    const start = text.indexOf(`\n  ${name}:\n`);
    expect(start, `job ${name}`).toBeGreaterThan(0);
    const next = text.slice(start + 1).search(/\n  [a-z][a-z0-9-]*:\n/);
    return next < 0 ? text.slice(start) : text.slice(start, start + 1 + next);
  };
  /** The `run: |` block that follows `marker` in the job. */
  const runAfter = (text: string, marker: string): string => {
    const at = text.indexOf(marker);
    expect(at, marker).toBeGreaterThan(0);
    const rest = text.slice(at);
    const m = rest.match(/\n( +)run: \|\n/)!;
    const indent = m[1]!.length + 2;
    const body: string[] = [];
    for (const line of rest.slice(m.index! + m[0].length).split('\n')) {
      if (line.trim() !== '' && line.length - line.trimStart().length < indent) break;
      body.push(line.slice(indent));
    }
    return body.join('\n');
  };
  const run = (script: string, env: Record<string, string>, prelude = '') => {
    const dir = mkdtempSync(join(tmpdir(), 'kob-ci-')).replace(/\\/g, '/');
    try {
      const r = spawnSync(bash!, ['--noprofile', '--norc', '-eo', 'pipefail', '-c', `${prelude}\n${script}`], {
        env: { ...process.env, GITHUB_OUTPUT: `${dir}/out`, GITHUB_REPOSITORY: 'o/r', ...env },
        encoding: 'utf8',
      });
      return { code: r.status, out: `${r.stdout}${r.stderr}` };
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  };
  // git fetch succeeds, git diff names one web file: on a branch only the web jobs would run
  const fakeGit = 'git() { case "$1" in fetch) return 0 ;; diff) echo web/src/x.ts ;; esac; }';
  const outputs = (out: string) => Object.fromEntries([...out.matchAll(/^(all|rust|web|contracts|deps)=(true|false)$/gm)].map((m) => [m[1], m[2]]));

  it.skipIf(!bash)('a push to master runs everything, whatever its diff; a branch push and a pull request keep the path filter', () => {
    const script = runAfter(job(ci, 'changes'), '- id: diff');
    const base = { BEFORE: 'a'.repeat(40), PR_BASE: 'b'.repeat(40) };
    for (const ref of ['refs/heads/master', 'refs/heads/main']) {
      const r = run(script, { ...base, EVENT: 'push', REF: ref }, fakeGit);
      expect(r.code, r.out).toBe(0);
      expect(outputs(r.out), ref).toEqual({ all: 'true', rust: 'true', web: 'true', contracts: 'true', deps: 'true' });
    }
    for (const [EVENT, REF] of [['push', 'refs/heads/ci/x'], ['pull_request', 'refs/pull/1/merge']]) {
      const r = run(script, { ...base, EVENT: EVENT!, REF: REF! }, fakeGit);
      expect(r.code, r.out).toBe(0);
      expect(outputs(r.out), `${EVENT} ${REF}`).toEqual({ all: 'false', rust: 'false', web: 'true', contracts: 'false', deps: 'false' });
    }
  });

  it.skipIf(!jq)('ci-ok fails on a skipped job where every job must run (a master push, or output all), and passes it on a filtered run', () => {
    const okJob = job(ci, 'ci-ok');
    expect(okJob).toContain("FULL: ${{ (github.event_name == 'push' && (github.ref == 'refs/heads/master' || github.ref == 'refs/heads/main')) || needs.changes.outputs.all == 'true' }}");
    const script = runAfter(okJob, '- name: Every job passed or was skipped');
    const needs = JSON.stringify({ changes: { result: 'success' }, test: { result: 'skipped' }, web: { result: 'success' } });
    expect(run(script, { NEEDS: needs, FULL: 'false' }).code).toBe(0);
    const full = run(script, { NEEDS: needs, FULL: 'true' });
    expect(full.code).toBe(1);
    expect(full.out).toContain('not run: test');
    expect(run(script, { NEEDS: needs.replace('skipped', 'success'), FULL: 'true' }).code).toBe(0);
    // every other job is in its needs, so none can be left out of the check
    const jobs = [...ci.slice(ci.indexOf('\njobs:\n')).matchAll(/^ {2}([a-z][a-z0-9-]*):\n/gm)].map((m) => m[1]).filter((n) => n !== 'ci-ok');
    const listed = okJob.match(/needs: \[([^\]]*)\]/)![1]!.split(',').map((s) => s.trim());
    expect(listed.sort()).toEqual(jobs.sort());
  });

  it.skipIf(!bash)('the deploy and release gates take only a successful master push run of this very sha', () => {
    for (const f of ['.github/workflows/deploy-pages.yml', '.github/workflows/release.yml']) {
      const text = read(f);
      const script = runAfter(text, '- name: ci passed for this commit');
      expect(script, f).toContain('actions/workflows/ci.yml/runs?head_sha=$GITHUB_SHA&branch=master&event=push&per_page=1');
      const gh = (line: string) => `gh() { echo "${line}"; }; sleep() { :; }; seq() { echo 1; }`;
      const sha = 'c'.repeat(40);
      expect(run(script, { GITHUB_SHA: sha }, gh(`completed success ${sha}`)).code, f).toBe(0);
      expect(run(script, { GITHUB_SHA: sha }, gh(`completed success ${'d'.repeat(40)}`)).code, f).toBe(1);
      expect(run(script, { GITHUB_SHA: sha }, gh(`completed failure ${sha}`)).code, f).toBe(1);
      expect(run(script, { GITHUB_SHA: sha }, gh(`in_progress null ${sha}`)).code, f).toBe(1);
    }
  });

  it('every cargo test of ci.yml runs with --no-fail-fast', () => {
    const lines = ci.split('\n').filter((l) => /cargo test /.test(l) && !l.trimStart().startsWith('#'));
    expect(lines.length).toBeGreaterThan(3);
    for (const l of lines) expect(l).toContain('--no-fail-fast');
  });

  it('a file outside the Rust areas that a Rust test reads makes job changes run the Rust jobs', () => {
    // the tracked Rust sources only (no target/, node_modules/ or soak run data)
    const ls = spawnSync('git', ['ls-files', '--', 'crates/*.rs', 'tools/*.rs'], { cwd: root, encoding: 'utf8' });
    expect(ls.status, ls.stderr).toBe(0);
    const rs = ls.stdout.split('\n').filter(Boolean);
    expect(rs.length).toBeGreaterThan(100);
    const read_ = new Set<string>();
    for (const f of rs) {
      for (const m of read(f).matchAll(/(?:include_str!\(|include_bytes!\(|read_to_string\(|\.join\()[^;\n]*?"(?:\.\.\/)*((?:docs|web|android)\/[^"]+)"/g)) read_.add(m[1]!);
    }
    expect([...read_].sort()).toEqual(['docs/argent/argent.md', 'docs/ops/indexer.md', 'docs/spec/kob1-payload.md', 'web/src/kob/orders/c6-economics.vectors.json', 'web/src/testing/genesis-chain.json']);
    const cases = job(ci, 'changes').split('\n').filter((l) => /rust=true/.test(l) && /\) /.test(l));
    for (const p of read_) expect(cases.some((l) => l.trim().split(')')[0]!.split('|').includes(p)), p).toBe(true);
  });

  it('the Playwright configs forbid test.only in CI, and the CI e2e runs the app suite', () => {
    for (const f of ['web/playwright.config.ts', 'web/playwright.ghpages.config.ts']) expect(read(f), f).toContain('forbidOnly: !!process.env.CI,');
    expect(read('web/playwright.config.ts')).toContain("throw new Error('KOB_E2E_NO_BUILD=1 in CI, but there is no dist/index.html");
    expect(job(ci, 'web-e2e')).toContain('KOB_E2E_TARGET: app');
  });

  it('the job that checks the deployment records has the whole history; the others say they skip the lock-history check', () => {
    expect(job(ci, 'contracts')).toContain('fetch-depth: 0');
    expect(job(ci, 'web')).toContain('KOB_DEPLOY_NO_HISTORY: "1"');
    expect(job(read('.github/workflows/deploy-pages.yml'), 'build')).toContain('KOB_DEPLOY_NO_HISTORY: "1"');
    expect(read('scripts/lib/deploy.mjs')).toContain("git('git rev-parse --is-shallow-repository').trim() !== 'false'");
    // The check itself runs against a real temporary git history in the same job.
    expect(job(ci, 'contracts')).toContain('node --test scripts/lib/deploy.test.mjs');
    expect(read('scripts/lib/deploy.mjs')).not.toContain('--diff-filter');
  });
});

describe('every workflow pins the same exact Node version', () => {
  it('node-version is one exact x.y.z, the same in every workflow', () => {
    const dir = fileURLToPath(new URL('../../.github/workflows/', import.meta.url));
    const versions = new Set<string>();
    for (const f of ['ci.yml', 'deploy-pages.yml', 'release.yml', 'wallet-drift.yml', 'site-drift.yml', 'android.yml', 'logo-report.yml', 'tx-dump.yml']) {
      const text = readFileSync(join(dir, f), 'utf8');
      for (const m of text.matchAll(/node-version: *([^\n#]*)/g)) versions.add(m[1]!.trim());
    }
    expect([...versions]).toHaveLength(1);
    expect([...versions][0]).toMatch(/^"\d+\.\d+\.\d+"$/);
  });
});

describe('there is no landing-only site (docs/ops/web-hosting.md, 4b): one public app, the same build on every host', () => {
  const wf = readFileSync(fileURLToPath(new URL('../../.github/workflows/deploy-pages.yml', import.meta.url)), 'utf8');
  const ci = readFileSync(fileURLToPath(new URL('../../.github/workflows/ci.yml', import.meta.url)), 'utf8');

  it('neither workflow knows a landing flag, and the only matrix entries are the testnet app and the internal mainnet app', () => {
    for (const text of [wf, ci]) expect(text.replace(/^[ 	]*#.*$/gm, '')).not.toMatch(/landing/i);
    expect(wf.match(/{site: "[a-z-]+", /g)).toHaveLength(2);
    expect(wf).toContain('{site: "testnet", project: $p, network: $n, branch: $br,');
  });

  it('the build has no landing entry: no e2e:landing script, no landing Playwright config', () => {
    const pkg = JSON.parse(readFileSync(fileURLToPath(new URL('../package.json', import.meta.url)), 'utf8')) as { scripts: Record<string, string> };
    expect(Object.keys(pkg.scripts).filter((k) => /landing/.test(k))).toEqual([]);
    expect(existsSync(fileURLToPath(new URL('../playwright.landing.config.ts', import.meta.url)))).toBe(false);
    expect(existsSync(fileURLToPath(new URL('../src/main-landing.tsx', import.meta.url)))).toBe(false);
  });
});

describe('the internal mainnet app: a preview of the mainnet project behind Cloudflare Access (docs/ops/web-hosting.md, 4c)', () => {
  const wf = readFileSync(fileURLToPath(new URL('../../.github/workflows/deploy-pages.yml', import.meta.url)), 'utf8');
  const deploy = wf.slice(wf.indexOf('\n  deploy:\n'));

  it('is the second matrix entry, only with KOB_PAGES_MAINNET_INTERNAL=1 and the mainnet project: the full mainnet app, on the branch `internal`, no public URL', () => {
    expect(wf).toContain('MAIN_INTERNAL: ${{ vars.KOB_PAGES_MAINNET_INTERNAL }}');
    expect(wf).toContain('(if $mp != "" and $mint == "1" then [{site: "mainnet-internal", project: $mp, network: "mainnet", branch: "internal", internal: "1", indexer: $mi,');
    expect(wf).toContain('names: $mnm, public: ""}] else [] end))}');
    // the production entries upload to KOB_PAGES_BRANCH
    expect(wf.match(/branch: \$br, internal: ""/g)).toHaveLength(1);
    expect(deploy).toContain('--branch="$PAGES_BRANCH"');
    expect(deploy.match(/PAGES_BRANCH: [^\n]*/g)).toEqual(['PAGES_BRANCH: ${{ matrix.branch }}']);
    expect(deploy).not.toContain('--branch=${{ needs.config.outputs.branch }}');
  });

  it('refuses a half-set configuration: not 1, no project or indexer, or a production branch that is `internal`', () => {
    expect(wf).toContain('if [ -n "$MAIN_INTERNAL" ] && [ "$MAIN_INTERNAL" != 1 ]; then');
    expect(wf).toContain('KOB_PAGES_MAINNET_INTERNAL=1 needs KOB_PAGES_MAINNET_PROJECT and KOB_PAGES_MAINNET_INDEXER_URL');
    expect(wf).toContain('if [ "$BRANCH" = internal ]; then');
  });

  it('the upload must come out as a preview (never the production deployment), and its check is the protection check, not the byte-for-byte one', () => {
    expect(deploy).toMatch(/if \[ -n "\$INTERNAL" \]; then[\s\S]*if \[ "\$PAGES_ENV" != preview \]; then/);
    expect(deploy).toContain('elif [ "$PAGES_ENV" != production ]; then');
    expect(deploy).toMatch(/Post-deploy check of the internal app[\s\S]*if: matrix\.internal != ''/);
    expect(deploy).toContain('node scripts/check-pages.mjs --protected "${urls[@]}"');
    expect(deploy).toContain('ALIAS: ${{ steps.deploy.outputs.pages-deployment-alias-url }}');
    // the ordinary check (headers, files) runs for the other sites only: an Access login page is not the app
    expect(deploy).toMatch(/- name: Post-deploy check \(headers of public\/_headers, every file byte for byte against the hashes recorded before the upload steps\)\n\s+if: matrix\.internal == ''/);
    // no custom domain for it (public is empty), and it is never given a public URL
    expect(deploy).toMatch(/Custom domain of the site[\s\S]*if: matrix\.public != ''/);
  });

  it('keeps the internal build out of search engines: robots.txt disallows everything, X-Robots-Tag noindex in its _headers; the source _headers is untouched', () => {
    // the flag reaches the config.json step of the build job, whose output the hashes (and so the deploy job's check) cover
    const build = wf.slice(wf.indexOf('\n  build:\n'), wf.indexOf('\n  deploy:\n'));
    const step = build.slice(build.indexOf('- name: config.json from the repository variables'), build.indexOf('run: node scripts/pages-config.mjs --dist dist'));
    expect(step).toContain('KOB_PAGES_INTERNAL: ${{ matrix.internal }}\n');
    expect(build.indexOf('xargs sha256sum')).toBeGreaterThan(build.indexOf('run: node scripts/pages-config.mjs --dist dist'));
    const dir = mkdtempSync(join(tmpdir(), 'kob-internal-'));
    try {
      const headers = readFileSync(fileURLToPath(new URL('../public/_headers', import.meta.url)), 'utf8');
      writeFileSync(join(dir, '_headers'), headers);
      const files = noindexDist(dir);
      expect(files.map((f) => f.path)).toEqual(['_headers', 'robots.txt']);
      expect(readFileSync(join(dir, 'robots.txt'), 'utf8')).toBe('User-agent: *\nDisallow: /\n');
      const out = readFileSync(join(dir, '_headers'), 'utf8');
      expect(out.startsWith(headers.replace(/\s*$/, '\n'))).toBe(true); // the app's rules are all still there
      expect(out.endsWith('\n/*\n  X-Robots-Tag: noindex, nofollow\n')).toBe(true);
      expect(headers).not.toContain('X-Robots-Tag'); // the public build is not noindexed by this
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });
});

describe('check-pages --protected: the internal app is never served openly', () => {
  const fake = (res: { status: number; location?: string } | Error) =>
    (async () => {
      if (res instanceof Error) throw res;
      return { status: res.status, headers: new Headers(res.location ? { location: res.location } : {}) };
    }) as unknown as typeof fetch;
  const URLS = ['https://abc123.kob-web-bs6.pages.dev', 'https://internal.kob-web-bs6.pages.dev'];

  it('passes when an unauthenticated visitor is sent to Cloudflare Access (any redirect status), or refused with 401 / 403', async () => {
    for (const status of [302, 307]) {
      const r = await checkProtected(URLS, { fetchFn: fake({ status, location: 'https://team.cloudflareaccess.com/cdn-cgi/access/login/abc?kid=1' }) });
      expect(r.ok, String(status)).toBe(true);
      expect(r.lines.every((l) => l.startsWith('ok'))).toBe(true);
    }
    expect((await checkProtected(URLS, { fetchFn: fake({ status: 302, location: '/cdn-cgi/access/login/x' }) })).ok).toBe(true);
    for (const status of [401, 403]) expect((await checkProtected(URLS, { fetchFn: fake({ status }) })).ok, String(status)).toBe(true);
  });

  it('fails when the app answers (200), when a redirect leads anywhere but Access, or on any other status', async () => {
    const open = await checkProtected(URLS, { fetchFn: fake({ status: 200 }) });
    expect(open.ok).toBe(false);
    expect(open.lines).toHaveLength(2);
    expect(open.lines[0]).toContain('the internal app is NOT protected');
    expect((await checkProtected(URLS, { fetchFn: fake({ status: 302, location: 'https://example.org/login' }) })).ok).toBe(false);
    expect((await checkProtected(URLS, { fetchFn: fake({ status: 302 }) })).ok).toBe(false);
    for (const status of [404, 500, 204]) expect((await checkProtected(URLS, { fetchFn: fake({ status }) })).ok, String(status)).toBe(false);
  });

  it('one open URL fails the check even when the other is protected (the branch alias and the deployment URL are separate hosts)', async () => {
    const mixed = (async (url: string) => (String(url).startsWith('https://internal.') ? { status: 200, headers: new Headers() } : { status: 403, headers: new Headers() })) as unknown as typeof fetch;
    const r = await checkProtected(URLS, { fetchFn: mixed });
    expect(r.ok).toBe(false);
    expect(r.lines.map((l) => l.split(' ')[0])).toEqual(['ok', 'FAIL']);
  });

  it('an unreachable URL is a failure (nothing is proven), after its retries', async () => {
    const r = await checkProtected([URLS[0]!], { fetchFn: fake(new Error('getaddrinfo ENOTFOUND')), attempts: 2, delayMs: 1 });
    expect(r.ok).toBe(false);
    expect(r.lines[0]).toContain('the protection cannot be confirmed');
  });
});

describe('site-drift: the hourly check that the public site serves the deployed build (.github/workflows/site-drift.yml)', () => {
  const HEADERS = readFileSync(fileURLToPath(new URL('../public/_headers', import.meta.url)), 'utf8');
  const script = fileURLToPath(new URL('../scripts/site-drift.mjs', import.meta.url));
  let dist: string;
  let list: string;
  const servers: Server[] = [];
  const sum = (body: string | Buffer) => createHash('sha256').update(body).digest('hex');
  const serve = async (s: Server): Promise<string> => {
    servers.push(s);
    await new Promise<void>((r) => s.listen(0, '127.0.0.1', () => r()));
    const a = s.address();
    return `http://127.0.0.1:${typeof a === 'object' && a ? a.port : 0}/`;
  };
  /** Runs the script (asynchronously: the stub hosts answer from this process). */
  const runScript = (args: string[]) =>
    new Promise<{ code: number | null; out: string }>((done) => {
      const p = spawn(process.execPath, [script, ...args], { env: { ...process.env, GH_TOKEN: '', GITHUB_TOKEN: '' } });
      let out = '';
      p.stdout.on('data', (d) => (out += d));
      p.stderr.on('data', (d) => (out += d));
      p.on('close', (code) => done({ code, out }));
    });

  beforeAll(() => {
    dist = mkdtempSync(join(tmpdir(), 'kob-drift-dist-'));
    mkdirSync(join(dist, 'assets'));
    writeFileSync(join(dist, 'index.html'), '<!doctype html><script type="module" src="./assets/main-1.js"></script>');
    writeFileSync(join(dist, 'signer.html'), '<!doctype html><title>signer</title>');
    writeFileSync(join(dist, 'assets', 'main-1.js'), 'console.log(1)');
    writeFileSync(join(dist, 'config.json'), '{}\n');
    writeFileSync(join(dist, '_headers'), HEADERS);
    list = ['_headers', 'index.html', 'signer.html', 'assets/main-1.js', 'config.json'].map((f) => `${sum(readFileSync(join(dist, f)))}  web/dist/${f}`).join('\n');
  });
  afterAll(async () => {
    await Promise.all(servers.map((s) => new Promise((r) => s.close(r))));
    rmSync(dist, { recursive: true, force: true });
  });

  it('passes when every host serves the build with its headers', async () => {
    const urls = [await serve(pagesHost(dist, HEADERS)), await serve(pagesHost(dist, HEADERS))];
    const r = await checkSites({ urls, hashes: parseHashes(list), attempts: 1 });
    expect(r.sites.flatMap((s) => s.lines.filter((l) => l.startsWith('FAIL')))).toEqual([]);
    expect(r.code).toBe(0);
    expect(r.requests).toBe(2 * (1 + 2 + 1 + 4));
  });

  it('a differing file: the report names the host, the path and both whole sha256', async () => {
    const good = await serve(pagesHost(dist, HEADERS));
    const bad = await serve(pagesHost(dist, HEADERS, { tamper: 'index.html' }));
    const r = await checkSites({ urls: [good, bad], hashes: parseHashes(list), attempts: 1 });
    expect(r.code).toBe(1);
    expect(r.sites.map((s) => s.code)).toEqual([0, 1]);
    const served = sum(Buffer.concat([readFileSync(join(dist, 'index.html')), Buffer.from('<script src="https://analytics.example/beacon.js"></script>')]));
    expect(r.sites[1]!.diffs).toEqual([{ path: '/index.html', expected: sum(readFileSync(join(dist, 'index.html'))), served }]);
    const report = driftReport({ runId: 7, sha: 'c'.repeat(40), uploaded: '2026-01-01T00:00:00.000Z', runUrl: 'https://github.com/o/r/actions/runs/7', sites: r.sites });
    expect(report.split('\n')[0]).toBe(`# ${ISSUE_TITLE}`);
    expect(report).toContain(`## ${bad}`);
    expect(report).toContain(`| \`/index.html\` | \`${sum(readFileSync(join(dist, 'index.html')))}\` | \`${served}\` |`);
    expect(report).toContain(`commit \`${'c'.repeat(40)}\``);
    expect(report).toContain('## What to do');
  });

  it('asks the way a browser does: a host that adds a script only to pages asked for as text/html is caught', async () => {
    const plain = pagesHost(dist, HEADERS);
    const beacon = '<script src="https://static.cloudflareinsights.com/beacon.min.js"></script>';
    const host = createServer((req, res) => {
      if (!/text\/html/.test(String(req.headers.accept)) || !['/', '/signer'].includes(new URL(req.url ?? '/', 'http://x').pathname)) return void plain.emit('request', req, res);
      const end = res.end.bind(res);
      res.end = ((body: Buffer) => end(Buffer.concat([body, Buffer.from(beacon)]))) as typeof res.end;
      plain.emit('request', req, res);
    });
    const r = await checkSites({ urls: [await serve(host)], hashes: parseHashes(list), attempts: 1 });
    expect(r.code).toBe(1);
    expect(r.sites[0]!.diffs.map((d) => d.path)).toEqual(['/index.html', '/signer.html']);
  });

  it('a missing file is a difference (HTTP 404 in the served column), not a network error', async () => {
    const host = await serve(pagesHost(dist, HEADERS));
    const r = await checkSites({ urls: [host], hashes: parseHashes(`${list}\n${'e'.repeat(64)}  web/dist/gone.txt`), attempts: 1 });
    expect(r.code).toBe(1);
    expect(r.sites[0]!.diffs).toEqual([{ path: '/gone.txt', expected: 'e'.repeat(64), served: 'HTTP 404' }]);
    expect(driftReport({ runId: 7, sha: 'c'.repeat(40), uploaded: 'x', sites: r.sites })).toContain(`| \`/gone.txt\` | \`${'e'.repeat(64)}\` | \`HTTP 404\` |`);
  });

  it('a changed header is a difference: the app page without frame-ancestors, the signer page with the app policy', async () => {
    const weak = HEADERS.replace("; frame-ancestors 'none'", '');
    const r = await checkSites({ urls: [await serve(pagesHost(dist, weak))], hashes: parseHashes(list), attempts: 1 });
    expect(r.code).toBe(1);
    expect(r.sites[0]!.diffs.map((d) => `${d.path} ${d.header}`)).toEqual(['/ content-security-policy']);
    expect(driftReport({ runId: 7, sha: 'c'.repeat(40), uploaded: 'x', sites: r.sites })).toContain('| path | header | expected | served |');
    const detached = await checkSites({ urls: [await serve(pagesHost(dist, HEADERS, { detach: false }))], hashes: parseHashes(list), attempts: 1 });
    expect(detached.code).toBe(1);
    expect(detached.sites[0]!.diffs.map((d) => `${d.path} ${d.header}`)).toContain('/signer x-frame-options');
  });

  it('a network error or a host error (503) is "could not check": code 2 and no difference', async () => {
    const down = await checkSites({ urls: ['http://127.0.0.1:9/'], hashes: parseHashes(list), attempts: 1, delayMs: 1 });
    expect(down.code).toBe(2);
    expect(down.sites[0]!.diffs).toEqual([]);
    const busy = await serve(createServer((_req, res) => void res.writeHead(503).end()));
    const r = await checkSites({ urls: [busy], hashes: parseHashes(list), attempts: 1, delayMs: 1 });
    expect(r.code).toBe(2);
    expect(r.sites[0]!.diffs).toEqual([]);
  });

  it('the script: exit 1 with the report written on a difference, exit 2 and no report when the host is unreachable, exit 0 when it serves the build', async () => {
    const dir = mkdtempSync(join(tmpdir(), 'kob-drift-'));
    try {
      writeFileSync(join(dir, 'deployed.sha256'), list);
      const args = (url: string, out: string) => ['check', '--hashes', join(dir, 'deployed.sha256'), '--run-id', '7', '--sha', 'c'.repeat(40), '--uploaded', 'x', '--url', url, '--out', join(dir, out)];
      const bad = await runScript(args(await serve(pagesHost(dist, HEADERS, { tamper: 'signer.html' })), 'bad.md'));
      expect(bad.code, bad.out).toBe(1);
      expect(readFileSync(join(dir, 'bad.md'), 'utf8')).toContain('`/signer.html`');
      const good = await runScript(args(await serve(pagesHost(dist, HEADERS)), 'good.md'));
      expect(good.code, good.out).toBe(0);
      expect(existsSync(join(dir, 'good.md'))).toBe(false);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  describe('which deploy the site is served from', () => {
    const NOW = Date.parse('2026-06-01T12:00:00Z');
    const iso = (minAgo: number) => new Date(NOW - minAgo * 60_000).toISOString();
    type Step = { name: string; conclusion: string | null; completed_at: string | null };
    type Job = { name: string; status: string; run_attempt: number; steps: Step[] };
    type Run = { id: number; head_sha: string; head_branch: string; event: string; status: string; run_attempt: number; updated_at: string; html_url: string; jobs: Job[]; artifacts?: { id: number; name: string; created_at: string; expired: boolean }[] };
    const deployJob = (o: { status?: string; upload?: string | null; production?: string | null; at?: string; attempt?: number } = {}): Job => ({
      name: 'deploy (testnet)',
      status: o.status ?? 'completed',
      run_attempt: o.attempt ?? 1,
      steps: o.status && o.status !== 'completed' ? [] : [
        { name: UPLOAD_STEP, conclusion: o.upload === undefined ? 'success' : o.upload, completed_at: o.at ?? null },
        { name: PRODUCTION_STEP, conclusion: o.production === undefined ? 'success' : o.production, completed_at: o.at ?? null },
      ],
    });
    const run = (id: number, minAgo: number, jobs: Job[], o: Partial<Run> = {}): Run => ({
      id, head_sha: String(id).repeat(40).slice(0, 40), head_branch: 'master', event: 'push', status: 'completed', run_attempt: 1, updated_at: iso(minAgo), html_url: `https://github.com/o/r/actions/runs/${id}`, jobs,
      artifacts: [{ id: id * 10, name: 'deployed-sha256-testnet', created_at: iso(minAgo + 1), expired: false }], ...o,
    });
    const api = (runs: Run[], calls: string[] = []) => async (path: string): Promise<unknown> => {
      calls.push(path);
      if (path.startsWith('actions/workflows/deploy-pages.yml/runs?')) return { workflow_runs: runs };
      const m = /^actions\/runs\/(\d+)\/(jobs|artifacts)\?/.exec(path);
      const r = runs.find((x) => x.id === Number(m?.[1]));
      if (!m || !r) throw new Error(`GitHub API ${path}: HTTP 404`);
      return m[2] === 'jobs' ? { jobs: r.jobs } : { artifacts: r.artifacts ?? [] };
    };
    const find = (runs: Run[], calls?: string[]) => findLiveDeploy({ api: api(runs, calls), now: NOW });

    it('takes the newest upload to production: a run that failed before its upload, or whose upload became a preview, is passed over', async () => {
      const runs = [
        run(3, 30, [deployJob({ upload: 'failure', production: null, at: iso(31) })], { conclusion: 'failure' } as Partial<Run>),
        run(2, 60, [deployJob({ production: 'failure', at: iso(61) })]),
        run(1, 120, [deployJob({ at: iso(121) })]),
      ];
      expect(await find(runs)).toEqual({ state: 'ok', runId: 1, sha: run(1, 0, []).head_sha, uploaded: iso(121), runUrl: 'https://github.com/o/r/actions/runs/1', artifactId: 10 });
      // a run that uploaded and then failed in verify serves its files: it is the one compared
      expect(await find([run(4, 40, [deployJob({ at: iso(41) })], { conclusion: 'failure' } as Partial<Run>), ...runs])).toMatchObject({ state: 'ok', runId: 4 });
    });

    it('a deploy in progress (uploading, or uploaded and not verified yet) is skipped; one waiting for its approval is not', async () => {
      const done = run(1, 120, [deployJob({ at: iso(121) })]);
      const uploading = run(2, 1, [deployJob({ status: 'in_progress' })], { status: 'in_progress' });
      expect(await find([uploading, done])).toMatchObject({ state: 'skip', reason: expect.stringContaining('run 2') });
      const verifying = run(2, 1, [deployJob({ at: iso(2) })], { status: 'in_progress' });
      expect((await find([verifying, done])).state).toBe('skip');
      const waiting = run(2, 1, [deployJob({ status: 'waiting' })], { status: 'waiting' });
      expect(await find([waiting, done])).toMatchObject({ state: 'ok', runId: 1 });
      // still building: no deploy job yet
      expect(await find([run(2, 1, [], { status: 'in_progress' }), done])).toMatchObject({ state: 'ok', runId: 1 });
    });

    it('an upload that just finished is left to its own verify job for 15 minutes', async () => {
      const fresh = run(2, 5, [deployJob({ at: iso(6) })]);
      expect(await find([fresh, run(1, 120, [deployJob({ at: iso(121) })])])).toMatchObject({ state: 'skip', reason: expect.stringContaining('verify') });
      expect(await find([run(2, 20, [deployJob({ at: iso(21) })])])).toMatchObject({ state: 'ok', runId: 2 });
    });

    it('a re-run of an older run that uploads later is the one served; the artifact is the newest made before that upload', async () => {
      const newer = run(2, 60, [deployJob({ at: iso(61) })]);
      const rerun = run(1, 10 + 20, [deployJob({ at: iso(200), attempt: 1 }), deployJob({ at: iso(31), attempt: 2 })], {
        run_attempt: 2,
        artifacts: [
          { id: 11, name: 'deployed-sha256-testnet', created_at: iso(201), expired: false },
          { id: 12, name: 'deployed-sha256-testnet', created_at: iso(33), expired: false },
          { id: 13, name: 'deployed-sha256-testnet', created_at: iso(5), expired: false },
        ],
      });
      expect(await find([newer, rerun])).toMatchObject({ state: 'ok', runId: 1, artifactId: 12, uploaded: iso(31) });
    });

    it('could not check: an API error, no upload among the runs, an expired or missing hash list', async () => {
      expect((await findLiveDeploy({ api: async () => { throw new Error('GitHub API x: HTTP 502'); }, now: NOW })).state).toBe('error');
      expect((await find([run(1, 60, [deployJob({ upload: 'failure' })])])).state).toBe('error');
      const expired = run(1, 120, [deployJob({ at: iso(121) })], { artifacts: [{ id: 5, name: 'deployed-sha256-testnet', created_at: iso(122), expired: true }] });
      expect(await find([expired])).toMatchObject({ state: 'error', reason: expect.stringContaining('expired') });
      expect((await find([run(1, 120, [deployJob({ at: iso(121) })], { artifacts: [] })])).state).toBe('error');
      // a branch or pull request run never counts
      expect((await find([run(1, 120, [deployJob({ at: iso(121) })], { head_branch: 'x' })])).state).toBe('error');
    });

    it('asks for no jobs of a finished run that ended before the upload it already found', async () => {
      const calls: string[] = [];
      await find([run(3, 60, [deployJob({ at: iso(61) })]), run(2, 100, [deployJob({ at: iso(101) })]), run(1, 200, [deployJob({ at: iso(201) })])], calls);
      expect(calls.filter((c) => c.includes('/jobs?'))).toEqual(['actions/runs/3/jobs?filter=all&per_page=100']);
    });
  });

  describe('the workflow', () => {
    const root = fileURLToPath(new URL('../../', import.meta.url));
    const wf = readFileSync(join(root, '.github/workflows/site-drift.yml'), 'utf8').replace(/\r/g, '');
    const deploy = readFileSync(join(root, '.github/workflows/deploy-pages.yml'), 'utf8').replace(/\r/g, '');
    const gitBash = 'C:/Program Files/Git/bin/bash.exe';
    const bash = process.platform === 'win32' ? (existsSync(gitBash) ? gitBash : null) : 'bash';
    /** The `run: |` block of the step named `name`. */
    const stepRun = (name: string): string => {
      const rest = wf.slice(wf.indexOf(`- name: ${name}`));
      const m = rest.match(/\n( +)run: \|\n/)!;
      const indent = m[1]!.length + 2;
      const body: string[] = [];
      for (const line of rest.slice(m.index! + m[0].length).split('\n')) {
        if (line.trim() !== '' && line.length - line.trimStart().length < indent) break;
        body.push(line.slice(indent));
      }
      return body.join('\n');
    };

    it('runs hourly and by hand, with the least permissions, no secret, no npm install and only the actions the other workflows pin', () => {
      expect(wf).toMatch(/\non:\n  schedule:\n    - cron: "\d{1,2} \* \* \* \*"\n  workflow_dispatch:\n/);
      expect(wf).toContain('\npermissions:\n  contents: read\n  actions: read # the deploy-pages runs, their jobs and their hash artifact\n  issues: write\n\njobs:');
      expect(wf).not.toMatch(/secrets\.|npm (ci|install)|npx |id-token|environment:/);
      const uses = [...wf.matchAll(/uses: ([^\s]+)/g)].map((m) => m[1]!);
      expect(uses).toEqual(['actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1', 'actions/setup-node@949feb2413d6458794dcd2491c4babbbce0c15c1']);
      for (const u of uses) expect(deploy).toContain(`uses: ${u}`);
      expect(wf).toContain('persist-credentials: false');
      expect(wf).toContain("if: vars.KOB_PAGES_PUBLIC_URL != ''");
      expect(wf).toMatch(/concurrency:\n  group: site-drift\n  cancel-in-progress: false\n/);
    });

    it('reads what deploy-pages records: the job and step names it looks for and the hash artifact, which is kept long enough', () => {
      const job = deploy.slice(deploy.indexOf('\n  deploy:\n'), deploy.indexOf('\n  verify:\n'));
      expect(job).toContain('name: deploy (${{ matrix.site }})');
      expect(job).toContain(`- name: ${UPLOAD_STEP}\n`);
      expect(job).toContain(`- name: ${PRODUCTION_STEP}\n`);
      expect(deploy).toMatch(/name: deployed-sha256-\$\{\{ matrix\.site \}\}\n\s+path: \$\{\{ runner\.temp \}\}\/deployed\.sha256\n\s+if-no-files-found: error\n\s+retention-days: 90\n/);
      expect(wf).toContain('unzip -p "$RUNNER_TEMP/expected.zip" deployed.sha256');
      expect(wf).toContain('node scripts/site-drift.mjs find --repo "$GITHUB_REPOSITORY" --site testnet');
      expect(GRACE_MS).toBe(15 * 60 * 1000);
    });

    it('a difference opens one issue or replaces the text of the open one; a failed check opens none', () => {
      const check = stepRun('Compare the served files and headers with it');
      expect(check).toContain('if [ "$code" -ne 0 ] && [ "$code" -ne 1 ]; then exit "$code"; fi');
      expect(wf).toMatch(/- name: Open or update the issue\n\s+if: steps\.check\.outputs\.code == '1'\n/);
      expect(wf).toMatch(/- name: Fail on a difference\n\s+if: steps\.check\.outputs\.code == '1'\n/);
    });

    it.skipIf(!bash)('the issue step edits an open issue of the same title and creates one otherwise', () => {
      const issue = stepRun('Open or update the issue');
      const dir = mkdtempSync(join(tmpdir(), 'kob-drift-issue-')).replace(/\\/g, '/');
      try {
        writeFileSync(join(dir, 'drift.md'), `# ${ISSUE_TITLE}\n\nbody\n`);
        const runWith = (list: string) => {
          const gh = `gh() { if [ "$1 $2" = "issue list" ]; then printf '%b' '${list}'; else echo "CALLED $*"; fi; }`;
          const r = spawnSync(bash!, ['--noprofile', '--norc', '-eo', 'pipefail', '-c', `${gh}\n${issue}`], { env: { ...process.env, RUNNER_TEMP: dir }, encoding: 'utf8' });
          return `${r.stdout}${r.stderr}`;
        };
        expect(runWith(`3\\tother\\n9\\t${ISSUE_TITLE}\\n`)).toContain(`CALLED issue edit 9 --body-file ${dir}/drift.md`);
        expect(runWith('3\\tother\\n')).toContain(`CALLED issue create --title ${ISSUE_TITLE} --body-file ${dir}/drift.md`);
      } finally {
        rmSync(dir, { recursive: true, force: true });
      }
    });
  });
});
