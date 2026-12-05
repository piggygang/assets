// Plans and checks a collection's on-chain metadata URIs against its manifest (PIG-204).
//
//   pnpm uris <slug> --cluster <mainnet-beta|devnet|localnet> --authority <pubkey>
//             [--owner <wallet>] [--mints <file>] [--limit <n>] [--map <file>] [--out <dir>]
//             [--rollback] [--check]
//
// Every JSON file in manifests/<slug>.json.sha256 is served at https://assets.piggygang.net/<path>,
// so its mint should point there. This reads each mint and its metadata account from the chain
// (reads only: it never signs or sends) and sorts it into done, pending, burned, blocked or
// missing (classify() in metadata.mjs). It then writes, under --out (runs/<cluster>/<slug>):
//
//   send.json           what `pnpm send-uris` sends: the pending mints, at most --limit, each with
//                       its URI now (from) and its manifest URI (to)
//   rollback-uris.json  every mint planned here, with its URI from before its first update. It
//                       only grows, so a re-plan after a partial run never loses an old URI; after
//                       a mainnet run it is data of record, committed with the run
//   plan.json           the counts, and every mint that is burned, blocked or missing, with why
//
// Run it again after a send to see what is left. --check writes nothing and exits 1 while any
// live mint is pending. Any blocked or missing mint exits 3, because the runbook stops there.
// --rollback plans the way back instead: the mints in rollback-uris.json (narrowed by --mints or
// --owner) go from their manifest URI back to the recorded one, and one at any other URI is
// blocked. It writes send.json and plan.json and leaves the record as it is.
//
// The RPC comes from MAINNET_RPC_URL, DEVNET_RPC_URL or LOCALNET_RPC_URL in .env.local, else the
// public endpoint; the chain it answers for must be --cluster. --owner keeps the mints a wallet
// holds (stage 1), --mints the ones listed in a JSON array. --map points manifest mints at other
// chain mints ({"<manifest mint>": "<mint>"}), which is how devnet fixtures stand in for mainnet NFTs.
import fs from "node:fs/promises";
import path from "node:path";
import { parseArgs } from "node:util";
import { CLUSTERS, clusterOf, mintsHeldBy, readNfts, rpc, rpcUrl } from "./chain.mjs";
import { ORIGIN, REPO, readJson, readManifest, setsOf, writeJson } from "./lib.mjs";
import { mergeRollback, planUris, rollbackTargets } from "./metadata.mjs";

const USAGE =
  "usage: pnpm uris <slug> --cluster <mainnet-beta|devnet|localnet> --authority <pubkey> [--owner <wallet>] [--mints <file>] [--limit <n>] [--map <file>] [--out <dir>] [--rollback] [--check]";

function fail(message) {
  console.error(message);
  process.exit(2);
}

const { values: opts, positionals } = parseArgs({
  allowPositionals: true,
  options: {
    cluster: { type: "string" },
    authority: { type: "string" },
    owner: { type: "string" },
    mints: { type: "string" },
    limit: { type: "string" },
    map: { type: "string" },
    out: { type: "string" },
    rollback: { type: "boolean", default: false },
    check: { type: "boolean", default: false },
  },
});

const [slug] = positionals;
if (positionals.length !== 1 || !opts.cluster || !opts.authority) fail(USAGE);
if (!CLUSTERS.includes(opts.cluster)) fail(`--cluster ${opts.cluster}: expected one of ${CLUSTERS.join(", ")}`);
const limit = opts.limit === undefined ? Infinity : Number(opts.limit);
if (opts.limit !== undefined && !(Number.isInteger(limit) && limit > 0)) fail("--limit: a whole number above 0");

// The manifest says which files the domain serves: a mint without its JSON there gets no URI.
const set = setsOf(slug).json;
const manifest = await readManifest(set.manifest);
if (manifest.size === 0) fail(`manifests/${set.manifest} is missing or empty: upload ${slug}'s JSON first`);
const served = new Map();
for (const pathname of manifest.keys()) served.set(path.basename(pathname, ".json"), `${ORIGIN}/${pathname}`);

const url = rpcUrl(opts.cluster);
const call = rpc(url);
const cluster = await clusterOf(call, url);
if (cluster !== opts.cluster) fail(`the RPC serves ${cluster}, not ${opts.cluster}`);

// Which manifest mints to look at, the chain mint standing for each, and the URI it should get.
let targets = [...served.keys()].map((key) => ({ key, mint: key, newUri: served.get(key) }));
if (opts.map) {
  const map = JSON.parse(await fs.readFile(opts.map, "utf8"));
  const unknown = Object.keys(map).filter((key) => !served.has(key));
  if (unknown.length) fail(`${opts.map}: ${unknown.length} keys are not in manifests/${set.manifest}, e.g. ${unknown[0]}`);
  targets = Object.entries(map).map(([key, mint]) => ({ key, mint, newUri: served.get(key) }));
}
const out = path.resolve(opts.out ?? path.join(REPO, "runs", cluster, slug));
const where = path.relative(process.cwd(), out).startsWith("..") ? out : path.relative(process.cwd(), out) || ".";
const rollbackFile = path.join(out, "rollback-uris.json");
if (opts.rollback) {
  const record = await readJson(rollbackFile, null);
  if (!record) fail(`${where}/rollback-uris.json: no rollback record, so nothing to roll back`);
  targets = rollbackTargets(targets, record);
}
if (opts.mints) {
  const wanted = new Set(JSON.parse(await fs.readFile(opts.mints, "utf8")));
  targets = targets.filter((t) => wanted.has(t.mint));
}
if (opts.owner) {
  const held = await mintsHeldBy(call, opts.owner);
  targets = targets.filter((t) => held.has(t.mint));
}
if (targets.length === 0) fail(`no mints to plan: check --map, --mints and --owner${opts.rollback ? ", and the rollback record" : ""}`);

const rows = await readNfts(call, targets.map((t) => t.mint));
const { planned, counts, reasons, pending, toSend } = planUris({ targets, rows, authority: opts.authority, limit });
const slots = [Math.min(...planned.map((p) => p.slot)), Math.max(...planned.map((p) => p.slot))];
const standards = {};
for (const row of rows.filter((r) => r.mintAccount?.supply === 1n && r.metadata)) {
  const standard = row.metadata.tokenStandard ?? "no token standard";
  standards[standard] = (standards[standard] ?? 0) + 1;
}

const what = `${slug}${opts.map ? ` (chain mints from ${path.basename(opts.map)})` : ""}${opts.rollback ? ", rollback," : ""}`;
console.log(`${what} on ${cluster}: ${planned.length} mints read at slots ${slots.join("–")}`);
console.log(`  ${counts.done} done, ${counts.pending} pending, ${counts.burned} burned, ${counts.blocked} blocked, ${counts.missing} missing`);
for (const [reason, n] of Object.entries(reasons)) console.log(`    ${n} ${reason}`);
for (const p of planned.filter((p) => p.status === "blocked" || p.status === "missing").slice(0, 10)) console.log(`  ${p.status} ${p.mint}: ${p.reason}`);
console.log(`  live: ${Object.entries(standards).map(([standard, n]) => `${n} ${standard}`).join(", ") || "none"}`);

if (!opts.check) {
  const updates = toSend.map((p) => ({ mint: p.mint, key: p.key, from: p.uri, to: p.newUri }));
  await writeJson(path.join(out, "send.json"), { slug, cluster, authority: opts.authority, rollback: opts.rollback, planned: new Date().toISOString(), slots, updates });
  let recorded = "";
  if (!opts.rollback) {
    const rollback = mergeRollback(await readJson(rollbackFile, []), toSend);
    await writeJson(rollbackFile, rollback);
    recorded = ` and rollback-uris.json (${rollback.length} mints)`;
  }
  await writeJson(path.join(out, "plan.json"), {
    slug,
    cluster,
    authority: opts.authority,
    rollback: opts.rollback,
    slots,
    planned: planned.length,
    counts,
    reasons,
    sent: toSend.length,
    notPending: planned.filter((p) => p.reason).map(({ mint, key, status, reason, uri }) => ({ mint, key, status, reason, uri })),
  });
  console.log(`  wrote ${where}/send.json (${toSend.length} updates${toSend.length < pending.length ? `, --limit ${limit}` : ""})${recorded}`);
}
if (counts.pending === 0 && counts.blocked === 0 && counts.missing === 0) {
  console.log(opts.rollback ? "  every live mint is back at its recorded URI" : `  every live mint points at ${ORIGIN}`);
}

process.exitCode = counts.blocked || counts.missing ? 3 : opts.check && counts.pending ? 1 : 0;
