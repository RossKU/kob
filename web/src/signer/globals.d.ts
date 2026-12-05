/**
 * The SHA-256 of the registry table pinned into the signer bundle at build time, by vite.config.ts
 * `define` (table.ts).
 */
declare const __KOB_REGISTRY_TABLE_HASH__: string;
/**
 * The covenant id and ticker of each token of that table, pinned into the signer bundle with it
 * (trusted-hints.ts `withListedTickers`).
 */
declare const __KOB_REGISTRY_TICKERS__: { covenantId: string; ticker: string }[];
