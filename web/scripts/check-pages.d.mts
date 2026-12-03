/** Every file under `dir`, as URL paths (`/assets/x.js`), sorted. */
export function distFiles(dir: string): string[];
/** The sha256 of every file of a `sha256sum` list of `dist/` files, by URL path. */
export function parseHashes(text: string): Map<string, string>;
/**
 * The post-deploy checks of a hosted web app (headers of `/`, the signer page and `/assets/`; with
 * `dist`, every built file's bytes).
 */
export function checkPages(
  base: string,
  o?: { dist?: string; hashes?: Map<string, string>; fetchFn?: typeof fetch; attempts?: number; delayMs?: number },
): Promise<CheckResult>;
/** What a host serves differently: a file (`served` is its sha256 or `HTTP <status>`) or a header. */
export type Diff = { path: string; header?: string; expected: string; served: string };
/** The result of checkPages. `unreachable` lists the checks a network or host error stopped. */
export type CheckResult = { ok: boolean; lines: string[]; diffs: Diff[]; unreachable: string[] };
/** The exit code of a check: 0 when it passed, 1 when something differs, 3 when it could not tell. */
export function exitCode(r: CheckResult): 0 | 1 | 3;
/**
 * The internal app's preview must send an unauthenticated visitor to Cloudflare Access (or refuse
 * it, 401 / 403): never serve the app.
 */
export function checkProtected(urls: string[], o?: { fetchFn?: typeof fetch; attempts?: number; delayMs?: number }): Promise<{ ok: boolean; lines: string[] }>;
