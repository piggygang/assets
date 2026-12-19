# Metadata update runbook

This runbook points every live Piggy SOL Gang, Piggy Girl Gang and Pig Mud NFT at its JSON on this domain, `https://assets.piggygang.net/<slug>/json/<mint>.json`. The mainnet runs are PIG-206, PIG-207 and PIG-208; PIG-204 rehearsed them on devnet. Piggy Gang is Metaplex Core and isn't covered here (PIG-192, PIG-209).

[Metaboss](https://github.com/samuelvanderwaal/metaboss) reads the chain and sends the updates. `pnpm uris` turns its snapshots into the files it sends, then checks what landed. Nothing else writes to the chain.

## Which Metaboss

| Collection | Live mints (2026-11-28) | Token standard | Sent by | Fee per update |
| --- | --- | --- | --- | --- |
| Piggy SOL Gang | 7,841 | NonFungible (7,825), unset (16) | 0.49.0, and 0.17.0 for the 16 | about 13,700 and 5,000 lamports |
| Piggy Girl Gang | 4,416 | unset, and no master edition | 0.17.0 | 5,000 lamports |
| Pig Mud | 1,995 | NonFungible | 0.49.0 | about 13,700 lamports |

`pnpm uris plan` picks the version for each mint from the token standard in its snapshot, and names each new-URIs file after the version that sends it. It refuses any other token standard.

The two versions send different instructions:

- **0.49.0 sends UpdateV1.** UpdateV1 writes a token standard on every update. On a mint without a master edition it fails with `IncorrectOwner`. On a mint whose token standard is unset but has an edition, it would set NonFungible.
- **0.17.0 sends the older UpdateMetadataAccountV2**, which changes only the URI. The last change to Piggy Girl Gang's URIs on mainnet used the same instruction: `127zbDtAE8N35KHHbF5MszMRiQj8LcA87dptJgEA4o7w`'s metadata account shows it on 2026-08-29.

Neither instruction resizes the metadata account, so no rent moves. `scripts/rehearse-localnet.sh` shows all this on a copy of a live Piggy Girl Gang account (Rehearsal, below).

## Before you start

- `bash scripts/install-metaboss.sh` installs both versions as `.tools/metaboss-0.49.0` and `.tools/metaboss-0.17.0`, each checked against its sha256. Call those paths, never a `metaboss` on PATH.
- Both rehearsals pass with those binaries: `bash scripts/rehearse-devnet.sh` and `bash scripts/rehearse-localnet.sh`.
- The collection's JSON is uploaded and `pnpm verify <slug>` passes. `pnpm uris plan` refuses a collection with an empty manifest; Piggy SOL Gang and Pig Mud aren't uploaded yet.
- `RPC` holds a paid mainnet endpoint. The public one is too slow and too rate-limited for thousands of reads.
- `KEY` holds the absolute path to the update authority's keypair, a file outside the repo. `solana-keygen pubkey "$KEY"` prints `7NsngNMtXJNdHgeK4znQDZ5xVzT2nkGoGRGhMWApejCV`. Put 0.6 SOL on it: all three collections cost about 0.5 SOL even at `--priority high` (Costs).
- `MINTS` is the indexer's mint list, `config/mainnet-beta/seeds/<slug>.mints.json`.
- `stage-1.json` lists the 10 team-owned mints for stage 1 as a JSON array. For Piggy SOL Gang, include one of the 16 with no token standard if the team holds one, so stage 1 runs both versions.

## Run a collection

The commands are for one collection. Each stage gets its own folder under `runs/`, which git ignores. 0.49.0 writes its cache file to the folder it runs in.

```sh
S=piggy-girl-gang
R=runs/mainnet/$S
T=$PWD/.tools
```

### 1. Snapshot, once

```sh
$T/metaboss-0.49.0 decode mint -L $MINTS --full -o $R/before -r $RPC
```

`before/` holds each mint's metadata as it was before the update:

- the plan reads from it the URIs to replace;
- the rollback files restore those URIs;
- `uris check` compares every other field against it.

Decode writes no file for a mint whose metadata account is closed or emptied by a burn, and none for a read that failed. The plan tells the two apart by the mint's supply. If the plan reports a live mint with no snapshot, decode again. Once anything is sent, never write to `before/` again.

### 2. Plan a stage

```sh
pnpm uris plan $S --mints $MINTS --before $R/before --rpc $RPC --out $R/stage-1 --only stage-1.json
```

The plan prints how many mints are live, burned (with their metadata left open or closed), already at their new URI, refused and to update, and the update authority. With `--limit`, it also prints how many of those the stage plans. If any mint is refused, it lists why, writes nothing and exits 3.

Otherwise it writes the stage folder, whole or not at all: a plan that fails part way leaves no folder to send from. `--out` must be a new folder. The plan won't write into one that exists, because a stage folder also collects that stage's decodes and Metaboss's cache file. The stage folder gets:

- `metaboss-0.49.0.json` and `metaboss-0.17.0.json`: the new-URIs files (`[{"mint_account", "new_uri"}]`), one for each version that has mints to send;
- `rollback/`: the same files, holding each mint's URI from `before/`;
- `mints.json`: the mints to decode after sending;
- `plan.json`: what `uris check` compares against.

Burned mints are reported and left out.

### 3. Send

Send each file the plan wrote, one at a time, with the version it's named after. Each command runs in its own subshell from the stage folder, where 0.49.0 keeps its cache file, so you can skip a version the plan wrote no file for. Start with 0.49.0's:

```sh
(cd $R/stage-1 && RUST_LOG=error $T/metaboss-0.49.0 update uri-all -k $KEY -r $RPC -u metaboss-0.49.0.json --rate-limit 5 --priority medium --retries 2)
```

Read what it printed before you send anything else, and stop if a stop condition holds (Stop conditions). Otherwise send 0.17.0's:

```sh
(cd $R/stage-1 && RUST_LOG=error RAYON_NUM_THREADS=4 $T/metaboss-0.17.0 update uri-all -k $KEY -r $RPC -u metaboss-0.17.0.json)
```

- **Both versions:**
  - Always set `RUST_LOG=error`. Both exit 0 even when updates fail, and 0.17.0 prints a failure only with it.
  - A mint that already has its new URI is skipped without a transaction, so sending a file again only sends what's missing.
  - **Let a run settle.** Its transactions can land until their blockhash expires, 150 blocks after it was fetched, and a slow cluster stretches that past any fixed wait. So when a run ends or you stop it, note `solana block-height --url $RPC`. Before you check, send again or roll back, wait until that command prints at least 200 more: 150 blocks, plus a margin.
- **0.49.0:**
  - `--rate-limit` is how many updates it starts per second (default 10). Each update makes several RPC requests, so 5 suits most paid plans. Lower it if the endpoint answers 429.
  - `--priority medium` pays 200,000 micro-lamports per compute unit, on a limit of 1.2 times the simulated units. That comes to about 8,700 lamports on top of the 5,000-lamport base fee.
  - If updates fail because they expired or weren't confirmed, let the run settle, then check (step 4). Once the check exits 1, send again with `--priority high`, five times that.
  - `--retries 2` tries a failed mint twice more in the same run, then writes it with its error to `mb-cache-update-uri-all.json`.
- **0.17.0:**
  - It has no rate, priority or retry options, and no cache file. It pays the 5,000-lamport base fee only.
  - It runs as many updates at once as the machine has cores; `RAYON_NUM_THREADS` sets fewer.

### 4. Check

```sh
$T/metaboss-0.49.0 decode mint -L $R/stage-1/mints.json --full -o $R/stage-1/after-1 -r $RPC
pnpm uris check $R/stage-1 --after $R/stage-1/after-1 --rpc $RPC
```

- **Exit 0:** every planned mint that is still live has its new URI, and nothing else changed.
- **Exit 1:** the check read every mint, and some don't have their new URI yet. Send the same files again, decode into a new folder (`after-2`) and check again.
- **Exit 5:** some live mints are missing from the decode, so the check can't tell what they hold. Decode again into a new folder and check again. Send nothing until a check reads every mint: a resend would overwrite whatever an unread mint holds, even a URI that should stop the run.
- **Exit 4:** stop; see Stop conditions.

A mint burned since the plan is reported as burned, not as missing.

### Stages

1. **Stage 1** (`--only stage-1.json --out $R/stage-1`): the 10 team-owned mints. After the check, look at each one on Solscan, Magic Eden, Tensor and in Phantom: image, name and the piggygang.net link. Go on only when all of them look right.
2. **Stage 2** (`--limit 100 --out $R/stage-2`): the first 100 mints by address.
3. **Stage 3** (`--out $R/all`, with no `--only` or `--limit`): every mint.

Metaboss sends one transaction per mint and has no batch size, so the stages are the batches. Every stage plans from the same `before/`. A later stage can list mints that an earlier one already updated, and Metaboss skips them.

## Stopping and resuming

- **Ctrl-C stops Metaboss at once**, because neither version handles it. Updates it already sent can still land until their blockhash expires. Let the run settle (step 3), then check (step 4).
- **To finish a stopped run, send the same new-URIs file again** once that check exits 1. 0.49.0's cache file can't resume a stopped run. It empties the file when a run starts and writes it only when a run ends with failures, so a stopped run leaves it empty.
- **Retry failures from the cache file.** When a 0.49.0 run ends with failures, its cache file lists them. Once a check exits 1, you can retry just those with `--cache-file mb-cache-update-uri-all.json -u metaboss-0.49.0.json`; the new-URIs file supplies their URIs. Each run tries a mint at most 1 + `--retries` times and then ends, so a mint that can't be updated stays in the cache file and is never retried forever. Sending the whole file again works too.
- **A mint burned after the plan:**
  - A Token Metadata burn (BurnV1, which marketplaces use) leaves a 1-byte metadata account, and an older burn closes it. Either way 0.49.0 fails the mint ("failed to decode metadata") and lists it in the cache file, and 0.17.0 logs the failure.
  - An SPL Token burn leaves the metadata account as it was, and both versions update it. That costs one fee and changes nothing anyone sees.
  - Either way, `uris check` reports the mint as burned since the plan.

## Costs

Measured on devnet (Rehearsal, below):

| Version | Fee per update | Compute units |
| --- | --- | --- |
| 0.49.0, `--priority medium` | about 13,700 lamports on average | about 34,000 to 37,500 |
| 0.17.0 | 5,000 lamports | 31,556; 33,685 on the copied Piggy Girl Gang account |

On mainnet, the 2026-08-29 UpdateMetadataAccountV2 on `127zbDtA…`'s metadata account used 30,490 compute units and paid 5,000 lamports. Each live mint takes one update. Reruns and burned mints cost nothing.

| Collection | Transactions | SOL at `medium` | SOL at `high` |
| --- | --- | --- | --- |
| Piggy SOL Gang | 7,841 | 0.107 | 0.380 |
| Piggy Girl Gang | 4,416 | 0.022 | 0.022 |
| Pig Mud | 1,995 | 0.027 | 0.097 |

## Stop conditions

Stop sending (Ctrl-C) and find the cause before anything else is sent when:

- `uris check` exits 4: a mint changed more than its URI, or has a URI that is neither its old one nor its new one;
- the whole-collection plan after the last stage finds a mint to update;
- the plan's update authority isn't `7NsngNMtXJNdHgeK4znQDZ5xVzT2nkGoGRGhMWApejCV`, or it refuses mints you expected it to plan;
- 0.49.0 fails a mint that isn't burned, above all with `IncorrectOwner`, which means a mint without a master edition went to the wrong version;
- 0.17.0 prints `ERROR` for a live mint;
- fees run above twice the estimate;
- a stage 1 mint doesn't look right on Solscan, Magic Eden, Tensor or Phantom.

## Rollback

A stage's `rollback/` files hold the URIs its mints had in `before/`, and a stage plans only its own mints. So roll back every stage you sent: `stage-1`, then `stage-2` and `all` if you sent them. Start only once the last forward run has settled (step 3), so that no update it sent can still land after the rollback. For each stage, first set `D` to its folder:

```sh
D=$R/stage-1   # then $R/stage-2 and $R/all
```

Then send its rollback files as in step 3, from that folder. Start with 0.49.0's:

```sh
(cd $D && RUST_LOG=error $T/metaboss-0.49.0 update uri-all -k $KEY -r $RPC -u rollback/metaboss-0.49.0.json --rate-limit 5 --priority medium --retries 2)
```

Read what it printed before you send anything else, and stop if a stop condition holds. Otherwise send 0.17.0's:

```sh
(cd $D && RUST_LOG=error RAYON_NUM_THREADS=4 $T/metaboss-0.17.0 update uri-all -k $KEY -r $RPC -u rollback/metaboss-0.17.0.json)
```

Let the run settle (step 3), then decode into a new folder and check with `--rollback`:

```sh
$T/metaboss-0.49.0 decode mint -L $D/mints.json --full -o $D/after-rollback -r $RPC
pnpm uris check $D --after $D/after-rollback --rpc $RPC --rollback
```

The exit status means what it does in step 4. Exit 0 for every stage means each mint has its old URI back and nothing else changed. A mint in more than one stage is sent back once; Metaboss skips it in the later stages.

A rollback helps only while the old URIs still serve, and the rollback check reads only the chain. So before you roll back, open a few of the old URIs from `rollback/` and the images they name:

- Piggy Girl Gang's old URIs point at its old JSON and images in this repo's store. They stay as long as a rollback may be needed (README, "Old Piggy Girl Gang paths").
- Piggy SOL Gang's and Pig Mud's old URIs are on hosts this repo doesn't control.

## After the last stage

Each stage's check covers only the mints that stage planned, and a mint that already had its new URI in `before/` is in none of them. So check the whole collection before the handoff: decode every mint again and plan from that decode.

```sh
$T/metaboss-0.49.0 decode mint -L $MINTS --full -o $R/final -r $RPC
pnpm uris plan $S --mints $MINTS --before $R/final --rpc $RPC --out $R/final-plan
```

The plan must end with `nothing to send: every live mint already has its new URI`. If it refuses a live mint because it has no snapshot, decode again into a new folder and plan again. If it finds a mint to update, stop and find out why (Stop conditions). Then:

- Ask Magic Eden and Tensor to refresh the collection's metadata, then spot-check a few items there and in Phantom.
- In the indexer:
  1. Remove the collection's `metadata_uri_template` from `config/mainnet-beta/collections.toml`.
  2. Run `indexer-admin seed`.
  3. Run `indexer-admin backfill --slug <slug> --check-images`. The backfill fetches a document again when its URI changed.

  The indexer's README ("DAS backfill") gives both forms of these commands, local (`cargo run -p indexer-admin -- …`) and on Railway.
- Attach the stage folders' check output and the final plan's output to the collection's issue.

## Rehearsal

Run both rehearsals with the pinned binaries before any mainnet update. Each one stops with `REHEARSAL FAILED` at the first check that doesn't hold.

### Devnet

`bash scripts/rehearse-devnet.sh` mints 20 NFTs per collection shape on devnet, with a devnet test key as update authority:

- Piggy SOL Gang and Pig Mud fixtures are NonFungible with a master edition.
- Piggy Girl Gang fixtures have no master edition.
- Each has its collection's symbol, its 500 seller fee basis points, and its creators: the collection's creator verified at 0%, and the update authority unverified at 100%.

Each fixture stands in for a Piggy Girl Gang mint, the one collection uploaded so far, so its new URI comes from that manifest.

The script then runs this runbook's steps against them. The results go to `runs/devnet/<time>/results.txt`. The run of 2026-12-17:

```text
devnet rehearsal 20261217T134937Z on https://api.devnet.solana.com, update authority DNQsUoxiduKTbFnjTfacgbMpTM6G7XDr3RCoYWn9Geki
Metaboss 0.49.0, Metaboss 0.17.0
60 fixtures cost 807415120 lamports
PSG plan: 18 live, 2 burned (1 with their metadata left open), 0 already at their new URI, 0 refused, 18 to update
PGG plan: 19 live, 1 burned (1 with their metadata left open), 0 already at their new URI, 0 refused, 19 to update
PMUD plan: 19 live, 1 burned (0 with their metadata left open), 0 already at their new URI, 0 refused, 19 to update
no new-URIs file lists a burned fixture
Piggy SOL Gang: stopped midway and settled 200 blocks, Metaboss's cache file empty; piggy-girl-gang: 18 planned: 2 at their new URI, 15 not yet, 1 burned since the plan, 0 missing from --after
Piggy SOL Gang: finished by the same file; the mint burned after planning tried 3 times, then left in the cache file; piggy-girl-gang: 18 planned: 17 at their new URI, 0 not yet, 1 burned since the plan, 0 missing from --after
Piggy SOL Gang: a retry from the cache file tried it 3 times again, then ended with it in the cache file
Piggy SOL Gang: sending again sent nothing, paid nothing, and the URIs stayed
Piggy Girl Gang: stopped midway and settled 200 blocks; piggy-girl-gang: 19 planned: 6 at their new URI, 12 not yet, 1 burned since the plan, 0 missing from --after
Piggy Girl Gang: finished by the same file; piggy-girl-gang: 19 planned: 18 at their new URI, 0 not yet, 1 burned since the plan, 0 missing from --after
Piggy Girl Gang: sending again sent nothing, paid nothing, and the URIs stayed
Pig Mud: three stages; piggy-girl-gang: 19 planned: 19 at their new URI, 0 not yet, 0 burned since the plan, 0 missing from --after
Metaboss 0.49.0 --priority medium: 19 updates cost 259212 lamports, 13642 each; the last: Fee: ◎0.000013188 Compute Units Consumed: 34416
Piggy Girl Gang: rolled back and forward again
Metaboss 0.17.0: 19 updates cost 95000 lamports, 5000 each; the last: Fee: ◎0.000005 Compute Units Consumed: 31556
Piggy SOL Gang: rolled back and forward again
all checks passed; the update authority has 506463204 lamports left
```

The devnet fixtures can't have Piggy Girl Gang's exact shape. The program no longer creates metadata without a token standard, so they get FungibleAsset, which 0.17.0 updates the same way.

### Local validator

`bash scripts/rehearse-localnet.sh` covers Piggy Girl Gang's exact shape. It runs mainnet's Token Metadata program on a local validator, with copies of a live Piggy Girl Gang mint (`127zbDtA…`) and its metadata account whose update authority is swapped for the test key. The run of 2026-12-17:

- The plan sends the mint with 0.17.0, because its token standard is unset (`null`).
- 0.49.0 (UpdateV1) fails with `IncorrectOwner` on both tries. Nothing changes and nothing is paid.
- 0.17.0 (UpdateMetadataAccountV2) changes only the URI. The account keeps its 607 bytes and 1,892,625 lamports. The update pays 5,000 lamports and uses 33,685 compute units.
- Sending again prints "URI is the same." and pays nothing.
- The rollback restores the old URI and changes nothing else.
