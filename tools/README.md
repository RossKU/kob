# Tools

| Tool | Role | Used by CI or build scripts | Documentation |
|---|---|---|---|
| `sil2argent` | Publishes the hand-written orders as an Argent app artifact and verifies it | Yes. `scripts/build-argent.sh` runs it. It is a workspace member and CI tests it | `src/main.rs`, [docs/argent/argent.md](../docs/argent/argent.md) |
| `argent-keyed` | Writes `contracts/argent/keyed/`: the Argent artifacts in the layout of current Argent | Yes. `scripts/build-argent.sh` runs it. It has its own lockfile and is not a workspace member | [docs/argent/argent.md](../docs/argent/argent.md), "The keyed layout" |
| `router-gen` | Writes `contracts/argent/kob_router.ag` from `router_head.ag` | Yes. `scripts/build-argent.sh` runs it, and `router_head.ag` is a pin file of `scripts/check-pins.mjs` | `gen-router.sh`, [docs/argent/argent.md](../docs/argent/argent.md) |
| `ablation` | Contract mutation runner. It shows which `require` rejects which attack | No, run by hand | [README](ablation/README.md), [RESULTS](ablation/RESULTS.md) |
| `soak` | Testnet-10 market simulator with executors, bots, a checker and reports | No, run by hand | [README](soak/README.md) |
| `wallet-gate` | Checks that browser wallets can sign covenant inputs. It carries a v1 `BidOrder`, which is not deployed | Yes. `scripts/check-wallet-gate.mjs` runs it, and `build-contracts.sh --check` runs that script. CI runs `npm audit` on it | [README](wallet-gate/README.md), [RESULTS](wallet-gate/RESULTS.md) |
| `kob-mcp` | MCP server: AI agents (Claude Desktop, Claude Code) read and trade through the `kob` CLI within local limits | Yes. CI runs its tests and `npm audit` on it | [README](kob-mcp/README.md), [TN10-RUN](kob-mcp/TN10-RUN.md) |
| `mm-bot` | Market maker for a dollar-stablecoin token on its KAS book. It quotes a bid and an ask ladder and drives the `kob` CLI | Yes. CI runs its tests. It has no npm dependencies | [README](mm-bot/README.md), [handover](../docs/releases/mm-bot-handover.md) |
| `fixtures` | `kob-cli-shapes.json`: the shapes of the `--json` documents that `mm-bot` and `kob-mcp` read from the `kob` CLI | Yes. A `kob-cli` test (`src/trade/tests_e2e.rs`) checks the CLI's output against it | - |
