#!/usr/bin/env node
// Recurring check that the public site still serves the build deploy-pages uploaded
// (.github/workflows/site-drift.yml, docs/ops/web-hosting.md 7a).
//
//   node scripts/site-drift.mjs find --repo <owner/name> [--site testnet]
//   node scripts/site-drift.mjs check --hashes <sha256sum list> --run-id <id> --sha <commit>
//        --uploaded <time> [--run-url <url>] --url <site url> [--url <site url> ...] --out <report.md>
//
// `find` names the deploy-pages run whose upload the site serves and the artifact with the sha256 of
// every file that run deployed. It reads the GitHub API with GH_TOKEN or GITHUB_TOKEN when one is
// set. It prints `key=value` lines for GITHUB_OUTPUT. `state=ok` names the run. `state=skip` means
// a deploy is under way or has just ended, and its own verify job checks it. Exit 2 means the API
// failed or the hash list is gone.
//
// `check` runs scripts/check-pages.mjs against each URL with that hash list. Exit 0 means every
// header and file is the build's. Exit 1 means something differs, and the report for the issue is
// written to `--out`. Exit 2 means a network or host error stopped the check, so nothing is known.
import { readFileSync, writeFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { checkPages, exitCode, parseHashes } from './check-pages.mjs';

/** The issue title. It is fixed, so a lasting difference keeps one issue. */
export const ISSUE_TITLE = 'site-drift: the public site does not serve the deployed build';

/** The step of deploy-pages.yml job `deploy` that uploads the site. */
export const UPLOAD_STEP = 'Upload web/dist to Cloudflare Pages';

/** The step of job `deploy` that confirms the upload became the production deployment. */
export const PRODUCTION_STEP = "The deployment is the production one (KOB_PAGES_BRANCH = the project's production branch); the internal app is a preview";

/** A new deployment is left to the verify job of its own run for this long. */
export const GRACE_MS = 15 * 60 * 1000;

/** The GitHub API for `repo`, as a function of a path below `repos/<repo>/`. */
export function githubApi({ repo, token, fetchFn = fetch, base = 'https://api.github.com' }) {
  return async (path) => {
    const headers = { accept: 'application/vnd.github+json', 'x-github-api-version': '2022-11-28' };
    if (token) headers.authorization = `Bearer ${token}`;
    const res = await fetchFn(`${base}/repos/${repo}/${path}`, { headers });
    if (res.status !== 200) throw new Error(`GitHub API ${path}: HTTP ${res.status}`);
    return res.json();
  };
}

const QUEUED = new Set(['queued', 'waiting', 'pending', 'requested']);

/**
 * Finds the deploy-pages run whose upload the site serves.
 *
 * That is the newest upload by any run on master whose job `deploy (<site>)` ran both the upload
 * step and the production step with success. A run that failed later, in verify for example, still
 * counts, because its files are online. A run that is uploading or not yet verified gives `skip`,
 * and so does an upload younger than `graceMs`. A deploy job that waits for its approval changes
 * nothing yet, so it does not.
 * @returns {Promise<{ state: 'ok', runId: number, sha: string, uploaded: string, runUrl: string, artifactId: number } | { state: 'skip', reason: string } | { state: 'error', reason: string }>}
 */
export async function findLiveDeploy({ api, site = 'testnet', now = Date.now(), graceMs = GRACE_MS, maxRuns = 30 }) {
  const jobName = `deploy (${site})`;
  let runs;
  try {
    runs = (await api(`actions/workflows/deploy-pages.yml/runs?branch=master&exclude_pull_requests=true&per_page=${maxRuns}`)).workflow_runs ?? [];
  } catch (e) {
    return { state: 'error', reason: String(e instanceof Error ? e.message : e) };
  }
  runs = runs.filter((r) => r.head_branch === 'master' && (r.event === 'push' || r.event === 'workflow_dispatch'));
  let best = null;
  for (const run of runs) {
    const open = run.status !== 'completed';
    // a finished run that ended before the best upload cannot hold a later one
    if (!open && best && Date.parse(run.updated_at) < best.at) continue;
    let jobs;
    try {
      jobs = (await api(`actions/runs/${run.id}/jobs?filter=all&per_page=100`)).jobs ?? [];
    } catch (e) {
      return { state: 'error', reason: String(e instanceof Error ? e.message : e) };
    }
    for (const job of jobs.filter((j) => j.name === jobName)) {
      if (open && job.run_attempt === run.run_attempt && !QUEUED.has(job.status)) {
        return { state: 'skip', reason: `deploy-pages run ${run.id} (commit ${run.head_sha}) is uploading the site or checking it` };
      }
      const step = (name) => (job.steps ?? []).find((s) => s.name === name);
      const upload = step(UPLOAD_STEP);
      if (upload?.conclusion !== 'success' || step(PRODUCTION_STEP)?.conclusion !== 'success') continue;
      const at = Date.parse(upload.completed_at);
      if (Number.isFinite(at) && (!best || at > best.at)) best = { run, at };
    }
  }
  if (!best) return { state: 'error', reason: `none of the last ${runs.length} deploy-pages runs on master uploaded the site` };
  if (now - best.at < graceMs) {
    return { state: 'skip', reason: `deploy-pages run ${best.run.id} uploaded the site at ${new Date(best.at).toISOString()}; its own verify job checks it` };
  }
  const name = `deployed-sha256-${site}`;
  let artifacts;
  try {
    artifacts = (await api(`actions/runs/${best.run.id}/artifacts?name=${encodeURIComponent(name)}&per_page=100`)).artifacts ?? [];
  } catch (e) {
    return { state: 'error', reason: String(e instanceof Error ? e.message : e) };
  }
  // a re-run can hold one per attempt: the newest one made before the upload is the one it checked
  const artifact = artifacts
    .filter((a) => a.name === name && Date.parse(a.created_at) <= best.at)
    .sort((a, b) => Date.parse(b.created_at) - Date.parse(a.created_at))[0];
  if (!artifact) return { state: 'error', reason: `deploy-pages run ${best.run.id} has no artifact ${name}` };
  if (artifact.expired) {
    return { state: 'error', reason: `the artifact ${name} of deploy-pages run ${best.run.id} has expired: run deploy-pages again (Actions > deploy-pages > Run workflow) to record the hashes of the site` };
  }
  return { state: 'ok', runId: best.run.id, sha: best.run.head_sha, uploaded: new Date(best.at).toISOString(), runUrl: best.run.html_url ?? '', artifactId: artifact.id };
}

/**
 * Checks every URL against the hash list with check-pages.
 * @returns {Promise<{ code: 0 | 1 | 2, sites: { url: string, code: number, lines: string[], diffs: { path: string, header?: string, expected: string, served: string }[] }[], requests: number }>}
 */
export async function checkSites({ urls, hashes, fetchFn = fetch, attempts = 3, delayMs = 10000 }) {
  let requests = 0;
  const counted = (...args) => {
    requests++;
    return fetchFn(...args);
  };
  const sites = [];
  for (const url of urls) {
    const r = await checkPages(url, { hashes, fetchFn: counted, attempts, delayMs });
    sites.push({ url, code: exitCode(r), lines: r.lines, diffs: r.diffs });
  }
  const code = sites.some((s) => s.code === 1) ? 1 : sites.some((s) => s.code !== 0) ? 2 : 0;
  return { code, sites, requests };
}

/** A value from the host, made safe for one table cell. */
const cell = (v) => `\`${String(v).replace(/[\u0000-\u001f\u007f`|]/g, '?').slice(0, 400)}\``;

/** The issue body for a check that found a difference. */
export function driftReport({ runId, sha, uploaded, runUrl, sites }) {
  const out = [`# ${ISSUE_TITLE}`, ''];
  const run = runUrl ? `[deploy-pages run ${runId}](${runUrl})` : `deploy-pages run ${runId}`;
  out.push(`The scheduled check (\`.github/workflows/site-drift.yml\`) fetched every file that ${run} deployed (commit \`${sha}\`, uploaded ${uploaded}) from the public site and compared its sha256 with the hash list that run recorded before the upload. It also compared the security headers that \`web/scripts/check-pages.mjs\` checks.`, '');
  for (const s of sites) {
    out.push(`## ${s.url}`, '');
    if (s.code === 0) {
      out.push('Every file and header is the build\'s.', '');
      continue;
    }
    if (s.code !== 1) {
      out.push('Could not be checked (network or host error):', '', ...s.lines.filter((l) => l.startsWith('FAIL')).map((l) => `- ${l.slice(6)}`), '');
      continue;
    }
    const files = s.diffs.filter((d) => !d.header);
    const headers = s.diffs.filter((d) => d.header);
    if (files.length) {
      out.push('| path | expected sha256 | served sha256 |', '|---|---|---|');
      for (const d of files) out.push(`| ${cell(d.path)} | \`${d.expected}\` | ${cell(d.served)} |`);
      out.push('');
    }
    if (headers.length) {
      out.push('| path | header | expected | served |', '|---|---|---|---|');
      for (const d of headers) out.push(`| ${cell(d.path)} | ${cell(d.header)} | ${cell(d.expected)} | ${cell(d.served)} |`);
      out.push('');
    }
  }
  out.push(
    '## What to do',
    '',
    '1. Until this is explained, treat the site as changed by someone else. Post the incident banner (`KOB_PAGES_INCIDENT_MESSAGE`, docs/ops/web-hosting.md) telling users not to enter a private key there.',
    '2. In the Cloudflare Pages project, open *Deployments*. The production deployment must be the one this run created (its id is in the run summary). A rollback or a deploy by hand also shows up here: then run deploy-pages again, or roll forward.',
    '3. A script from `static.cloudflareinsights.com` at the end of an HTML page is Cloudflare Web Analytics, which the host adds to the pages it sends to browsers. Turn it off for the site in the Cloudflare dashboard (Web Analytics, or the Metrics tab of the Pages project), then wait for the next run.',
    '4. If nobody on the team changed it: revoke the Cloudflare API token, read the account audit log, and run deploy-pages again (*Actions* > *deploy-pages* > *Run workflow*). Its verify job checks the new upload.',
    '5. Close this issue once the next scheduled run passes. While the difference lasts, each run replaces this text.',
    '',
  );
  return out.join('\n');
}

function arg(argv, name) {
  const i = argv.indexOf(name);
  return i >= 0 ? argv[i + 1] : undefined;
}

async function main(argv) {
  const [cmd] = argv;
  if (cmd === 'find') {
    const repo = arg(argv, '--repo');
    if (!repo || !/^[\w.-]+\/[\w.-]+$/.test(repo)) {
      console.error('usage: node scripts/site-drift.mjs find --repo <owner/name> [--site testnet]');
      return 2;
    }
    const api = githubApi({ repo, token: process.env.GH_TOKEN || process.env.GITHUB_TOKEN || '' });
    const r = await findLiveDeploy({ api, site: arg(argv, '--site') ?? 'testnet' });
    if (r.state === 'error') {
      console.error(`could not find the deployed build: ${r.reason}`);
      return 2;
    }
    if (r.state === 'skip') console.log(`state=skip\nreason=${r.reason}`);
    else console.log(`state=ok\nrun=${r.runId}\nsha=${r.sha}\nuploaded=${r.uploaded}\nrun-url=${r.runUrl}\nartifact=${r.artifactId}`);
    return 0;
  }
  if (cmd === 'check') {
    const urls = argv.filter((a, i) => argv[i - 1] === '--url');
    const hashFile = arg(argv, '--hashes');
    const out = arg(argv, '--out');
    if (!hashFile || !out || urls.length === 0 || urls.some((u) => !/^https?:\/\//.test(u))) {
      console.error('usage: node scripts/site-drift.mjs check --hashes <list> --run-id <id> --sha <commit> --uploaded <time> --url <url> [--url <url>] --out <report.md>');
      return 2;
    }
    const hashes = parseHashes(readFileSync(hashFile, 'utf8'));
    const r = await checkSites({ urls, hashes });
    for (const s of r.sites) {
      console.log(`== ${s.url}`);
      for (const l of s.lines) console.log(l);
    }
    console.log(`${r.requests} GET requests (redirect hops not counted), ${hashes.size} files in the hash list`);
    if (r.code === 1) {
      writeFileSync(out, driftReport({ runId: arg(argv, '--run-id') ?? '?', sha: arg(argv, '--sha') ?? '?', uploaded: arg(argv, '--uploaded') ?? '?', runUrl: arg(argv, '--run-url') ?? '', sites: r.sites }));
      console.log('THE SITE DIFFERS FROM THE DEPLOYED BUILD');
    } else console.log(r.code === 0 ? 'every site serves the deployed build' : 'COULD NOT CHECK (network or host error); no issue is opened');
    return r.code;
  }
  console.error('usage: node scripts/site-drift.mjs find|check ...');
  return 2;
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) process.exit(await main(process.argv.slice(2)));
