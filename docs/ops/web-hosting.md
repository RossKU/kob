# Hosting the web app on Cloudflare Pages

The web app (`web/`) is static files: HTML, JavaScript, CSS and two wasm modules. This page publishes it on Cloudflare Pages
(free plan) from this repository with `.github/workflows/deploy-pages.yml`, or by hand from a PC. The data it shows comes from an
indexer (`kobd --indexer`; running one for the public: `docs/ops/chart-server.md`) and from Kaspa nodes.

**First setup, in order.** The workflow needs the public address of an indexer, and that address needs a domain: the order of the
whole first setup (domain, indexer, tunnel, then this page) is in `docs/ops/chart-server.md`, "Start here". Sections 1 to 3 below are
the Pages half of it.

Why Pages and not GitHub Pages: GitHub Pages may not be used for sites "primarily directed at facilitating commercial
transactions", and it cannot send the security headers of `web/public/_headers` (Content-Security-Policy with
`frame-ancestors 'none'`, `X-Frame-Options: DENY`, the signer page's own policy). Pages reads `_headers` from the upload.
There is no GitHub Pages mirror (section 10).

## 1. Cloudflare account and Pages project

1. Create a Cloudflare account (free plan) at https://dash.cloudflare.com/sign-up and verify the e-mail address.
2. Note the **Account ID**: dashboard, *Workers & Pages*, right-hand column (or the URL `dash.cloudflare.com/<account id>/...`).
3. (Optional: the workflow's first run creates it with the API token of section 2 when it does not exist.) Create the Pages project as a **Direct Upload** project (not "Connect to Git": Cloudflare's build image cannot build the app,
   which needs Rust and wasm-bindgen; GitHub Actions builds it and uploads the result). From a PC, with the wrangler pinned by
   `scripts/deploy/package-lock.json` (never `npx wrangler`, which runs whatever version is newest) and the token of section 2 in
   `CLOUDFLARE_API_TOKEN` (section 6, step 3; not `wrangler login`, which grants the whole account):

   ```
   (cd scripts/deploy && npm ci --ignore-scripts --no-audit --no-fund)
   scripts/deploy/node_modules/.bin/wrangler pages project create kob-web --production-branch=main
   ```

   `kob-web` is an example name (lower-case letters, digits and `-`): the app is then served at `https://kob-web.pages.dev`, unless that name is taken by another Cloudflare account: then the project gets a suffixed address (for example `kob-web-bs6.pages.dev`), and a `CNAME` to the plain name would reach someone else's site (Cloudflare error 1014). Copy the address from the project page (*Workers & Pages* > the project) and use it wherever `<project>.pages.dev` appears below.
   In the dashboard instead: *Workers & Pages* > *Create* > *Pages* > *Upload assets*, name the project, upload any small folder
   (the first real deployment replaces it). Check the production branch under the project's *Settings* (`main` for a project
   created as above); the workflow must upload to that branch name (variable `KOB_PAGES_BRANCH`, default `main`), otherwise the
   upload becomes a preview and the workflow fails.
4. Do **not** enable Web Analytics for the project, and keep the features that rewrite pages off in a custom domain's zone
   (Rocket Loader, Email Address Obfuscation, Automatic HTTPS Rewrites): the app sends no telemetry, and the post-deploy check
   fails when a served file differs from the build.

## 2. API token

*My Profile* > *API Tokens* > *Create Token* > *Create Custom Token*:

* Name: `kob-pages-deploy`
* Permissions: **Account** > **Cloudflare Pages** > **Edit** (nothing else)
* Account Resources: *Include* > your account
* Optional: an expiry date, and *Client IP Address Filtering* left empty (GitHub's runners have no fixed addresses)

Copy the token once; Cloudflare does not show it again. It can deploy and delete Pages projects of the account and nothing
else. Revoke it on the same page if it leaks.

## 3. GitHub secrets and variables

**Secrets: secrets of the environment `production`, never repository secrets.**

| Name | Value |
|---|---|
| `CLOUDFLARE_API_TOKEN` | the token of section 2 |
| `CLOUDFLARE_ACCOUNT_ID` | the Account ID of section 1 |

GitHub gives a **repository** secret to every workflow run of every branch, including a workflow file that someone adds on a
branch of their own: anyone who can push any branch could read the token and upload a bundle to the site, past the reviewer and
the branch rule of section 4a. An **environment** secret is given only to a job that runs in that environment, after its
protection rules pass. In `deploy-pages.yml` only job `deploy` runs in `production`, so only it gets the token. Job
`secret-scope`, which runs in no environment, asks whether a repository-level copy still exists: on a mainnet run (or with the
internal mainnet app) it then fails the run; on testnet-10 it warns.

Step by step (repository owner):

1. *Settings* > *Environments* > *production* (if it is not listed: *New environment*, name `production`, *Configure
   environment*). Set the required reviewer and the deployment-branch rule of section 4a first (steps 1 and 2 there).
2. On the same page, under *Environment secrets*, click *Add environment secret*: name `CLOUDFLARE_API_TOKEN`, value the token of
   section 2, *Add secret*. Again for `CLOUDFLARE_ACCOUNT_ID` with the Account ID of section 1. (CLI:
   `gh secret set CLOUDFLARE_API_TOKEN --env production --repo RossKU/kob`, which reads the value from the prompt or stdin.)
3. *Settings* > *Secrets and variables* > *Actions* > tab *Secrets* > *Repository secrets*: delete `CLOUDFLARE_API_TOKEN` and
   `CLOUDFLARE_ACCOUNT_ID` there (the trash icon). Do this only after step 2. If the token may have been read while it was a
   repository secret, roll it as well: Cloudflare > *My Profile* > *API Tokens* > the token > *Roll*, and put the new value in step 2.
4. *Actions* > *deploy-pages* > *Run workflow* on `master`: job `secret-scope` prints "no repository-level Cloudflare secret", and
   job `deploy` (after the approval) uploads. A `deploy` that fails at "The Cloudflare secrets of the environment production are
   set" means step 2 is missing.

**Variables** (*Settings* > *Secrets and variables* > *Actions* > tab *Variables*; not secrets: they end up in the public `config.json`):

| Name | Required | Value |
|---|---|---|
| `KOB_PAGES_PROJECT` | yes | the Pages project name, e.g. `kob-web` |
| `KOB_PAGES_INDEXER_URL` | yes | the indexer the app reads, `https://...` (e.g. `https://chart.example.org`, `docs/ops/chart-server.md`) |
| `KOB_PAGES_NETWORK` | no | `testnet-10` (default) or `mainnet`, exactly: any other value, a trailing space or newline included, fails the run |
| `KOB_PAGES_EXTRA_INDEXER_URLS` | no | further indexers, comma-separated `https://` URLs, at most 4: they cross-check the primary and take over its reads when it is down (see "Further indexers: cross-check and failover") |
| `KOB_PAGES_NODE_URL` | no | a `wss://` wRPC node **with its path** (see "The node and the SDK resolver"); empty (default) = a public node the Kaspa SDK resolver names, reached over Borsh |
| `KOB_PAGES_EXPLORER_URL` | no | block explorer base, `https://...`; empty = kaspa.stream of the network |
| `KOB_PAGES_TOKEN_NAMES_URL` | no | the source of token names and icons: the base of a kascov.io-shaped data set, `https://...` (default `https://kascov.io/data`); `off` = none (see "Token names and icons" below) |
| `KOB_PAGES_NETWORKS` | no | the servers of the site's other network, as JSON: `config.json` `networks` (section 4d). Only `testnet-10` on a mainnet site; unset = none |
| `KOB_PAGES_HOST_NETWORKS` | no | the default network of each host name, as JSON: `config.json` `hostNetworks` (section 4d); unset = the site's network on every host |
| `KOB_PAGES_NETWORK_SWITCH` | no | `1` / `true` = the header network switch (section 6); unset or `0` = the site is pinned (`"lockNetwork": true`); any other value fails the run. The internal mainnet app is always pinned |
| `KOB_PAGES_INCIDENT_MESSAGE` | no | an incident notice: every page of the app shows it as one warning banner at the top (`config.json` `incident`, see "The incident banner" below). Plain text, at most 280 characters; unset = no banner. Every site of the run gets it |
| `KOB_PAGES_INCIDENT_SINCE`, `KOB_PAGES_INCIDENT_URL` | no | with the message only: when the incident began (an ISO date, e.g. `2026-11-23T10:00Z`) and an `https://` link to more (a status page); a wrong value fails the run |
| `KOB_PAGES_BRANCH` | no | the project's production branch, default `main` |
| `KOB_PAGES_EXTRA_PUBLIC_URLS` | no | read only by `site-drift.yml` (section 7a): further hosts of the same deployment, space-separated; unset in `RossKU/kob` = `https://kob.kaspa.ag`, `none` = the public URL only |
| `KOB_PAGES_MAINNET_PROJECT` | no | the Pages project of the **internal mainnet app** only (e.g. `kob-web-mainnet`, section 4c). There is no public mainnet site: set without `KOB_PAGES_MAINNET_INTERNAL=1` it fails the run. Create the project empty first (section 4c, step 1) |
| `KOB_PAGES_MAINNET_INDEXER_URL` | no | the indexer of the internal mainnet app (section 4c); set without `KOB_PAGES_MAINNET_PROJECT` it fails the run |
| `KOB_PAGES_MAINNET_INTERNAL` | no | `1` = also deploy the internal mainnet app, the full app as a preview of its own project on the branch `internal`, and state that the project's previews are behind Cloudflare Access (section 4c: set it only after enabling the access policy). Needs `KOB_PAGES_MAINNET_PROJECT` and `KOB_PAGES_MAINNET_INDEXER_URL`; any other value fails the run |
| `KOB_PAGES_MAINNET_EXTRA_INDEXER_URLS`, `KOB_PAGES_MAINNET_NODE_URL`, `KOB_PAGES_MAINNET_EXPLORER_URL`, `KOB_PAGES_MAINNET_TOKEN_NAMES_URL`, `KOB_PAGES_MAINNET_NETWORKS`, `KOB_PAGES_MAINNET_HOST_NETWORKS` | no | the internal mainnet app's own values of the variables above (nothing is inherited from the public site; the branch is shared). There is no `KOB_PAGES_MAINNET_PUBLIC_URL`: the internal app has no public URL |
| `KOB_PAGES_PUBLIC_URL` | no | the origin the app is served from, `https://...` (the custom domain of section 5, e.g. `https://kob-tn10.kaspa.ag`): the link preview's `og:url` and `og:image` need it; empty = no absolute preview links |

### Further indexers: cross-check and failover

The URLs in `KOB_PAGES_EXTRA_INDEXER_URLS` (`extraIndexerUrls` in `config.json`) do two jobs. List only indexers you trust to read the same
network; each is a `kobd` read API (`docs/api.md`).

1. **Cross-check** (always): the key facts a decision rests on (a token's powers, an open-list market's price scale, the best ask and bid, the
   start of a market order) are compared with the indexer in use; a disagreement is shown and a market order whose start is too far from another
   indexer's is refused.
   These are a second opinion on prices. They do not replace the node check: whatever indexers are configured, the top of the book a market or close
   order starts from is confirmed on the user's node before signing (`web/README.md`, *Book against the node*).
2. **Failover for reads**: when the primary (`KOB_PAGES_INDEXER_URL`) is unreachable, failing or not ready, the app reads the book, charts, tokens and
   orders from a healthy further indexer, says "Using backup indexer <host>" in the bell's current status, and goes back to the primary, dropping that entry, once the
   primary has answered well twice in a row. Nothing is built from the node: a node alone would give a partial book, so with no healthy backup the
   bell shows the primary's own "indexer cannot be reached" / "behind the chain" entries as before.

How a backup is chosen (`web/src/data/indexer-failover.ts`):

* **Healthy** is what the header's status dot already means for the primary: `/v1/health` answers, `network` is the app's, and the state is `following` (or
  `catching_up` within the lag tolerance), at most 2 minutes behind. A backup must also report `payload_version` equal to the one this app build
  writes (4); an older executor without the field is not used. A backup on another network, of another payload version, lagging, catching up or
  starting is never used.
* **Preference**: a backup whose health says `book_complete: true` comes first, then one that does not report it, then one whose store started late
  (`book_complete: false`, `history_from_daa`). A late store can serve the live book, but charts, trades and older orders may be partial: the entry
  adds "History may be incomplete". Within a rank the list order decides, and the backup in use is kept (two equal backups do not take turns).
* **Retries are bounded**: a failing primary is re-read after 2 s and 4 s before it is given up (not when it has not answered well since the page
  opened: the page has nothing to show meanwhile); then every indexer is probed once. With nothing healthy it looks again after 5 s, 10 s, 20 s and so
  on, at most once a minute. On a backup the primary is probed every 15 s, backing off to a minute while it stays down, and not at all while the page is
  hidden. The status poll (`/v1/health` of the indexer in use, every 15 s) is the only steady load.
* **Cross-checking continues on a backup**: the primary (while it answers well) and the other further indexers are the references. One that is down,
  behind or on another network is left out until a probe shows it fit again, and the footer says "single indexer, not cross-checked" when none is left.
* **One indexer at a time**: a read goes to one indexer; the order environment (book, own orders, trades) of one ticket is read from the same one; when
  the indexer changes, the live feed reconnects to the new one and every open view reads again.
* **Which URLs**: only the primary and `extraIndexerUrls` of the merged configuration: the deployment's, or what the user saved in Settings (the bell's
  current status names a saved list on every page; a link can never add one). A backup is never taken from a link or from an indexer's own answer.

Each backup serves the whole read load while the primary is down: give it the capacity of the primary (`docs/ops/chart-server.md`).

### The node and the SDK resolver

With `nodeUrl` empty the page asks the community resolvers of the official Kaspa SDK for a node (`web/src/data/public-node.ts`): the
SDK's built-in list (`*.kaspa.stream`, `*.kaspa.red`, `*.kaspa.green`, `*.kaspa.blue`) is asked over HTTPS from the visitor's browser,
four at once and one more every 300 ms, for a public wRPC node of that network; the first `wss://` node named wins and the page connects to
it. The SDK's own `new Resolver()` asks them one after another, and a resolver that does not answer held it for about 20 s (testnet-10
2026-11-17: 5 of the 16 hung), so the page now falls back to it only when no resolver answers. The node picked is kept for the browser session
(10 minutes) and forgotten when it fails. The code is the same on both networks (only `networkId` is `testnet-10` or `mainnet`). Two things
to know:

* The resolvers answer 404 for the JSON encoding and serve **Borsh** only, so the page asks for Borsh when the node comes from the resolver
  (since commit 3195209b; before it an empty `nodeUrl` left the page at "Node: unreachable" in a browser). That was verified live on testnet-10
  (2026-10-27); nothing in this repository's tests reaches a real resolver, and mainnet through the resolver has not been run. A public node
  is someone else's server: for a deployment others rely on, run a node of your own behind TLS and set `KOB_PAGES_NODE_URL`.
* A `wss://` node URL you set is the whole wRPC endpoint **including its path**, in JSON encoding. For a public node of the resolver family on
  testnet-10 that is `wss://<host>/kaspa/testnet-10/wrpc/json`; a bare `wss://<host>` answers 404 at the WebSocket handshake, and the page
  shows "Node: unreachable". `web/scripts/pages-config.mjs` prints a note when the URL has no `/wrpc/` path.

A node that does not answer is never "checking..." for ever: after about 25 seconds the header's status dot turns red ("Node: unreachable" when pressed), the bell turns red and its dialog says
whether no node URL is set (use Settings > Node URL, or ask whoever hosts the page) or the URL set did not answer.

### Token names and icons: an external dependency (kascov.io)

KOB keeps no token list of its own: not in the repository, not in the indexer. The market list is completed in the visitor's browser from a
third-party explorer, kascov.io (MIT, `github.com/Knitser/kascov`), which serves a static data set per network:

```
https://kascov.io/data/{mainnet|testnet-10}/tokens.json        the tokens (CORS *, Cache-Control max-age=30, no ETag or Last-Modified)
https://kascov.io/img/{mainnet|testnet-10}/<covenant id>        kascov's saved copy of a token's hash-committed picture (CORS *)
```

What the app takes from it, and what it does not (`web/src/data/kascov.ts`, `web/src/ui/market/kascov-merge.ts`):

* **Taken:** the creator's claimed ticker, name and image hash/URL (`claimed_*`), the declared decimals (only to flag a disagreement) and
  the program hash (`standard.view_template_hash`), and `status`, only as a labelled third-party remark: `status: "verified"` shows the chip "Verified by
  kascov" (shown only in the token details, "Status and checks"; the sentence says kascov checked the token's history and KOB has not yet; it changes no warning and no rule).
  **Never read:** `review`, `alive`, `invalid_reason`, `listed_*`, and `lineage_complete` (kascov's "provably genesis": it only says kascov's index began
  before the token did).
  Supply, decimals used for trading, prices and orders stay the chain's and the KOB indexer's.
* **Which tokens:** one kascov knows and no KOB source lists is added (as a "no orders" row) only if the program hash it names is one of the
  programs this build pins (`crates/kob-protocol/data/programs.json`) and enables for the network: on mainnet a `reviewed` program, and the
  profile's `networks` (KForge: testnet-10 only; KaspaRocket: mainnet and testnet-10). The 46-byte KRON family has no hash in kascov's data set, so those
  tokens appear only through the registry or the indexer, as before.
* **Icons:** shown only when the fetched bytes hash (SHA-256 of the raw bytes, checked on real tokens of both networks) to the
  `claimed_image_hash`; otherwise a letter. The creators' own hosts (mostly `storage.googleapis.com`) send no CORS header, so the browser
  cannot read their bytes: the app fetches kascov's saved copy first (its `/img/` route is part of the kascov web app, not of its documented
  data API, so it is best effort; a 404 means no CHECKED picture: this checked path never contacts the creator's host, and redirects are refused). The
  verified bytes are shown from a `blob:` URL. A token with no checked picture may still show its logo from the address its creator gave, labelled as
  not checked: see *Token logos from the creator's address* below. `img-src` is `'self' data: blob: https:` for that one case.
* **Failure:** unreachable, slow (8 s), not JSON, a changed shape, a file for another network, larger than 12 MB: the list is exactly what
  the registry and the indexer give, plus a one-line "unavailable" hint. Nothing is thrown into the UI and nothing is stored as authority
  (the persistent items are the visitor's two icon switches, `kob.icons` and `kob.icons.creator`, the display currency, `kob.currency` = `usd` when USD is chosen, and the last blocklist read, `kob.logo-blocklist.v1`, a cache).

* **Price (optional, third party, never a fact):** a token's `market.spot_num_sompi` / `spot_den` (strict: two positive safe integers or digit strings, else
  unpriced) only decides whether the chart offers a small toggle (off by default, remembered in `kob.chart.kascov`) and adds one line to the market list's price-cell tooltip. Only
  while the toggle is on, the chart asks `https://kascov.io/data/{network}/token/<covenant id>/candles?bucket={15m|1h|1d}&phase=all` (1m and 5m use 15m: kascov's 1m is about
  10 MB for a token with a month of history), at most every 2 minutes while the tab is visible, and draws the closes as one thin line behind KOB's candles that never takes part in the
  price scale. That request names the viewed token to kascov.io (it is the same origin as the list, so a pinned `connect-src` that allows `https://kascov.io` covers it).
  KOB uses the price for nothing else (`web/src/data/kascov-candles.ts`, `web/src/ui/market/kascov-overlay.ts`).

### Token logos from the creator's address (no image is stored by KOB)

A token created on KOB's own Create page is not indexed by kascov.io, and a creator's declaration (KCC-23, `image`; the older `logo` is read too) carries an address and, optionally, a hash (`image_hash`, the SHA-256 of the picture file; the Create
page fills it from a file the creator picks, `docs/spec/token-metadata.md` 2). So, beside kascov's checked copy, the app loads a logo **straight from the address its creator gave, in the visitor's browser**
(`web/src/data/logos.ts`). KOB never stores, caches or serves a third-party image: a cache would make the operator the publisher.

* **Order.** 1. kascov's saved copy, when its bytes hash to the creator's committed hash (above). 2. `ipfs://<cid>[/path]`: the bytes are fetched from a public
  gateway (`ipfsGatewayUrl`, default `https://dweb.link/ipfs`; `https://` only; empty turns `ipfs://` logos off) and shown from a `blob:` URL. Where it can be
  done without a library the bytes are compared with the CID (a CIDv1 raw leaf, or a one-block file of at most 256 KiB); a larger file or one inside a
  directory cannot be checked without the whole DAG, and is shown only when its bytes match the declaration's `image_hash` (else the next source); with an `image_hash` the bytes are compared with it too (a
  different file: the letter and the note "The picture at this address does not match the hash in the token's creation record"). 3. `https://`: with an `image_hash`, the page
  first tries `fetch(url, {mode: 'cors', credentials: 'omit', referrerPolicy: 'no-referrer'})` (this is `connect-src`, which already allows `https:`; a host that sends
  no CORS header makes it fail silently): readable bytes that hash to `image_hash` are shown from a `blob:` URL as checked, readable bytes that do not give the letter and
  the note above; if the bytes cannot be read, or there is no hash, a plain `<img src>` with `referrerpolicy="no-referrer"`, no `crossorigin`, lazy, in the icon's fixed
  box, titled "Image from the creator's site, not checked" (the page cannot read the bytes of a host that sends no CORS header, so nothing is checked). 4. The letter.
* **Refused for every source:** SVG, `data:` URLs, and hosts that are IP literals, `localhost` or names without a dot.
* **Settings.** "Load token icons" (`kob.icons`) is the master switch: off, no image request of any kind. "Load token logos from creator sites"
  (`kob.icons.creator`, on by default) turns steps 2 and 3 off: "Loads token logos from the address their creator gave; that site sees your IP address and
  when you looked."
* **CSP.** `img-src` is `'self' data: blob: https:`: the browser may load an `<img>` from any https host. This is the one widening for creator sites; it does not
  touch `script-src`, `connect-src` or Trusted Types (an image cannot run code, and SVG is refused). The creators' hosts are not known in advance, so `img-src`
  cannot be pinned to a host list; a deployment that wants no creator image requests keeps the shipped policy and tells its visitors to switch the setting off, or
  sets `img-src 'self' data: blob:` itself, in which case such logos simply do not show.
* **Reports and the blocklist.** The app reads `GET <indexer>/v1/logo-blocklist` at start and every 2 minutes (`logoBlocklistUrl` in config.json overrides the
  address; the last list is cached in localStorage; it **fails open**: an indexer that cannot be reached or has no such route leaves logos visible). A token on
  the list shows its letter and, in its details, "Logo hidden after a report". "Report logo" in the token's details posts `{covenant_id, reason}` to
  `POST <indexer>/v1/logo-reports` (reasons: illegal, impersonation, other; no free text). The first report hides the logo for everyone at once; the operator
  reviews it with `kobd logo-reports` (`docs/ops/indexer.md`) and may restore it; reports of a restored token are only recorded for `cooldown_secs`
  (default 6 hours). The same list is fed by the GitHub Issue form `.github/ISSUE_TEMPLATE/logo-report.yml` through the workflow `.github/workflows/logo-report.yml`,
  which posts to the repository variable `KOB_LOGO_REPORT_URL` (the public indexer's `/v1/logo-reports` address; unset: the workflow only comments that the report
  waits for manual review). The indexer needs `[logo_reports] enabled = true` (`docs/ops/chart-server.md`, `docs/api-reference.md` 3.19 and 3.20).
* **Privacy.** The creator's host (and an IPFS gateway) sees the visitor's IP address, the time, and that this token's logo was looked at, and the host
  decides what it sends. KOB's own host sees nothing of this. The same holds in the wallet views (Balances, My orders, fills): the tokens a wallet holds
  are looked up at kascov.io and the gateway or the creator's host, so the set of covenant ids they see can identify the address.

### KOB's own genesis check: more external sources (a token page only)

When a token page opens, the app checks the token's genesis itself (`web/src/data/genesis-check.ts`; rules in `crates/kob-protocol/src/genesis_open.rs`, the
wasm export `verifyGenesis`). The bytes come from public history, **once per token and session** (an in-memory cache; the market list makes none of these requests):

```
https://kascov.io/data/{mainnet|testnet-10}/c/<covenant id>.json   the token's file: genesis txid, the genesis outputs (value, script, revealed redeem script), the KCC-23 binding (CORS *)
https://api.kaspa.org/transactions/<genesis txid>?inputs=true&outputs=true&resolve_previous_outpoints=no
                                                                   mainnet, only when kascov's file is not enough (CORS *); api-tn10.kaspa.org for testnet-10
https://api.kaspa.org/addresses/<script address>/full-transactions?limit=50&offset=0&resolve_previous_outpoints=no
                                                                   the spend that revealed a genesis script (at most 3 pages; at most 6 explorer requests per token for scripts)
```

* **Trust.** None: the covenant id commits to the authorising outpoint and to the index, value and script public key of every genesis output, and each redeem script
  is hashed against its output, so a source can make the check fail or come back empty but cannot make a wrong group pass. Kascov's file is needed only for the
  genesis transaction id (no source maps a covenant id to its genesis); `KOB_PAGES_TOKEN_NAMES_URL` = `off` therefore turns the check off (no genesis chip; the details say "Genesis not verified:
  history not available").
* **Result.** `verified` ("Genesis verified" in the token details, KOB's own fact), `failed` (the "High risk" chip, whose reason is "Genesis check failed", also when kascov says verified) or
  `unavailable` (no chip; the token's details say "Genesis not verified" with a reason; asked again after 5 minutes when the page is opened later). Nothing is gated by it.
* **Saved evidence.** The evidence of a token that verified (its genesis group, at most 24 tokens, at most 150 KB each) is kept in the visitor's `localStorage`
  (`kob.genesis-evidence.v1`) so the sources are not asked again; it is verified again on every use, so it is a convenience and never authority. Without storage
  the check simply runs again.
* **Coverage.** Mainnet: the explorer is effectively archival (tokens up to 100 days old were checked). Testnet-10: the explorer keeps about 7 days; older tokens verify only
  from kascov's file (tokens with a KCC-23 declaration). A token whose genesis holds an unspent output of a program that no spend has revealed stays unverified until that cell is spent: in the samples checked (about 14 tokens of the roughly 150 such cases) it is a launchpad's curve cell, which the public-mint profile does not declare as a companion, and kascov lists no live `PublicMint` for them (so there is no minter state to rebuild). Public-mint tokens whose unspent genesis output is a `TokenSeed` are rebuilt and verified.
* **CSP.** The shipped `connect-src` allows `https:`, so nothing changes. A deployment that **pins `connect-src`** adds `https://api.kaspa.org` and
  `https://api-tn10.kaspa.org` (for its network) beside `https://kascov.io`; without them the check answers "sources unreachable" or "history not available" and
  the page is otherwise unchanged.
* **Privacy.** The explorers see the visitor's IP address and the genesis transaction of the token opened (kascov.io sees the token's covenant id).

### The Support page: one more external source (`#/support` only)

The page reads who has paid `SUPPORT_ADDRESS` (`web/src/ui/support/support-model.ts`) in the visitor's browser (`web/src/data/contributors.ts`). The address is a mainnet one, so
the source is the mainnet explorer on every deployment, a testnet-10 site included:

```
https://api.kaspa.org/addresses/<address>/full-transactions-page?limit=500&resolve_previous_outpoints=light&acceptance=accepted&fields=transaction_id,block_time,is_accepted,inputs,outputs[&before=<X-Next-Page-Before>]
                                                                   at most 10 pages, one after the other (CORS *, the paging header is exposed)
```

* **CSP.** Nothing changes: `connect-src` allows `https:`, and the QR code is drawn as SVG elements. A deployment that **pins `connect-src`** adds `https://api.kaspa.org` for this page even on testnet-10; without it
  the table is replaced by one line and the rest of the page stays.
* **Privacy.** The explorer sees the visitor's IP address and that the page was opened.

**Refresh policy** (one constant, `KASCOV_REFRESH_MS` = 120 s in `web/src/data/kascov.ts`; kascov rebuilds the file about every 2 minutes):

* fetched when a view that needs names or icons is shown (the market list, a token page); while that view stays visible, again at most every
  2 minutes; no polling on other pages, none while `document.hidden`, none after the view is left (coming back to a stale list fetches once);
* one in-flight request and one in-memory cache are shared by every component of the page; nothing is kept between page loads;
* after a failure the next try waits 30 s, then 60 s, doubling to 10 minutes, and the list already shown stays on screen;
* when `generated_at_ms` did not advance the parsed result is kept as it is and nothing re-renders;
* load per visitor with the list open: mainnet about 0.8 MB (about 120 KB gzipped) and testnet-10 about 2.4 MB per 2 minutes, plus the pictures
  of the rows scrolled into view (about 70 KB on average, 0.5 MB at most; at most 4 at a time, each fetched once per visit).

**The source is a host setting.** `KOB_PAGES_TOKEN_NAMES_URL` (config.json `tokenNamesUrl`, the variables table above): the base of the
data set, read as `<base>/<network>/tokens.json` in kascov's shape, `https://` only; unset or empty in the workflow = `https://kascov.io/data`;
`off` in the workflow (an empty `"tokenNamesUrl": ""` in a hand-written config.json) turns the feature off: no request is made and the
Settings toggle is disabled (GitHub cannot tell an empty variable from an unset one, hence the word). The saved pictures are read from `img`
beside the last segment of the base (`https://kascov.io/data` -> `https://kascov.io/img`). Only the deployment can set it: a link or a stored
setting is ignored. A host can put a caching proxy in front of kascov without a code change: serve the same two routes with
`Access-Control-Allow-Origin: *`, keep `Cache-Control` of 30 s or more, and do not rewrite the bodies (the app checks every picture against its
hash, but names are the creators' claims as the source gives them).

**CSP.** The shipped `connect-src` allows `https:`, so the default works as built. A deployment that **pins `connect-src` to exact origins**
(`web/README.md`, "Deployment headers") must add the origin of the token-names source (`https://kascov.io` by default, your proxy's
origin otherwise); without it the list silently shows no names or icons. The `ipfs://` logos are fetched as bytes and need the gateway's origin (default
`https://dweb.link`, and the per-CID subdomains `https://*.ipfs.dweb.link` it redirects to) in `connect-src`; a pinned policy without it turns them into letters, which is safe.
The creators' own `https://` images are plain `<img>` loads governed by `img-src`, which ships as `'self' data: blob: https:` (see *Token logos from the creator's
address* above); the blocklist and the report use the indexer's origin, already in `connect-src`.

**Privacy.** The visitor's browser asks the source for the list (it sees the visitor's IP and that the market list was opened) and for the
pictures of the rows in view (kascov.io for the checked copies; for a token without one, the creator's own host or an IPFS gateway, see above). KOB does this
as other trading front ends do; there is no proxy through the host. The visitor can switch pictures off in Settings ("Load token icons", on by default): letters only, and no image host
is contacted; "Load token logos from creator sites" switches off only the creators' addresses. The host sees nothing of this.

**Neutrality.** The names are the creators' own claims, labelled "declared by its creator"; the list is not curated or ranked, and KOB marks nothing
"verified" on a third party's word: kascov's `status` appears only as the chip "Verified by kascov" (a third-party remark that says KOB has not checked the token itself),
and "Genesis verified" is KOB's own check. A host that repoints `KOB_PAGES_TOKEN_NAMES_URL` to a curated source
changes what the page says about tokens: section 9 applies.

Every URL must be `https://` (a node `wss://`) on a public host, without user name, password, query or fragment: the page is
served over https, so a browser refuses `http://` and `ws://` from it, and `config.json` is public (never put an API key in a
URL). `web/scripts/pages-config.mjs` checks this before anything is built and fails the run with every problem listed.

**Changing a variable does not deploy.** The workflow runs on a push to `master` that touches the app (section 4) and on *Run workflow*;
editing a repository variable (`KOB_PAGES_NETWORK=mainnet`, a new `KOB_PAGES_INDEXER_URL`, ...) changes nothing until the next run.
After a change, open *Actions* > *deploy-pages* > *Run workflow* (branch `master`), approve the `production` deployment if reviewers are set
(section 4a) and check the result (section 7).

**Until the two required variables are set, the workflow does nothing**: job `config` writes "Cloudflare Pages deploy skipped"
and what is missing into the run's summary, and job `deploy` is skipped. CI stays green (forks too). Job `config` cannot see the
environment's secrets, so it does not check them: with the variables set and the secrets missing from `production`, job `deploy`
fails at its first secret step and says so.

### The incident banner

During an incident (an indexer down or behind, a bug being fixed) the operator can tell every visitor without a code change:
set `KOB_PAGES_INCIDENT_MESSAGE` (and optionally `KOB_PAGES_INCIDENT_SINCE` and `KOB_PAGES_INCIDENT_URL`), then *Run workflow*
(a variable change alone does not deploy, see above). `scripts/pages-config.mjs` writes it into `config.json`:

```json
"incident": { "message": "The indexer is behind the chain; books may be out of date.", "since": "2026-11-23T10:00Z", "url": "https://status.example.org/1" }
```

The app (`web/src/config.ts` `parseIncident`, `ui/shell/Banners.tsx` `IncidentBanner`) shows one warning banner with no dismiss at the
top of every page. The message is plain text, never HTML: control and invisible characters become spaces and it is cut at 280
characters. The link is shown only if it is `https://` without credentials. The banner blocks nothing and changes no order flow.
A malformed `incident` is ignored with a configuration warning, and the app works as without it. Only `config.json` (or
`window.__KOB_CONFIG__`) can set it, never a link or a stored setting. To end it, delete the variables and run the workflow again.

## 4. What the workflow does

On a push to `master` that changes `web/` or an input of the app (kob-wasm, kob-protocol, contracts, registry, the toolchain), and
on *Actions* > *deploy-pages* > *Run workflow*:

1. in job `build`, which holds no secret and runs in no environment, builds and tests the app as the `web` job of `ci.yml` does, from source with no build cache restored (kob-wasm slim bindings, the pinned kaspa-wasm SDK,
   typecheck, unit tests, then `npm run build:release` and `scripts/release-hashes.sh`, so the upload is the release bundle), and uploads nothing
   until the `ci.yml` master push run of the same commit has passed (a master push runs every job, and its `ci-ok` fails when one was
   skipped): that run carries the mock e2e suite (sharded), which the deploy does not run again;
2. writes `web/dist/config.json` from the variables (still in job `build`, which then hands `web/dist` and the sha256 of every file on as
   artifacts); on `testnet-10` also `web/dist/registry/tokens.json` as the supported
   token programs with no token entries (the shipped registry names mainnet tokens; it is the same list `kobd setup`
   writes as `kob-tokens.json`), on `mainnet` the pinned registry of `build:release` stays. With no token entries the app names no
   token: it opens on the tokens that have a ticker or declared decimals, and lists the others (no ticker, no declaration) only
   behind "Show N token(s) without a name" on the market page (a search or a covenant id finds them anyway); a testnet-10 page can
   therefore open on "No tokens yet." while the indexer holds tokens;
3. in job `deploy` (environment `production`, the only job with the Cloudflare secrets): checks the downloaded `web/dist` against those
   hashes and uploads it with wrangler to the production branch. Wrangler and its whole dependency tree are pinned by
   `scripts/deploy/package-lock.json` (exact versions and integrity hashes) and installed with `npm ci --ignore-scripts`; this job
   builds nothing and runs no install script. To move wrangler, change the version in `scripts/deploy/package.json`, run
   `npm install --package-lock-only --ignore-scripts` in that folder and commit both files (CI job `deps` audits the lockfile);
4. writes the deployment URL, `config.json`, the sha256 of every deployed file and the output of `scripts/release-hashes.sh`
   into the run's summary;
5. checks the live deployment in a job of its own, `verify`, which holds no secret and reads the hashes job `build` uploaded as an artifact (job `build` never sees the Cloudflare token) (`web/scripts/check-pages.mjs`, from a fresh checkout): `/` sends the app's Content-Security-Policy (with
   `frame-ancestors 'none'`), `X-Frame-Options: DENY`, `X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer`;
   `/signer.html` and `/signer` send the signer's own policy and `X-Frame-Options: SAMEORIGIN`, never the app's; `/assets/*`
   sends `Access-Control-Allow-Origin: *`; every built file is served byte for byte. Any failure fails the run. `site-drift.yml`
   repeats this check every hour (section 7a).

Jobs `build` and `deploy` are a matrix with one entry, `testnet` (project `KOB_PAGES_PROJECT`, network `KOB_PAGES_NETWORK`, today `testnet-10`): the one public site. With `KOB_PAGES_MAINNET_INTERNAL=1` a second entry, `mainnet-internal`, uploads the full mainnet app as a protected preview of its own project on the branch `internal` (section 4c); its post-deploy check is the protection check instead of the headers and files one. The site's custom domain (section 5) is the host of `KOB_PAGES_PUBLIC_URL`: the last step, `web/scripts/pages-domain.mjs`, attaches it to the project through the Pages API when it is not attached yet.

One deployment runs at a time; a newer push cancels an older run. Every job has read access to the repository only. With required
reviewers set (section 4a), the approval is asked once job `build` has finished and the `ci.yml` run of the commit has passed.

### 4b. Hosts today, and what the mainnet launch changes

**Today** `https://kob.kaspa.ag` and `https://kob-tn10.kaspa.ag` serve the same Cloudflare Pages project (`kob-web`, `KOB_PAGES_PROJECT`): the same deployment and the same files, the testnet-10 app. Its `config.json` names `testnet-10`, the testnet-10 indexer (`https://kob-api-tn10.kaspa.ag`) and `"lockNetwork": true`, so both hosts open on testnet-10 with no network switch. `kob-tn10.kaspa.ag` is the host of `KOB_PAGES_PUBLIC_URL`; it is an alias of the same deployment, not a second site. The page at `#/` is the app's own front page (`web/src/ui/landing/`), part of the app: wallets connect and orders can be placed from every address.

The repository variables behind it: `KOB_PAGES_PROJECT=kob-web`, `KOB_PAGES_PUBLIC_URL=https://kob-tn10.kaspa.ag`, `KOB_PAGES_NETWORK=testnet-10`, `KOB_PAGES_INDEXER_URL=https://kob-api-tn10.kaspa.ag`. `KOB_PAGES_MAINNET_PROJECT` is not set. There is no landing-only mainnet front page ("Mainnet in preparation") and no separate mainnet site: an earlier design for one (`KOB_LANDING_ONLY`) was never deployed and has been removed.

**The mainnet launch** changes that one deployment (section 4d has the details):

1. `kob.kaspa.ag` opens on mainnet by default and `kob-tn10.kaspa.ag` stays on testnet-10, through `hostNetworks` of `config.json` (`KOB_PAGES_HOST_NETWORKS`, with `KOB_PAGES_NETWORK=mainnet`, the mainnet indexer in `KOB_PAGES_INDEXER_URL` and the testnet-10 servers in `KOB_PAGES_NETWORKS`);
2. the header network switch is turned on (`KOB_PAGES_NETWORK_SWITCH=1`): until then every site gets `"lockNetwork": true`;
3. the workflow passes `KOB_PAGES_NETWORK_SWITCH` through; the variables are set after the release gates (`docs/ops/release.md`, runbook `docs/releases/mainnet-launch.md`), and the testnet app stays on `kob.kaspa.ag` behind the switch. No new Pages project and no domain move is needed.

To test the full mainnet app before that, without opening it to anyone, use the protected internal preview (section 4c).

### 4c. The internal mainnet app (a protected preview)

The maintainer needs the full mainnet app to test with, while the public site stays on testnet-10. With `KOB_PAGES_MAINNET_INTERNAL=1` the workflow adds a
second site, `mainnet-internal`: the normal app, network `mainnet`, the mainnet indexer (`KOB_PAGES_MAINNET_INDEXER_URL`, e.g.
`https://kob-api.kaspa.ag`, and the other `KOB_PAGES_MAINNET_*` values), uploaded to **its own Pages project** (`KOB_PAGES_MAINNET_PROJECT`, never the public one) as a **preview**
deployment on the branch `internal` (`--branch=internal`; the project's production branch, `KOB_PAGES_BRANCH`, must not be `internal`, and the run fails if the
upload does not come out as a preview). It is served at `https://<hash>.<subdomain>.pages.dev` and, as the branch alias, at `https://internal.<subdomain>.pages.dev`,
where `<subdomain>` is the project's pages.dev name (it may carry a suffix, section 1; copy it from the project page). It has no custom domain and no public URL
and nothing public links to it. It is kept out of search engines:
`robots.txt` disallows everything and its `_headers` adds `X-Robots-Tag: noindex, nofollow`.

**It is protected by the Pages project's access policy, which is a setting in the Cloudflare dashboard, not in this repository.** The variable
`KOB_PAGES_MAINNET_INTERNAL=1` is your statement that it is enabled: the workflow cannot enable it, and it uploads the internal app only when the variable says so.
After the upload, the job checks it for real (`web/scripts/check-pages.mjs --protected`): an unauthenticated request to the deployment URL and to the
`internal.` alias must be redirected to Cloudflare Access (`<team>.cloudflareaccess.com`) or refused (401 / 403); if either answers with the app, the job fails
and its summary says the internal app is NOT protected. Then enable the policy, or delete the deployment (*Workers & Pages* > the project > *Deployments* >
*Preview* > the deployment > *Delete*): until you do, the real mainnet app is open to anyone who finds the address. This is why the order below matters.

Setup, in order (the labels are Cloudflare's current ones and may move):

1. Create the project empty, so that nothing is uploaded before step 5: Cloudflare dashboard > *Workers & Pages* > *Create* > *Pages* > *Direct Upload*, or
   `scripts/deploy/node_modules/.bin/wrangler pages project create <name> --production-branch=main` (the pinned wrangler, section 6 step 3). Set `KOB_PAGES_MAINNET_PROJECT` to its name. Do not set `KOB_PAGES_MAINNET_INTERNAL` yet
   (a project without it fails the run, which is intended).
2. Cloudflare dashboard > *Zero Trust* (set it up once if the account has not: a team name; the free plan is enough for a few users). *Settings* >
   *Authentication* > *Login methods*: **One-time PIN** must be on (it is by default).
3. *Workers & Pages* > the mainnet project > *Settings* > *General* > **Access policy** > **Enable access policy**. Cloudflare creates an Access application
   for the project's preview deployments (`*.<subdomain>.pages.dev`). Choose *Manage* (the Zero Trust application): edit its policy so that *Action: Allow*,
   *Include: Emails* lists the addresses that may open it (yours, and nobody else), with One-time PIN as the login method. The default policy admits everyone with an
   e-mail address on your Cloudflare account's domain, which is not what you want for a public mail provider. The policy covers previews only: the production
   deployment stays public, and this project has no custom domain.
4. Check it before anything is uploaded: `curl -sI https://internal.<subdomain>.pages.dev/` must answer a redirect (`302`) whose `location` is on
   `cloudflareaccess.com` (every hostname under `<subdomain>.pages.dev` is covered, including one that does not exist yet). If it answers `200`, `404` or the
   app, the policy is not in force: stop here.
5. Set the repository variables `KOB_PAGES_MAINNET_INDEXER_URL` (the mainnet indexer, `https://...`) and `KOB_PAGES_MAINNET_INTERNAL=1`, and run the workflow (the
   deploy job's environment `production` may need your approval, section 4a). Open `https://internal.<subdomain>.pages.dev/`: Access asks for your e-mail, mails
   you a PIN, and the app opens on mainnet. Use only funds you can afford to lose: the specification is not final.

Unset `KOB_PAGES_MAINNET_INTERNAL` to stop updating it; the last internal deployment stays (still behind Access) until you delete it in the dashboard.

### 4d. One deployment for both networks

Today `kob.kaspa.ag` and `kob-tn10.kaspa.ag` already serve the same deployment (section 4b): the same bundle and the same `config.json`. At the mainnet launch they keep doing so, and the config tells them apart by host. Two optional
`config.json` fields make that work (`web/src/config.ts`). Both are read from `config.json` and `window.__KOB_CONFIG__` only, never from a link or a
stored setting.

* `networks`: the servers of each network, e.g. `{"testnet-10": {"indexerUrl": "...", "registryUrl": "..."}}`. An entry holds the fields that belong to
  one network: `indexerUrl`, `extraIndexerUrls`, `nodeUrl`, `registryUrl`, `explorerUrl`, `logoBlocklistUrl`, `quoteTokens` and `home`. The
  top-level fields still are the servers of `network` (`deploymentNetwork`), so an old `config.json` works unchanged. On another network the page uses
  that network's entry; a field the entry leaves out is the default, never the top-level value. Without an entry the page has no servers there (no
  indexer, the SDK's public node, the bundled registry), as before. The URLs follow the rules of the top-level fields.
* The server URLs (the top-level fields and the entries of `networks`) carry no query string or fragment, on any layer (`config.json` is public, and the app appends paths to them): a URL with one is ignored with a warning.
* `hostNetworks`: the default network of each host name, e.g. `{"kob.kaspa.ag": "mainnet"}`. The match is exact (case and a trailing dot aside): no
  port, path or wildcard.

Which network a page opens on: a link (`?network=`, only with `allowQueryOverrides`), then the visitor's stored choice (Settings or the header
switch, saved in this browser for this host), then `hostNetworks`, then `network`. A server the visitor saved in Settings, or a link names, still wins
over the deployment's on any network. Unknown networks, bad hosts and bad URLs in either field are ignored, and the bell lists them with the other configuration warnings.

The workflow writes them from `KOB_PAGES_NETWORKS` and `KOB_PAGES_HOST_NETWORKS` (`KOB_PAGES_MAINNET_*` for the internal mainnet app), both JSON. An
entry of `KOB_PAGES_NETWORKS` takes `indexerUrl` (required), `extraIndexerUrls`, `nodeUrl` and `explorerUrl`, checked like the site's own variables.
Only `testnet-10` on a mainnet site is accepted (a testnet-10 site replaces the shipped mainnet registry); the script gives it the token-program list
as `registry/testnet-10/tokens.json` and sets its `registryUrl`. With both variables unset, `config.json` is byte for byte what it was before.

The launch config, for the one public project (`KOB_PAGES_PROJECT`, with `KOB_PAGES_NETWORK=mainnet`), with `KOB_PAGES_NETWORKS={"testnet-10": {"indexerUrl": "https://kob-api-tn10.kaspa.ag"}}` and
`KOB_PAGES_HOST_NETWORKS={"kob.kaspa.ag": "mainnet", "kob-tn10.kaspa.ag": "testnet-10"}`:

```json
{
  "network": "mainnet",
  "indexerUrl": "https://<the mainnet indexer>",
  "extraIndexerUrls": [],
  "nodeUrl": "",
  "networks": {
    "testnet-10": {
      "indexerUrl": "https://kob-api-tn10.kaspa.ag",
      "extraIndexerUrls": [],
      "nodeUrl": "",
      "registryUrl": "./registry/testnet-10/tokens.json"
    }
  },
  "hostNetworks": { "kob.kaspa.ag": "mainnet", "kob-tn10.kaspa.ag": "testnet-10" }
}
```

`kob.kaspa.ag` then opens on mainnet and `kob-tn10.kaspa.ag` on testnet-10, each with its own indexer; the header switch reaches the other one.
A visitor's choice is stored per origin, so a choice on one host does not follow them to the other.

Nothing changes until the launch (runbook: `docs/releases/mainnet-launch.md`):

1. the header switch is on only with `KOB_PAGES_NETWORK_SWITCH=1`, which the workflow passes to the public site; unset, every site gets `"lockNetwork": true`;
2. the shared bundle is built with `KOB_NETWORK=mainnet` (from `KOB_PAGES_NETWORK`): the static title has no "Testnet ·" prefix, but the page sets it at runtime
   from the network in force (`web/src/app/page-title.tsx`), so a testnet-10 page still says so; `og:url` names `kob.kaspa.ag` (`KOB_PAGES_PUBLIC_URL`) on both hosts.

The repository variables (`KOB_PAGES_NETWORK`, `KOB_PAGES_INDEXER_URL`, `KOB_PAGES_NETWORKS`, `KOB_PAGES_HOST_NETWORKS`, `KOB_PAGES_PUBLIC_URL`) are set by hand, not by the
commit, and no Pages project or domain changes: both hosts stay attached to `kob-web`. The previous deployment stays available for a rollback (section 8). Both indexers must answer CORS for both hosts (`cors_allow_origin = "*"` does, `docs/ops/chart-server.md` section 3).

### 4a. The deploy gate

The signer page of this deployment is where users type private keys, so whoever can change what the workflow deploys can steal them.
Two guards are in the workflow, one setting is yours:

* **Only `refs/heads/master` deploys.** A run of any other ref (for example *Run workflow* with a branch selected) fails in the first
  step of job `config`, and job `deploy` also checks it. A push to a branch never runs this workflow; the push trigger is `master`
  only. That shapes this one file only: another workflow file pushed on a branch is stopped by the environment, which is why the
  Cloudflare secrets must be environment secrets (section 3).
* **Job `deploy` runs in the environment `production`** (`environment: production`). GitHub creates the environment the first time
  the workflow runs. With no reviewer the environment changes nothing: deployments run as before (the gate is then only the master
  check). The two settings below make it a human gate: every deployment then waits for an approval in the run (*Review
  deployments*) before the job, and the Cloudflare upload, starts.
* **A mainnet site does not deploy without that gate.** When `KOB_PAGES_NETWORK=mainnet`, job `config` reads the `production`
  environment through the API and fails the run unless it has at least one required reviewer and a deployment-branch rule (the
  branch `master` only, or "protected branches" with `master` protected). A read that shows either missing fails, whatever else is
  set. If GitHub refuses the read itself (HTTP 403), the run fails unless the repository variable `KOB_PAGES_PRODUCTION_GATE_CONFIRMED` is `1`:
  set it only after the two settings below are done, as your statement that they are. Any other failed read fails the run whatever
  the variable says: a 404 means there is no environment `production` (job `deploy` would create it with no protection), and a
  server error or rate limit proves nothing (re-run). `KOB_PAGES_NETWORK` must be exactly `testnet-10` or `mainnet`: the build
  trims the value, so the gate refuses any other spelling rather than skip itself on `mainnet ` while the build makes mainnet.
  A testnet-10 site is not checked, and neither
  is the internal mainnet app (section 4c, behind Cloudflare Access). The run warns when administrators may bypass the reviewer.
* **The Cloudflare secrets are environment secrets of `production`** (section 3, the names are unchanged). Only job `deploy` reads
  them. Job `secret-scope` fails a mainnet run while a repository-level copy of either exists. Also useful, outside this
  repository: two-factor authentication with a hardware key on the GitHub and Cloudflare accounts, and a Cloudflare token limited
  to *Account > Cloudflare Pages > Edit*.

**The two settings, step by step** (repository owner; do them before `KOB_PAGES_NETWORK=mainnet`):

1. **Required reviewer.** Repository *Settings* > *Environments* > *production* (if it is not listed, run the workflow once, or
   click *New environment* and name it `production`). Under *Deployment protection rules* tick **Required reviewers**, add yourself
   (and a second person if there is one), leave *Prevent self-review* unticked when you are the only reviewer, and click *Save
   protection rules*. Untick *Allow administrators to bypass configured protection rules* if it is shown.
2. **Branch rule.** On the same page, under *Deployment branches and tags*, choose **Selected branches and tags**, click *Add
   deployment branch or tag rule*, choose *Ref type: Branch*, enter `master` and click *Add rule*. Remove any other rule.
3. **The secrets** into the environment, and the repository copies deleted: section 3, steps 2 and 3.
4. Only if a run says the API refused the read of the environment (HTTP 403): *Settings* > *Secrets and variables* > *Actions* > *Variables* > *New
   repository variable*, name `KOB_PAGES_PRODUCTION_GATE_CONFIRMED`, value `1`.
5. Check: *Actions* > *deploy-pages* > *Run workflow* on `master`. The run must stop at *Review deployments* before job `deploy`
   starts. On a mainnet site job `config` prints "production gate: 1 required reviewer(s)", and job `secret-scope` "no
   repository-level Cloudflare secret".

Also protect `master` itself: *Settings* > *Rules* > *Rulesets* > *New ruleset* > *New branch ruleset*, target `master` (*Add
target* > *Include default branch*), enforcement *Active*, tick *Restrict deletions* and *Block force pushes* (and *Require a pull
request before merging* if you work through pull requests), *Create*. Add a second one for the release tags: *New tag ruleset*,
*Include by pattern* `v*`, tick *Restrict deletions*, *Restrict updates* and *Block force pushes*, *Create*.

The post-deploy check compares the deployment with the `dist` built by job `build`, so it detects a bad upload, not a bad commit: the
reviewer approving a deployment is the one who vouches for the commit (the run names it, and the summary lists the sha256 of every
deployed file). Nothing independent rebuilds the deployed bundle: `reproducible` in `ci.yml` builds the plain `dist` twice on one
runner, which shows only that the build does not depend on its directory (`docs/ops/release.md` 6). The trust in the bundle is
`web/package-lock.json` plus the reviewer.

The deployment does not set `quoteTokens` (no token is marked as a dollar) and keeps the scheme-only `connect-src` of
`_headers`: with the public resolver the node is any public Kaspa node the resolver names, and users may point the app at another indexer in
Settings, so the hosts cannot be pinned (README, *Deployment headers*).

## 5. Custom domain

The workflow does this for the host of `KOB_PAGES_PUBLIC_URL`: the last step of job `deploy` adds the domain to the project through the Pages API (the token of section 2 is enough) and, when the token may also edit DNS, creates the proxied `CNAME`; with a token limited to Pages it prints the record to add in the dashboard (the job summary says which). A domain that is still attached to another project is never moved by the workflow (the other site would go down): remove it there first, then run the workflow again. By hand:

Pages project > *Custom domains* > *Set up a custom domain*, e.g. `kob.example.org`. With the domain's DNS on Cloudflare the
record is created for you; elsewhere add a `CNAME kob.example.org -> kob-web.pages.dev` at your DNS provider (the target is the project's own pages.dev address, which may carry a suffix: copy it from the project page; the workflow reads it from the Pages API, `subdomain`, and prints the record with it). The certificate
is issued automatically (minutes). `_headers` applies to the custom domain as to `*.pages.dev`. Check it (section 7) with the
custom domain as the URL.

`kob.kaspa.ag/indexer` was the canary's indexer relay before the app moved to Pages and is gone, with no redirect: an older `kob`, whose default it
was, needs `--indexer https://kob-api-tn10.kaspa.ag` (or `KOB_INDEXER_URL`) on testnet-10.

## 6. Deploying by hand from a PC

The same result without GitHub Actions, for when CI is red or too slow in an incident (`docs/ops/incident.md`). It skips CI and
the `production` approval: deploy only from a clean checkout of a pushed `master` commit (`git status` clean), so the files match
what anyone can rebuild, and say in the incident post that it was a hand deploy. Needs the Node version of the workflows
(`node-version`, 22.23.1), the Rust toolchain of `rust-toolchain.toml`, and Git Bash on Windows.

**1. Build** (job `build`). `KOB_NETWORK` and `KOB_PUBLIC_URL` are the site's network and public origin, as the workflow passes
them: today `testnet-10` and `https://kob-tn10.kaspa.ag`; after the mainnet launch `mainnet` and `https://kob.kaspa.ag`.

```
cd web && npm ci && npm run fetch-sdk && cd ..
bash scripts/build-wasm.sh --install-bindgen --web --slim
cd web && npm run build:wasm -- --copy && npm run typecheck && npm test && cd ..
(cd web && KOB_NETWORK=mainnet KOB_PUBLIC_URL=https://kob.kaspa.ag npm run build:release)
bash scripts/release-hashes.sh                       # the record reproduces, the bundle ships the pinned registry
```

**2. config.json from the same variables the repository has.** `gh variable list -R RossKU/kob` lists them; export every
`KOB_PAGES_*` that the workflow passes to `pages-config.mjs` (the network, the indexer URLs, node, explorer, token names, the
networks, the host networks, the switch, the incident banner). A missing one writes a different site, for example a mainnet
site without its testnet-10 servers, or a site pinned to one network. After the mainnet launch (`docs/releases/mainnet-launch.md`
section 2) that is at least:

```
export KOB_PAGES_NETWORK=mainnet KOB_PAGES_INDEXER_URL=https://kob-api.kaspa.ag KOB_PAGES_NETWORK_SWITCH=1
export KOB_PAGES_NETWORKS='{"testnet-10": {"indexerUrl": "https://kob-api-tn10.kaspa.ag"}}'
export KOB_PAGES_HOST_NETWORKS='{"kob.kaspa.ag": "mainnet", "kob-tn10.kaspa.ag": "testnet-10"}'
# only during an incident: export KOB_PAGES_INCIDENT_MESSAGE='...' (and _SINCE, _URL)
node web/scripts/pages-config.mjs --dist web/dist
```

Before the launch the testnet-10 site needs only `KOB_PAGES_NETWORK=testnet-10 KOB_PAGES_INDEXER_URL=https://kob-api-tn10.kaspa.ag`
(and the other variables the repository sets). Compare the `config.json` it prints with `curl -s https://kob.kaspa.ag/config.json`:
any difference you did not intend means a variable is missing; stop and fix it.

**3. Upload with the pinned wrangler**, never `npx wrangler` (that downloads and runs the newest wrangler and its whole tree at that
moment), and with a token limited to Pages (section 2) instead of `wrangler login` (which grants the whole account):

```
(cd scripts/deploy && npm ci --ignore-scripts --no-audit --no-fund)
read -rs CLOUDFLARE_API_TOKEN && export CLOUDFLARE_API_TOKEN     # paste the Pages-only token; not echoed, not in the history
export CLOUDFLARE_ACCOUNT_ID=<the Account ID of section 1>
scripts/deploy/node_modules/.bin/wrangler pages deploy web/dist --project-name kob-web --branch main --commit-hash "$(git rev-parse HEAD)"
node web/scripts/check-pages.mjs https://kob-web.pages.dev --dist web/dist
unset CLOUDFLARE_API_TOKEN
```

On Windows run these in Git Bash (`scripts/deploy/node_modules/.bin/wrangler` is a shell script there; in PowerShell use
`scripts\deploy\node_modules\.bin\wrangler.cmd`). The next workflow run on `master` deploys over the hand deploy, so set the
repository variables to what you exported before that run.

**Both networks.** One site can serve both (`networks`, `hostNetworks`: section 4d). To publish the testnet-10 and the
mainnet app as two sites instead, deploy the second network by hand to a second Pages project (`wrangler pages project create` with another
name, then the commands above with its `KOB_PAGES_NETWORK`, `KOB_PAGES_INDEXER_URL` and `--project-name`) or fork the workflow; each needs its
own indexer (`docs/ops/chart-server.md`, section 7). Users who saved a network or indexer in Settings keep it; the bell's current status names it.

**The header's network switch.** The network chip in the header opens a small panel; choosing the other network saves it (like Settings) and reloads the
page. The top-level servers in `config.json` (`indexerUrl`, `nodeUrl`, `extraIndexerUrls`, `registryUrl`, `explorerUrl`, `logoBlocklistUrl`) belong to the
network the file names: on the other network the page uses that network's entry of `networks` (section 4d) and, without one, none of them (no indexer,
the SDK's public node, the bundled registry) unless the visitor's own Settings name servers, so the book and the charts stay empty there. A browser that saved servers in Settings gets no switch (they would stay in force
on the other network) and is pointed to Settings. To pin a deployment to its network, add `"lockNetwork": true` to `config.json` (`window.__KOB_CONFIG__`):
the chip is then a plain label. `scripts/pages-config.mjs` writes it unless `KOB_PAGES_NETWORK_SWITCH=1`.

## 7. Checking a deployment

* Headers and files: `node web/scripts/check-pages.mjs <url> --dist web/dist` (the build of the same commit, with the same
  `config.json`). Without `--dist` it checks the headers only.
* By hand: `curl -sI https://kob-web.pages.dev/` shows `content-security-policy: ... frame-ancestors 'none'` and
  `x-frame-options: DENY`; `curl -sIL https://kob-web.pages.dev/signer.html` ends with the signer policy
  (`sandbox allow-scripts; frame-ancestors 'self'`) and `x-frame-options: SAMEORIGIN`.
* The indexer, which `check-pages.mjs` never contacts (it checks headers and files only, and `pages-config.mjs` only the syntax of the
  URLs): after every deploy, and after every change of `KOB_PAGES_INDEXER_URL`, open the app and look at the status strip (it must say
  "following"), or by hand `curl -si -H "Origin: https://kob-web.pages.dev" https://chart.example.org/v1/health` must answer `200`, carry
  `access-control-allow-origin`, and show `"network"` equal to `KOB_PAGES_NETWORK`. A wrong host, a server without CORS or a down tunnel
  deploys green; the bell then shows its "no indexer" or wrong-network entry.
* Token names: the page's request to the names source, in the browser's network tab, is `<tokenNamesUrl>/<network>/tokens.json` and answers
  `200` with `access-control-allow-origin`; `curl -s https://kob-web.pages.dev/config.json` shows `tokenNamesUrl` (absent = kascov.io). If you
  pinned `connect-src`, the origin must be in it (section 3). The app works without it, so a wrong source deploys green and the list simply
  shows no names.
* Provenance: job `attest` records a build provenance attestation (keyless Sigstore) of every file of the deployed `dist`.
  Check a served file with `curl -so index.html https://kob.kaspa.ag/` and `gh attestation verify index.html --repo RossKU/kob
  --signer-workflow RossKU/kob/.github/workflows/deploy-pages.yml`: it names the run and the commit that built the file. It proves
  where the file was built, not that the build was honest (a compromised dependency would be attested too). A hand deploy
  (section 6) has no attestation.
* Hashes: the run's summary lists the sha256 of every deployed file. Anyone can rebuild the commit with section 6, steps 1
  and 2 (the same Node version, network, public URL and variables) and compare; no workflow does this for you (`ci.yml` job
  `reproducible` only checks that the plain bundle does not depend on the build directory, `docs/ops/release.md` 6). `curl -s https://kob-web.pages.dev/config.json`
  shows the configuration in force.

### 7a. The hourly check that the site is still the build (site-drift)

A page cannot vouch for itself: a host that serves a changed file can change any check inside it too. So
`.github/workflows/site-drift.yml` checks from outside, every hour and on *Run workflow*:

1. It finds the deploy-pages run whose upload the site serves: the newest run on `master` whose job `deploy (testnet)` passed the
   steps "Upload web/dist to Cloudflare Pages" and "The deployment is the production one" (`web/scripts/site-drift.mjs find`). A run
   that failed later, in `verify` for example, counts, because its files are online.
2. It downloads that run's artifact `deployed-sha256-testnet`. Job `build` wrote it before any step with a secret ran, an artifact
   cannot be changed after its upload, and job `deploy` uploaded exactly those files (it checked them against it). The artifact is
   kept 90 days. The check needs only the default token with `actions: read`.
3. It runs `web/scripts/check-pages.mjs` with that list against `KOB_PAGES_PUBLIC_URL` and each host of
   `KOB_PAGES_EXTRA_PUBLIC_URLS`: every file byte for byte, and the headers of section 4, item 5. It asks with a browser's
   `Accept: text/html` header, because a host can rewrite only the pages it sends to browsers.

It does not rebuild the commit. `ci.yml` job `reproducible` shows that two builds of the plain bundle at the same time give the same
bytes, but the deployed `config.json` comes from the repository variables of the deploy, which can change later, and the runner image
moves. The recorded list is the exact set of bytes that was uploaded.

Results:

* **Same:** the job passes.
* **Skipped:** a deploy is uploading or not yet verified, or its upload is less than 15 minutes old. Its own `verify` job checks it. A
  deploy that waits for its approval changes nothing and is not a reason to skip.
* **Differs:** a file has another sha256, a file is missing, or a header is wrong. The job asks once more which deploy is live, so a
  deploy that started during the check does not count. Then it opens one issue, "site-drift: the public site does not serve the
  deployed build", or replaces the text of the one that is open. The issue lists each path with the expected and the served sha256 in
  full, and says what to do. The job fails.
* **Could not check:** a network error, a 5xx or 429 answer, a GitHub API error, or an expired hash list (more than 90 days without a
  deploy: run deploy-pages again). The job fails and opens no issue.

Load: plain GETs of the site's own static files, about 42 per host per run. They are the files of the hash list (36 files, the
host's `_headers` left out), `/`, `/signer.html` and `/signer` again for their headers, and the redirect hops of `/index.html` and
`/signer.html`. It downloads the whole site per host. It also makes about five GitHub API calls.

What it cannot do:

* It finds a changed host after the fact, within about an hour. A visitor in that hour gets the changed files.
* It sees what the host sends to a GitHub runner. A host that serves other bytes to one visitor, one region or one browser only is not
  seen.
* It does not cover a compromised build or dependency. The hash list is the build's own, so a bad build matches it.
* It does not check the indexer, the node or a wallet extension.

Cloudflare Web Analytics must be off for the site. Its automatic setup adds a script from `static.cloudflareinsights.com` to every HTML
page sent to a browser, so `index.html` and `signer.html` differ from the build, and the check reports them.

### 7b. Checking the site yourself

The user guide (section 11, "Check the site yourself") gives the steps for a visitor. Without a GitHub account, the per-file record
is the attestation of section 7: `https://api.github.com/repos/RossKU/kob/attestations/sha256:<sha256>` answers with a list for a
file a workflow of this repository built, and "Not Found" otherwise. The full list of a deployment is in the summary of its
deploy-pages run and in its artifact `deployed-sha256-testnet`. The artifact needs a GitHub login, and the run's logs say
"Sign in to view logs".

## 8. Rolling back

Pages keeps every deployment. Pages project > *Deployments* > the older production deployment > *...* > *Rollback to this
deployment*: it serves at once, with that deployment's files and `config.json`. The next push to `master` deploys again; to
stay on the old version, revert the commit (or clear `KOB_PAGES_PROJECT`, which makes the workflow skip). The list from a PC, with the pinned wrangler and the token of section 6, step 3:
`scripts/deploy/node_modules/.bin/wrangler pages deployment list --project-name kob-web`.

**Old deployments stay online.** Every deployment keeps its own address, `https://<hash>.kob-web.pages.dev`, with the files and
the signer page it had, after a newer one replaced it. A deployment whose app or signer page had a security bug is still served
there to anyone who has the link. After a deploy that fixes such a bug: Pages project > *Deployments* > each older production
deployment that carries the bug > *...* > *Delete deployment* (keep the last good one before it if you may need a rollback, and
delete it once the fix has run a week). From a PC: `wrangler pages deployment delete <id> --project-name kob-web` with the
pinned wrangler (section 6, step 3). The workflow does not delete them.

## 9. Neutrality rules for whoever hosts the app

* **No fee.** The hosted app adds no fee, tip or surcharge to any order beyond what the user sets in the ticket.
* **No ranking, no curation.** No token, market, indexer or executor is promoted, hidden, labelled "verified" or ordered by
  anything but the app's own neutral columns. `quoteTokens` and `home` are not used to favour a token.
* **Token names are the creators' claims.** The market list shows names, tickers and icons that a token's creator recorded on chain, as a
  third-party service passes them on ("Token names and icons" in section 3), labelled "declared by its creator". A deployment must not
  turn that into a recommendation: no "verified" or "official" marks, no ordering by it, no source that rates or hides tokens.
* **No default routing to an executor.** The app talks to an indexer (read only) and to Kaspa nodes; orders are covenants on
  chain that any executor may fill. The deployment names no executor or facilitator, and the host runs none.
* **Several indexers welcome.** `KOB_PAGES_EXTRA_INDEXER_URLS` should list independent third-party indexers when they exist;
  the app cross-checks them, reads from one of them when the primary is down ("Using backup indexer ..."), and says "single indexer, not
  cross-checked" otherwise. Users can choose their own in Settings.
* **No telemetry.** No analytics, no tracking scripts, no Cloudflare Web Analytics.
* **Risk disclosure stays.** The app's warnings and disclosures (token powers, unverified genesis, look-alike tickers, the
  order disclosure before signing) are never removed or softened by a deployment.

## 10. No GitHub Pages mirror

Until 2026-11-09 https://rossku.github.io/kob/ served the same app from GitHub Pages as a fallback entrance. It was removed: the
GitHub Pages limits do not allow a site "primarily directed at facilitating commercial transactions", and a trading app may
count as one. The repository setting *Settings > Pages* is unpublished by hand (the workflow `deploy-gh-pages.yml` is gone).

The headerless build it used stays for a future fallback on a host that sends no custom headers (an IPFS gateway, for one):
`KOB_MIRROR=github-pages npm run build:release` (`web/src/app/mirror.ts`) puts the CSP into a `<meta>` (without what a meta cannot
carry: `frame-ancestors`, `X-Frame-Options`, the signer page's `sandbox`), guards against framing by script, and offers no
private-key signing. `npm run e2e:ghpages` in `web/` checks it under the sub-path `/kob/` from a server that sends no headers.
