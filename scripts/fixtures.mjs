// Mints the fixtures for the metadata-update rehearsal (PIG-204): Token Metadata NFTs shaped like
// each collection's mainnet tokens, so the update meets accounts like the ones it will meet on
// mainnet. Devnet, or the local validator (pnpm localnet) to try the steps without devnet SOL.
//
//   pnpm fixtures [--cluster devnet|localnet] [--count <n>] [<slug> ...]
//
// Each collection (all three by default) copies one live mainnet NFT, read and never signed:
// symbol, royalty and creator shares as they are, its name and URI with the fixture's number and
// mint (fixtureData() in metadata.mjs). The keys only the team holds get stand-ins in
// .tools/<cluster>/keys/, made when missing:
//
//   update-authority-keypair.json        mints every fixture, so it is their update authority, and
//                                        stays an unverified creator with share 100, as on mainnet
//   creator-<mainnet address>-keypair.json  the creator verified on mainnet; it signs each fixture
//                                        after the mint (`metaboss sign one`)
//   team-keypair.json, holder-keypair.json  hold fixtures 1-10 and 11-n of each collection, so a
//                                        stage-1 pick (--owner) and a holder's burn can be rehearsed
//
// Every fixture stands in for one mint of the piggy-girl-gang manifest, the only one uploaded so
// far, and .tools/<cluster>/<slug>.map.json records which, for `pnpm uris --map`. Each fixture's
// mint keypair is made and recorded in .tools/<cluster>/fixtures.json before its mint is sent, so
// a rerun goes on from the chain: it mints what is not there, signs what is unsigned and checks
// every fixture against its sample. The update authority pays for everything (0.02 SOL a fixture,
// mostly rent and Token Metadata's 0.01 SOL creation fee); on localnet it is airdropped what it needs.
import path from "node:path";
import { parseArgs } from "node:util";
import { clusterOf, mintsHeldBy, readNfts, redact, rpc, rpcUrl } from "./chain.mjs";
import { newKeypair, ORIGIN, REPO, pool, readJson, readManifest, run as runCommand, setsOf, sleep, writeJson } from "./lib.mjs";
import { fixtureData, fixtureExpected, mismatches } from "./metadata.mjs";

const USAGE = "usage: pnpm fixtures [--cluster devnet|localnet] [--count <n>] [<slug> ...]";
// One live mainnet NFT per collection, whose account each fixture copies.
const SAMPLES = {
  "piggy-sol-gang": "CVqmUYDPX4FgVjoTCLASdt4Nz3TUgKEV8KCYoxrwcUuv",
  "piggy-girl-gang": "Dk1cJAAYPMa6Y39Qs31Jo8EofTJqJFFE62FXDdtyRQmN",
  "pig-mud": "HM1MP6f13C5NjZHV6WBGgXXPnP9jbu6DyPpKVpCxGuiz",
};
const MAINNET_AUTHORITY = "7NsngNMtXJNdHgeK4znQDZ5xVzT2nkGoGRGhMWApejCV";
const MANIFEST = "piggy-girl-gang";
const TEAM_FIXTURES = 10;
const LAMPORTS = 1_000_000_000;
// What the update authority pays per fixture, rounded up: rent for the mint, token, metadata and
// edition accounts, Token Metadata's creation fee and the transaction fee.
const PER_FIXTURE = 0.025 * LAMPORTS;
// Keys that sign (the stand-ins, and the holder for burns) are topped up to this from the authority.
const TOP_UP = 0.01 * LAMPORTS;
const METABOSS = path.join(REPO, ".tools", "bin", "metaboss");
const CONCURRENCY = 3;

function fail(message) {
  console.error(message);
  process.exit(2);
}

const { values: opts, positionals } = parseArgs({
  allowPositionals: true,
  options: { cluster: { type: "string", default: "devnet" }, count: { type: "string", default: "20" } },
});
if (!["devnet", "localnet"].includes(opts.cluster)) fail(`--cluster ${opts.cluster}: fixtures are made on devnet or localnet only\n${USAGE}`);
const count = Number(opts.count);
if (!Number.isInteger(count) || count < 1 || count > 100) fail("--count: a whole number from 1 to 100");
const shapes = positionals.length ? positionals : Object.keys(SAMPLES);
for (const shape of shapes) if (!SAMPLES[shape]) fail(`${shape}: no mainnet sample; expected one of ${Object.keys(SAMPLES).join(", ")}`);

const url = rpcUrl(opts.cluster);
const call = rpc(url);
const cluster = await clusterOf(call, url);
if (cluster !== opts.cluster) fail(`the RPC serves ${cluster}, not ${opts.cluster}`);
const version = await run(METABOSS, ["--version"]).catch(() => ({ out: "" }));
if (version.out.trim() !== "Metaboss 0.49.0") fail("the pinned Metaboss is not installed: pnpm metaboss:install");

const dir = path.join(REPO, ".tools", cluster);

// Each sample as mainnet has it now: the shape must still be the one the stand-ins replace.
const mainnetUrl = rpcUrl("mainnet-beta");
const mainnet = rpc(mainnetUrl);
if ((await clusterOf(mainnet, mainnetUrl)) !== "mainnet-beta") fail("MAINNET_RPC_URL does not serve mainnet-beta");
const samples = {};
for (const [shape, row] of (await readNfts(mainnet, shapes.map((s) => SAMPLES[s]))).map((row, i) => [shapes[i], row])) {
  if (row.mintAccount?.supply !== 1n || !row.metadata) fail(`${shape}: sample ${row.mint} is no longer a live NFT on mainnet; pick another`);
  if (row.metadata.updateAuthority !== MAINNET_AUTHORITY) fail(`${shape}: sample ${row.mint} answers to ${row.metadata.updateAuthority}`);
  samples[shape] = row;
}

const keys = { authority: await key("update-authority"), team: await key("team"), holder: await key("holder") };
// mainnet creator -> the key standing in for it
const standIns = new Map([[MAINNET_AUTHORITY, keys.authority]]);
for (const row of Object.values(samples)) {
  for (const c of row.metadata.creators ?? []) if (!standIns.has(c.address)) standIns.set(c.address, await key(`creator-${c.address}`));
}
const standInAddresses = Object.fromEntries([...standIns].map(([mainnetAddress, k]) => [mainnetAddress, k.address]));

// Record every fixture, mint keypair included, before anything is sent.
const recordsFile = path.join(dir, "fixtures.json");
const records = await readJson(recordsFile, []);
const manifestKeys = [...(await readManifest(setsOf(MANIFEST).json.manifest)).keys()].map((p) => path.basename(p, ".json"));
const used = new Set(records.map((r) => r.key));
const freeKeys = manifestKeys.filter((k) => !used.has(k));
for (const shape of shapes) {
  for (let n = 1; n <= count; n++) {
    if (records.some((r) => r.shape === shape && r.n === n)) continue;
    const role = n <= TEAM_FIXTURES ? "team" : "holder";
    const mint = await newKeypair(mintFile({ shape, n }));
    const { name, uri } = fixtureData(samples[shape], { n, mint, standIns: standInAddresses });
    records.push({ shape, n, mint, name, uri, key: freeKeys.shift(), role, owner: keys[role].address });
    records.sort((a, b) => Object.keys(SAMPLES).indexOf(a.shape) - Object.keys(SAMPLES).indexOf(b.shape) || a.n - b.n);
    await writeJson(recordsFile, records);
  }
}
const wanted = records.filter((r) => shapes.includes(r.shape));
for (const r of wanted.filter((r) => !r.uri)) Object.assign(r, (({ name, uri }) => ({ name, uri }))(fixtureData(samples[r.shape], { n: r.n, mint: r.mint, standIns: standInAddresses })));
await writeJson(recordsFile, records);

let rows = await readNfts(call, wanted.map((r) => r.mint));
const toMint = wanted.filter((r, i) => !rows[i].mintAccount);
const signers = [...new Set([...standIns.values()].filter((k) => k !== keys.authority))];
const startBalance = await balance(keys.authority.address);
const topUps = await Promise.all([...signers, keys.holder].map(async (k) => ((await balance(k.address)) < TOP_UP / 2 ? TOP_UP : 0)));
const need = toMint.length * PER_FIXTURE + topUps.reduce((a, b) => a + b, 0);
if (startBalance < need) {
  if (cluster === "localnet") await airdrop(keys.authority.address, need - startBalance + LAMPORTS);
  else fail(`${keys.authority.address} holds ${sol(startBalance)} SOL; ${toMint.length} fixtures and the top-ups need about ${sol(need)}. Send it devnet SOL (https://faucet.solana.com) and run this again.`);
}
const before = await balance(keys.authority.address);
for (const [i, k] of [...signers, keys.holder].entries()) {
  if (topUps[i]) {
    await solana(["transfer", "--from", keys.authority.file, "--fee-payer", keys.authority.file, "--allow-unfunded-recipient", "--commitment", "confirmed", k.address, sol(topUps[i])]);
    console.log(`  sent ${sol(topUps[i])} SOL to ${k.name} ${k.address}`);
  }
}

const failures = [];
if (toMint.length) console.log(`minting ${toMint.length} fixtures on ${cluster}`);
await pool(toMint, CONCURRENCY, async (r) => {
  const dataFile = path.join(dir, "nft-data", `${r.shape}-${r.n}.json`);
  await writeJson(dataFile, fixtureData(samples[r.shape], { n: r.n, mint: r.mint, standIns: standInAddresses }));
  // The data file has no primary-sale flag: Metaboss sets it only when told to.
  const sale = samples[r.shape].metadata.primarySaleHappened ? ["--primary-sale-happened"] : [];
  const { code, out } = await run(METABOSS, ["mint", "one", "-r", url, "-k", keys.authority.file, "-d", dataFile, "-R", r.owner, "--mint-path", mintFile(r), ...sale]);
  const minted = /Mint account: "?([1-9A-HJ-NP-Za-km-z]{32,44})/.exec(out)?.[1];
  if (code === 0 && minted === r.mint) console.log(`  minted ${r.shape} #${r.n} ${r.mint}`);
  else failures.push(`${r.shape} #${r.n} ${r.mint}: metaboss mint one exited ${code}\n${indent(out)}`);
});

// The stand-ins sign for the creators verified on mainnet.
rows = await readNfts(call, wanted.map((r) => r.mint));
const toSign = [];
wanted.forEach((r, i) => {
  const md = rows[i].metadata;
  if (!md) return;
  samples[r.shape].metadata.creators.forEach((c, j) => {
    if (c.verified && !md.creators?.[j]?.verified) toSign.push({ r, signer: standIns.get(c.address) });
  });
});
if (toSign.length) console.log(`signing ${toSign.length} fixtures as their stand-in creators`);
await pool(toSign, CONCURRENCY, async ({ r, signer }) => {
  const { code, out } = await run(METABOSS, ["sign", "one", "-r", url, "-k", signer.file, "-a", r.mint]);
  if (code === 0) console.log(`  signed ${r.shape} #${r.n} as ${signer.name}`);
  else failures.push(`${r.shape} #${r.n} ${r.mint}: metaboss sign one exited ${code}\n${indent(out)}`);
});

// Check every fixture against its sample, and write the maps the planner reads.
rows = await readNfts(call, wanted.map((r) => r.mint));
const held = { team: await mintsHeldBy(call, keys.team.address), holder: await mintsHeldBy(call, keys.holder.address) };
for (const shape of shapes) {
  const mine = wanted.map((r, i) => ({ r, row: rows[i] })).filter(({ r }) => r.shape === shape);
  const tally = { ready: 0, burned: 0, original: 0, new: 0, other: 0 };
  for (const { r, row } of mine) {
    const data = fixtureData(samples[shape], { n: r.n, mint: r.mint, standIns: standInAddresses });
    const label = `${shape} #${r.n} ${r.mint}`;
    if (!row.mintAccount) {
      failures.push(`${label}: not minted`);
      continue;
    }
    if (row.mintAccount.supply === 0n) {
      tally.burned++;
      continue;
    }
    if (!row.metadata) {
      failures.push(`${label}: no metadata account`);
      continue;
    }
    const wrong = mismatches(row.metadata, fixtureExpected(samples[shape], data, keys.authority.address));
    if (!held[r.role].has(r.mint)) wrong.push(`not held by the ${r.role} key ${r.owner}`);
    if (wrong.length) failures.push(`${label}:\n${indent(wrong.join("\n"))}`);
    else tally.ready++;
    const uri = row.metadata.uri;
    tally[uri === r.uri ? "original" : uri === `${ORIGIN}/${setsOf(MANIFEST).json.folder}/${r.key}.json` ? "new" : "other"]++;
  }
  const map = Object.fromEntries(mine.map(({ r }) => [r.key, r.mint]));
  await writeJson(path.join(dir, `${shape}.map.json`), map);
  console.log(
    `${shape}: ${mine.length} fixtures, ${tally.ready} ready, ${tally.burned} burned; URIs ${tally.original} original, ${tally.new} at ${ORIGIN}, ${tally.other} other`,
  );
}
const spent = before - (await balance(keys.authority.address));
if (toMint.length) console.log(`the update authority spent ${sol(spent)} SOL, ${sol(spent / toMint.length)} per fixture minted`);
console.log(`\nupdate authority ${keys.authority.address}; plan a collection's run with`);
for (const shape of shapes) {
  const where = path.relative(process.cwd(), dir);
  console.log(`  pnpm uris ${MANIFEST} --cluster ${cluster} --authority ${keys.authority.address} --map ${where}/${shape}.map.json --out runs/${cluster}/${shape}`);
}
if (samples["piggy-girl-gang"]?.metadata.tokenStandard === null) {
  console.log("note: Piggy Girl Gang's mainnet accounts have no master edition and no token standard, which a fixture cannot copy; pnpm localnet loads copies of real ones");
}
if (failures.length) {
  console.error(`\n${failures.length} problems:\n${failures.join("\n")}`);
  process.exitCode = 1;
}

/** A key in .tools/<cluster>/keys/, made if missing. */
async function key(name) {
  const file = path.join(dir, "keys", `${name}-keypair.json`);
  return { name, file, address: await newKeypair(file) };
}

function mintFile(r) {
  return path.join(dir, "mints", `${r.shape}-${r.n}-keypair.json`);
}

async function balance(address) {
  return (await call("getBalance", [address, { commitment: "confirmed" }])).value;
}

async function airdrop(address, lamports) {
  const signature = await call("requestAirdrop", [address, Math.ceil(lamports), { commitment: "confirmed" }]);
  for (let i = 0; i < 60; i++) {
    const { value } = await call("getSignatureStatuses", [[signature]]);
    if (value[0]?.err) throw new Error(`airdrop failed: ${JSON.stringify(value[0].err)}`);
    if (["confirmed", "finalized"].includes(value[0]?.confirmationStatus)) return;
    await sleep(500);
  }
  throw new Error("airdrop not confirmed after 30 s");
}

/** Runs the Solana CLI against this cluster as the update authority. */
async function solana(args) {
  const { code, out } = await run("solana", [...args, "-u", url, "-k", keys.authority.file]);
  if (code !== 0) throw new Error(`solana ${args[0]} exited ${code}:\n${indent(out)}`);
  return out;
}

/** Runs a command, with the RPC URL and any API key taken out of what it prints. */
async function run(command, args) {
  const result = await runCommand(command, args);
  return { ...result, out: redact(result.out, url) };
}

function sol(lamports) {
  return (lamports / LAMPORTS).toFixed(6);
}

function indent(text) {
  return text.trim().replace(/^/gm, "    ");
}
