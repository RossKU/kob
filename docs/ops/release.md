# KOB mainnet release checklist

> **Status: no mainnet launch is planned.** The maintainer runs no mainnet service (no web app, indexer or executor). This checklist is kept for reference.

What a release manager does to cut a mainnet release, and what an operator needs to run it. KOB ships
software only (ISC): the release is a commit, its reproducible artifacts and the hashes below; the
mainnet services (node, Indexer, Executor with its matcher and keepers, x402 facilitator) are run by community operators.

Nothing in KOB has been independently audited, and a launch would have no external audit:
it would be a canary, with a visible open review notice in the web app (`SECURITY.md`). The order
contracts and the token programs this build supports were reviewed internally only, and nothing on chain can pause or
rescue an order. The launch therefore runs with a strict program allowlist (section 3).

## 1. No genesis step: the build is reproducible from source

No order template depends on a network or a genesis (a stop is armed by a fill in the same transaction, the touch
trigger), so there is no transaction to broadcast before the release: every order template is the reference artifact
of `contracts/artifacts`, the same on every network. A mainnet deployment is therefore a
**record**, not a rebuild:

| Piece | Source | Reproduced by |
|---|---|---|
| Order and token templates | `contracts/**/*.sil`, `contracts/silverc.lock`, `contracts/adapters/kron/templates/*.bin` | `scripts/build-contracts.sh --check` (and `--upstream` with the official silverc binary) |
| Mainnet deployment record | `contracts/deploy/mainnet/` (`deployment.json`, `DEPLOYMENT.md`, `SHA256SUMS`) | `scripts/build-deploy.sh mainnet --check` |
| Token registry (pinned) | `registry/tokens.json` (its sha256 is in the record) | the same `--check`, and `kob registry verify-genesis` for the genesis facts |
| Binaries | `cargo build --release --locked --features deploy-mainnet` | from the commit; publish the hash of what you built (section 6) |
| Web app | `web/` (`npm ci`, `npm run fetch-sdk` with its pinned SDK zip hash, `npm run build:wasm`, `npm run build:release`) | from the commit; publish the hash of every file of `web/dist` |

**Plain build and deployment build of the command line.** `cargo build --release --bin kob` builds `kob` with the same order
and token templates and the same embedded registry as a deployment build (nothing in the templates depends on a network); it
defaults to mainnet and takes `--testnet` (`--netsuffix=10`, `--network testnet-10`) at run time, like kaspad. What the features
`deploy-mainnet` / `deploy-tn10` add is the binding: the build records its network (`artifacts::deployment_network()`), refuses the other
one, and the mainnet build checks the registry pin (`deployment_registry_sha256()`). The release archives are deployment builds,
so their hashes are the ones this checklist publishes; a plain build is for development and for users who build from source.
Both deployment records are embedded in every build, which is how a plain build finds the default indexer of the network it runs
for.

The record's `indexer_url` (the default indexer of `kob`; the testnet-10 record names the canary indexer, `https://kob-api-tn10.kaspa.ag`, and the
mainnet one the production index-only server, `https://kob-api.kaspa.ag`; https on mainnet, no credentials) is edited in `deployment.json` and carried over by `scripts/build-deploy.sh mainnet`, which regenerates
`DEPLOYMENT.md` and `SHA256SUMS`; set it in the commit that is released.

The record and the registry pin are checked in every build: `kob-protocol`'s
`mainnet_deployment_record_matches_the_embedded_templates_and_registry` test fails when a template or
`registry/tokens.json` changed without `scripts/build-deploy.sh mainnet`. CI runs `build-deploy.sh --check`
for testnet-10 and mainnet.

## 2. Release gates (all must hold before a mainnet release)

1. Wallet signing gate passed for the wallets the release supports (covenant inputs signed by the wallet).
2. KCC-20 template bytes pinned against the upstream specification (Last Call) and its conformance vectors
   (`crates/kob-tests/vectors`, `docs/spec/kcc-conformance.md`); the KCC-20 programs other than the two below stay
   `pending-review` (not supported for trading). The reference 3/3 (`kcc20-ref-3x3`, issued only when named since 2026-11-04) is `reviewed` by internal
   review only (2026-10-12, canary launch), and so is the reference's published public-mint build
   (`kcc20-ref-public-mint`, 2026-10-13, the same permissionless KCC-20 policy), which `kob token create`
   and the web app issue by default since 2026-11-04.
3. Internal review: no open high or critical finding.
4. The TN10 soak completed by the operator, including the incident, `recover` and backup / restore drills
   (`docs/ops/indexer.md` 7.8).
5. Legal review of the OSS-provider position.

## 3. Registry for launch

`registry/tokens.json` is the mainnet registry the release pins: a snapshot of facts and of the programs this build
supports, not a list of approved tokens. KOB makes no listing decision; curation (official status, anti-impersonation,
logos, warnings written by people) belongs to external community token lists (`registry/README.md`, "Curation is not
KOB's"). At launch:

* **Supported programs (the program allowlist):** the two KRON programs (`kron-2433`, `kron-2732`), reviewed with
  conditions, and the reference KCC-20 3/3 (`kcc20-ref-3x3`, issued by `kob token create --program 3x3` only),
  reviewed internally (2026-10-12): every token of these programs is tradable, with a registry entry
  or without one (issuance is permissionless; there is no listing step for any token). The reference's published
  public-mint build (`kcc20-ref-public-mint`, the program `kob token create` and the web app issue by default since
  2026-11-04, and the program of third-party launchpads such as Kasseal) is reviewed internally too (2026-10-13)
  and supported (why it is the default: it is the de-facto standard that kascov.io lists as a KCC-20 token, and
  the standalone 3/3 is used only by KOB; a 1 -> 1 transfer costs 0.00901 KAS against 0.00678 KAS for the 3/3, measured on
  testnet-10 on 2026-11-04, issuance 0.00415 KAS for both; `docs/spec/kcc-conformance.md` 4.4); a token KOB issues holds no
  `PublicMint`, so its supply is fixed: its tokens are tradable the same
  way; a token whose genesis carries a `PublicMint` can grow up to `supply + mint_allowance` (recorded by verify-genesis,
  and reported as the warning `live_mint_authority` while a minter with allowance lives). The 8/8 prototype and KaspaCom's
  KCC20 0.2.5 stay `pending-review`: this build does not trade their tokens on mainnet.
* **Two launchpad builds of the public-mint actor** are supported too, by internal review only: KaspaRocket's 10 / 10 build
  (`kasparocket-token-11458`, 2026-10-27) and KForge's 6 / 6 build (`kforge-token-7214`, 2026-11-05), both with
  the supply fixed at genesis (`registry/README.md`). With the four above that makes **six supported programs**.
* **Token entries:** the eight KRON tokens of the census (KRON, KASCOV, PEPE, ANSEM, IFWEN, PEEPS, DNBT, KDIST) have
  entries with their identity check (`verified`) and genesis records (every genesis output an instance of the program on
  mainnet data, no live mint authority). An entry states facts only: it does not make a token tradable, and KOB says
  nothing about whether any token is genuine (PEPE's and DNBT's own names call them tests; that is their creators'
  statement, not KOB's). The web app shows no verification or officialness of any token: token issuance is
  permissionless and the UI does not curate tokens. It shows a short note on every token whose ticker another token it
  shows uses too.
* Before the release: `cargo run -p kob-cli -- registry verify-genesis --network mainnet` must pass on the
  committed evidence (`registry/README.md`, "Genesis check").

Any registry change after the record was written makes the record stale: rerun
`scripts/build-deploy.sh mainnet` and commit the result together with the registry change.

## 4. Build

From a clean checkout of the release commit (`git status` clean; Rust toolchain from `rust-toolchain.toml`,
Node of the workflows' `node-version`, 22.23.1):

```
scripts/build-contracts.sh --check
scripts/build-contracts.sh --check --upstream --no-argent
scripts/build-deploy.sh testnet-10 --check
scripts/build-deploy.sh mainnet --check
cargo run --locked -p kob-cli -- registry verify-genesis --network mainnet

# binaries: the deployment build records mainnet, refuses any other --network, and embeds the pinned registry;
# KOB_GIT_COMMIT (optional) is the commit /v1/health reports as `commit` (section 7); it is the only thing it changes
KOB_GIT_COMMIT=$(git rev-parse HEAD) cargo build --release --locked -p kobd -p kob-cli --features deploy-mainnet

# web app (static; network-independent bundle whose default network is mainnet; build:release ships the
# pinned registry/tokens.json as dist/registry/tokens.json, the bundle itself embeds no registry hash)
cd web && npm ci && npm run fetch-sdk && npm run build:wasm && npm run typecheck && npm test && npm run build:release && cd ..

# optional: node / bot bindings of the deployment variant (crates/kob-wasm/pkg-node-mainnet, pkg-mainnet)
scripts/build-wasm.sh --mainnet --web
```

`deploy-mainnet` and `deploy-tn10` are exclusive (a compile error names both). The templates are the same in
every build; the feature only records the network and pins the registry: `kobd` refuses a configured
network other than `mainnet`, and without `--tokens` it reads the embedded, pinned registry (its supported programs and token facts)
(an operator may still pass `--tokens` with an own list; the executor logs that its hash differs from the pin,
and `GET /v1/tokens` reports `registry.source` and `registry.sha256` either way).

The web bundle carries no network-dependent code (the browser build is the slim kob-wasm variant: no x402
payer entry point); its defaults are `network: mainnet` and `./registry/tokens.json`, which `npm run build:release`
ships in `dist/registry/` (the pinned file; a plain `npm run build` leaves the registry to the host). A hosting
operator may set `config.json` next to the app (`indexerUrl`, `nodeUrl`, ...). The project's own hosting (the static hosting, from
`.github/workflows/deploy-pages.yml`, config from repository variables, post-deploy header and hash check, rollback) is
`docs/ops/web-hosting.md`; its public read server (`kobd --indexer` behind the tunnel) is `docs/ops/chart-server.md`.

The private-key signer frame pins the SHA-256 of the token table (covenant id, ticker, decimals) of `registry/tokens.json` at build time
(`web/src/signer/table.ts`; AUDIT-2026-10, section 15). A deployment that serves another registry builds with `KOB_SIGNER_REGISTRY=<path to that file>`;
otherwise the frame shows every token as unverified ("decimals assumed 8"). `npm run build:release` pins the release registry.

The page's link preview (title, description, Open Graph and Twitter tags, icons, `manifest.webmanifest`, `og.png`) is in `web/index.html` and `web/public/`.
Two build-time variables complete it (`web/head-meta.mjs`): `KOB_PUBLIC_URL=https://kob.example.org` (the public origin; `og:url` and `og:image` need absolute
URLs, so they are emitted only when it is set) and `KOB_NETWORK=testnet-10` (a testnet build prefixes the title with "Testnet · "; default `mainnet`).
There is no landing-only build: every deployment is the app (a host can still show only the landing page through `config.json` `landingOnlyHosts`, `docs/ops/web-hosting.md` 4d). The build is independent of any host (the `reproducible` job builds without them). `public/robots.txt` allows `/` and disallows `/indexer/` and `/node/`
(the relays of a host that serves its own indexer and node, such as the soak's `serve-ui.mjs`).

## 5. Tests before tagging

```
cargo fmt --all --check
cargo clippy --locked --all-targets -p kob-protocol -p kob-wasm -p kobd -p kob-cli -p kob-tests -p sil2argent -- -D warnings
KOB_SKIP_NETWORK_TESTS=1 cargo test --workspace --locked --no-fail-fast
cargo test --locked --no-fail-fast -p kob-protocol -p kobd --lib --features deploy-mainnet
scripts/build-wasm.sh --test
cd web && npm test && npm run e2e
node scripts/check-pins.mjs                                     # every 64-hex constant in the pinned docs and sources matches a generated artifact
scripts/build-deploy.sh testnet-10 --check && scripts/build-deploy.sh mainnet --check
cargo deny --locked --config .cargo/deny.toml check             # advisories, bans, licenses, sources (cargo-deny 0.20.2)
```

`node scripts/check-pins.mjs` fails when a 64-hex constant in a pinned file (the docs among them) is not a hash the generated
artifacts carry: do not paste a real covenant id, transaction id or hash into a document; write a placeholder such as `<64 hex>`.

CI runs all of these on every push to `master` (`.github/workflows/ci.yml`: the `deploy-mainnet` lib tests in job `test`), and
`scripts/release-hashes.sh` over the release bundle (`npm run build:release`) in job `web`. A push to `master` runs every job,
whatever it changed, and its `ci-ok` fails when a job was skipped (other branches and pull requests run only the jobs their diff
touches). **Tag only a commit whose own `ci.yml` master push run is fully green**: every job ran and passed on that exact commit, not
on an earlier one. Every `cargo test` there runs with `--no-fail-fast`, so a failing test binary does not hide the ones after it.

## 6. Hashes to publish

```
scripts/release-hashes.sh target/release/kobd target/release/kob
```

prints the commit, every order template hash of the record, the registry sha256 and the sha256 of
`contracts/SHA256SUMS`, the deployment record, every file of `web/dist` and the binaries given. It refuses
to run when the record does not reproduce, and when the web bundle does not ship the pinned registry as
`dist/registry/tokens.json` (the bundle embeds no registry hash: the app shows no registry identity).
Publish its output with the release (release notes, the operator announcement and an on-chain `KOB-REL`
anchor when one is made). Users and operators check:

* the template hashes against `contracts/deploy/mainnet/DEPLOYMENT.md` of the commit and the chain (an order's
  P2SH is the template over its state; kob-wasm `templates()` lists what a build embeds);
* the registry hash against `GET /v1/tokens` `registry.sha256` of the operator's executor and the sha256 of the
  `registry/tokens.json` the web host serves;
* the web files against what the host serves (`index.html` carries the Content-Security-Policy).

Rust release binaries are reproducible only on an identical toolchain and host; the hashes say what was
built from the commit. CI (job `reproducible`) builds `web/dist` (with the kob-wasm bindings), the plain
kobd release binary, and `kobd` and `kob` with the flags `release.yml` uses for the Linux mainnet archive (`--features
deploy-mainnet`, `KOB_GIT_COMMIT` set, `--target x86_64-unknown-linux-gnu`) twice, from two checkouts at different paths,
and fails when any file differs. The source-level artifacts (templates, record, registry) reproduce byte for byte
everywhere.

**What `reproducible` proves, and what it does not.** It proves that two builds of one commit **on one runner** match: the
output does not depend on the build directory. It does **not** prove that a published release or the deployed site rebuilds:

* it never rebuilds a tagged release and compares it with that release's `SHA256SUMS` (no workflow does), and it runs on
  `ubuntu-latest`, while `release.yml` builds the Linux archives on `ubuntu-22.04`;
* the `web/dist` it builds is the plain `npm run build`, not the deployed bundle (`build:release` with `KOB_NETWORK`,
  `KOB_PUBLIC_URL`, the registry and `config.json`, `deploy-pages.yml`);
* the Windows and Android builds are not compared at all.

Node is pinned to one exact version in every workflow (`node-version`), because the web bundle and the archives (written
with Node's zlib by `scripts/package-release.mjs`) depend on it; rebuild with that same version. The manual rebuild check of the
launch checklist (`docs/releases/mainnet-launch.md` section 3) is what ties a release to its source.

**Prebuilt binaries for operators** (`.github/workflows/release.yml`; the operators' page is
`docs/ops/executor-quickstart.md`). The tag is `v` + the workspace version (`Cargo.toml` `[workspace.package] version`, which
`kobd` and `kob-cli` inherit, so their `--version` is the tag; the CLI binary is `kob`): bump it, with `Cargo.lock` and the golden vectors
(`KOB_REGEN=1 cargo test -p kob-protocol --test golden`: every placement the builders write carries the build's release, the
RELEASE record of section 7a, so the vectors' payloads change with it), in the very commit that is
tagged; the workflow refuses any other tag before it builds (`node scripts/package-release.mjs --check-tag v<version>` checks it
locally). Pushing the tag `v<version>` builds `kobd` and `kob` (the `kob-cli` crate's binary) with `--release --locked`
for Windows x86_64 (`x86_64-pc-windows-msvc`, static C runtime), Linux x86_64 (`x86_64-unknown-linux-gnu`, on the
oldest supported Ubuntu runner for the widest glibc range) and Android arm64 (`aarch64-linux-android`, bionic, for Termux;
built with the runner image's NDK clang for API 24), each as the `deploy-tn10` and the `deploy-mainnet` build, and
checks that each binary refuses the other network (not the Android one, which cannot run on the x86_64 runner: it is only
checked to be an arm64 ELF). `scripts/package-release.mjs` packs each into two archives,
`kobd-<version>-<network>-<target>.zip` (Windows) or `.tar.gz` with `kobd`, `kob`, `QUICKSTART.md`, `LICENSE`, `NOTICE`
and a `SHA256SUMS` of those files, and `kob-<version>-<network>-<target>` (the command line alone, with its `README.md` and `REFERENCE.md`); the archive bytes depend only on the files and `SOURCE_DATE_EPOCH` (the commit time). The
release job attaches the twelve archives, the Android app and a `SHA256SUMS` of them all to a **draft** release of the tag: add the output of
`scripts/release-hashes.sh` (above, with the binaries of the archives) to its notes, then publish it. `workflow_dispatch`
from `master` runs the same builds as a dry run that only uploads workflow artifacts (a manual run from a tag is not a dry run:
it builds the draft release of that tag again). **No paid code signing**:
the binaries and archives are not code-signed, and the Windows binary shows SmartScreen ("More info", "Run
anyway"); what an operator checks instead is `SHA256SUMS`, the build provenance below and, for an executor that holds funds,
a rebuild from the tagged commit. The Android app is signed with the **release key** (below).

**Build provenance.** The release job attests every file it attaches (the archives, the APK and `SHA256SUMS`) with
`actions/attest-build-provenance` (keyless Sigstore: a short-lived certificate for the workflow's GitHub identity, no key to
keep, nothing paid; the job has only `id-token: write` and `attestations: write` besides `contents: write`). The attestation
binds each file's SHA-256 to the workflow file, the run and the commit, and is stored in the repository's attestations, apart
from the release page. Anyone checks a downloaded file with the GitHub CLI:

```
gh attestation verify kobd-<version>-mainnet-x86_64-unknown-linux-gnu.tar.gz --repo RossKU/kob --signer-workflow RossKU/kob/.github/workflows/release.yml --source-ref refs/tags/v<version>
```

(it prints the workflow, `.github/workflows/release.yml`, and the commit; `--signer-workflow` requires that workflow and
`--source-ref` the tag: without them a file any workflow of the repository built, on any ref, passes). A file or a `SHA256SUMS` swapped into the release afterwards fails it. It proves where a file was built,
not that the tagged source is sound: the release hashes above and a rebuild remain the check of the source. A dry run
(`workflow_dispatch` from `master`) attests nothing. No container image is
published (`crates/kobd/Dockerfile` builds one from the source for operators who want a container, quickstart 6).

**The Android app in the release** (`android/`, built by `.github/workflows/android.yml`, which `release.yml` calls as the job
`android`): `kobd-<version>-testnet-10-android.apk`, built with the testnet-10 deployment build of the executor and
listed in the release's `SHA256SUMS` like the archives. `versionName` is the workspace version (the tag without the `v`);
`versionCode` is the commit time in minutes, so every later commit, and so every later release, is an update of the earlier
ones. It is signed with the Android release key when the secrets `ANDROID_KEYSTORE_B64`,
`ANDROID_KEYSTORE_PASSWORD`, `ANDROID_KEY_ALIAS` and `ANDROID_KEY_PASSWORD` of the **environment** `android-release` exist (made
once with `node scripts/make-android-keystore.mjs`, stored as environment secrets, backed up; `android/README.md`, "Release
signing"): a new APK then installs over the old one and keeps the app's data, the operator key included. `release.yml` passes no
secret to `android.yml`; only its signing job runs in `android-release`, on `master` and `v*` tags. Set up once, in this order:

1. *Settings* > *Environments* > *New environment* `android-release`: **Required reviewers** (yourself), *Allow administrators to
   bypass* unticked, *Deployment branches and tags* > **Selected branches and tags** with the branch rule `master` and the tag rule
   `v*`, *Save protection rules*.
2. *Environment secrets* > *Add environment secret*, four times (the names above; the values from the files the script wrote, or
   `gh secret set <name> --env android-release --repo RossKU/kob < <file>`).
3. *Settings* > *Secrets and variables* > *Actions* > *Repository secrets*: delete the four `ANDROID_*` there. A tag run fails in
   job `version` while any of them exists at repository level (any workflow on any branch could read it), and a manual run of
   `release` is refused from anything but `master` or a tag.
4. A release run now stops at *Review deployments* for `android-release`: approve it after checking the run is the tag's.

Job `version` also waits for the `ci.yml` master push run of the tagged commit (the same `head_sha`) and fails the release unless
it concluded `success`: push the release commit to `master` and let CI pass, fully green, before pushing the tag. **Check before publishing the draft** that the
APK file name has no `-debug-signed` (the run warns and the draft's notes say so when the secrets were missing: such an APK
cannot be updated in place, and the fix is to set the secrets, delete the draft and re-run the tag's `release` workflow, not to publish it).
The workflow verifies the signature with `apksigner`, that the APK is not debuggable, and its `versionName` / `versionCode`,
and prints the signer certificate's SHA-256 in the run summary: it must be the same on every release.

## 7. Upgrade order: indexers before wallets

A release that changes the `KOB1` payload version (version 4 today, `docs/spec/kob1-payload.md`) must reach the indexers
before the wallets: an indexer refuses a payload version it does not know (`payload:unsupported KOB1 version N`), so it
would list none of the orders the new wallets place.

1. Operators upgrade their **executors / indexers** first. A database schema change says in the release notes whether
   the database is brought up to date in place, migrated offline with `kobd db migrate` (any older schema to the current one in one run, for
   example 9 or 13 to 14; `docs/ops/indexer.md` 7.6a has the steps of each; `kobd db info` shows a store's schema: free disk about
   the size of the store, the old file kept as `index.sqlite3.before-migrate`, and an older build refuses the migrated store) or rebuilt with `kobd db replay`
   (`docs/ops/indexer.md` 7.6 and 7.6a). Since 2026-11-19 the sealed record-log segments are zstd, which an older build cannot read:
   a rollback decompresses them first (`indexer.md` 7.6c).
   Check `GET /v1/health` and that a placement made with `kob` is listed.
   `GET /v1/health` reports the build that answers: `version` (the crate version, the tag without the `v`), `commit` (the git
   commit of the build, `null` when the build did not say), `payload_version` (the `KOB1` payload version it reads and
   writes), `template_generation` (16 hex digits of a hash of the order templates and the automatic creator lock the build pins: two
   builds with the same value fill the same orders and release the same locks, `docs/spec/template-retirement.md`) and `cancel_only_generations` (the retirements whose
   orders it still serves for their makers' cancel). Compare them with the release:
   `curl -s https://<indexer>/v1/health | jq '{version, commit, payload_version, template_generation}'`. The executor's status
   line ends with the same facts (`kobd 0.1.0 (commit ...), payload v4, templates ...`), and the metrics carry them as the labels
   of `kob_build_info`. A different `template_generation` means a different pinned set: a changed order template, a removed
   order kind or a changed lock template. Only a changed template of a kind both builds serve makes an executor miss orders
   (compare the order pins, `deployment.json` `templates`). An executor whose `template_generation` differs from the release's
   may not see the orders placed under the release's templates: upgrade it. It skips those orders, and a later upgrade does not bring back what it skipped,
   so roll the public index and every executor **before** anyone places orders on the new templates.

   **Template re-versions.** A release that changes order templates (a new
   `template_generation`) is announced with a **published migration window**: its dates, the old and the new generation, and
   what makers of resting orders under the old templates do (cancel and place again, `docs/spec/template-retirement.md`).
   The first mainnet release has no window: mainnet has no KOB orders under older templates.
   Executors upgrade within the window. After it, an upgraded executor serves the old generation only for its makers' cancel:
   no keeper refunds, kills or closes such an order (that service is not built, by decision). Nothing is stuck for good: the
   maker cancels at any time, and at worst an order waits for its own expiry, a GTC order for its 90-day idle limit, after
   which its permissionless refund validates (built with the release it was placed with).
   The release workflow (`.github/workflows/release.yml`) and `crates/kobd/Dockerfile` (`--build-arg KOB_GIT_COMMIT=...`) set
   `KOB_GIT_COMMIT` to the tagged commit; a plain `cargo build` leaves `commit` null. The value is read with `option_env!`
   at compile time: there is no build script, no `git` call and no timestamp, so the same source, toolchain and
   `KOB_GIT_COMMIT` give the same binary bytes (a build with another commit differs in that string only; to compare a
   rebuild with a published binary, set the same value).

   **`version` is the workspace version.** It is `[workspace.package] version` in the root `Cargo.toml`, which every crate
   inherits. The release manager sets it in the commit that is tagged (the release commit; the bump is the release manager's
   decision and is not made on a feature branch): `0.1.0` is the first release (testnet-10 only, no external audit). A binary built from a
   commit before that bump reports `"version": "0.0.0"`, which is not a defect of the build: tell builds of one version apart by
   `commit` (it is the git commit the build was made from) and compare that with the commit you mean. Between two releases
   `master` keeps the last release's version, so `version` equals the release only for the build of the tagged commit; `commit`
   and `payload_version` are what a later build adds. `kob --version` reports the same workspace version and the build (`kob 0.1.0 (testnet-10 build, commit a1b2c3d4e5f6)`), and `kobd --version` the same with the payload
   version and the template generation (`kobd 0.1.0 (testnet-10 build, commit 9e877ae7c0de, payload v4, templates 0506de663e7837a3)`; a plain build says
   `development build, no network`) (the web app shows its
   own package version, `web/package.json`, kept at the release version).
2. Then the **web app** and other wallets (`kob`, bots) are published with the new builders.
3. Announce the order in the release notes; a host serving the web app should point it only at indexers
   whose `/v1/health` reports the release `version` (after the bump; before it, the release `commit`) (and, for a payload version
   change, a `payload_version` at least the new one).

A release that changes what a wallet writes on chain for an indexer to read follows the same order: the genesis payload of a token
creation (`KOBG`, `docs/spec/token-metadata.md` section 3) is read by an indexer of this build or later, which lists the issued
outputs to the issuer's key in any browser; an older indexer ignores the payload (the token is created all the same), so the issuer's
outputs are listed only by indexers already upgraded.

The record log keeps every payload as it was, so a rebuilt database replays the old ones unchanged; a rollback of the
wallets is safe, a rollback of an indexer below the payload version in use is not.

## 7a. How operators learn of a release

There is no project server to ask: an operator learns of a release in two ways.

1. **The chain.** Every placement a build writes carries that build's release (the optional RELEASE record,
   `docs/spec/kob1-payload.md`), the web app's and `kob`'s alike. An executor or indexer that sees a release newer than its own
   on at least 3 accepted placements of at least 2 makers says so: its status line ends with
   `| a newer KOB release is in use on chain (0.1.1): update`, `GET /v1/health` has
   `"newer_release_seen": {"version": "0.1.1", "first_seen_daa": ...}` (`null` otherwise), the metric `kob_newer_release_seen`
   is 1, `kob watch health` prints the same words, and the log has one INFO line per release. The notice is informational:
   nothing the executor does changes, and the operator updates when convenient (it goes away when the executor runs that
   release). It survives a restart (the store keeps it) and appears only once the new release is in use: after the release
   commit is deployed to the web app, or makers place with the new `kob`. A pre-release build announces nothing.
2. **The maintainer's posts on X**, which announce each release with its notes and hashes (section 6), including what the chain
   cannot say: a migration window (section 7) and whether an update is urgent.

The RELEASE record is optional, so it adds no upgrade order: an older indexer skips it and lists the placement as before.
Anyone can write any release into a payload, which is why the notice needs several makers' placements and only ever informs;
check a release against its tag and its published hashes (section 6) before installing it.

## 7b. Rollback and incidents

* A bad binary release: `docs/releases/mainnet-launch.md`, 6a (mark it a pre-release, post, fix forward; a migrated store goes back only
  with its `before-migrate` file and the log as it was).
* A contract or app bug after a release, or an indexer serving wrong data: `docs/ops/incident.md`. Nothing on chain can pause or rescue an
  order: the maker's cancel is the protection, and the incident runbook is about getting makers to use it.

## 8. Operator requirements

| | Requirement | Basis (`docs/ops/executor.md`; B: `docs/ops/indexer.md`) |
|---|---|---|
| Node | **default: the public Kaspa nodes through the resolvers, a cross-checked pair** (`rpc_url = "resolver"`, also what a configuration without `rpc_url` uses; nothing to install; `executor-quickstart.md`, 2): slower than an own node, with a longer first catch-up, and dependent on the public node network. **Option for a serious operator: an own node**, rusty-kaspa v2.1.0, `--utxoindex --retention-period-days=7 --disable-upnp`, JSON wRPC on loopback (`:18110` mainnet), never `--unsaferpc`; official minimum hardware 8 cores, 16 GB RAM, 640 GB SSD (up to ~1.6 TB worst case at 7-day retention) | Part B 2, Part C "Node" |
| Placement | with an own node, **the indexer runs on the node's host (loopback) or LAN** (the chain traffic is large and latency slows catching up), and an Indexer on it sets `[failover]` `fallback = "resolver"` so the public pair carries it while the node is down (Part C, *Node failover*; the Executor refuses it and runs on the pair instead when it must outlive its node). A server others rely on never depends on one node it does not control | B 3 "Bandwidth", Part C "Node" |
| Bandwidth | about **1.4 KB/s per tx/s** of chain load at `High` verbosity (1.35 MB/s at 1,000 tx/s, 4.2 MB/s = 34 Mbit/s at 3,000 tx/s); give the link 3x the peak to catch up after an outage | B 3 |
| CPU | 3 to 10 us of one core per accepted transaction of a realistic mix, plus 0.25 to 0.3 ms per KOB transaction (single-threaded database pass: about 3,500 KOB tx/s per core at the tip); 3 to 4 % of one core at 3,000 tx/s with the default mix | B 3 "Processing capacity" |
| Memory | 0.3 to 1 GB typical, budget up to 4 GB for full-size batches while catching up | B 3 |
| Disk (indexer) | plan on about 10 KB per order in the full index (soak: 5.4 to 5.7 KB of database and 3.9 KB of record log per order; the synthetic 2.6 KB + 1 KB is the lower bound), plus a 42 MB constant block window; a lean Executor store is capped at 500 MB and keeps no log; the record log is the asset to back up off site | B 3, B 8, A.1.2 |
| Keys and funds | an operator hot key for the Executor (`kobd --executor`: matcher, keepers, facilitator) with a small working balance; the Indexer (`kobd --indexer`) alone is keyless | Part C "Keys and funds" |
| Monitoring | `/v1/health`, textfile metrics, alerts on `gap`, lag and node version | B 6, A.4 |

An operator should also keep a standby node and the TN10 drill current (B 7.8), and upgrade nodes
TN10 first, then standby, then primary (B 2).
