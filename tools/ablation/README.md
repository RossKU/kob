# Contract ablation (mutation) tooling

One runner, `ablate.mjs`, for the contract-source ablations of the harness suites: the KAS-quoted order kinds (KCC-20 and
KRON: sell side, buy side) and the pair orders (`KobPair`, `KobCondPair` with its repeat-IFD checks, `KobIfdPair`). Node 22, no dependencies, no `cargo` unless you do not pass `--exe-dir`. Works on Windows, Linux and macOS (the
repo root is derived from the script location, `tools/ablation/../..`).

Bid delivery (modes 0 / 1 / 2): the `KobBid`, `KobCondBid`, `KobIfdAsk` and pair catalogs carry entries for the delivery rules (bought-custody, top-up, stray guard, release at the end); the Suites table counts are the current catalog sizes.

Latest results: [RESULTS.md](RESULTS.md). Full run of 2026-11-24 (audit AUD-COV, `a7e9d9ef2`, re-run of three repaired entries at
`ed2f83f70`): every entry of the nine suites, **1,559/1,559 confirmed, 52/52 held**; `coverage.mjs`: 99 -> 46 require lines
without a mutation, all 46 documented in the catalog headers as checks without a witness attack. Audit completion (2026-10-13): every `require` of the KAS-kind templates has an
entry or is documented as unwitnessable in its catalog header (`coverage.mjs`: 598 -> 35 require lines without a mutation over
all eight catalogs, the 35 all documented), **562/562 new entries confirmed, 14/14 held**. Pre-mainnet covenant fixes
(2026-10-12): every suite of the changed templates in full, **698/698 confirmed, 30/30 held**. Template version after the
audit (AUD-EXT: the evidence's extension commitment, `-ext` / `-bidext` touch entries, `EV*EXT`, `IF120`..`IF124`, witnessed by
the `audit_pair_sec_tests` reproducers; AUD-NP: `F6` re-pointed at `sScale`): **19/19 confirmed**; `coverage.mjs` 37 require
lines without a mutation, the two new ones (`tScale > 0` / `bScale > 0`) documented in the cond-pair / ifd-pair headers.

## What ablation proves

The harness suites in `crates/kob-tests/tests/` push transactions through the real script engine. Every attack scenario
(`run_bad`) must be REJECTED. A passing suite does not say which check did the rejecting; it could be another check, a
malformed transaction, or a bug in the scenario. Ablation answers that: remove exactly one check from a copy of the
contract source, rerun the suite, and see which attacks are now ACCEPTED.

A mutation is **confirmed** when

1. the unmutated contracts reject the attack (the baseline, see `--baseline`), and
2. with the check removed, every named attack scenario is accepted by every input (`all_inputs_ok=true`), in every
   template section of the run (the KRON suites loop over both pinned KRON templates; a mutation must flip on both).

A few checks are defence in depth (two independent checks bind the same thing). A mutation may list scenarios under
`hold`: removing this check alone must NOT flip them (they must be reached and still rejected). A mutation with only
`hold` entries has the status `HELD`; a mutation with both `expect` and `hold` is `CONFIRMED` when both hold. Example:
the exit script equality and the exit genesis id of the KRON sell-first entry both bind the booked exit; removing either
alone leaves the booked-exit attacks rejected, removing both flips them (`IA24a`, `IA24b`, `IA24`).

## The two hooks (crates/kob-tests)

| Env var | Effect |
|---|---|
| `KOB_ABLATION=1` (any value) | `run_bad` prints `ABLATION-PASS <scenario name> all_inputs_ok=<bool>` and returns, instead of failing, when the attacked input is accepted (every suite). `run_ok` of every suite (KCC-20 sell / buy, KRON sell / buy, the pair suites) prints `ABLATION-POS-FAIL <name> (...)` and returns when a positive scenario is rejected by a weakened contract, instead of panicking. Without `KOB_ABLATION` a rejected positive scenario still panics. Rejected attacks print `NEGATIVE <name> [REJECTED ...]` as always. The KCC-20 KAS-kind suites print the token program after the name (`@KCC20Ref`, `@KCC20PublicMint`), the pair suites the pair tag `<A>+<B>`. |
| `KOB_ABLATION_SRC=<dir>` | `common::contract_source(name)` reads `<dir>/<name>.sil` if that file exists, else the committed `contracts/**/<name>.sil`. The committed contracts are never touched. |

The runner sets both for every run and uses the repo root as working directory. The executables find the repo through
the compile-time `CARGO_MANIFEST_DIR`, so build them from the same tree you run the tool in. To keep the runs
independent of anything else, the runner copies every `.sil` of the suite's contract directory into the scratch
directory (line endings normalised to LF) and mutates only the copies.

## Suites

| Suite | Family | Test binary | Contracts (`srcDir`) | Contracts mutated | Mutations |
|---|---|---|---|---|---|
| `kcc20-sell` | KCC-20, sell side: repeat IFD lifecycle, touch trigger (the `TA` / `TU` / `TI` entries flip on the reference 3/3 program and on 8/8), v3 checks (minFill, rounding, tip, merge push, merge scale) | `kob_v2_tests` | `contracts/orders` | KobAsk, KobBid, KobCondAsk, KobIfdBid | 348 |
| `kcc20-buy` | KCC-20, buy side: repeat IFD lifecycle, touch trigger (the `TB` / `TV` / `TW` / `TK` / `TL` entries of the touch batteries flip on the reference 3/3 program and on 8/8), v3 checks (minFill, rounding, tip, merge push, merge scale, re-arm bound) | `kob_v2_buy_tests` | `contracts/orders` | KobCondBid, KobIfdAsk | 263 |
| `kron-sell` | KRON adapter, sell side (v3) | `kob_kron_v2_tests` | `contracts/orders/kron` | KobAskKron, KobBidKron, KobCondAskKron, KobIfdBidKron | 326 |
| `kron-buy` | KRON adapter, buy side (v3) | `kob_kron_v2_buy_tests` | `contracts/orders/kron` | KobCondBidKron, KobIfdAskKron | 221 |
| `pair` | pair orders, plain (`KobPair`, both sides, both families of A and B) | `kob_pair_tests` | `contracts/orders` | KobPair | 104 |
| `cond-pair` | pair conditionals (`KobCondPair`): legs, trigger evidence in both modes, trailing, updates | `kob_cond_pair_tests` | `contracts/orders` | KobCondPair | 156 |
| `cond-pair-rpt` | the repeat-IFD checks of `KobCondPair` (TP fills with / without the entry, re-arm profit, budget, prefund, the merge bound) | `kob_ifd_pair_tests` | `contracts/orders` | KobCondPair | 12 |
| `ifd-pair` | pair if-done entries (`KobIfdPair`, buy-first and sell-first, merges, stop entries) | `kob_ifd_pair_tests` | `contracts/orders` | KobIfdPair | 137 |
| `curve-ask` | stepped curve ask (`KobCurveAsk`): the level walk, its rounding, custody, refund, cancel | `kob_curve_ask_tests` | `contracts/orders` | KobCurveAsk | 44 |

The pair suites run every scenario on token pairs of both families (`common/pair_harness.rs`: the three pair templates are
compiled from source in dependency order, KobCondPair against the compiled KobPair and KobIfdPair against both, so a
mutation of KobPair is also seen where a resting KobPair is the trigger evidence of a conditional, and a mutation of
KobCondPair where an entry creates its exit). The `cond-pair`, `cond-pair-rpt` and `ifd-pair` test functions run their
KCC-20 mixes on both KCC-20 programs, KCC20Ref_8x8 and the 3 / 3 KCC20Ref (the tradable one on mainnet), so their
mutations must flip on both; a scenario whose transaction or honest build exceeds the 3 / 3 token slots is skipped there
(`SKIP-SLOTS` lines: the stray-scan slots beyond the third input, shapes with a 4th token output).

Each suite is a catalog in `catalogs/<suite>.mjs` exporting `suite` (`name`, `family`, `testBin`, `srcDir`,
`templateMarker` = regex for the `=== KRON template <file>` marker or `null`, `expectedTemplates` = number of template
sections one run must show: 2 for KRON, 1 for KCC-20) and `mutations`. A test reference in a mutation (`test`, the keys of
`run` and `hold`) is a test fn of the suite's binary, or `<bin>::<fn>` for a test fn of another kob-tests binary (a
KobPair check whose attack is a conditional armed by a fake pair quote, in `kob_cond_pair_tests`).

Mutation ids are unique per suite only (`A1` exists in `kcc20-sell` and `kron-sell`); `--only` accepts `id` or
`suite:id`.

### Touch trigger mutations

A stop leg, a trailing ratchet and a stop entry arm only in a transaction that fills a plain resting KobAsk / KobBid of the
same token (the evidence), read by `touchAsk(ev, tk)`, `touchBid(ev)` or `touch(ev, tk)` (update, either side). The checks
are the same in every contract of both families, so `lib/touch.mjs` generates one mutation per check, scoped to the function
by its header: `<prefix>-push08` (the evidence sigscript starts with the 8-byte push of n), `-npos` (n > 0), `-tpl` (template
hash only; the P2SH check kept), `-p2sh` (P2SH only; the template hash kept), `-token`, `-scale` (the evidence quotes per the
same scale), `-mintouch` (n >= minTouch base units), `-slope`, `-cltv` (tx.daa >= exposed + minRestDaa), the three exposure terms `-interval`, `-active`,
`-tokdaa`, `-ivpos` (the evidence interval is not negative, AUDIT-2026-10, section 12: scenarios 04n2 / 04n3, interval -R / -10^12 on an
evidence UTXO one DAA old; 04n1 is also refused by another input of its transaction), and for ask evidence `-tkcov` / `-owner` (the custody input carries the token and is owned by the evidence ask)
and `-tktpl` / `-tkp2sh` (the custody is a holder UTXO of the token's program: template hash only / P2SH only, the other
kept; their scenarios 02c / 02d are also refused by the evidence ask's stray guard and the token program, so they are
`inputOnly`). The KCC-20 batteries run on the 8/8 program (`v2_touch_*`) and on the reference 3/3 program
(`v2_touch_*_3x3`, the scenarios that fit 3 token inputs / 3 token outputs of one covenant; the others print `SKIPPED`):
the generated `TA` / `TU` / `TI` entries of `kcc20-sell` must flip on both. Likewise `kcc20-buy` (`v2_buy_touch_*` and
`v2_buy_touch_*_3x3`): every touch entry whose run names a battery test fn (`TB-*`, `TV-*`, `TW-k`, `TW-step`, `TK-*`
except `TK-auc`, `TL-*` except `TL-origin`) expects its ids on both programs, except `NTK16` (8/8 only).
Hand-written entries cover the side / price rules in settle and update (`-rule`), the trailing step (`TT-k` / `TW-k`: k = 0
would drain keeperTip, k < 0 would move the stop back), the auction that opens at the trigger (`TI-auc` / `TK-auc`) and
update's own-token guard (`-own`, or the re-pointed `I14` / `CB3` / `IA3` entries in the KRON catalogs).

Prefixes (sell / buy catalogs): `TA` KobCondAsk stop leg armed in settle, `TU` KobCondAsk update (`TU-*` flips both the
arm scenarios `NTU*` and the trail scenarios `NTT*`), `TI` KobIfdBid buy-stop entry (`NTI*` fill, `NTJ*` update); `TB`
KobCondBid buy-stop leg armed in settle, `TV` KobCondBid update (`NTV*` arm, `NTW*` trail), `TK` KobIfdAsk sell-stop entry
(`NTK*` settle, `NTL*` update). The scenario numbers are the same in every battery (`crates/kob-tests`, `touch_battery`):
01..04 exposure (UTXO, custody, activeFrom, interval; exactly R accepted, R - 1 refused), 02b a fresh custody hidden behind an
old token UTXO of another token, 02c / 02d behind an old input of this token's covenant id reading the evidence ask as
owner: a look-alike holder under another program / the genuine holder script pushed by a non-P2SH input, 05 slope, 06 side, 07 / 07b token, 08 another scale, 09 minTouch (one base unit below refused), 10 a cancel whose signature is
ground to read as n > 0, 11 / 11b refund / n = 0, 12..14 ev at the order, a token input, a P2PK input, 15 / 16 tk at a token
input the evidence ask does not own / another ask's custody (fresh real custody), 17 look-alike template, 18 non-P2SH redeem,
19 / 19b the price edge, 20 one fill arming two orders, 21 the order's own counterparty, 22 conditional / if-done fills, 23
update's own-token guard. In the KRON catalogs `I1`, `I7`, `I14`, `CB3`, `IA3`, `IA8` and `IA8c` remove the touch call, the
price rule or the own-token guard (the ids `I2`..`I4` and `IA8b` are not used).

## Usage

```
node tools/ablation/ablate.mjs [--suite kcc20-sell|kcc20-buy|kron-sell|kron-buy|pair|cond-pair|cond-pair-rpt|ifd-pair|curve-ask|all] [--only ID,ID]
     [--jobs N] [--exe-dir DIR] [--out DIR] [--dry-run] [--baseline] [--no-baseline] [--list] [--keep]
     [--release] [--timeout SEC]
```

| Option | Meaning |
|---|---|
| `--suite` | one suite, a comma list, or `all` (default) |
| `--only` | run only these mutations (`A1,C7` or `kron-sell:A1`) |
| `--jobs N` | parallel test processes, default 4 |
| `--exe-dir DIR` | use the newest `<bin>-<hash>[.exe]` in DIR (e.g. `target/debug/deps`). Without it the runner calls `cargo test -p kob-tests --test <bin> --no-run --message-format=json` (once per binary; add `--release` for release executables) and takes the reported executable. |
| `--out DIR` | scratch and result directory, default `<repo>/target/ablation` |
| `--dry-run` | apply and validate all edits, run nothing; the mutated sources are left in `--out` for inspection |
| `--baseline` | run each distinct (suite, test fn) once without mutation and require zero `ABLATION-PASS`, zero `ABLATION-POS-FAIL`, a clean exit, the full number of template sections, and a `NEGATIVE` line for every scenario id the catalog expects. Runs nothing else. |
| `--no-baseline` | skip the baseline that a normal run does first. A mutation whose test fn has a dirty baseline is reported `BASELINE-DIRTY` and not run. |
| `--list` | print ids, contract, test fn, expected scenarios and notes |
| `--keep` | keep the scratch directories of confirmed mutations (failed ones are always kept: mutated `.sil`, `edits.txt`, one `<testFn>.log` per run) |
| `--timeout SEC` | kill a test run after SEC seconds, default 1800 |

Examples:

```
node tools/ablation/ablate.mjs --list --suite kron-buy
node tools/ablation/ablate.mjs --dry-run --suite all --out /tmp/abl
node tools/ablation/ablate.mjs --suite kron-sell --only A1,C17 --jobs 2 --exe-dir target/debug/deps
node tools/ablation/ablate.mjs --baseline --suite all --exe-dir target/debug/deps
node tools/ablation/ablate.mjs --suite all --jobs 6            # full run, cargo builds the test executables
```

Exit codes: `0` everything as expected; `1` at least one mutation not confirmed, an edit error, a dirty baseline; `2`
usage error or executables not found.

## How a run works

1. Load the catalogs, apply `--suite` / `--only`.
2. For every mutation: copy the suite's `.sil` files to `<out>/<suite>/<id>/`, apply the edits to the mutated contract
   (and the `also` contracts). Every edit must match exactly once and must change the text, or the mutation is an
   `EDIT-ERROR` (never a silent no-op).
3. Locate the executables (`--exe-dir` or cargo).
4. Baseline runs (unless `--no-baseline`).
5. For every (mutation, test fn): run `<exe> --exact <test fn> --nocapture --test-threads=1` with `KOB_ABLATION=1
   KOB_ABLATION_SRC=<scratch>`, cwd = repo root, at most `--jobs` at a time.
6. Parse stdout per template section, decide the verdict, print one line per mutation, write `results.md` and
   `results.json` into `--out`, print `N/M confirmed`.

Scenario ids are matched by the first whitespace-delimited token of the scenario name (`NRP10 booked exit ...` is
`NRP10`), so a trailing space in a catalog id does not matter.

## Reading the results

Console line: `<STATUS> <suite>:<id> [<contract>] <expected ids> :: <flipped per template> (<seconds>)`.

| Status | Meaning |
|---|---|
| `CONFIRMED` | every expected scenario was accepted by all inputs in every template section |
| `HELD` | defence in depth: none of the listed scenarios flipped and all were reached (`NEGATIVE` line present) |
| `NOT-CONFIRMED` | reason follows: `still rejected` (another check also rejects it, or the edit removed the wrong thing), `not reached` (the test aborted first: panic, compile error of the mutated contract, wrong scenario id), `partial` (accepted, but not by all inputs, shown as `ID(F)`), or a wrong number of template sections. Defence-in-depth entries fail with `flipped ..., expected to stay rejected` |
| `EDIT-ERROR` | an anchor or pattern no longer matches the committed source exactly once, or the edit is a no-op: fix the catalog entry |
| `BASELINE-DIRTY` | the unmutated contracts already accept an attack (or the run is broken); the mutation was not run |

`results.md` has one table per suite: id, contract, check ablated, expected, flipped scenarios per template, status.
"Flipped" lists every scenario accepted in that run; scenarios beyond the expected ones are collateral (checks that
guard the same attack twice, or a check shared by several attacks) and are listed under the table. `(F)` marks a flip
that not all inputs accepted. Panics after the expected flips (for example a positive scenario that the weakened contract
now rejects) are noted in the status. In every suite these show up as `positive scenarios rejected: ...`.

## Adding a mutation

Append an object to the `mutations` array of the suite's catalog:

```js
{
  id: 'C7',                              // unique within the suite, no whitespace
  file: 'KobCondAskKron',                // contract mutated (name of the .sil without extension)
  test: T_STOP,                          // test fn ...
  expect: ['NK1'],                       // ... and the attack scenario ids that must flip
  // or several tests: run: { [T_A]: ['NA1'], [T_B]: ['NB1', 'NB2'] },
  note: 'keeper takes at most keeperTip',
  edits: [ del('        require(tx.outputs[selfOut].value >= tx.inputs[self].value - keeperTip);\n') ],
  // also: [{ file: 'KobIfdBidKron', edits: [ ... ] }],   // extra edits in other contracts (double removals)
  // hold: { [T_X]: ['NX9'] },                            // scenarios that must stay rejected (defence in depth)
  // inputOnly: ['NX3'],                                  // accepted by the attacked input, other inputs reject anyway
}
```

Edit ops (`lib/edits.mjs`; helpers `del`, `rep`, `rx`, `rxDel`, `fn` build the object forms):

| Op | Object form | Semantics |
|---|---|---|
| `del(s)` | `{ del: s }` | remove `s`; must occur exactly once |
| `rep(from, to)` | `{ replace: [from, to] }` | replace `from`; must occur exactly once |
| `rx(anchor, re, to)` | `{ regex: { anchor, pattern, to } }` | `anchor` must occur exactly once; the first match of `re` at or after it, before the next `entry` / `function` declaration, is replaced by `to` (string or `m => string`) |
| `rxDel(anchor, re)` | `{ regex: { anchor, pattern, to: '' } }` | same, deleting the match and its line break |
| `fn(label, f)` | `{ fn: f, label }` | callback `text => text`, for anything else; still checked for no-op |

Guidance: prefer the smallest edit that removes one check; write the anchor so that it is unique (`--dry-run` tells you);
pick `expect` ids from the scenario names in the test (`run_bad(... "NK1 ..." ...)`), list only the scenario that the
check is meant to catch (other flips are reported as collateral); when two independent checks bind the same thing, make
one entry per check listing the scenarios under `hold`, and one entry removing both (`also`, or two ops) with the flips
expected. `inputOnly` lists scenario ids for which `all_inputs_ok=false` is acceptable: the attack transaction is
rejected on another input by a different check (`KB-P3b` / `KI-P3b`: 5 token inputs, rejected by the token program on
input 1 whatever the order does), so the proof is that the order's own input (0) flips. Such flips show as `ID(F)`.
A mutation of a contract that a test function does not exercise cannot flip, and shows as `not reached` or
`still rejected`.

## Coverage (which checks have no mutation)

```
node tools/ablation/coverage.mjs [--suite kcc20-sell,...|all] [--file REGEX] [--summary] [--root REPO]
```

Lists, per mutated template, the `require` lines (the line holding a statement's `require(`) that no catalog mutation
deletes or changes. A line counts as covered when at least one mutation of the selected catalogs (its `edits`, or an
`also` part on that contract) changes that very line: the committed source and the mutated text are compared with an
exact LCS line diff, so a check that merely lies between two edits of a multi-edit mutation is not covered. Covered means
"some entry removes it", not "confirmed": run the entries with `ablate.mjs`. Contracts mutated by several catalogs collect
the mutations of all of them; commented-out lines are ignored. `--summary` prints the counts only; `--root` points at
another checkout's contracts (e.g. to measure an older catalog). Completion criterion of the catalogs: every line it lists
is documented in the catalog's header as a check without a witness attack (with the reason). Since the audit completion of
2026-10-13 it lists only such documented lines (2026-11-24: 46 lines over the nine catalogs, see RESULTS.md).

```
node tools/ablation/coverage.mjs --suite ... --results A/results.json,B/results.json [--program KCC20PublicMint]
```

With `--results`, only the mutations those `ablate.mjs` runs report as `CONFIRMED` or `HELD` count, so a covered line is a
confirmed one; with `--program`, only those whose verdict was seen on that token program (`programs` in `results.json`:
the program names printed with the flipped scenarios, or for a hold the rejected ones: the pair tag `<A>+<B>` of the pair
suites, `@<program>` of the KCC-20 KAS-kind suites). The completion criterion of a run on another program is that this
lists exactly the documented lines of the static check.

## Other KCC-20 programs (public-mint build, audit AUD-PM)

The KCC-20 KAS-kind suites run their default token (`Token::new()`, every test fn but the 8/8 touch batteries) on the
reference 3 / 3 program; `KOB_KCC20_PROGRAM=KCC20PublicMint` runs them on the published public-mint build instead (the pinned
template, 3 / 3), and `ablate.mjs` records the program in its report. The touch batteries also have permanent `_pm` twins
(`kob_v2_tests`, `kob_v2_buy_tests`), and every id a catalog expects on a `_3x3` twin is expected on the `_pm` twin too
(`lib/pm.mjs`). The pair suites run the public-mint build permanently, next to 8/8 and 3/3 (`pair_harness::mixed_pairs_pm`,
`KKPM`; `kob_pair_tests` now gates slots too). A full run on the public-mint build:

```
KOB_KCC20_PROGRAM=KCC20PublicMint node tools/ablation/ablate.mjs --suite kcc20-sell --exe-dir target/debug/deps --out target/ablation-pm-sell
KOB_KCC20_PROGRAM=KCC20PublicMint node tools/ablation/ablate.mjs --suite kcc20-buy  --exe-dir target/debug/deps --out target/ablation-pm-buy
node tools/ablation/ablate.mjs --suite pair,cond-pair,cond-pair-rpt,ifd-pair --exe-dir target/debug/deps --out target/ablation-pm-pair
node tools/ablation/coverage.mjs --suite kcc20-sell,kcc20-buy,pair,cond-pair,cond-pair-rpt,ifd-pair \
  --results target/ablation-pm-sell/results.json,target/ablation-pm-buy/results.json,target/ablation-pm-pair/results.json --program KCC20PublicMint
```

## KaspaRocket's program (10 / 10, reviewed 2026-10-27)

`KOB_KCC20_PROGRAM=KaspaRocketToken11458` runs the KAS-kind suites' default token on KaspaRocket's 10 / 10 build of the
public-mint actor (`kasparocket-token-11458`, the pinned template). Its slots are above the eight token inputs a KOB order
transaction carries, so the scenarios the 3 / 3 programs skip for slots run on it like on 8/8, and the stray-scan slots
beyond the third input are witnessed on it. The pair suites run it permanently (`pair_harness::mixed_pairs_kr`, `KKKR`), and
`kob_ifd_pair_tests` NIS8 / NIS9 refuse a ninth token input of it at the order. A full run (results: RESULTS.md):

```
KOB_KCC20_PROGRAM=KaspaRocketToken11458 node tools/ablation/ablate.mjs --suite kcc20-sell --exe-dir <exes> --out target/ablation-kr-sell
KOB_KCC20_PROGRAM=KaspaRocketToken11458 node tools/ablation/ablate.mjs --suite kcc20-buy  --exe-dir <exes> --out target/ablation-kr-buy
node tools/ablation/ablate.mjs --suite pair,cond-pair,cond-pair-rpt,ifd-pair --exe-dir <exes> --out target/ablation-kr-pair
node tools/ablation/coverage.mjs --suite kcc20-sell,kcc20-buy,pair,cond-pair,cond-pair-rpt,ifd-pair   --results target/ablation-kr-sell/results.json,target/ablation-kr-buy/results.json,target/ablation-kr-pair/results.json --program KaspaRocketToken11458
```

## Runtime

Debug-build executables, one machine, one suite per invocation with `--jobs 2`: 736 s (kcc20-sell), 1,165 s (kcc20-buy),
1,430 s (kron-sell) and 2,693 s (kron-buy) for the KAS-kind suites (2026-10-05/06). One test run takes 5 to 120 s (the KRON
tests run both templates); the `kron-buy` negative, lifecycle, touch and repeat-IFD suites are the slowest. Baseline of
everything: about 2.5 minutes with 6 jobs. The runs are CPU-bound and independent, so `--jobs` near the physical core count is
the right setting.

## Relation to the other ablation work

* **The project's own lifecycle review** ("36 of 36 ablations confirmed") is part of the `kcc20-sell` and `kcc20-buy`
  catalogs, run against scratch copies, with its two mutation controls: `M2` (auction `require(t >= newArmed)` in KobCondAsk,
  witness `NA3`; and in KobCondBid, witness `NB29`, in `kcc20-buy`: one entry per contract because the two live in different
  test binaries) and `M4` (`require(keeperTip >= 0)` in KobCondAsk, witness `NK2`). Scenario ids follow the current test names
  (`NRP*` / `NRPB*`).
* **KRON adapter ablations**: in `kron-sell` and `kron-buy`, the pin of the only token output is removed by an `rxDel` on the
  `validateOutputStateWithInputTemplate(...)` call after the `Pin the only token output` comment; `IA24a` and `IA24b` are the
  defence-in-depth pair (`hold`) with their measured scenario lists.
* **Argent router** (`crates/kob-tests/tests/argent/argent_router_tests.rs`, `router_ablation_*`): ablates the generated router
  source inside the test itself. Each ablation edits one entry and asserts that every needle occurs exactly once, so it
  cannot silently be a no-op. That in-test variant is kept as is; this tool covers only the contract-source ablations of
  the order suites.

Checks without a witness attack (no transaction becomes acceptable when the check is removed, e.g. `sb.length == 65`
before checkSig, `refundTip >= 0`) are not in the catalogs; each catalog lists them, with the reason, in its header, and
`coverage.mjs` shows that nothing else is left without a mutation.
