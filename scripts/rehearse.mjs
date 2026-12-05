// Rehearses the mainnet metadata update (PIG-204) and prints each check the runbook relies on as
// ok or not ok. It drives `pnpm uris` and `pnpm send-uris` the way the runbook does, on the
// fixtures, one collection's fixtures per scenario:
//
//   piggy-girl-gang  a holder burns one fixture before the plan (an SPL burn: the metadata account
//                    stays open) and one after it (burnV1: the account is closed), and another
//                    fixture's URI changes after the plan. The plan leaves out the first. The send
//                    reports the second burned and refuses the third, sends neither a transaction
//                    and exits 3; a re-plan takes the third from its new URI.
//   piggy-sol-gang   stage 1: the team wallet's ten fixtures alone (--owner, --limit 10). Then the
//                    rest, stopped part-way with Ctrl-C (it sees what is in flight through and
//                    exits 130), and killed outright part-way through the next run. A third run
//                    waits out what the killed one left open and sends the rest, so every fixture
//                    is updated by exactly one transaction.
//   pig-mud          an RPC that drops some transactions while answering as if it sent them: they
//                    expire, the next round sends them again, and the run finishes.
//   all three        sending each collection's first plan again sends nothing; one mint goes back
//                    to its old URI (pnpm uris --rollback) and forward again; pnpm uris --check
//                    passes for every collection.
//   copies           on localnet, the copies of real mainnet NFTs that pnpm localnet loaded: each
//                    collection's are updated, which the sender checks byte for byte, keep their
//                    token standard, and rolled back are byte for byte the accounts mainnet has.
//
// Last, it prints the fee and compute of every update it sent.
//
//   pnpm rehearse [--cluster devnet|localnet]
//
// Run `pnpm fixtures` first (on localnet, `pnpm localnet` before that). This starts by putting
// every live fixture back on its original URI and clearing runs/<cluster>/, so it can run again:
// each run burns two of piggy-girl-gang's holder fixtures, and the update authority pays about
// 0.001 SOL in fees.
import fs from "node:fs/promises";
import http from "node:http";
import path from "node:path";
import { parseArgs } from "node:util";
import { getBase58Decoder, getBase58Encoder } from "@solana/kit";
import {
  associatedTokenAddress,
  clusterOf,
  metadataAddress,
  readNfts,
  redact,
  rpc,
  RPC_ENV,
  rpcUrl,
  TOKEN_METADATA,
  UPDATE_METADATA_ACCOUNT_V2,
} from "./chain.mjs";
import { addressOfKeypair, REPO, readJson, run, writeJson } from "./lib.mjs";

const SHAPES = ["piggy-girl-gang", "piggy-sol-gang", "pig-mud"];
const MANIFEST = "piggy-girl-gang";
const METABOSS = path.join(REPO, ".tools", "bin", "metaboss");
const COMPUTE_BUDGET = "ComputeBudget111111111111111111111111111111";
// Priority fees to price the update at, in micro-lamports per compute unit.
const PRIORITIES = [0, 20_000, 200_000, 1_000_000];
const CHANGED = "https://example.invalid/changed-after-the-plan.json";

function fail(message) {
  console.error(message);
  process.exit(2);
}

const { values: opts } = parseArgs({ options: { cluster: { type: "string", default: "devnet" } } });
if (!["devnet", "localnet"].includes(opts.cluster)) fail(`--cluster ${opts.cluster}: the rehearsal runs on devnet or localnet only`);
const url = rpcUrl(opts.cluster);
const call = rpc(url);
const cluster = await clusterOf(call, url);
if (cluster !== opts.cluster) fail(`the RPC serves ${cluster}, not ${opts.cluster}`);
const version = await run(METABOSS, ["--version"]).catch(() => ({ out: "" }));
if (version.out.trim() !== "Metaboss 0.49.0") fail("the pinned Metaboss, which burns a fixture here, is not installed: pnpm metaboss:install");

const dir = path.join(REPO, ".tools", cluster);
const runs = path.join(REPO, "runs", cluster);
const fixtures = await readJson(path.join(dir, "fixtures.json"), []);
for (const shape of SHAPES) if (!fixtures.some((f) => f.shape === shape)) fail(`no ${shape} fixtures on ${cluster}: pnpm fixtures --cluster ${cluster}`);
const keyFile = (name) => path.join(dir, "keys", `${name}-keypair.json`);
const authority = await addressOfKeypair(keyFile("update-authority"));
const out = (shape) => path.join(runs, shape);
const sendFile = (shape) => path.join(out(shape), "send.json");
const firstSend = (shape) => path.join(out(shape), "send.first.json");

let failed = 0;
const txCache = new Map();
function check(ok, what, detail = "") {
  if (!ok) failed++;
  console.log(`${ok ? "ok" : "not ok"} - ${what}${detail ? ` (${detail})` : ""}`);
}

console.log(`rehearsing on ${cluster} as update authority ${authority}`);
const startSlot = await slotNow();

// Every live fixture back on its original URI, and no files from an earlier rehearsal.
await fs.rm(runs, { recursive: true, force: true });
let chain = await readFixtures();
const live = (f) => chain.get(f.mint)?.mintAccount?.supply === 1n;
const reset = fixtures.filter((f) => live(f) && chain.get(f.mint).metadata?.uri !== f.uri);
if (reset.length) {
  const r = await send(await writeSend(runs, "reset", reset.map((f) => ({ mint: f.mint, key: f.key, from: chain.get(f.mint).metadata.uri, to: f.uri }))));
  if (r.code !== 0) fail(`putting the fixtures back failed:\n${r.out}`);
}
chain = await readFixtures();
check(fixtures.filter(live).every((f) => chain.get(f.mint).metadata?.uri === f.uri), "every live fixture starts on its original URI", `${reset.length} put back`);

// piggy-girl-gang: one burned before the plan, one burned after it, one changed after it.
const pgg = "piggy-girl-gang";
const [splBurned, v1Burned] = fixtures.filter((f) => f.shape === pgg && f.role === "holder" && live(f)).sort((a, b) => a.n - b.n);
if (!v1Burned) fail(`fewer than two live ${pgg} holder fixtures are left: pnpm fixtures --cluster ${cluster} --count 30 ${pgg}`);
const changed = fixtures.find((f) => f.shape === pgg && f.role === "team" && live(f));
const ata = await associatedTokenAddress(splBurned.owner, splBurned.mint);
await must(run("spl-token", ["burn", ata, "1", "--owner", keyFile("holder"), "--fee-payer", keyFile("holder"), "-u", url]), "spl-token burn");
let p = await plan(pgg);
check(
  !p.send.updates.some((u) => u.mint === splBurned.mint) && reasonOf(p, splBurned) === "burned, metadata account still open",
  "the plan leaves out a burned NFT whose metadata account is still open",
  `${pgg} #${splBurned.n}`,
);
await fs.copyFile(sendFile(pgg), firstSend(pgg));
const planned = p.send.updates.length;
await must(metaboss(["burn", "asset", "-k", keyFile("holder"), "-a", v1Burned.mint]), "metaboss burn asset");
await mustSend(await writeSend(out(pgg), "change", [{ mint: changed.mint, key: changed.key, from: changed.uri, to: CHANGED }]));
let mark = await slotNow();
let r = await send(sendFile(pgg));
let sent = await updatesSince(mark);
check(
  r.code === 3 && r.counts?.burned === 1 && r.counts.refused === 1 && r.counts.updated === planned - 2,
  "a send reports an NFT burned after the plan, refuses one whose URI changed since, updates the rest and exits 3",
  `exit ${r.code}, ${tally(r)}`,
);
const skipped = [await metadataAddress(v1Burned.mint), await metadataAddress(changed.mint)];
check(
  sent.length === planned - 2 && !sent.some((s) => skipped.includes(s.metadata)),
  "it sends no transaction for either, and one for each of the rest",
  `${sent.length} transactions for ${planned} planned`,
);
check(
  r.out.includes(`burned ${v1Burned.mint}: burned, metadata account closed`) && r.out.includes(`refused ${changed.mint}: URI changed since the plan`),
  "and names both, with why",
);
p = await plan(pgg);
const record = await readJson(path.join(out(pgg), "rollback-uris.json"), []);
check(
  p.send.updates.length === 1 && p.send.updates[0].from === CHANGED && reasonOf(p, v1Burned) === "burned, metadata account closed",
  "a re-plan takes up the changed one from its new URI and reports both burned ones",
  summary(p),
);
check(record.find((m) => m.mint === changed.mint)?.uri === changed.uri, "while rollback-uris.json keeps the URI it had before the first plan");
await mustSend(sendFile(pgg));

// piggy-sol-gang: stage 1, then the rest stopped twice.
const psg = "piggy-sol-gang";
const team = await addressOfKeypair(keyFile("team"));
p = await plan(psg, ["--owner", team, "--limit", "10"]);
const teamMints = fixtures.filter((f) => f.shape === psg && f.role === "team").map((f) => f.mint);
check(
  p.send.updates.length === 10 && p.send.updates.every((u) => teamMints.includes(u.mint)),
  "stage 1: --owner with --limit 10 plans the team wallet's ten fixtures and nothing else",
);
r = await send(sendFile(psg));
check(r.code === 0 && r.counts?.updated === 10, "and a send updates those ten", tally(r));
p = await plan(psg);
await fs.copyFile(sendFile(psg), firstSend(psg));
const rest = p.send.updates.map((u) => u.mint);
mark = await slotNow();
r = await send(sendFile(psg), ["--rate", "1"], { interruptAfter: 4_500 });
const afterStop = await plan(psg, ["--check"]);
const updated = rest.length - afterStop.counts.pending;
check(
  r.code === 130 && updated > 0 && updated < rest.length && (await openInJournal(psg)) === 0,
  "Ctrl-C part-way stops sending, sees the transactions in flight through and exits 130",
  `${updated} of ${rest.length} updated, exit ${r.code}`,
);
r = await send(sendFile(psg), ["--rate", "1"], { interruptAfter: 3_500, signal: "SIGKILL" });
const leftOpen = await openInJournal(psg);
check(r.signal === "SIGKILL" && leftOpen > 0, "a run killed outright part-way leaves its transactions in flight open in the journal", `${leftOpen} open`);
r = await send(sendFile(psg));
check(r.code === 0 && r.out.includes(`waiting for ${leftOpen} transactions an earlier run left open`), "the next run waits for those to land or expire first", tally(r));
p = await plan(psg, ["--check"]);
const perMint = await updatesPerMint(rest, mark);
check(
  p.code === 0 && perMint.every((n) => n === 1),
  "and finishes the collection with exactly one transaction per fixture across the three runs",
  perMint.join(" "),
);

// pig-mud: an RPC that drops transactions.
const mud = "pig-mud";
p = await plan(mud);
await fs.copyFile(sendFile(mud), firstSend(mud));
const total = p.send.updates.length;
const proxy = await droppingProxy(url, (n) => n <= total && n % 3 === 2);
r = await send(sendFile(mud), ["--retries", "1"], { env: { [RPC_ENV[cluster]]: proxy.url } });
proxy.close();
check(
  r.code === 0 && proxy.dropped() > 0 && r.out.includes(`${proxy.dropped()} to retry`) && r.counts?.updated === total,
  "transactions an RPC drops expire, and the next round sends them again and finishes",
  `${proxy.dropped()} of ${total} dropped; ${tally(r)}`,
);

// Each collection's first plan again: nothing to send.
mark = await slotNow();
const codes = [];
for (const shape of SHAPES) codes.push((await send(firstSend(shape))).code);
sent = await updatesSince(mark);
check(codes.every((c) => c === 0) && sent.length === 0, "sending each collection's first plan again sends no transaction", `exit ${codes.join(", ")}; ${sent.length} sent`);

// One mint back to its old URI, and forward again.
const one = fixtures.find((f) => f.shape === psg && f.n === 1);
const oneFile = path.join(out(psg), "one.json");
await writeJson(oneFile, [one.mint]);
p = await plan(psg, ["--rollback", "--mints", oneFile]);
check(
  p.send.rollback && p.send.updates.length === 1 && p.send.updates[0].to === one.uri,
  "pnpm uris --rollback plans one mint back to the URI rollback-uris.json holds for it",
);
r = await send(sendFile(psg));
chain = await readFixtures();
check(r.code === 0 && chain.get(one.mint).metadata.uri === one.uri, "sending that puts the old URI back on chain");
p = await plan(psg);
check(p.send.updates.length === 1 && p.send.updates[0].mint === one.mint, "a re-plan lists it again, alone");
await mustSend(sendFile(psg));

for (const shape of SHAPES) {
  p = await plan(shape, ["--check"]);
  check(p.code === 0 && p.counts.pending === 0, `${shape}: every live fixture's on-chain URI is its manifest URI`, summary(p));
}

// The copies of mainnet NFTs, on localnet.
const copiesDir = path.join(dir, "copies");
const copies = cluster === "localnet" ? await readJson(path.join(copiesDir, "copies.json"), null) : null;
if (cluster === "localnet" && !copies) console.log("# no copies of mainnet NFTs: start the validator with pnpm localnet to rehearse them");
if (copies) {
  const original = new Map();
  for (const c of copies) original.set(c.mint, Buffer.from((await readJson(path.join(copiesDir, "accounts", `${c.metadata}.json`))).account.data[0], "base64"));
  const readCopies = async () => new Map((await readNfts(call, copies.map((c) => c.mint))).map((row) => [row.mint, row]));
  let rows = await readCopies();
  const off = copies.filter((c) => !sameBytes(rows.get(c.mint).metadataBytes, original.get(c.mint)));
  if (off.length) {
    const back = off.map((c) => ({ mint: c.mint, key: c.mint, from: rows.get(c.mint).metadata.uri, to: decodedUri(original.get(c.mint)) }));
    await mustSend(await writeSend(path.join(runs, "copies"), "reset", back));
  }
  for (const slug of [...new Set(copies.map((c) => c.slug))]) {
    const mine = copies.filter((c) => c.slug === slug);
    const folder = path.join(runs, "copies", slug);
    const copyPlan = (extra = []) => plan(slug, extra, { map: path.join(copiesDir, `${slug}.map.json`), outDir: folder });
    await copyPlan();
    r = await send(path.join(folder, "send.json"));
    rows = await readCopies();
    const kept = mine.every((c) => rows.get(c.mint).metadata.tokenStandard === c.tokenStandard && rows.get(c.mint).metadataBytes.length === c.bytes);
    const standards = [...new Set(mine.map((c) => c.tokenStandard ?? "none"))].join(" and ");
    check(
      r.code === 0 && r.counts?.updated === mine.length && kept && (await copyPlan(["--check"])).code === 0,
      `${slug} copies of mainnet accounts: each update changes the URI and not one other byte, and keeps the token standard`,
      `${mine.length} updated; token standard ${standards}`,
    );
    await copyPlan(["--rollback"]);
    r = await send(path.join(folder, "send.json"));
    rows = await readCopies();
    check(
      r.code === 0 && mine.every((c) => sameBytes(rows.get(c.mint).metadataBytes, original.get(c.mint))),
      `${slug} copies: a rollback leaves every account byte for byte as mainnet has it`,
    );
  }
}

await costs();
console.log(failed ? `\n${failed} checks failed` : "\nall checks ok");
process.exitCode = failed ? 1 : 0;

/** `pnpm uris` for one collection's fixtures (or `map`); reads back its counts, and its files unless --check. */
async function plan(shape, extra = [], { map = path.join(dir, `${shape}.map.json`), outDir = out(shape) } = {}) {
  const args = [path.join(REPO, "scripts", "uris.mjs"), MANIFEST, "--cluster", cluster, "--authority", authority, "--map", map, "--out", outDir, ...extra];
  const { code, out: text } = await run(process.execPath, args);
  const m = /(\d+) done, (\d+) pending, (\d+) burned, (\d+) blocked, (\d+) missing/.exec(text);
  if (!m) fail(`pnpm uris ${shape} exited ${code}:\n${redact(text, url)}`);
  const result = { code, counts: { done: +m[1], pending: +m[2], burned: +m[3], blocked: +m[4], missing: +m[5] } };
  if (extra.includes("--check")) return result;
  return { ...result, plan: await readJson(path.join(outDir, "plan.json")), send: await readJson(path.join(outDir, "send.json")) };
}

/** `pnpm send-uris` with the rehearsal's update authority; reads back its tally when it got to print one. */
async function send(file, extra = [], { env, interruptAfter, signal } = {}) {
  const args = [path.join(REPO, "scripts", "send-uris.mjs"), file, "--keypair", keyFile("update-authority"), ...extra];
  const result = await run(process.execPath, args, { env, interruptAfter, signal });
  const text = redact(result.out, url);
  const m = /(\d+) updated, (\d+) already at the new URI, (\d+) burned, (\d+) refused, (\d+) not updated; (\d+) transactions sent/.exec(text);
  const counts = m && { updated: +m[1], already: +m[2], burned: +m[3], refused: +m[4], notUpdated: +m[5], sent: +m[6] };
  return { ...result, out: text, counts };
}

async function mustSend(file) {
  const r = await send(file);
  if (r.code !== 0) fail(`pnpm send-uris ${path.relative(REPO, file)} exited ${r.code}:\n${r.out}`);
  return r;
}

/** A send file in pnpm uris's format, for updates the rehearsal makes itself. */
async function writeSend(folder, name, updates) {
  const file = path.join(folder, `${name}.send.json`);
  await writeJson(file, { slug: name, cluster, authority, rollback: false, updates });
  return file;
}

/** The Metaboss build, against this cluster, with the RPC URL redacted from what it prints. */
async function metaboss(args) {
  const result = await run(METABOSS, [...args, "-r", url]);
  return { ...result, out: redact(result.out, url) };
}

async function must(promise, what) {
  const result = await promise;
  if (result.code !== 0) fail(`${what} exited ${result.code}:\n${redact(result.out, url)}`);
  return result;
}

/** The transactions in a collection's journal that never got an outcome. */
async function openInJournal(shape) {
  const entries = (await fs.readFile(path.join(out(shape), "sent.jsonl"), "utf8")).split("\n").filter(Boolean).map((l) => JSON.parse(l));
  const open = new Set();
  for (const e of entries) {
    if (e.event === "sent") open.add(e.signature);
    else open.delete(e.signature);
  }
  return open.size;
}

function reasonOf(p, fixture) {
  return p.plan.notPending.find((x) => x.mint === fixture.mint)?.reason;
}

function summary(p) {
  return Object.entries(p.counts)
    .filter(([, n]) => n)
    .map(([status, n]) => `${n} ${status}`)
    .join(", ");
}

function tally(r) {
  if (!r.counts) return `no tally, ${r.signal ?? `exit ${r.code}`}`;
  return Object.entries(r.counts)
    .filter(([, n]) => n)
    .map(([k, n]) => `${n} ${k}`)
    .join(", ");
}

async function readFixtures() {
  const rows = await readNfts(call, fixtures.map((f) => f.mint));
  return new Map(rows.map((row) => [row.mint, row]));
}

function sameBytes(a, b) {
  return Boolean(a && b) && Buffer.compare(Buffer.from(a), Buffer.from(b)) === 0;
}

/** The URI field of a 2021-layout metadata account: a u32 length at byte 115, then the padded URI. */
function decodedUri(bytes) {
  const length = bytes.readUInt32LE(115);
  return bytes.subarray(119, 119 + length).toString("utf8").replace(/\0+$/, "");
}

async function slotNow() {
  return call("getSlot", [{ commitment: "confirmed" }]);
}

/** The update authority's successful URI updates after `slot`, with the metadata account each wrote. */
async function updatesSince(slot) {
  const signatures = [];
  for (let before; ; ) {
    const page = await call("getSignaturesForAddress", [authority, { limit: 1000, before, commitment: "confirmed" }]);
    const newer = page.filter((s) => s.slot > slot);
    signatures.push(...newer.filter((s) => !s.err));
    if (page.length < 1000 || newer.length < page.length) break;
    before = page.at(-1).signature;
  }
  const updates = [];
  for (const { signature } of signatures) {
    const tx = await transaction(signature);
    if (tx.update) updates.push({ signature, metadata: tx.metadata });
  }
  return updates;
}

/** How many successful transactions wrote each mint's metadata account after `slot`. */
async function updatesPerMint(mints, slot) {
  const counts = [];
  for (const mint of mints) {
    const page = await call("getSignaturesForAddress", [await metadataAddress(mint), { limit: 100, commitment: "confirmed" }]);
    counts.push(page.filter((s) => s.slot > slot && !s.err).length);
  }
  return counts;
}

/** A transaction's fee and compute, and whether it is a URI update (UpdateMetadataAccountV2), and of which account. */
async function transaction(signature) {
  if (txCache.has(signature)) return txCache.get(signature);
  const tx = await call("getTransaction", [signature, { encoding: "json", maxSupportedTransactionVersion: 0, commitment: "confirmed" }]);
  const { accountKeys, instructions } = tx.transaction.message;
  const b58 = getBase58Encoder();
  const metadataIxs = instructions.filter((ix) => accountKeys[ix.programIdIndex] === TOKEN_METADATA);
  let limit = 0;
  for (const ix of instructions.filter((ix) => accountKeys[ix.programIdIndex] === COMPUTE_BUDGET).map((ix) => b58.encode(ix.data))) {
    if (ix[0] === 2) limit = new DataView(ix.buffer, ix.byteOffset).getUint32(1, true);
  }
  const update = metadataIxs.length === 1 && b58.encode(metadataIxs[0].data)[0] === UPDATE_METADATA_ACCOUNT_V2;
  const result = {
    update,
    metadata: update ? accountKeys[metadataIxs[0].accounts[0]] : null,
    fee: tx.meta.fee,
    used: tx.meta.computeUnitsConsumed,
    limit,
    signers: tx.transaction.signatures.length,
    slot: tx.slot,
  };
  txCache.set(signature, result);
  return result;
}

/** Fee and compute of every URI update this rehearsal landed, by collection, from the journals. */
async function costs() {
  const groupOf = new Map(fixtures.map((f) => [f.mint, f.shape]));
  for (const c of (await readJson(path.join(dir, "copies", "copies.json"), null)) ?? []) groupOf.set(c.mint, `${c.slug} copies`);
  const updates = [];
  for (const file of await journals(runs)) {
    const mintOf = new Map();
    for (const e of (await fs.readFile(file, "utf8")).split("\n").filter(Boolean).map((l) => JSON.parse(l))) {
      if (e.event === "sent") mintOf.set(e.signature, e.mint);
      if (e.event !== "landed") continue;
      const tx = await transaction(e.signature);
      if (tx.update && tx.slot > startSlot) updates.push({ ...tx, group: groupOf.get(mintOf.get(e.signature)) ?? "other" });
    }
  }
  const range = (xs) => {
    const sorted = [...xs].sort((a, b) => a - b);
    return `${sorted[0]}–${sorted.at(-1)}, median ${sorted[Math.floor(sorted.length / 2)]}`;
  };
  console.log(`\n${updates.length} URI updates landed in this rehearsal, each signed by ${[...new Set(updates.map((u) => u.signers))].join("/")} key(s):`);
  for (const group of [...new Set(updates.map((u) => u.group))].sort()) {
    const mine = updates.filter((u) => u.group === group);
    console.log(`  ${group}: ${mine.length} updates; fee ${range(mine.map((u) => u.fee))} lamports; compute used ${range(mine.map((u) => u.used))}`);
  }
  if (!updates.length) return;
  const limit = Math.max(...updates.map((u) => u.limit));
  const most = Math.max(...updates.map((u) => u.used));
  check(most <= 0.9 * limit, "every update used at most 90% of the compute units it asks for", `${most} of ${limit}`);
  console.log(`  fee per update for a limit of ${limit} compute units, by priority (micro-lamports a unit):`);
  for (const price of PRIORITIES) {
    const fee = 5000 + Math.ceil((limit * price) / 1e6);
    console.log(`    ${String(price).padStart(9)}  ${String(fee).padStart(6)} lamports, ${((fee * 1000) / 1e9).toFixed(4)} SOL per 1,000 updates`);
  }
}

async function journals(folder) {
  const found = [];
  for (const entry of await fs.readdir(folder, { withFileTypes: true }).catch(() => [])) {
    const full = path.join(folder, entry.name);
    if (entry.isDirectory()) found.push(...(await journals(full)));
    else if (entry.name === "sent.jsonl") found.push(full);
  }
  return found;
}

/**
 * An RPC in front of `upstream` that drops the sendTransaction calls `drop(n)` picks (n counts
 * them from 1), answering with the transaction's signature as if it had sent it.
 */
function droppingProxy(upstream, drop) {
  let sends = 0;
  let dropped = 0;
  const b58 = getBase58Decoder();
  const server = http.createServer(async (req, res) => {
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    const body = Buffer.concat(chunks);
    const request = JSON.parse(body);
    if (request.method === "sendTransaction" && drop(++sends)) {
      dropped++;
      const wire = Buffer.from(request.params[0], "base64");
      const signature = b58.decode(wire.subarray(1, 65));
      return res.writeHead(200, { "content-type": "application/json" }).end(JSON.stringify({ jsonrpc: "2.0", id: request.id, result: signature }));
    }
    try {
      const up = await fetch(upstream, { method: "POST", headers: { "content-type": "application/json" }, body });
      res.writeHead(up.status, { "content-type": "application/json" }).end(Buffer.from(await up.arrayBuffer()));
    } catch {
      res.writeHead(502).end();
    }
  });
  return new Promise((resolve) =>
    server.listen(0, "127.0.0.1", () => resolve({ url: `http://127.0.0.1:${server.address().port}`, dropped: () => dropped, close: () => server.close() })),
  );
}
