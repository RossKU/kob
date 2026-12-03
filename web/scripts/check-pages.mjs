#!/usr/bin/env node
// Post-deploy check of a hosted web app (.github/workflows/deploy-pages.yml,
// docs/ops/web-hosting.md): the host must send what public/_headers asks for, and serve exactly the
// built files.
//
//   node scripts/check-pages.mjs <base url> [--dist dist]
//   node scripts/check-pages.mjs --protected <url> [<url> ...]     (the internal mainnet app:
//                                                                  unauthenticated requests must
//                                                                  meet Cloudflare Access, never
//                                                                  the app)
//
// * `/`: Content-Security-Policy equal to CSP_HEADER of csp.mjs (with `frame-ancestors 'none'`),
// X-Frame-Options DENY,
//   X-Content-Type-Options nosniff, Referrer-Policy no-referrer, Strict-Transport-Security,
//   Cross-Origin-Opener-Policy, Permissions-Policy.
// * `/signer.html` and `/signer` (Cloudflare Pages serves the page under both): the signer's own
// policy (SIGNER_CSP_HEADER:
//   sandbox, `frame-ancestors 'self'`) and X-Frame-Options SAMEORIGIN, never the app's
//   `frame-ancestors 'none'` / DENY (the app could not frame its signer).
// * a file under `/assets/`: Access-Control-Allow-Origin `*` (the sandboxed signer loads its bundle
// cross-origin).
// * with --dist: every built file (except the host's own `_headers` / `_redirects`) is fetched and
// its sha256 compared with the
//   local file, so a host that rewrites pages (an injected analytics script, minification, an old
//   deployment) is caught.
// * with --hashes <sha256sum list>: the same, against the hashes recorded when the bundle was built
// (before any third-party step ran), not
//   against the directory as it is by then.
// Redirects are followed (Pages sends `/index.html` to `/`). Prints one line per check. Exits 1
// when a header or a file differs (a 4xx answer counts as a difference), and 3 when only a network
// error or a 5xx or 429 answer stopped a check, which proves nothing either way.
import { createHash } from 'node:crypto';
import { readdirSync, readFileSync, statSync } from 'node:fs';
import { join, relative, resolve, sep } from 'node:path';
import { fileURLToPath } from 'node:url';
import { CSP_HEADER, SIGNER_CSP_HEADER } from '../csp.mjs';

const HOST_FILES = new Set(['_headers', '_redirects']);
const sha256 = (buf) => createHash('sha256').update(buf).digest('hex');

/** Every file under `dir`, as URL paths (`/assets/x.js`), sorted. */
export function distFiles(dir) {
  const out = [];
  const walk = (d) => {
    for (const name of readdirSync(d)) {
      const p = join(d, name);
      if (statSync(p).isDirectory()) walk(p);
      else out.push('/' + relative(dir, p).split(sep).join('/'));
    }
  };
  walk(dir);
  return out.sort();
}

/**
 * The hashes of a `sha256sum` list of the files under a `dist/` directory, as a map of URL paths
 * (`/assets/x.js`) to sha256.
 */
export function parseHashes(text) {
  const out = new Map();
  const re = /^([0-9a-f]{64})\s+\*?(?:.*?\/)?dist(\/.*)$/;
  for (const line of text.split(/\r?\n/)) {
    const m = re.exec(line);
    if (m) out.set(m[2], m[1]);
  }
  return out;
}

/** The Accept header of a browser that opens a page. */
export const BROWSER_ACCEPT = 'text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8';

/** An answer that says nothing about what the host serves: the host or the network failed. */
const unavailable = (status) => status >= 500 || status === 429 || status === 408;

/**
 * Runs the checks against `base`. `fetchFn` is injectable (tests); `attempts` / `delayMs` cover a
 * deployment that is not reachable yet (only the first request is retried: a wrong header on a
 * reachable deployment is a failure, not a delay).
 *
 * `diffs` lists what the host serves differently: a file's sha256 (`served` is the served sha256,
 * or `HTTP <status>`) or a header (`header` is set). `unreachable` lists the checks a network
 * error or a 5xx or 429 answer stopped. `ok` is false when any check failed.
 * @returns {Promise<{ ok: boolean, lines: string[], diffs: { path: string, header?: string, expected: string, served: string }[], unreachable: string[] }>}
 */
export async function checkPages(base, { dist, hashes, fetchFn = fetch, attempts = 6, delayMs = 5000 } = {}) {
  const root = new URL(base.endsWith('/') ? base : base + '/');
  const lines = [];
  const diffs = [];
  const unreachable = [];
  let ok = true;
  const pass = (m) => lines.push(`ok    ${m}`);
  const fail = (m) => {
    ok = false;
    lines.push(`FAIL  ${m}`);
  };
  const cannot = (m) => {
    unreachable.push(m);
    fail(m);
  };
  // A host can rewrite only the HTML it sends to browsers. Cloudflare's automatic Web Analytics adds
  // a script to a page asked for as text/html, so the check asks the way a browser does.
  const get = (path) => fetchFn(new URL(path.replace(/^\//, ''), root), { redirect: 'follow', cache: 'no-store', headers: { accept: BROWSER_ACCEPT } });
  /** The answer for `path`, or null after a network error or an unavailable answer (recorded). */
  const tryGet = async (path) => {
    let res;
    try {
      res = await get(path);
    } catch (e) {
      cannot(`${path} unreachable: ${e instanceof Error ? e.message : String(e)}`);
      return null;
    }
    if (unavailable(res.status)) {
      cannot(`${path} answered HTTP ${res.status}`);
      return null;
    }
    return res;
  };

  let index;
  for (let i = 1; ; i++) {
    try {
      index = await get('/');
      if (index.status === 200 || i >= attempts) break;
    } catch (e) {
      if (i >= attempts) {
        cannot(`/ unreachable: ${e instanceof Error ? e.message : String(e)}`);
        return { ok, lines, diffs, unreachable };
      }
    }
    await new Promise((r) => setTimeout(r, delayMs));
  }
  const expect = (path, res, name, want) => {
    const got = res.headers.get(name);
    if (got === want) pass(`${path} ${name}: ${want.length > 60 ? want.slice(0, 57) + '...' : want}`);
    else {
      diffs.push({ path, header: name, expected: want, served: got === null ? 'none' : got });
      fail(`${path} ${name}: expected \`${want}\`, got ${got === null ? 'none' : `\`${got}\``}`);
    }
  };
  const status = (path, res) => {
    if (unavailable(res.status)) cannot(`${path} answered HTTP ${res.status}`);
    else {
      diffs.push({ path, expected: 'HTTP 200', served: `HTTP ${res.status}` });
      fail(`${path} answered HTTP ${res.status}`);
    }
  };

  if (index.status !== 200) status('/', index);
  else {
    expect('/', index, 'content-security-policy', CSP_HEADER);
    expect('/', index, 'x-frame-options', 'DENY');
    expect('/', index, 'x-content-type-options', 'nosniff');
    expect('/', index, 'referrer-policy', 'no-referrer');
    expect('/', index, 'strict-transport-security', 'max-age=31536000');
    expect('/', index, 'cross-origin-opener-policy', 'same-origin-allow-popups');
    if (!index.headers.get('permissions-policy')) {
      diffs.push({ path: '/', header: 'permissions-policy', expected: 'present', served: 'none' });
      fail('/ permissions-policy: none');
    } else pass('/ permissions-policy present');
  }

  for (const path of ['/signer.html', '/signer']) {
    const res = await tryGet(path);
    if (!res) continue;
    if (res.status !== 200) {
      status(path, res);
      continue;
    }
    const csp = res.headers.get('content-security-policy') ?? '';
    const xfo = res.headers.get('x-frame-options') ?? '';
    // the header checks below record what differs in `diffs`
    if (csp.includes("frame-ancestors 'none'") || /deny/i.test(xfo)) fail(`${path} carries the app's frame-ancestors 'none' / X-Frame-Options DENY: the app cannot frame its signer`);
    expect(path, res, 'content-security-policy', SIGNER_CSP_HEADER);
    expect(path, res, 'x-frame-options', 'SAMEORIGIN');
  }

  const files = (hashes ? [...hashes.keys()] : dist ? distFiles(resolve(dist)) : []).filter((f) => !HOST_FILES.has(f.slice(1))).sort();
  const asset = files.find((f) => f.startsWith('/assets/') && f.endsWith('.js')) ?? (await firstScript(index));
  if (!asset) fail('no file under /assets/ to check Access-Control-Allow-Origin on');
  else {
    const res = await tryGet(asset);
    if (res && res.status !== 200) status(asset, res);
    else if (res) expect(asset, res, 'access-control-allow-origin', '*');
  }

  if (hashes || dist) {
    // an empty or unparseable hash list (or an empty dist) must not pass as "all 0 files served"
    if (files.length === 0) fail('no built file to compare: the hash list or the dist is empty');
    let same = 0;
    for (const f of files) {
      const want = hashes ? hashes.get(f) : sha256(readFileSync(join(resolve(dist), ...f.slice(1).split('/'))));
      const res = await tryGet(f);
      if (!res) continue;
      let body;
      try {
        body = Buffer.from(await res.arrayBuffer());
      } catch (e) {
        cannot(`${f} unreachable: ${e instanceof Error ? e.message : String(e)}`);
        continue;
      }
      if (res.status !== 200) {
        diffs.push({ path: f, expected: want, served: `HTTP ${res.status}` });
        fail(`${f} answered HTTP ${res.status}`);
      } else if (sha256(body) !== want) {
        diffs.push({ path: f, expected: want, served: sha256(body) });
        fail(`${f} served bytes differ from the build (sha256 ${sha256(body)}, built ${want})`);
      } else same++;
    }
    if (files.length > 0 && same === files.length) pass(`all ${files.length} built files are served byte for byte`);
  }
  return { ok, lines, diffs, unreachable };
}

/** The exit code of a check: 0 when it passed, 1 when something differs, 3 when it could not tell. */
export const exitCode = ({ ok, lines, unreachable }) => (ok ? 0 : unreachable.length > 0 && lines.filter((l) => l.startsWith('FAIL')).length === unreachable.length ? 3 : 1);

/** The first `/assets/` script that index.html references (when no dist is given). */
async function firstScript(res) {
  try {
    const html = await res.clone().text();
    return html.match(/src="\.?(\/assets\/[^"]+\.js)"/)?.[1] ?? null;
  } catch {
    return null;
  }
}

/**
 * The internal mainnet app is a preview deployment behind the Pages project's access policy
 * (Cloudflare Access, docs/ops/web-hosting.md 4c). An unauthenticated request to each of `urls`
 * must NOT get the app: it must be sent to Cloudflare Access (a redirect to
 * `<team>.cloudflareaccess.com` or a `/cdn-cgi/access/` path) or refused (401 / 403). Anything else
 * (a 2xx above all) means the app is open to the world: the check fails. Redirects are not
 * followed; a network error is retried (`attempts`, a new deployment is not reachable at once) and
 * then fails (an unreachable URL proves nothing). @returns {Promise<{ ok: boolean, lines: string[]
 * }>}
 */
export async function checkProtected(urls, { fetchFn = fetch, attempts = 4, delayMs = 5000 } = {}) {
  const lines = [];
  let ok = true;
  for (const url of urls) {
    let res = null;
    let err = '';
    for (let i = 1; i <= attempts && !res; i++) {
      try {
        res = await fetchFn(url, { redirect: 'manual', cache: 'no-store', headers: { accept: 'text/html' } });
      } catch (e) {
        err = e instanceof Error ? e.message : String(e);
        if (i < attempts) await new Promise((r) => setTimeout(r, delayMs));
      }
    }
    if (!res) {
      ok = false;
      lines.push(`FAIL  ${url} unreachable (${err}): the protection cannot be confirmed`);
      continue;
    }
    const where = res.headers.get('location') ?? '';
    let to = null;
    try {
      to = where ? new URL(where, url) : null;
    } catch {
      /* not a URL */
    }
    if ([301, 302, 303, 307, 308].includes(res.status) && to && (to.hostname.endsWith('.cloudflareaccess.com') || to.pathname.startsWith('/cdn-cgi/access/'))) {
      lines.push(`ok    ${url} sends an unauthenticated visitor to Cloudflare Access (HTTP ${res.status} -> ${to.hostname}${to.pathname.startsWith('/cdn-cgi/access/') ? to.pathname : ''})`);
    } else if (res.status === 401 || res.status === 403) {
      lines.push(`ok    ${url} refuses an unauthenticated visitor (HTTP ${res.status})`);
    } else {
      ok = false;
      lines.push(`FAIL  ${url} answered HTTP ${res.status}${to ? ` (to ${to.origin}${to.pathname})` : ''} to an unauthenticated request: the internal app is NOT protected. Enable the Pages project's access policy for previews (docs/ops/web-hosting.md 4c) and delete this deployment`);
    }
  }
  return { ok, lines };
}

async function main(argv) {
  if (argv.includes('--protected')) {
    const urls = argv.filter((a) => /^https:\/\//.test(a));
    if (urls.length === 0) {
      console.error('usage: node scripts/check-pages.mjs --protected <https url> [<https url> ...]');
      return 2;
    }
    const { ok, lines } = await checkProtected(urls);
    for (const l of lines) console.log(l);
    console.log(ok ? 'every URL is behind Cloudflare Access' : 'PROTECTION CHECK FAILED');
    return ok ? 0 : 1;
  }
  const base = argv.find((a) => !a.startsWith('--') && !['--dist', '--hashes'].includes(argv[argv.indexOf(a) - 1]));
  const i = argv.indexOf('--dist');
  const h = argv.indexOf('--hashes');
  if (!base || !/^https?:\/\//.test(base)) {
    console.error('usage: node scripts/check-pages.mjs <base url> [--dist dist | --hashes <sha256sum list>]');
    return 2;
  }
  const result = await checkPages(base, { dist: i >= 0 ? argv[i + 1] : undefined, hashes: h >= 0 ? parseHashes(readFileSync(argv[h + 1], 'utf8')) : undefined });
  for (const l of result.lines) console.log(l);
  const code = exitCode(result);
  console.log(code === 0 ? `${base}: every check passed` : code === 3 ? `${base}: COULD NOT CHECK (network or host error)` : `${base}: CHECK FAILED`);
  return code;
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) process.exit(await main(process.argv.slice(2)));
