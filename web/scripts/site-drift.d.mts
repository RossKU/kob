import type { Diff } from './check-pages.mjs';
/** The issue title. It is fixed, so a lasting difference keeps one issue. */
export const ISSUE_TITLE: string;
/** The step of deploy-pages.yml job `deploy` that uploads the site. */
export const UPLOAD_STEP: string;
/** The step of job `deploy` that confirms the upload became the production deployment. */
export const PRODUCTION_STEP: string;
/** A new deployment is left to the verify job of its own run for this long. */
export const GRACE_MS: number;
/** A GitHub API reader: a path below `repos/<repo>/` to its parsed JSON. */
export type Api = (path: string) => Promise<unknown>;
/** The GitHub API for `repo`, as a function of a path below `repos/<repo>/`. */
export function githubApi(o: { repo: string; token?: string; fetchFn?: typeof fetch; base?: string }): Api;
/** The result of findLiveDeploy. */
export type LiveDeploy =
  | { state: 'ok'; runId: number; sha: string; uploaded: string; runUrl: string; artifactId: number }
  | { state: 'skip'; reason: string }
  | { state: 'error'; reason: string };
/** Finds the deploy-pages run whose upload the site serves. */
export function findLiveDeploy(o: { api: Api; site?: string; now?: number; graceMs?: number; maxRuns?: number }): Promise<LiveDeploy>;
/** One host's check. */
export type SiteResult = { url: string; code: number; lines: string[]; diffs: Diff[] };
/** Checks every URL against the hash list with check-pages. */
export function checkSites(o: { urls: string[]; hashes: Map<string, string>; fetchFn?: typeof fetch; attempts?: number; delayMs?: number }): Promise<{ code: 0 | 1 | 2; sites: SiteResult[]; requests: number }>;
/** The issue body for a check that found a difference. */
export function driftReport(o: { runId: number | string; sha: string; uploaded: string; runUrl?: string; sites: SiteResult[] }): string;
