// Generates Pig Mud's metadata JSON (PIG-200).
//
//   pnpm build-pig-mud --mints <list> --rpc <url> [--out <dir>]
//
// <list> is the indexer's mint list, config/mainnet-beta/seeds/pig-mud.mints.json, and <url> an RPC
// endpoint that serves the DAS methods getAsset and getAssetBatch. The name, symbol, creators and
// royalty come from DAS, which still has them for burned mints. The image and the links are on our domains.
//
// Without --out it's a dry run: it builds and checks every file and writes nothing. With --out it
// writes <out>/pig-mud/, whole or not at all: json/ and json.sha256, which `pnpm upload` holds the
// files to. The image goes beside them, as <out>/pig-mud/images/mud.png.
//
// A mint DAS doesn't have, one that isn't a Pig Mud, a name used twice or a break with the Metaplex
// JSON standard is listed, and then nothing is written (exit 1).
import fs from "node:fs/promises";
import path from "node:path";
import { parseArgs } from "node:util";
import { BUILD_MANIFEST, compare, pool, readMintList, setsOf, writeBuild } from "./lib.mjs";
import { call } from "./metadata.mjs";
import { SLUG, assetProblems, mudToken, tokenProblems } from "./pig-mud.mjs";
import { formatToken } from "./token-json.mjs";

const USAGE = "usage: pnpm build-pig-mud --mints <list> --rpc <url> [--out <dir>]";

function fail(message) {
  console.error(message);
  process.exit(2);
}

const { values: opts, positionals } = parseArgs({
  allowPositionals: true,
  options: { mints: { type: "string" }, rpc: { type: "string" }, out: { type: "string" } },
});
if (positionals.length || !opts.mints || !opts.rpc) fail(USAGE);
if (opts.out === "") fail(`--out is empty: name a folder, or leave it out for a dry run\n${USAGE}`);
const dest = opts.out === undefined ? null : path.resolve(opts.out, SLUG);
if (dest && (await fs.stat(dest).catch(() => null))) fail(`--out: ${dest} already exists; build into a new folder`);

const mints = await readMintList(opts.mints, "--mints").catch((err) => fail(err.message));
if (mints.length === 0) fail("--mints: lists no mints");
const assets = await readAssets(opts.rpc, mints).catch((err) => fail(`--rpc: ${err.message}`));

const { folder } = setsOf(SLUG).json;
const files = [];
const problems = [];
const mintOf = new Map();
for (const mint of [...mints].sort(compare)) {
  const pathname = `${folder}/${mint}.json`;
  const why = assetProblems(assets.get(mint), mint);
  if (why.length === 0) {
    const token = mudToken(assets.get(mint));
    if (mintOf.has(token.name)) why.push(`${token.name} is also ${mintOf.get(token.name)}`);
    mintOf.set(token.name, mint);
    why.push(...tokenProblems(token));
    files.push({ pathname, built: formatToken(token) });
  }
  for (const problem of why) problems.push(`${pathname}: ${problem}`);
}

// Not every endpoint tells a burn the same way: the public one leaves burnt false and has a supply of 0.
const burned = mints.filter((mint) => assets.get(mint)?.burnt === true || assets.get(mint)?.token_info?.supply === 0).length;
console.log(`${SLUG}: ${mints.length} mints, ${burned} of them burned`);
if (problems.length) {
  for (const problem of problems.slice(0, 20)) console.log(`  ${problem}`);
  if (problems.length > 20) console.log(`  … and ${problems.length - 20} more`);
  console.log("nothing written");
  process.exit(1);
}
console.log(`  ${files.length} files built, and every one passes the link and Metaplex checks`);
if (dest) {
  await writeBuild(dest, files);
  console.log(`wrote ${dest}: json/ (${files.length} files), ${BUILD_MANIFEST}`);
}

/** Each mint's DAS asset. A batch leaves some burned mints null, and those are asked for one by one. */
async function readAssets(rpc, mints) {
  const assets = new Map();
  for (let i = 0; i < mints.length; i += 1000) {
    const ids = mints.slice(i, i + 1000);
    const batch = await call(rpc, "getAssetBatch", { ids });
    ids.forEach((mint, j) => batch[j] && assets.set(mint, batch[j]));
  }
  const left = mints.filter((mint) => !assets.has(mint));
  await pool(left, 4, async (mint) => {
    const asset = await call(rpc, "getAsset", { id: mint }).catch((err) => {
      if (/not found/i.test(err.message)) return null;
      throw err;
    });
    if (asset) assets.set(mint, asset);
  });
  return assets;
}
