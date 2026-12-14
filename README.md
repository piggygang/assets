# assets.piggygang.net

The one origin for every Piggy file: art, per-token metadata JSON and collection JSON (decided in PIG-184, set up in PIG-190). The Vercel project `assets` in the PiggyGang team serves the domain from this repo's `vercel.json`. It stores nothing itself. It rewrites each request to the team's Blob store `rk2cjjujjgvqwsmy`, so `https://assets.piggygang.net/<path>` serves the blob stored at `<path>`.

## Layout

| URL path | File | Key |
| --- | --- | --- |
| `/<slug>/images/<key>.png` | art | the mint, or the art id for Piggy Gang |
| `/<slug>/json/<key>.json` | per-token metadata | the same key as the art |
| `/collections/<slug>.json` | collection metadata | |

The slugs are the indexer's: `piggy-sol-gang`, `piggy-girl-gang`, `pig-mud` and `piggy-gang`. Pig Mud's tokens all share one image, `/pig-mud/images/mud.png` (PIG-200).

## URL rules

- On-chain URIs and every URL inside the JSON (`image`, `properties.files[].uri`) use `https://assets.piggygang.net/…`, never a Blob or vendor host. That way the next storage move is a change to `vercel.json`, not to 17,000 tokens.
- `external_url` is `https://piggygang.net`.

## Serving

`vercel.json` is the whole deployment: there is no install and no build, and `public/` holds only `robots.txt`, so no file from this repo is served. Pushing `main` deploys it.

- One rewrite sends the folders above to the store. Any other path gets Vercel's 404, so blobs outside those folders (such as the old `piggy-girl-gang-images/`) can't be reached through the domain. A new top-level folder goes into the rewrite first: `cargo upload` refuses a slug the rewrite doesn't list.
- Every response carries `Access-Control-Allow-Origin: *`, so web apps can fetch the JSON and draw the art.
- It is a rewrite, not a redirect. A redirect response carries no CORS header, so browsers stop a cross-origin `fetch()` there. A redirect also costs a second request and gives every client the Blob URL (PIG-184).

## Caching

| What | `cache-control` |
| --- | --- |
| Images | `public, max-age=31536000` (a year) |
| JSON and collection JSON | `public, max-age=86400` (a day) |
| A missing file | `public, max-age=0, must-revalidate` |

- `cargo upload` sets each file's lifetime in the store, and the rewrite passes the store's header through. Don't put `Cache-Control` in `vercel.json`: in the PIG-184 test, a header set there was also put on 404s.
- Never replace an image under the same key, because browsers may keep the old one for a year. New art gets a new key.
- The domain's CDN keeps its own copy in front of the store. After replacing JSON, purge the `assets` project's CDN cache, or allow a day.

## Tools

The tools are one Rust program, `assets`, with a subcommand for each (`src/cmd/`). `.cargo/config.toml` names each subcommand as a cargo alias, so `cargo upload …` builds the program and runs `assets upload …`. The aliases build in release mode with `--locked`, so every run uses the dependencies in `Cargo.lock`. `rust-toolchain.toml` pins Rust 1.95.0, and rustup installs it on first use. `cargo test` runs the tests, as CI does.

## Uploading

```sh
cp .env.example .env.local    # then paste the store's BLOB_READ_WRITE_TOKEN
cargo upload <slug> --from <dir> --dry-run
cargo upload <slug> --from <dir>
cargo verify <slug>
```

- `<dir>` mirrors the store: `<dir>/<slug>/images/`, `<dir>/<slug>/json/` and `<dir>/collections/<slug>.json`. The PIG-217 backup has this layout, so its root works as `--from`. Use `--only images` while the JSON still needs rebuilding.
- `--only images|json|collection` picks the sets to upload and can be repeated. `--limit <n>` sends only the first n files, for a smoke test.
- A file is skipped when its manifest records the same sha256 and the store has a file of that size at its path. Everything else is uploaded, replacing what differs. Files in the store that aren't under `--from` are left alone.
- The manifests are saved as uploads land and on Ctrl-C, so a re-run continues where the last one stopped.
- `cargo verify <slug>` reads every file in the manifests back through the domain and checks its sha256, `content-type`, `cache-control` and CORS header. `--sample <n>` checks a random n per set instead.

## Manifests

`manifests/<slug>.images.sha256`, `manifests/<slug>.json.sha256` and `manifests/collections.sha256` record what the store holds. They use sha256sum's format with store paths, the same as the PIG-217 backup's manifests, so `diff` compares an upload with the backup and `shasum -a 256 -c` checks a local copy. `cargo upload` writes them. Commit them after each upload, and don't edit them by hand.

## Pointing the on-chain URIs here

Each NFT's metadata account names its JSON's URI, so moving a collection here means rewriting that URI on every live mint, signed by the update authority. The tools below plan, send, rehearse and check it; [docs/metadata-update-runbook.md](docs/metadata-update-runbook.md) is the procedure.

```sh
cargo uris <slug> --cluster mainnet-beta --authority <pubkey>             # plan
cargo send-uris runs/mainnet-beta/<slug>/send.json --keypair <file>       # send: the operator, on mainnet
cargo uris <slug> --cluster mainnet-beta --authority <pubkey> --check     # check
```

- `cargo uris` reads every mint in `manifests/<slug>.json.sha256` and its metadata account from the chain, and never signs. It sorts each mint into done, pending, burned, blocked or missing, and writes `runs/<cluster>/<slug>/send.json` (the pending mints, at most `--limit`, each with its URI now and its new one), `rollback-uris.json` (each mint's URI when a plan first listed it) and `plan.json`. `--owner <wallet>` keeps the mints a wallet holds, for the first small stage, and `--rollback` plans the way back from `rollback-uris.json`, for the whole record or the mints `--mints` lists. `--check` writes nothing and exits 1 while a live mint is pending; a blocked or missing mint exits 3.
- `cargo send-uris` sends a plan, one UpdateMetadataAccountV2 transaction per mint, which copies every field of the account but the URI byte for byte. It reads each account again before it signs: a mint already done or burned is skipped, and one that changed since the plan is refused. After the update it reads each account back, and anything changed besides the URI stops the run (exit 4). Each transaction goes into `sent.jsonl` beside the plan. Ctrl-C lets the transactions in flight finish, and running the plan again sends only what is left. Metaboss isn't used for the update: its UpdateV1 needs a master edition, and no Piggy Girl Gang mint has one.
- RPC URLs come from `MAINNET_RPC_URL` and `DEVNET_RPC_URL` in `.env.local`, else the public endpoints. `--cluster localnet` uses the validator `cargo localnet` starts, which costs no devnet SOL. That validator holds copies of real mainnet NFTs, with the update authority swapped for a local key. It is the only way to rehearse Piggy Girl Gang's accounts, since nothing mints that shape any more.
- A mainnet run's `rollback-uris.json` is committed with the run. Everything else under `runs/` and `.tools/` stays out of git.

### Rehearsing

The rehearsal mints NFTs shaped like each collection, the fixtures, and runs every check the runbook relies on against them. It needs the Solana CLI from Agave's installer (`solana`, `solana-keygen`, `solana-test-validator` and `spl-token`) and the pinned Metaboss, which mints the fixtures:

```sh
bash scripts/install-metaboss.sh   # builds the pinned Metaboss into .tools/bin/metaboss
```

On localnet the validator runs in the foreground, so use two terminals:

```sh
cargo localnet                       # terminal 1: a local validator holding copies of mainnet NFTs
cargo fixtures --cluster localnet    # terminal 2: the fixtures
cargo rehearse --cluster localnet    # terminal 2: every check the runbook relies on
```

On devnet, skip `cargo localnet` and run the same two commands with `--cluster devnet`. The fixtures' update authority, `.tools/devnet/keys/update-authority-keypair.json`, pays for them, about 0.02 SOL a fixture. If it holds too little, `cargo fixtures` says how much it needs and stops: send it devnet SOL and run it again. Devnet has no copies of mainnet NFTs, so the checks on Piggy Girl Gang's real accounts run only on localnet.

## Old Piggy Girl Gang paths

The store still holds `piggy-girl-gang-images/<mint>.png` and `piggy-girl-gang-json/<mint>.json`, and the domain doesn't serve them. They stay until PIG-207 points the on-chain URIs at this domain and the indexer, Explorer and the raffles fixtures stop using them.
