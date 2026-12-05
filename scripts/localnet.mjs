// Starts a local validator for the rehearsal (PIG-204), running mainnet's Token Metadata program
// with copies of real mainnet NFTs in it, so the update meets the exact accounts it will meet on
// mainnet. Devnet fixtures cannot stand in for all of them: Piggy Girl Gang's mints have no master
// edition and no token standard, a shape nothing mints any more.
//
//   pnpm localnet
//
// It reads each NFT in COPIES from mainnet (MAINNET_RPC_URL, else the public RPC; reads only): the
// mint, the metadata account, and the master edition if there is one. In each metadata account the
// update authority is swapped for .tools/localnet/keys/update-authority-keypair.json (made if
// missing), the key the rehearsal signs with; every other byte stays as on mainnet. The accounts go
// to .tools/localnet/copies/accounts/, with copies.json and a <slug>.map.json per collection for
// `pnpm uris --map`. Then solana-test-validator runs in the foreground on a fresh ledger in
// .tools/localnet/ledger, cloning Token Metadata from mainnet as it starts; Ctrl-C stops it, and
// the next start begins afresh. In another terminal: pnpm fixtures --cluster localnet, then
// pnpm rehearse --cluster localnet.
import { spawn } from "node:child_process";
import fs from "node:fs/promises";
import path from "node:path";
import { address, getAddressEncoder, getProgramDerivedAddress } from "@solana/kit";
import { clusterOf, decodeMetadata, decodeMint, metadataAddress, rpc, rpcUrl, SPL_TOKEN, TOKEN_METADATA } from "./chain.mjs";
import { newKeypair, readManifest, REPO, setsOf, sleep, writeJson } from "./lib.mjs";

// Picked from a read of every live mint on 2026-12-05, to cover each shape of account there is.
const COPIES = {
  // All 4,416 live mints: no master edition, no token standard, 607-byte metadata.
  "piggy-girl-gang": [
    "xHiFdRaANj314ExfXY2YYprWcK9Mn8dYh1GExg5vgB7",
    "yPuZNggF4AzF4NqZaSWTxGrwnUzSNu5ECLkiABNSR7h",
    "yXQHQBfLmjYHiweQbRVmSBfVdq3JKNBU6CTAcpAUsBd",
    "ygnMdUdG5MQ1gLdBAYLdXnER71zrBnMPjj3QTCNnPhM",
    "yqwaJeYWeMwXzULmcws4QTCpCAERZgMX9jfSxZr3BWi",
    "z4dyXmJT3RTg74gLWTHtyeFVamVby4nQQMLs7cbqxpx",
    "zTdtK89VQ9vymB6YvG4EvokhbBQjufL5YwbyTFQwyH5",
    "zeVXzpHbYnQMzacbN3PBk4x6CuT3q5D7Aq7azoZQA6j",
  ],
  // 7,825 of 7,841 live mints are NonFungible with a master edition; the other 16, whose URIs
  // were on shdw-drive, have a master edition and no token standard (the last two here).
  "piggy-sol-gang": [
    "CVqmUYDPX4FgVjoTCLASdt4Nz3TUgKEV8KCYoxrwcUuv",
    "688ZXQ49k8numws1xGrisSEfKH7vh9afRuUoMBVbCHPT",
    "F8qpvx7aTxxSmTFK6LTDQgoqLKYfqYRCsCxThQgopFm3",
    "AS6Fbvinh98VNCqV2u7TVYqF6Tf4bTfckSUSPzQoP9BD",
    "HBCaEg7sJq6cdSycdRidALoF4YTrCzd7fLVaSpH2Nszq",
  ],
  // All 1,995 live mints: NonFungible with a master edition.
  "pig-mud": ["HM1MP6f13C5NjZHV6WBGgXXPnP9jbu6DyPpKVpCxGuiz", "8DPHJiGdXZNMVQdrfcfDub3R18V4YWy8jsWxcECxfxH3", "5ZTfVj9JwNPfWP2JDvrWN2mz93vjT2ZstWqnLdYVTnkY"],
};
const MAINNET_AUTHORITY = "7NsngNMtXJNdHgeK4znQDZ5xVzT2nkGoGRGhMWApejCV";
// Only Piggy Girl Gang's JSON is uploaded so far, so the other copies borrow keys from the end
// of its manifest (fixtures take theirs from the start), the way fixtures do.
const MANIFEST = "piggy-girl-gang";
const LOCAL = "http://127.0.0.1:8899";
// The validator clones Token Metadata over the public RPC: its URL is on the command line.
const PUBLIC_MAINNET = "https://api.mainnet-beta.solana.com";

function fail(message) {
  console.error(message);
  process.exit(2);
}

if (await healthy()) fail(`something already answers on ${LOCAL}: stop that validator first`);
const dir = path.join(REPO, ".tools", "localnet");
const copies = path.join(dir, "copies");
const authority = await newKeypair(path.join(dir, "keys", "update-authority-keypair.json"));

const mainnetUrl = rpcUrl("mainnet-beta");
const mainnet = rpc(mainnetUrl);
if ((await clusterOf(mainnet, mainnetUrl)) !== "mainnet-beta") fail("MAINNET_RPC_URL does not serve mainnet-beta");
const encoder = getAddressEncoder();
const listed = Object.entries(COPIES).flatMap(([slug, mints]) => mints.map((mint) => ({ slug, mint })));
for (const copy of listed) {
  copy.metadata = await metadataAddress(copy.mint);
  [copy.edition] = await getProgramDerivedAddress({
    programAddress: address(TOKEN_METADATA),
    seeds: ["metadata", encoder.encode(address(TOKEN_METADATA)), encoder.encode(address(copy.mint)), "edition"],
  });
}
const keys = listed.flatMap((c) => [c.mint, c.metadata, c.edition]);
const accounts = [];
for (let i = 0; i < keys.length; i += 99) {
  const { value } = await mainnet("getMultipleAccounts", [keys.slice(i, i + 99), { encoding: "base64", commitment: "finalized" }]);
  accounts.push(...value);
}

await fs.rm(copies, { recursive: true, force: true });
const borrowed = [...(await readManifest(setsOf(MANIFEST).json.manifest)).keys()]
  .map((p) => path.basename(p, ".json"))
  .filter((key) => !COPIES[MANIFEST].includes(key))
  .reverse();
const maps = {};
const record = [];
for (const [i, copy] of listed.entries()) {
  const [mint, metadata, edition] = accounts.slice(3 * i, 3 * i + 3);
  const data = metadata && Buffer.from(metadata.data[0], "base64");
  const md = data && decodeMetadata(data);
  if (mint?.owner !== SPL_TOKEN || decodeMint(Buffer.from(mint.data[0], "base64"))?.supply !== 1n || !md) fail(`${copy.slug} ${copy.mint} is no longer a live NFT on mainnet; pick another`);
  if (md.updateAuthority !== MAINNET_AUTHORITY) fail(`${copy.slug} ${copy.mint} answers to ${md.updateAuthority}`);
  encoder.encode(address(authority)).forEach((b, j) => (data[1 + j] = b));
  await writeAccount(copy.mint, mint);
  await writeAccount(copy.metadata, { ...metadata, data: [data.toString("base64"), "base64"] });
  if (edition) await writeAccount(copy.edition, edition);
  maps[copy.slug] ??= {};
  maps[copy.slug][copy.slug === MANIFEST ? copy.mint : borrowed.shift()] = copy.mint;
  record.push({ slug: copy.slug, mint: copy.mint, metadata: copy.metadata, name: md.name, tokenStandard: md.tokenStandard, masterEdition: Boolean(edition), bytes: data.length });
}
for (const [slug, map] of Object.entries(maps)) await writeJson(path.join(copies, `${slug}.map.json`), map);
await writeJson(path.join(copies, "copies.json"), record);
for (const slug of Object.keys(COPIES)) {
  const mine = record.filter((r) => r.slug === slug);
  const shapes = {};
  for (const r of mine) {
    const shape = `${r.masterEdition ? "master edition" : "no master edition"}, ${r.tokenStandard ?? "no token standard"}, ${r.bytes} bytes`;
    shapes[shape] = (shapes[shape] ?? 0) + 1;
  }
  console.log(`${slug}: ${mine.length} copies (${Object.entries(shapes).map(([s, n]) => `${n} ${s}`).join("; ")})`);
}

const ledger = path.join(dir, "ledger");
await fs.rm(ledger, { recursive: true, force: true });
const validator = spawn(
  "solana-test-validator",
  ["--reset", "--quiet", "--ledger", ledger, "--url", PUBLIC_MAINNET, "--clone-upgradeable-program", TOKEN_METADATA, "--account-dir", path.join(copies, "accounts")],
  { stdio: ["ignore", "inherit", "inherit"] },
);
validator.on("error", (err) => fail(`solana-test-validator: ${err.message}`));
validator.on("exit", (code, signal) => {
  console.log(`solana-test-validator stopped (${signal ?? `exit ${code}`})`);
  process.exit(code ?? 0);
});
for (const signal of ["SIGINT", "SIGTERM"]) process.on(signal, () => validator.kill("SIGINT"));

for (let i = 0; i < 120 && !(await healthy()); i++) await sleep(500);
if (!(await healthy())) {
  validator.kill("SIGINT");
  fail(`solana-test-validator did not come up on ${LOCAL}`);
}
const local = rpc(LOCAL);
const { value } = await local("getMultipleAccounts", [record.map((r) => r.metadata), { encoding: "base64" }]);
if (value.some((a) => !a)) fail("the validator is up without some of the copies");
console.log(`\nlocalnet is up at ${LOCAL} with ${record.length} copies of mainnet NFTs, update authority ${authority}`);
console.log("in another terminal: pnpm fixtures --cluster localnet, then pnpm rehearse --cluster localnet; Ctrl-C here stops it");

async function writeAccount(pubkey, account) {
  const data = Buffer.from(account.data[0], "base64");
  await writeJson(path.join(copies, "accounts", `${pubkey}.json`), {
    pubkey,
    account: { lamports: account.lamports, data: [data.toString("base64"), "base64"], owner: account.owner, executable: false, rentEpoch: 0, space: data.length },
  });
}

async function healthy() {
  try {
    const res = await fetch(LOCAL, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ jsonrpc: "2.0", id: 1, method: "getHealth" }) });
    return (await res.json()).result === "ok";
  } catch {
    return false;
  }
}
