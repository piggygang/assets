// Plans and checks the on-chain URI update (PIG-204): each NFT of a Token Metadata collection gets
// https://assets.piggygang.net/<slug>/json/<mint>.json as its metadata URI. Metaboss reads the chain
// and sends the updates; this turns its snapshots into the files it sends and checks what landed.
// docs/metadata-update-runbook.md has the whole procedure.
//
//   pnpm uris plan <slug> --mints <list> --before <dir> --rpc <url> --out <dir> [--only <list>] [--limit <n>] [--map <file>]
//   pnpm uris check <plan dir> --after <dir> --rpc <url> [--rollback]
//
// plan reads --before, the output of `metaboss decode mint -L <list> --full` for the collection's
// mint list, and each mint's supply over --rpc. Under --out it writes a new-URIs file for each
// Metaboss version with mints to send (metaboss-0.49.0.json, metaboss-0.17.0.json), the URIs they
// replace under rollback/, mints.json to decode after sending, and plan.json for check. When a mint
// can't be planned it writes nothing and exits 3.
//
// check reads --after, a decode of the plan's mints.json made after sending. It exits 0 when each
// planned mint has its new URI (its old one with --rollback) and nothing else changed, and 1 when it
// read every mint and some don't have it yet. It exits 5 when --after lacks a live mint: decode
// again before sending anything, since a resend would overwrite whatever that mint holds. It exits 4
// when a mint changed in any other way: stop the run.
import fs from "node:fs/promises";
import path from "node:path";
import { parseArgs } from "node:util";
import { collectionSlugs, compare, readManifest, readVercelConfig, servedStore, setsOf } from "./lib.mjs";
import { checkUpdates, newUrisFile, planUpdates, readSupplies } from "./metadata.mjs";

const USAGE = `usage:
  pnpm uris plan <slug> --mints <list> --before <dir> --rpc <url> --out <dir> [--only <list>] [--limit <n>] [--map <file>]
  pnpm uris check <plan dir> --after <dir> --rpc <url> [--rollback]`;

const VERSIONS = ["metaboss-0.49.0", "metaboss-0.17.0"];

function fail(message) {
  console.error(message);
  process.exit(2);
}

const { values: opts, positionals } = parseArgs({
  allowPositionals: true,
  options: {
    mints: { type: "string" },
    before: { type: "string" },
    rpc: { type: "string" },
    out: { type: "string" },
    only: { type: "string" },
    limit: { type: "string" },
    map: { type: "string" },
    after: { type: "string" },
    rollback: { type: "boolean", default: false },
  },
});

const [command, target] = positionals;
if (positionals.length !== 2 || !["plan", "check"].includes(command)) fail(USAGE);
if (!opts.rpc) fail("--rpc: the RPC endpoint of the cluster the snapshots were read from");
if (command === "plan") await plan(target);
else await check(target);

async function plan(slug) {
  const slugs = collectionSlugs(servedStore(await readVercelConfig()));
  if (!slugs.includes(slug)) fail(`${slug}: vercel.json does not serve this folder (it serves ${slugs.join(", ")})`);
  for (const name of ["mints", "before", "out"]) if (!opts[name]) fail(`--${name} is required\n${USAGE}`);
  const limit = opts.limit === undefined ? Infinity : Number(opts.limit);
  if (limit !== Infinity && !(Number.isInteger(limit) && limit > 0)) fail("--limit: a whole number above 0");
  const { manifest: manifestName } = setsOf(slug).json;
  const manifest = await readManifest(manifestName);
  if (manifest.size === 0) fail(`manifests/${manifestName} lists nothing: upload ${slug}'s JSON first`);

  let mints = await readMintList(opts.mints, "--mints");
  if (opts.only) {
    const only = await readMintList(opts.only, "--only");
    const listed = new Set(mints);
    const strays = only.filter((mint) => !listed.has(mint));
    if (strays.length) fail(`--only: not in --mints: ${strays.join(", ")}`);
    mints = only;
  }
  const keys = opts.map ? new Map(Object.entries(await readJson(opts.map, "--map"))) : new Map();
  const snapshots = await readSnapshots(opts.before, mints, "--before");
  const supplies = await readSupplies(opts.rpc, mints);
  const { updates, done, burned, refused } = planUpdates({ slug, mints, snapshots, supplies, keys, manifest });

  const live = mints.filter((mint) => supplies.get(mint) === 1n).length;
  const leftOpen = burned.filter((b) => b.metadata === "left open").length;
  console.log(`${slug}: ${mints.length} mints${opts.only ? " in --only" : ""}`);
  console.log(`  ${live} live, ${burned.length} burned (${leftOpen} with their metadata left open)`);
  console.log(`  ${done.length} already at their new URI, ${refused.length} refused, ${updates.length} to update`);
  if (refused.length) {
    for (const { mint, why } of refused.slice(0, 20)) console.log(`  refused ${mint}: ${why}`);
    if (refused.length > 20) console.log(`  … and ${refused.length - 20} more`);
    console.log("nothing written");
    process.exit(3);
  }

  const chosen = updates.sort((a, b) => compare(a.mint, b.mint)).slice(0, limit);
  const out = opts.out;
  await fs.mkdir(path.join(out, "rollback"), { recursive: true });
  const written = [];
  for (const version of VERSIONS) {
    const forward = newUrisFile(chosen, version);
    for (const file of [path.join(out, `${version}.json`), path.join(out, "rollback", `${version}.json`)]) await fs.rm(file, { force: true });
    if (!forward.length) continue;
    await writeJson(path.join(out, `${version}.json`), forward);
    await writeJson(path.join(out, "rollback", `${version}.json`), newUrisFile(chosen, version, { rollback: true }));
    written.push(`${version}.json (${forward.length})`);
  }
  await writeJson(path.join(out, "mints.json"), chosen.map((u) => u.mint));
  await writeJson(path.join(out, "plan.json"), { slug, planned: new Date().toISOString(), updates: chosen });
  if (chosen.length) console.log(`  update authority: ${chosen[0].before.update_authority}`);
  console.log(`wrote ${out}: ${[...written, "rollback/", "mints.json", "plan.json"].join(", ")}`);
  if (!chosen.length) console.log("nothing to send: every live mint already has its new URI");
}

async function check(dir) {
  if (!opts.after) fail(`--after is required\n${USAGE}`);
  const { slug, updates } = await readJson(path.join(dir, "plan.json"), "plan.json");
  const mints = updates.map((u) => u.mint);
  const after = await readSnapshots(opts.after, mints, "--after");
  const supplies = await readSupplies(opts.rpc, mints);
  const { done, pending, burned, unread, stop } = checkUpdates(updates, after, supplies, { rollback: opts.rollback });

  const target = opts.rollback ? "old" : "new";
  console.log(`${slug}: ${updates.length} planned: ${done.length} at their ${target} URI, ${pending.length} not yet, ${burned.length} burned since the plan, ${unread.length} missing from --after`);
  for (const mint of pending.slice(0, 10)) console.log(`  not yet: ${mint}`);
  for (const mint of unread.slice(0, 10)) console.log(`  missing from --after (decode it again): ${mint}`);
  for (const { mint, why } of stop) console.log(`  STOP ${mint}: ${why}`);
  if (stop.length) {
    console.log("STOP: a mint changed in a way the plan doesn't explain. Send nothing more (docs/metadata-update-runbook.md, Stop conditions).");
    process.exit(4);
  }
  if (unread.length) {
    console.log("Decode the missing mints again and check again before sending anything: a resend would overwrite whatever they hold.");
    process.exit(5);
  }
  if (pending.length) process.exit(1);
  console.log(`every planned mint that is still live has its ${target} URI, and nothing else changed`);
}

async function readJson(file, what) {
  try {
    return JSON.parse(await fs.readFile(file, "utf8"));
  } catch (err) {
    fail(`${what}: ${err.code === "ENOENT" ? `${file} not found` : err.message}`);
  }
}

async function readMintList(file, what) {
  const list = await readJson(file, what);
  if (!Array.isArray(list) || !list.every((m) => typeof m === "string" && /^[1-9A-HJ-NP-Za-km-z]{32,44}$/.test(m))) fail(`${what}: expected a JSON array of mint addresses`);
  if (new Set(list).size !== list.length) fail(`${what}: lists a mint twice`);
  return list;
}

/** Metaboss writes one <mint>.json per decoded mint; a mint without one has no metadata account, or wasn't read. */
async function readSnapshots(dir, mints, what) {
  const names = new Set(await fs.readdir(dir).catch(() => fail(`${what}: ${dir} is not a folder`)));
  const snapshots = new Map();
  for (const mint of mints) {
    if (names.has(`${mint}.json`)) snapshots.set(mint, await readJson(path.join(dir, `${mint}.json`), what));
  }
  return snapshots;
}

async function writeJson(file, value) {
  await fs.writeFile(file + ".tmp", JSON.stringify(value, null, 2) + "\n");
  await fs.rename(file + ".tmp", file);
}
