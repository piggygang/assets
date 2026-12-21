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

- One rewrite sends the folders above to the store. Any other path gets Vercel's 404, so blobs outside those folders (such as the old `piggy-girl-gang-images/`) can't be reached through the domain. A new top-level folder goes into the rewrite first: `pnpm upload` refuses a slug the rewrite doesn't list.
- Every response carries `Access-Control-Allow-Origin: *`, so web apps can fetch the JSON and draw the art.
- It is a rewrite, not a redirect. A redirect response carries no CORS header, so browsers stop a cross-origin `fetch()` there. A redirect also costs a second request and gives every client the Blob URL (PIG-184).

## Caching

| What | `cache-control` |
| --- | --- |
| Images | `public, max-age=31536000` (a year) |
| JSON and collection JSON | `public, max-age=86400` (a day) |
| A missing file | `public, max-age=0, must-revalidate` |

- `pnpm upload` sets each file's lifetime in the store, and the rewrite passes the store's header through. Don't put `Cache-Control` in `vercel.json`: in the PIG-184 test, a header set there was also put on 404s.
- Never replace an image under the same key, because browsers may keep the old one for a year. New art gets a new key.
- The domain's CDN keeps its own copy in front of the store. After replacing JSON, purge the `assets` project's CDN cache, or allow a day.

## Uploading

```sh
pnpm install
cp .env.example .env.local    # then paste the store's BLOB_READ_WRITE_TOKEN
pnpm upload <slug> --from <dir> --dry-run
pnpm upload <slug> --from <dir>
pnpm verify <slug>
```

- `<dir>` mirrors the store: `<dir>/<slug>/images/`, `<dir>/<slug>/json/` and `<dir>/collections/<slug>.json`. The PIG-217 backup has this layout, so its root works as `--from`. Its JSON still has the old links: upload that set with `--only images`, and build the JSON first (Building the JSON).
- `--only images|json|collection` picks the sets to upload and can be repeated. `--limit <n>` sends only the first n files, for a smoke test.
- A file is skipped when its manifest records the same sha256 and the store has a file of that size at its path. Everything else is uploaded, replacing what differs. Files in the store that aren't under `--from` are left alone.
- Images go first, and the JSON follows only once every image of the run is up. JSON that links an image on this domain is refused when the manifests don't list that image and the run doesn't send it.
- The manifests are saved as uploads land and on Ctrl-C, so a re-run continues where the last one stopped.
- `pnpm verify <slug>` reads every file in the manifests back through the domain and checks its sha256, `content-type`, `cache-control` and CORS header. `--sample <n>` checks a random n per set instead.

## Building the JSON

`pnpm build-json` rebuilds a collection's JSON with its links on our domains, from the PIG-217 backup or any copy laid out like the store (PIG-191).

```sh
pnpm build-json <slug> --from <dir>                     # a dry run: checks every file and prints what would change
pnpm build-json <slug> --from <dir> --out runs/json
pnpm upload <slug> --from runs/json --only json --dry-run
```

- It changes `external_url`, `image`, `properties.files[].uri` and any `piggygang.xyz` in `description`, and leaves every other byte as it was. A source that isn't in `JSON.stringify`'s two-space format is refused, because writing it back would change more.
- An image moves to the folder of the collection its old host held, under the same file name. Each Piggy Gang file also links the Piggy SOL Gang art it was made from, so `/piggy-gang/json/` needs `/piggy-sol-gang/images/` uploaded too. The build says how many linked images `manifests/` doesn't list yet.
- Every built file must link its own image, link nothing outside our domains and pass the checks for the Metaplex JSON standard. If one doesn't, the build lists why, writes nothing and exits 1.
- `<out>/<slug>/` gets `json/`, `json.sha256` (what the build checked) and `report.json` (each file's changes, old value and new). `<out>/<slug>/` must not exist yet.
- `pnpm upload` refuses JSON that no longer matches the `json.sha256` beside it: a file changed, added or removed since the build. Build it again into a new folder.

### Pig Mud

Pig Mud's old hosts are dead, so there is no JSON to rebuild. `pnpm build-pig-mud` generates it from what DAS has for each mint (PIG-200).

```sh
I=../indexer/config/mainnet-beta/seeds/pig-mud.mints.json    # the indexer's mint list
RPC=https://api.mainnet-beta.solana.com
pnpm build-pig-mud --mints $I --rpc $RPC                      # a dry run
pnpm build-pig-mud --mints $I --rpc $RPC --out runs/pig-mud
mkdir runs/pig-mud/pig-mud/images && cp <mud.png> runs/pig-mud/pig-mud/images/mud.png
pnpm upload pig-mud --from runs/pig-mud --dry-run
```

- The RPC has to serve the DAS methods `getAsset` and `getAssetBatch`. The public endpoint did on 2026-12-21. If it stops, use a provider's.
- The name, symbol, creators and royalty are the chain's. The image, the links and the description are the same for every Pig Mud, and `attributes` is empty: the old JSON's only trait repeated the name.
- Every listed mint gets a file, burned ones too. A mint DAS doesn't have, one that isn't a Pig Mud or a name used twice stops the build: it lists why, writes nothing and exits 1.
- `mud.png` is the original art, 1600×1600, sha256 `50ebf5dc43ca86b3fbb2110bba0091ba2e86428667e35f8b77483f9eb8c10fcc`. The team archive's copy is byte for byte what the old host served ([Wayback Machine, 2024-03-04](https://web.archive.org/web/20240304171750/https://shdw-drive.genesysgo.net/4BmrpDTtePAebAUXpZSdR2KCM6ziU6eL1wQZa2US8wKx/mud.png)).

## Manifests

`manifests/<slug>.images.sha256`, `manifests/<slug>.json.sha256` and `manifests/collections.sha256` record what the store holds. They use sha256sum's format with store paths, the same as the PIG-217 backup's manifests, so `diff` compares an upload with the backup and `shasum -a 256 -c` checks a local copy. `pnpm upload` writes them. Commit them after each upload, and don't edit them by hand.

## On-chain URIs

[Metaboss](https://github.com/samuelvanderwaal/metaboss) points each Token Metadata NFT's on-chain URI at its JSON here, and `pnpm uris` plans and checks that update (PIG-204). [docs/metadata-update-runbook.md](docs/metadata-update-runbook.md) is the procedure. `scripts/rehearse-devnet.sh` and `scripts/rehearse-localnet.sh` rehearse it, and no mainnet update runs before they pass.

```sh
bash scripts/install-metaboss.sh    # the two pinned Metaboss versions, as .tools/metaboss-<version>
pnpm uris plan <slug> --mints <list> --before <dir> --rpc <url> --out <dir> [--only <list>] [--limit <n>]
pnpm uris check <plan dir> --after <dir> --rpc <url> [--rollback]
```

## Old Piggy Girl Gang paths

The store still holds `piggy-girl-gang-images/<mint>.png` and `piggy-girl-gang-json/<mint>.json`, and the domain doesn't serve them. They stay until PIG-207 points the on-chain URIs at this domain, the indexer, Explorer and the raffles fixtures stop using them, and rolling PIG-207 back is no longer an option: a rollback points the NFTs at these paths again ([runbook](docs/metadata-update-runbook.md#rollback)).
