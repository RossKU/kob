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
store, a store that was ever pruned, moderation rows, imports, gap operations, torn frames, skipped
frames or dropped records. An index that saw an order template this build no longer reads can therefore
not be published, except for the bid below. An initial history marker is preserved. Between log checkpoints the database can have a newer
cursor. The last frame must match its recorded log position.

Replay recognizes the plain `KobBid` retired by `a163fa7` (hash prefix `3dbfad20`).
It verifies the original placement script and covenant ID. The order keeps its retired hash
and remains cancel-only. What such a replay cannot rebuild, and how to handle bids it leaves open,
is in [the operations manual](../ops/indexer.md), section 7.6.

For a network-connected publisher, add `--check-settled --rpc-url <node>` to
`publish-history`. Use a stopped copy old enough to meet `settle_depth_daa`. The
node must be synced, know the cursor above pruning and confirm it is on the
selected chain. The snapshot must still have that cursor. This reduces the risk of
a stale release. Bootstrap always checks chain membership again.

Optionally add `--verify-replay` to rebuild a temporary database before signing.
Allow space for a second database and SQLite sorts on a filesystem with hard links.
The check compares order terms, state, outputs, custody, events, pair fills, token holdings,
token sightings and captured declaration identities in stable order. It excludes local row
numbers, the block window with the terms kept for a reorg, pending preparations, supplemental
proofs and the KAS of a genesis output, which a migrated store may not know. It also excludes
whether an order is listed, which follows the rules, the registry and the supplemental proofs
of the time. A store that an earlier build wrote can differ although nothing is wrong with it,
because that build derived a field in another way or indexed a retired bid live. The error names
the table, the row and the column. Then rebuild the store with `kobd db replay` and publish
that one. A match does not establish that all historical blocks were captured. The sorts go to SQLite's temporary directory. Set `SQLITE_TMPDIR` when the
default one is small or in memory. The rebuilt copy is in `.kob-replay-*` next to the output
and is removed at the end. Delete it, and `.kob-stage-*`, after a command that was killed.

Files larger than 16 MiB are served as numbered parts, such as
`index.sqlite3.part-00000000`. The signed manifest commits to the BLAKE3 digest of
each part in order and to the digest and size of the reassembled file. Keep the
names and directory structure. Allow temporary space for the largest file to be
split. A reader gets a short or corrupt part from another mirror, without downloading
earlier parts again. It refuses a larger file without parts.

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
only. The genesis IDs in the inventory vouch for what the covenant IDs do not commit to, such as
what a creator lock holds. Limits are 4 MiB for the inventory, 1 MiB per proof and 64 MiB of input proofs in total.
The signed checkpoint counts supplemental proofs separately in `tokens.metadata`. Restore
rechecks them. A subsequent snapshot retains them. A record-log rebuild alone loses them.

These proofs count as those of [`kobd db fetch-declarations`](../ops/indexer.md#79-fetching-missing-declarations).
The declared decimals apply to the token views and to the listing, and the open orders of the staged
copy are listed anew by them. Captured declarations take precedence. The supplement creates no
holdings, orders, registrations or lock records. Keep the inventory for the next publication after
a rebuild.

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

The newest acceptable signed manifest selects the files. Every peer sends one file or part at a
time, and a part counts when its size and digest match. So up to 16 MiB for each peer are in
memory. When no part is left to begin with, a peer that is free is asked for one that another is
still sending. A slow or stalled peer does not hold up the others. Together the peers must send
256 KiB/s. One that is 30 seconds behind its share counts as silent, and so does one that needs for a
part 30 seconds more than the part takes at that share. It is asked again after pauses
of 5 seconds to two minutes. One that has no valid copy of three parts in a row is not asked again.

A peer sends the newest release that it has. Peers that have only an older one wait five minutes, or
until no peer has a valid copy of a part of the newest. Then they send that one at the same time. The
first release that is complete is used, never one below `--min-sequence`. So a slow peer that alone has
the newest release does not hold up the others. The command ends when no release can be completed, when
every peer with a valid copy was silent six times in a row, when this machine cannot store the files or
when the node does not answer. Start it again then.

The download goes to a directory of its release in `<data-dir>.partial`, which becomes the data
directory at the end. It stays after a failure or an interruption. The next run checks it against
the signed digests and asks for the rest only, also when no peer offers that release any more. An
older release that is fetched at the same time needs space next to it. On a full disk a release that
cannot be completed is removed, else the one with the most to come, as long as another is left.
Releases that expired are removed at the next start. Delete
`<data-dir>.partial` to start over. Before and after the transfer the command asks the node
for its state, two blocks and the next hashes of the selected chain from the cursor (up to 2,480,
about 170 KB). Each older release on offer adds one such check. Peers offer at most 16.

The default limit is 64 GiB of stored files for a release (`--max-bytes`). Set it to what the disk can hold. Allow additional space for SQLite work, verification and future indexing.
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

The [archive tests](../../crates/kobd/src/index_cli/history/tests.rs) cover a preparation before
pruning with a genesis after the restore, the signed handoff, peer fallback, an interrupted
download and the refusals. A pending preparation lives only in SQLite. Replaying the log over an
older snapshot can miss it.
