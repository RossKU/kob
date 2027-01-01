# Starting an indexer after pruning

Experimental, opt-in database tools. Existing startup, trading and API behavior stay the same.
A node can confirm that a snapshot's cursor is on its selected chain and still readable. The
operator trusts a publisher for the history before it. **Only accept a publisher you would
trust with a database restore.** Anyone can mirror a signed release. A signature cannot
establish that every event was included.

## Prepare a release

Use a stopped, dedicated, full indexer copy with its [matching record log](../ops/indexer.md#8-backups).
Keep the original intact. Supply the same network, registry and listing rules used to build it.
Never publish an executor directory. Review the copy for private or custom data first. Use a
new archive-only key kept outside both directories. One example on Unix, in a private directory
with no existing key, is `(umask 077 && openssl rand 32 > archive.key)`. Keep it offline.

```sh
kobd db publish-history --network testnet-10 --data-dir ./stopped-copy \
  --signing-key ./archive.key --sequence 1 --out ./release-1
```

The writer lock holds across the SQLite backup and segment copy. The command refuses a lean
store, moderation rows, imports, gap operations, torn frames, skipped frames or dropped records.
An initial history marker is preserved. Between log checkpoints the database can have a newer
cursor. The last frame must match its recorded log position.

Replay recognizes the plain `KobBid` retired by `a163fa7` (hash prefix `3dbfad20`).
It verifies the original placement script and covenant ID. The four-argument fill uses
the old refund position `outputs - 1 - input`. Replay and archive checks require that
the revealed script matches the recorded outpoint. The order keeps its retired hash
and remains cancel-only. Other unsupported reveals still prevent publication.

For a network-connected publisher, add `--check-settled --rpc-url <node>` to
`publish-history`. Use a stopped copy old enough to meet `settle_depth_daa`. The
node must be synced, know the cursor above pruning and confirm it is on the
selected chain. The snapshot must still have that cursor. This reduces the risk of
a stale release. Bootstrap always checks chain membership again.

Optionally add `--verify-replay` to rebuild a temporary database before signing.
Allow space for a second database and SQLite sorts on a filesystem with hard links.
The check compares order terms, state, outputs, events, token holdings and captured
declaration identities in stable order. It excludes local row numbers, the block
window, pending preparations and supplemental proofs. A match does not establish
that all historical blocks were captured.

Files larger than 16 MiB are served as numbered parts, such as
`index.sqlite3.part-00000000`. The signed manifest commits to the BLAKE3 digest of
each part in order and to the digest and size of the reassembled file. Keep the
names and directory structure. Allow temporary space for the largest file to be
split. A reader retries a short or corrupt part across the configured mirrors,
up to two passes, without downloading earlier parts again. The partial download is
discarded if the command exits. Existing single-file releases are still readable.
Older readers reject a manifest with parts.

Publish only the resulting directory. Serve it as static files over HTTPS with Content-Length,
no redirects or transfer encoding. Peers can copy and serve those files independently. No
service starts automatically. Distribute the printed public key, first log start hash and
minimum sequence independently of the mirrors. Increase the sequence for every release.
The default lifetime is six hours, adjustable with `--lifetime` in seconds up to one day.
Keep all segments from the announced start on independent hosts and refresh the snapshot
before expiry or loss of overlap. Test restores regularly.

### Optional historical metadata

Add `--metadata-dir ./catalog` to `publish-history` to supply missing KCC-23 launch proofs.
The directory contains `inventory.json` and `proofs/<covenant_id>.json` in
[`kob-kcc23-proof/1` format](../spec/token-metadata.md). The inventory names the network
and the expected IDs from accepted transactions. Use lowercase hex and hash the exact file bytes.

```json
{
  "network": "mainnet",
  "proofs": [
    { "covenant_id": "<id>", "preparation_txid": "<txid>", "genesis_txid": "<txid>", "sha256": "<digest>" }
  ]
}
```

Check acceptance on the intended network before publication. A proof binds the declaration
to a covenant ID but cannot establish acceptance, network or complete coverage. The publisher
checks the inventory, recomputes all three IDs and adds missing proofs to the staged database
only. Limits are 4 MiB for the inventory, 1 MiB per proof and 64 MiB of input proofs in total.
The signed checkpoint counts supplemental proofs separately in `tokens.metadata`. Restore
rechecks them. A subsequent snapshot retains them. A record-log rebuild alone loses them.

The declaration endpoint and market views can use these proofs, including declared decimals.
Captured declarations take precedence. The supplement creates no holdings, orders, registrations
or lock records. It has no role in listing decisions. Check displayed scales against existing
orders before serving traffic. Keep the inventory for the next publication after a rebuild.

## Join

Choose a new directory under an existing private parent. Use up to 16 explicit peers.
A local release directory works in place of a URL. Use a trusted synced node.

```sh
kobd db bootstrap --network testnet-10 --data-dir ./new-index \
  --rpc-url ws://127.0.0.1:18210 --peer https://a.example/release-1 \
  --peer https://b.example/release-1 --trusted-key "$PUBLISHER" \
  --expected-start "$FIRST_START" --min-sequence 1
kobd --indexer --network testnet-10 --data-dir ./new-index --rpc-url ws://127.0.0.1:18210
```

The newest acceptable signed manifest selects the files. A failed file can come from another
peer if its size and digest match. The default transfer limit is 64 GiB of stored files
(`--max-bytes`). Allow additional space for SQLite work, verification and future indexing.
The default records directory is required. The command checks the node before and after the
transfer. If the cursor has fallen behind pruning, get a newer release. Start the ordinary
follower promptly after success. Keep traffic off the new index until it has caught up and
an independent comparison at the same settled block agrees on orders, custody, fills and
token facts. The signed receipt stays in `bootstrap.json`. It describes the initial snapshot.

## What history is covered?

A pruning-point start can report a complete book without having seen older launches. To build
the first archive, use accepted chain history from a node retaining the required blocks.
Run a separate fresh indexer with `--start <block-hash>` before the earliest relevant activity,
including token preparations. Preserve already existing orders and their custody. Never join
unrelated logs or rebase across an unread interval to claim coverage.

The manifest counts distinct KCC-20 IDs with observed holdings, even without orders, and
how many have declarations. All stored [KCC-23 proofs](../spec/token-metadata.md#4-reading-a-tokens-facts)
are reverified against both transaction IDs and their covenant ID. Some declarations are for
other kinds of covenant. Proof verification establishes binding. Chain acceptance, program
support and registry status are separate. Unrevealed states, unsupported programs, missing
historic blocks and preparations outside the capture window can still leave omissions.

The [restore test](../../crates/kobd/tests/recovery.rs) covers a preparation before pruning
with a genesis after restoration. The pending preparation lives only in SQLite. Replaying
the log over an older snapshot can miss it. The [archive tests](../../crates/kobd/src/index_cli/history/tests.rs)
exercise signed handoff, peer fallback and refusals.
