# Runbook: pointing a collection's on-chain URIs at assets.piggygang.net

This is how a collection's live NFTs get their metadata URI moved to `https://assets.piggygang.net/<slug>/json/<mint>.json`, one collection at a time: Piggy SOL Gang (PIG-206), Piggy Girl Gang (PIG-207) and Pig Mud (PIG-208). PIG-204 rehearsed it. An operator runs it, holding the update authority's key, with a checker beside them.

## What changes, and what doesn't

One field changes on each live NFT: the `uri` in its Token Metadata account. `cargo send-uris` sends Token Metadata's `UpdateMetadataAccountV2`, one transaction per mint, signed by the update authority `7NsngNMtXJNdHgeK4znQDZ5xVzT2nkGoGRGhMWApejCV`. The instruction copies everything else from the account as it stands: name, symbol, royalty, creators with their verified flags, collection and uses. The program leaves the primary-sale flag, mutability, edition nonce and token standard alone. After each update the sender reads the account back. If any byte but the URI changed, it stops the run (exit 4). The account keeps its 607 bytes, so no rent moves.

Metaboss is not used for the update. Its `update uri-all` sends `UpdateV1`, which needs a master edition, and no Piggy Girl Gang mint has one. Without the edition account, `UpdateV1` sets their token standard to FungibleAsset, and marketplaces stop treating them as NFTs. Metaboss only mints the rehearsal's fixtures.

## What the rehearsal showed

The rehearsal ran on localnet on 2026-12-05, first on the tools in Node (`pnpm rehearse --cluster localnet`), then again after their port to Rust (`cargo rehearse --cluster localnet`). The validator ran mainnet's Token Metadata program, cloned from mainnet, holding:

- 60 fixtures, 20 shaped like each collection;
- 16 copies of real mainnet NFTs, the update authority swapped for a local key.

The copies cover every account shape on mainnet:

- Piggy Girl Gang's mints have no master edition and no token standard.
- Piggy SOL Gang's and Pig Mud's are NonFungible with a master edition.
- 16 Piggy SOL Gang mints, the ones that were on shdw-drive, have a master edition and no token standard.

Every check passed, on both:

- **Burns.** A mint burned before the plan is left out of it. One burned after the plan is reported and gets no transaction.
- **Changed since the plan.** A mint whose URI changed after the plan is refused, with no transaction, and the next plan takes it up from its new URI.
- **Stage 1.** `--owner` with `--limit 10` plans the team wallet's ten mints and nothing else.
- **Interruptions.** Ctrl-C part-way sees in-flight transactions through and exits 130. A run killed outright leaves some open in the journal, and the next run waits for those to land or expire before it sends. Across the three runs each mint was updated by exactly one transaction.
- **Dropped transactions.** An RPC that dropped 7 of 20 sends while reporting them sent: they expired, the next round sent them again, and all 20 updated with 27 transactions.
- **Reruns.** Sending each collection's first plan again sends nothing.
- **Rollback.** One mint went back to the URI in `rollback-uris.json` and forward again. Rolling back the copies left every account byte for byte as mainnet has it.
- **Acceptance.** `cargo uris --check` passes for all three: each live mint's on-chain URI is its manifest URI.
- **Byte for byte.** Each copy's update changed only the URI and kept its token standard.

On the Rust tools and a fresh validator, 100 transactions were sent and 93 landed, one per update; the other 7 were the dropped ones, which expired and cost nothing. Each update used 30,749–34,119 compute units, the same range as on Node, and the sender asks for 45,000. The fee at priority 0 was 5,000 lamports, the base fee for one signature. A second run on the same validator first put back the 58 fixtures the first had left at new URIs, then passed every check again.

One more update on a copy, at priority 200,000, paid exactly 14,000 lamports and used 33,814 compute units, on either version of the tools. The fee was the only balance that moved: the metadata account's lamports stayed the same.

The devnet rehearsal hasn't run yet: the devnet wallet `9EBVBG2qBrZe95EWzA2rBxXghPUeDBB7pKwSYiYcabMA` has no SOL. Its results go in the [Results](#results) table.

## Numbers

The live counts below come from the authority check of 2026-11-28 and were re-read on 2026-12-05. Burns lower them, so the plan on the day is the count that matters. Each live mint takes one transaction. A transaction that expires costs nothing and is sent again. One that fails on chain costs its fee.

A transaction pays 5,000 lamports plus the priority fee, which is the priority (in micro-lamports per compute unit) × the 45,000 units asked for ÷ 10⁶.

| priority | per update | Piggy SOL Gang (7,841) | Piggy Girl Gang (4,416) | Pig Mud (1,995) | all 14,252 |
|---:|---:|---:|---:|---:|---:|
| 0 | 5,000 lamports | 0.0392 SOL | 0.0221 SOL | 0.0100 SOL | 0.0713 SOL |
| 20,000 | 5,900 | 0.0463 | 0.0261 | 0.0118 | 0.0841 |
| **200,000** | **14,000** | **0.1098** | **0.0618** | **0.0279** | **0.1995** |
| 1,000,000 | 50,000 | 0.3921 | 0.2208 | 0.0998 | 0.7126 |

This runbook sends at 200,000. The fee is small at any of these priorities, and a priority fee helps a transaction land when the network is busy.

**Time.** These are estimates from the send rate, not measured on mainnet. Each chunk of 50 is sent at `--rate` a second, then waits a few seconds to confirm.

| `--rate` | Piggy SOL Gang | Piggy Girl Gang | Pig Mud |
|---:|---:|---:|---:|
| 5 (the default) | 35 min | 20 min | 10 min |
| 10 | 21 min | 12 min | 5 min |

Each batch also takes about a minute to plan. A chunk with an expired transaction waits up to about 90 seconds more, for the chain to pass the transaction's last valid block.

## Before the first collection

- **Gates.** Before the first collection, the devnet rehearsal must pass, with its row filled in under [Results](#results), and this runbook must be reviewed (PIG-204). The devnet rehearsal is still pending.
- **The collection's files.**
  - The JSON and images are uploaded, and `cargo verify <slug>` passes in full, without `--sample`.
  - The JSON must sit at `<slug>/json/<mint>.json`. The planner reads each manifest key as a mint address, so a key that isn't one shows up as missing.
- **RPC.** Use a paid mainnet endpoint, set as `MAINNET_RPC_URL` in `.env.local`. The public RPC throttles `sendTransaction` and drops more. `--rate` must stay within what the plan allows for `sendTransaction`. The run makes a little more than `--rate` requests a second in all.
- **The key.**
  - Use the update authority's keypair file: the JSON array of 64 bytes that `solana-keygen` writes. `send-uris` cannot sign with a hardware wallet.
  - Keep the file outside the repo, `chmod 600`.
  - `send-uris` refuses any key that isn't the plan's authority.
- **SOL.** The update authority pays the fees. It should hold 1 SOL: at 1,000,000, one landing for every mint of all three collections costs 0.7126 SOL. A retry costs nothing unless its transaction lands: one that expires, or that the RPC refuses before it lands, pays no fee. Only a transaction that lands and fails on chain is paid for and then sent again. `send-uris` refuses to start a run unless the balance covers one landing for each of its mints, plus 20%.
- **Two people.**
  - The operator runs the commands and holds the key.
  - The checker reads each plan before it is sent, and checks stage 1 on an explorer, the marketplaces and the indexer.
- **A team wallet** holding at least 10 of the collection's NFTs, for stage 1.
- **Tools.** Rust through rustup: `rust-toolchain.toml` pins the version, and rustup installs it on first use. Run `cargo build --locked --release` in this repo beforehand, so the first command of the day doesn't wait for a build. No Solana CLI is needed for the update.

## Per collection

```sh
SLUG=piggy-girl-gang                    # or piggy-sol-gang, pig-mud
UA=7NsngNMtXJNdHgeK4znQDZ5xVzT2nkGoGRGhMWApejCV
KEY=/secure/path/update-authority.json  # chmod 600, outside the repo
TEAM=<team wallet holding 10 or more of $SLUG>
RUN=runs/mainnet-beta/$SLUG
```

Run one `send-uris` at a time per collection. Don't edit `send.json` by hand: plan again instead. Every plan reads the whole collection again, and every send reads each account again before it signs.

Nothing else may change the collection's metadata from its first plan until its check passes: no second `send-uris`, and no other tool or person using the update authority. Each update copies every field but the URI from the account as the sender read it just before signing, and writes them all back. An edit that lands in between would be undone, and the read-back wouldn't catch it, because it compares with that same read.

### 1. Preflight

```sh
cargo verify $SLUG
cargo uris $SLUG --cluster mainnet-beta --authority $UA --check
```

In the indexer repo (the public RPC serves every call it makes):

```sh
python3 -I authority-check/authority.py check --cluster mainnet-beta --rpc https://api.mainnet-beta.solana.com --expect-unchanged
```

Go on only if all of these hold:

- `verify` exits 0.
- `uris --check` exits 1, which means mints are pending, and prints `0 blocked, 0 missing`.
- `done + pending` equals the live count the authority check prints for the collection. If it is lower, some live mints have no JSON in the manifest and would never be updated.
- The authority check exits 0.

### 2. Stage 1: ten team-owned NFTs

```sh
cargo uris $SLUG --cluster mainnet-beta --authority $UA --owner $TEAM --limit 10
cargo send-uris $RUN/send.json --keypair $KEY --priority 200000
```

Before typing `yes`, the checker opens `$RUN/send.json`. It should hold 10 updates, each going from the mint's URI now to `https://assets.piggygang.net/$SLUG/json/<that mint>.json`. The send should end with `10 updated … 10 transactions sent, 10 paid for, 0.000140 SOL` and exit 0.

Then the checker looks at those ten:

- **On an explorer** (Solana Explorer or Solscan), for two of them: the transaction is one `UpdateMetadataAccountV2` signed by the update authority. The metadata shows the new URI with the same name, symbol, royalty and verified creators.
- **On Magic Eden and Tensor**, for each of the ten, after the item page's refresh-metadata button: the image, name and traits render from the new JSON.

Then test a rollback on one of the ten. This is PIG-25's check, and it costs two transactions, 0.000028 SOL.

```sh
echo '["<one of the ten mints>"]' > $RUN/one.json
cargo uris $SLUG --cluster mainnet-beta --authority $UA --rollback --mints $RUN/one.json
cargo send-uris $RUN/send.json --keypair $KEY --priority 200000   # the old URI is back: check on the explorer
cargo uris $SLUG --cluster mainnet-beta --authority $UA --mints $RUN/one.json
cargo send-uris $RUN/send.json --keypair $KEY --priority 200000   # forward again
```

Record both runs' summary lines in [Results](#results). If anything in stage 1 looks wrong, stop: see [Stop conditions](#stop-conditions).

### 3. The rest, in batches

First a batch of 100:

```sh
cargo uris $SLUG --cluster mainnet-beta --authority $UA --limit 100
cargo send-uris $RUN/send.json --keypair $KEY --priority 200000
```

Then batches of 1,000, until the plan says `0 pending`:

```sh
cargo uris $SLUG --cluster mainnet-beta --authority $UA --limit 1000
cargo send-uris $RUN/send.json --keypair $KEY --priority 200000
```

- **Between batches.**
  - Read the summary line. On exit 0, the checker opens two random updated mints on a marketplace.
  - Plan again right before each send. The plan records each mint's URI now, and the send refuses any mint that has moved since.
- **`--rate`.** Start at the default, 5. After a batch of 1,000 with fewer than 20 to retry, it may go to 10.
- **`--retries`.** The default, 2 more rounds, is enough while transactions land.
- **Not landing.** If a round prints more than a tenth of its mints `to retry`, send the next batch at `--priority 1000000`.
- **Resuming.** After Ctrl-C (exit 130), a crash, a lost terminal or exit 1, plan again and send again. A run that was killed first waits out what it left open (`waiting for N transactions an earlier run left open`), so nothing is sent twice. It then checks each of those that landed byte for byte, as the killed run would have, and stops (exit 4) before sending anything if one changed more than the URI. A STOP stays in the journal: every forward plan from `$RUN` stops the same way until that mint's rollback has landed and checked clean, so a run killed before it could print STOP can't be resumed past it. A rollback plan still goes out. If that mint has been burned since, no rollback can reach it: once you know why its update changed more than the URI, send the forward plan with `--release <mint>`. It checks on chain that the mint is burned, records the release in the journal and sends.
  - The first Ctrl-C stops sending and waits for the transactions in flight.
  - A second Ctrl-C quits at once.
- **The journal.** Keep `$RUN/sent.jsonl` until the collection passes its check: it is how the next run knows what the last one left open.

### 4. Check and record

```sh
cargo uris $SLUG --cluster mainnet-beta --authority $UA --check
```

This is the acceptance check: every live mint's on-chain URI equals its manifest URI. It must exit 0 and print `every live mint points at https://assets.piggygang.net`.

- Commit `$RUN/rollback-uris.json` with the collection's issue. It holds every URI the run overwrote and is data of record; never edit it by hand. Everything else under `runs/` stays out of git.
- Fill in [Results](#results). The transactions and SOL are the sums of each run's summary line.

### 5. Refresh the indexer and the marketplaces

**The indexer** (piggygang/indexer):

1. Check that DAS serves the new URI. For three updated mints, Helius `getAsset` should return `content.json_uri` equal to the new URI.
2. Piggy SOL Gang and Piggy Girl Gang: remove `metadata_uri_template` from the collection's entry in `config/mainnet-beta/collections.toml` and merge. The config ships in the admin image. Without the template, the indexer reads the on-chain URI. Pig Mud has no template: its backfill has had no document to store until now.
3. Apply the registry, then refill the collection:

   ```sh
   railway ssh --service admin --environment production -- indexer-admin seed --config /app/config/mainnet-beta/collections.toml --dry-run
   railway ssh --service admin --environment production -- indexer-admin seed --config /app/config/mainnet-beta/collections.toml
   railway ssh --service admin --environment production -- indexer-admin backfill --slug $SLUG --check-images
   ```

   The backfill fetches each document again, because the URI it reads now differs from the `metadata_source_uri` recorded with the document. `--check-images` checks that each image answers.
4. Spot-check `https://api.indexer.piggygang.net/v1/nfts/<mint>` for a few mints: the name, traits and image come from assets.piggygang.net.

**The marketplaces** (Magic Eden and Tensor):

1. Each marketplace caches the JSON, and may pick the new URI up from the chain on its own. Once the collection's check passes, ask each one for a collection-wide metadata refresh, through its creator support.
2. On each marketplace, check five random mints and the stage-1 ten. The per-item refresh button fixes one that lags.

## Stop conditions

Stop means: no more sends for this collection until the cause is understood. Then plan again from scratch.

| what you see | what it means | do |
|---|---|---|
| `cargo verify` fails | a file the URIs will point at isn't served as uploaded | fix the upload first |
| the authority check exits 1 or 2 | who can sign has changed, or it could not be checked | stop |
| `cargo uris` exits 3 | a mint is blocked or missing. Blocked: another authority, immutable, programmable, or changed since the plan. Missing: not a mint | stop; it prints up to ten of them with the reason. A plan without `--check` lists every one in `$RUN/plan.json`. After a `--check`, which writes nothing, plan again without it for the full list, and don't send that plan |
| `send-uris` exits 4 (`STOP`) | an update changed more than the URI | stop every collection; roll that mint back; find out why. Forward plans from that `$RUN` stop with exit 4 until the rollback has landed, or, for a mint burned since, until a send with `--release <mint>` |
| `send-uris` exits 3 | mints refused, changed since the plan | plan again; if that exits 3, stop |
| `send-uris` exits 1 twice for the same mints | transactions aren't landing | stop; check the RPC and the reasons it printed |
| more than a tenth `to retry` at `--priority 1000000` | the RPC or the network is dropping them | stop; change RPC or wait |
| anything wrong in stage 1 (explorer, marketplace, JSON) | — | stop; fix forward (see [Rollback](#rollback)); roll the ten back only if the domain itself fails, with a rollback without `--mints`: after stage 1 the record holds only those ten |
| `send-uris` exits 2 on the balance | the update authority is low on SOL | top it up, then plan and send again |

## Rollback

Every mint a plan ever listed is in `$RUN/rollback-uris.json`, with the URI it had when a plan first listed it. While nothing else writes the collection's metadata (see [Per collection](#per-collection)), that is the URI its first update overwrote. A mint refused as changed since the plan, then planned again, keeps its first URI: the record is the collection as it was before the run. Each `sent` entry in `$RUN/sent.jsonl` also keeps, as `before`, the account the sender read just before signing that update. To put some or all of them back:

```sh
cargo uris $SLUG --cluster mainnet-beta --authority $UA --rollback [--mints <file with a JSON array of mints>]
cargo send-uris $RUN/send.json --keypair $KEY --priority 200000
cargo uris $SLUG --cluster mainnet-beta --authority $UA --rollback --check [the same --mints]   # exits 0: every live mint is back at its recorded URI
```

- **What it plans.** A rollback plans only mints now at their manifest URI. One at any other URI is blocked, not overwritten.
- **Which mints.** The whole record, or a fixed list with `--mints`. `--rollback` refuses `--owner`: what a wallet holds can change between the plan and the check, and the check would then pass without a mint that left the wallet.
- **If the check exits 1,** plan and send the rollback again. An update that a killed run left in flight can land after the rollback was planned, and the plan left that mint out because it was still at its old URI.
- **Files.** It rewrites `send.json` and `plan.json`, and leaves the record as it is.
- **Cost.** It costs what the update did.

Know what you'd be rolling back to:

| collection | URIs before the update | |
|---|---|---|
| Piggy Girl Gang | the store's public Vercel Blob URLs, `rk2cjjujjgvqwsmy.public.blob.vercel-storage.com/piggy-girl-gang-json/<mint>.json` | served while the store keeps `piggy-girl-gang-json/`: keep it until rolling back is off the table |
| Piggy SOL Gang | mostly `pub-b1a45763f0a64d8fa271f66f5514a561.r2.dev/old/metadata/<mint>.json`; the 16 former shdw-drive mints `shdw-drive.genesysgo.net/…/<n>.json` | r2.dev answered on 2026-12-05, but the team doesn't control it; shdw-drive is dead |
| Pig Mud | `shdw-drive.genesysgo.net/…/<n>.json` | dead |

So prefer fixing forward. When the JSON is wrong, upload the corrected JSON under the same key and purge the `assets` project's CDN cache: no transaction is needed. Roll back only when the domain itself fails and won't be fixed soon.

## Results

Fill in one row per run. Take the counts and SOL from `send-uris`' summary line.

| date | collection | stage | priority | rate | updated | sent | paid for | SOL | time | notes |
|---|---|---|---:|---:|---:|---:|---:|---:|---|---|
| 2026-12-05 | localnet, all three | the rehearsal, Node tools | 0 | 5 | 117 | 124 | 117 | 0.000585 | | fixtures and mainnet copies; 7 dropped by the test RPC, sent again; 30,749–34,119 compute units |
| 2026-12-05 | localnet, one copy | a check at priority 200,000, Node tools | 200,000 | 5 | 1 | 1 | 1 | 0.000014 | | 33,814 compute units; no balance but the fee payer's moved |
| 2026-12-05 | localnet, all three | the rehearsal, Rust tools | 0 | 5 | 93 | 100 | 93 | 0.000465 | | a fresh validator; 7 dropped by the test RPC, sent again; 30,749–34,119 compute units |
| 2026-12-05 | localnet, all three | the rehearsal again, same validator, Rust tools | 0 | 5 | 149 | 156 | 149 | 0.000745 | | put back the 58 fixtures the run before left at new URIs, then as above |
| 2026-12-05 | localnet, one copy | a check at priority 200,000, Rust tools | 200,000 | 5 | 1 | 1 | 1 | 0.000014 | | 33,814 compute units; no balance but the fee payer's moved |
| | devnet, all three | the rehearsal | | | | | | | | waiting on devnet SOL |
| | | | | | | | | | | |
