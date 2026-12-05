# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Git rules

- **Never commit, push, tag, open PRs or deploy.** That means no `git commit`, `git push`, `git tag`, `gh pr create` or `vercel`, not even when asked to "finish up". Pushing `main` deploys assets.piggygang.net. Creating a branch is fine: use the Linear issue's suggested name (`feature/pig-NNN-<slug>`). When the work is done, run `pnpm test`, then output a suggested commit message plus the exact paths to stage. Never suggest `git add -A` or `git add .`.
- **Suggested commit messages** are a single line in Conventional Commits form: lowercase imperative subject, optional scope, no trailing period, no body. Types are `feat`, `fix`, `docs`, `refactor`, `chore`, `build` and `ci`. Scopes are `serve` (vercel.json), `upload`, `verify`, `manifests`, `metadata` (the on-chain URI update: uris, send-uris, localnet, fixtures, rehearse) and `deps`. Example: `feat(upload): skip files the store already holds`. Never append ` (#N)`.
- **No AI attribution anywhere.** Never write `Co-Authored-By: Claude …`, "🤖 Generated with Claude Code" or anything similar, whether in commit messages, PR text, code comments, README or manifests.

## Commands

Use pnpm (version pinned via `packageManager` in package.json; Node 24 via `.tool-versions`).

- `pnpm test`: the unit tests (`node --test`), which CI runs
- `pnpm upload <slug> --from <dir> [--dry-run]`: upload to the store (README, "Uploading")
- `pnpm verify <slug> [--sample <n>]`: read files back through the domain and check them against the manifests
- `pnpm uris <slug> --cluster <mainnet-beta|devnet|localnet> --authority <pubkey> [--rollback] [--check]`: plan or check the on-chain URIs against the manifest (reads only)
- `pnpm send-uris <send.json> --keypair <file>`: send a plan's URI updates (signs)
- `pnpm localnet`: a local validator with mainnet's Token Metadata program and copies of mainnet NFTs (foreground)
- `pnpm metaboss:install`: build the pinned Metaboss, which mints the fixtures, into `.tools/bin/metaboss`
- `pnpm fixtures [--cluster devnet|localnet]` and `pnpm rehearse [--cluster devnet|localnet]`: mint the rehearsal fixtures, then run the rehearsal's checks on them

## How it fits together

- `vercel.json` is the whole deployment: no install, no build, and `public/` holds only robots.txt. Its one rewrite is also the scripts' allowlist. `servedStore()` in `scripts/lib.mjs` reads the store id and the served folders from it, so the scripts can't upload a slug the domain doesn't serve, or to another store. Keep the rewrite in the `/:prefix(a|b|…)/:path*` shape, or the scripts refuse to run.
- Store paths equal URL paths. Cache lifetimes are set per file at upload (`MAX_AGE` in `scripts/lib.mjs`) and passed through by the rewrite. Never add `Cache-Control` to vercel.json: PIG-184 found it also landed on 404s.
- There is no staging store, so every upload is production. Dry-run first, and upload only when the task asks for it. The token lives only in `.env.local`: never print it or write it anywhere else.
- `manifests/` is data of record, written only by `pnpm upload`. Never hand-edit it or regenerate it from another source.
- Never replace an image under an existing key, because browsers may cache it for a year: a new image gets a new key. JSON may be replaced. The domain's CDN then serves the old copy for up to a day unless the `assets` project's CDN cache is purged.

## The on-chain URI update (PIG-204)

- `scripts/chain.mjs` reads accounts and encodes the update's instruction, and never signs; `scripts/metadata.mjs` holds the decisions as pure functions, tested in `metadata.test.mjs`. `uris.mjs` plans and `send-uris.mjs` sends. `fixtures.mjs` and `rehearse.mjs` sign on devnet or localnet only and refuse other clusters. Never run anything that signs on mainnet-beta, `send-uris` included: that is the runbook's operator, with the real update authority.
- The update is Token Metadata's UpdateMetadataAccountV2 with every field but the URI copied from the account (`updateUriData()`), checked byte for byte after (`uriUpdateProblems()`). Never switch it to UpdateV1 or Metaboss's `update uri-all`: Piggy Girl Gang's mints have no master edition, so UpdateV1 fails on them, and without the edition account it sets their token standard to FungibleAsset.
- Rehearsal keys and fixtures live in `.tools/<cluster>/` (git-ignored). `pnpm localnet` copies real mainnet NFTs into `.tools/localnet/copies/` with the update authority swapped for the local key; only those copies have Piggy Girl Gang's real shape.
- RPC URLs (`MAINNET_RPC_URL`, `DEVNET_RPC_URL` in `.env.local`) often carry an API key: never print one. Child-process output goes through `redact()`, which is one reason `runs/` is ignored.
- `runs/mainnet-beta/<slug>/rollback-uris.json` is data of record, written only by `pnpm uris`: the URIs a mainnet run overwrote. Commit it with the run; never hand-edit it.
