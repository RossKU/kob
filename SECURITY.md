# Security policy

## Status

KOB is in **open review**: the code is public, the specification is not final and reports are
welcome. There is **no external security audit**. What
exists: internal review passes by the author, the engine test suites in `crates/kob-tests` (the
contracts run in the real rusty-kaspa script engine), the ablation (mutation) suites that show
which check rejects which attack (`tools/ablation/README.md`) and fuzz/soak tests. None of that
is an independent audit, and a passing test suite is not one either.

The maintainer runs **no mainnet service**: no web app, no indexer and no executor. Anyone who runs KOB on
mainnet does so by their own decision and on their own responsibility. The app shows a visible open review
notice (a header badge and a footer line on every page, and an entry of the bell's current status until it is
dismissed). **Use it at your own risk, and only with funds you can afford to lose.**

Token programs (`registry/tokens.json`): the two KRON programs are `reviewed` after an internal
review whose per-token conditions (a genesis check, no live minter) are reported as the derived
warnings `genesis_unverified` and `live_mint_authority`; KOB lists no token. KCC-20 token
issuance is permissionless: tokens issued with the reference's published public-mint build (what KOB issues by default since
2026-11-04, also used by third-party launchpads such as Kasseal) or with the standalone 3 / 3 reference program (issued
only when named) are tradable on mainnet with no listing or curation step, and being
tradable says nothing about a token's safety or genuineness (curation belongs to the community token
lists a user chooses, `registry/README.md`). The web app shows the facts instead of a verdict: wherever a token is shown (token header,
next to the order button, market list) it prints neutral badges for the indexer's `genesis_unverified` and `live_mint_authority` and for the program's
mint and blacklist powers, and a stop on a token whose genesis is not verified gets a one-line note next to the order button; none of them blocks an
order or asks for a click (the order flow has no acknowledgement boxes). Both programs (`kcc20-ref-3x3`, 2026-10-12, and
`kcc20-ref-public-mint`, 2026-10-13) are `reviewed` by internal review only; a public-mint token
with a live `PublicMint` can still grow up to its genesis allowance. Two launchpad builds of the public-mint actor are
`reviewed`, and so tradable, by internal review only as well: KaspaRocket's 10 / 10 build `kasparocket-token-11458`
(2026-10-27) and KForge's 6 / 6 build `kforge-token-7214` (2026-11-05), both with the supply fixed at genesis. That makes six
supported programs. The other KCC-20 programs (the
8 / 8 prototype, KaspaCom's) are `pending-review` and not tradable on mainnet.

## Reporting a vulnerability

Please report suspected vulnerabilities **privately**, not in public issues:

* Use GitHub's private vulnerability reporting, which is on for this repository (Security tab,
  "Report a vulnerability", or [the form](https://github.com/RossKU/kob/security/advisories/new)).
* If that is unavailable, open a public issue that only says you have a security report and how
  to reach you, without any detail, and the maintainer will move the conversation to a private
  channel.

Helpful details: the affected file or contract (`contracts/orders/*.sil`, `crates/kob-protocol`,
`crates/kobd`, ...), a transaction or test that reproduces it (the harness in
`crates/kob-tests` runs contracts in the rusty-kaspa v2.1.0 script engine, which makes small
reproductions easy), and what an attacker gains.

This is a small, volunteer-run project: expect an acknowledgement within a few days rather
than hours. There is no bug bounty.

## Scope

In scope: the SilverScript order contracts, the Argent shell and router (`contracts/argent/`),
the Rust protocol library and the `kobd` daemon (the Indexer; the Executor with its matcher and keepers; the x402 facilitator), the
WebAssembly bindings and the web UI, and the specifications in `docs/spec/`.

**x402 is experimental.** x402 (the `kob-x402` crate, the facilitator in `kobd`, the client SDK `packages/kob-x402` and `docs/spec/x402-*.md`) is outside the mainnet launch review of 2026-11-23 and has no payment UI in the web app (it only has a read-only watch of an invoice's status, in the notification panel); it gets a dedicated audit of its own before it is recommended for real funds or its KCC-20 profile is proposed as a standard. Open findings: [docs/security/x402-open-findings.md](docs/security/x402-open-findings.md). Reports on x402 are welcome and go into that list.

Out of scope: vulnerabilities in third-party code that KOB only uses (rusty-kaspa, SilverScript,
Argent, token programs such as KaspaCom's KCC20 or the KRON programs, wallets); please report
those upstream. If KOB's use of them makes the problem worse, that part is in scope.

## Design notes that matter for reports

* The order contracts enforce prices, quantities, custody and triggers on chain. A matcher that
  misbehaves should only be able to build invalid or unprofitable transactions; a report that
  shows otherwise is the most valuable kind.
* There is no operator key and no admin function in the order contracts.
* The Executor holds only an operator hot key (it runs the matcher and the keepers); the x402 facilitator and
  the Indexer hold none. The key is never taken from the command line: a key file or a systemd credential (an environment variable is supported but discouraged).

## Disclaimer

The software is provided as is, without warranty (see `LICENSE`). Using it on any network is at
your own risk.
