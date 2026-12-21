# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Git rules

- **Never commit, push, tag, open PRs or deploy.** That means no `git commit`, `git push`, `git tag`, `gh pr create` or `vercel`, not even when asked to "finish up". Pushing `main` deploys assets.piggygang.net. Creating a branch is fine: use the Linear issue's suggested name (`feature/pig-NNN-<slug>`). When the work is done, run `pnpm test`, then output a suggested commit message plus the exact paths to stage. Never suggest `git add -A` or `git add .`.
- **Suggested commit messages** are a single line in Conventional Commits form: lowercase imperative subject, optional scope, no trailing period, no body. Types are `feat`, `fix`, `docs`, `refactor`, `chore`, `build` and `ci`. Scopes are `serve` (vercel.json), `upload`, `verify`, `manifests` and `deps`. Example: `feat(upload): skip files the store already holds`. Never append ` (#N)`.
- **No AI attribution anywhere.** Never write `Co-Authored-By: Claude …`, "🤖 Generated with Claude Code" or anything similar, whether in commit messages, PR text, code comments, README or manifests.

## Commands

Use pnpm (version pinned via `packageManager` in package.json; Node 24 via `.tool-versions`).

- `pnpm test`: the unit tests (`node --test`), which CI runs
- `pnpm build-json <slug> --from <dir> [--out <dir>]`: rebuild a collection's JSON with its links on our domains; a dry run without `--out` (README, "Building the JSON")
- `pnpm build-pig-mud --mints <list> --rpc <url> [--out <dir>]`: generate Pig Mud's JSON from DAS (README, "Pig Mud")
- `pnpm upload <slug> --from <dir> [--dry-run]`: upload to the store (README, "Uploading")
- `pnpm verify <slug> [--sample <n>]`: read files back through the domain and check them against the manifests
- `pnpm uris plan|check …`: plan and check the on-chain URI update that Metaboss sends (docs/metadata-update-runbook.md)

## How it fits together

- `vercel.json` is the whole deployment: no install, no build, and `public/` holds only robots.txt. Its one rewrite is also the scripts' allowlist. `servedStore()` in `scripts/lib.mjs` reads the store id and the served folders from it, so the scripts can't upload a slug the domain doesn't serve, or to another store. Keep the rewrite in the `/:prefix(a|b|…)/:path*` shape, or the scripts refuse to run.
- Store paths equal URL paths. Cache lifetimes are set per file at upload (`MAX_AGE` in `scripts/lib.mjs`) and passed through by the rewrite. Never add `Cache-Control` to vercel.json: PIG-184 found it also landed on 404s.
- There is no staging store, so every upload is production. Dry-run first, and upload only when the task asks for it. The token lives only in `.env.local`: never print it or write it anywhere else.
- `manifests/` is data of record, written only by `pnpm upload`. Never hand-edit it or regenerate it from another source.
- Never replace an image under an existing key, because browsers may cache it for a year: a new image gets a new key. JSON may be replaced. The domain's CDN then serves the old copy for up to a day unless the `assets` project's CDN cache is purged.
- A Metaboss update on mainnet rewrites NFTs that people hold. Send one only when the task asks for it, and only as docs/metadata-update-runbook.md says. Keypairs stay outside the repo; `runs/` and `.tools/` are gitignored.
