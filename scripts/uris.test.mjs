import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import fs from "node:fs/promises";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import { after, before, test } from "node:test";
import { promisify } from "node:util";
import { REPO, readManifest } from "./lib.mjs";

const run = promisify(execFile);
const uris = (...args) => run(process.execPath, [path.join(REPO, "scripts/uris.mjs"), ...args]);

// A JSON-RPC stand-in that answers getMultipleAccounts with an SPL mint of the supply set here.
const supplies = new Map();
let server;
let rpc;
before(async () => {
  server = http.createServer(async (req, res) => {
    let body = "";
    for await (const chunk of req) body += chunk;
    const { method, params } = JSON.parse(body);
    assert.equal(method, "getMultipleAccounts");
    const value = params[0].map((mint) => {
      if (!supplies.has(mint)) return null;
      const data = Buffer.alloc(82);
      data.writeBigUInt64LE(supplies.get(mint), 36);
      return { owner: "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA", data: [data.toString("base64"), "base64"] };
    });
    res.setHeader("content-type", "application/json");
    res.end(JSON.stringify({ jsonrpc: "2.0", id: 1, result: { context: { slot: 1 }, value } }));
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  rpc = `http://127.0.0.1:${server.address().port}`;
});
after(() => server.close());

// Three Piggy Girl Gang mints from the manifest, so their JSON is on record.
const [A, B, C] = [...(await readManifest("piggy-girl-gang.json.sha256")).keys()].slice(0, 3).map((p) => path.basename(p, ".json"));
const UA = "7NsngNMtXJNdHgeK4znQDZ5xVzT2nkGoGRGhMWApejCV";
const snapshot = (mint, fields = {}) => ({
  key: "MetadataV1",
  update_authority: UA,
  mint,
  name: "Piggy Girl Gang",
  symbol: "PGG",
  uri: `https://rk2cjjujjgvqwsmy.public.blob.vercel-storage.com/piggy-girl-gang-json/${mint}.json`,
  seller_fee_basis_points: 500,
  creators: [{ address: UA, verified: false, share: 100 }],
  primary_sale_happened: true,
  is_mutable: true,
  edition_nonce: 254,
  token_standard: null,
  collection: null,
  uses: null,
  collection_details: null,
  programmable_config: null,
  ...fields,
});
const newUri = (mint) => `https://assets.piggygang.net/piggy-girl-gang/json/${mint}.json`;

async function folder(files) {
  const dir = await fs.mkdtemp(path.join(os.tmpdir(), "uris-test-"));
  for (const [name, value] of Object.entries(files)) {
    await fs.mkdir(path.dirname(path.join(dir, name)), { recursive: true });
    await fs.writeFile(path.join(dir, name), JSON.stringify(value));
  }
  return dir;
}

const read = async (file) => JSON.parse(await fs.readFile(file, "utf8"));

test("plan writes a new-URIs file per Metaboss version, and check follows the update through", async () => {
  supplies.set(A, 1n).set(B, 1n).set(C, 0n);
  const dir = await folder({
    "mints.json": [A, B, C],
    [`before/${A}.json`]: snapshot(A, { token_standard: "NonFungible" }),
    [`before/${B}.json`]: snapshot(B),
    [`before/${C}.json`]: snapshot(C),
  });
  const out = path.join(dir, "plan");
  const { stdout } = await uris("plan", "piggy-girl-gang", "--mints", path.join(dir, "mints.json"), "--before", path.join(dir, "before"), "--rpc", rpc, "--out", out);
  assert.match(stdout, /2 live, 1 burned \(1 with their metadata left open\)/);
  assert.match(stdout, /0 already at their new URI, 0 refused, 2 to update/);

  assert.deepEqual(await read(path.join(out, "metaboss-0.49.0.json")), [{ mint_account: A, new_uri: newUri(A) }]);
  assert.deepEqual(await read(path.join(out, "metaboss-0.17.0.json")), [{ mint_account: B, new_uri: newUri(B) }]);
  assert.deepEqual(await read(path.join(out, "rollback/metaboss-0.17.0.json")), [{ mint_account: B, new_uri: snapshot(B).uri }]);
  assert.deepEqual((await read(path.join(out, "mints.json"))).sort(), [A, B].sort());

  const check = (afterDir, ...extra) => uris("check", out, "--after", afterDir, "--rpc", rpc, ...extra);
  // A updated, B not yet: exit 1.
  const halfway = await folder({ [`${A}.json`]: snapshot(A, { token_standard: "NonFungible", uri: newUri(A) }), [`${B}.json`]: snapshot(B) });
  await assert.rejects(check(halfway), (err) => err.code === 1 && /1 at their new URI, 1 not yet/.test(err.stdout));
  // B missing from the decode: what it holds is unknown, so check asks for a new decode, not a resend (exit 5).
  const unread = await folder({ [`${A}.json`]: snapshot(A, { token_standard: "NonFungible" }) });
  await assert.rejects(check(unread), (err) => err.code === 5 && /0 at their new URI, 1 not yet, 0 burned since the plan, 1 missing from --after/.test(err.stdout));
  // A stop still outranks it.
  const unreadAndChanged = await folder({ [`${A}.json`]: snapshot(A, { token_standard: "NonFungible", name: "other" }) });
  await assert.rejects(check(unreadAndChanged), (err) => err.code === 4 && /STOP .*changed more than the URI: name/.test(err.stdout));
  // Both updated: exit 0. Rolling back is then what is pending.
  const updated = await folder({ [`${A}.json`]: snapshot(A, { token_standard: "NonFungible", uri: newUri(A) }), [`${B}.json`]: snapshot(B, { uri: newUri(B) }) });
  assert.match((await check(updated)).stdout, /2 at their new URI, 0 not yet/);
  await assert.rejects(check(updated, "--rollback"), (err) => err.code === 1 && /0 at their old URI, 2 not yet/.test(err.stdout));
  // B burned since the plan, its metadata account closed: reported, not pending.
  supplies.set(B, 0n);
  const burned = await folder({ [`${A}.json`]: snapshot(A, { token_standard: "NonFungible", uri: newUri(A) }) });
  assert.match((await check(burned)).stdout, /1 burned since the plan/);
  // The same with its metadata account left open, even though it holds the new URI.
  assert.match((await check(updated)).stdout, /1 at their new URI, 0 not yet, 1 burned since the plan/);
  // Anything but the URI changed: stop.
  const changed = await folder({ [`${A}.json`]: snapshot(A, { token_standard: "NonFungible", uri: newUri(A), name: "other" }), [`${B}.json`]: snapshot(B, { uri: newUri(B) }) });
  await assert.rejects(check(changed), (err) => err.code === 4 && /STOP .*changed more than the URI: name/.test(err.stdout));
});

test("plan writes nothing when a live mint has no snapshot", async () => {
  supplies.set(A, 1n).set(B, 1n);
  const dir = await folder({ "mints.json": [A, B], [`before/${A}.json`]: snapshot(A) });
  const out = path.join(dir, "plan");
  await assert.rejects(
    uris("plan", "piggy-girl-gang", "--mints", path.join(dir, "mints.json"), "--before", path.join(dir, "before"), "--rpc", rpc, "--out", out),
    (err) => err.code === 3 && new RegExp(`refused ${B}: live, but --before has no snapshot`).test(err.stdout),
  );
  await assert.rejects(fs.stat(out), { code: "ENOENT" });
});

test("plan finds nothing to send once every live mint has its new URI", async () => {
  supplies.set(A, 1n).set(B, 0n);
  const dir = await folder({ "mints.json": [A, B], [`before/${A}.json`]: snapshot(A, { uri: newUri(A) }) });
  const { stdout } = await uris("plan", "piggy-girl-gang", "--mints", path.join(dir, "mints.json"), "--before", path.join(dir, "before"), "--rpc", rpc, "--out", path.join(dir, "plan"));
  assert.match(stdout, /1 live, 1 burned \(0 with their metadata left open\)/);
  assert.match(stdout, /1 already at their new URI, 0 refused, 0 to update/);
  assert.match(stdout, /nothing to send: every live mint already has its new URI/);
});

test("plan --only and --limit narrow the plan to a stage", async () => {
  supplies.set(A, 1n).set(B, 1n).set(C, 1n);
  const dir = await folder({ "mints.json": [A, B, C], "team.json": [B, C], [`before/${A}.json`]: snapshot(A), [`before/${B}.json`]: snapshot(B), [`before/${C}.json`]: snapshot(C) });
  const out = path.join(dir, "plan");
  const { stdout } = await uris("plan", "piggy-girl-gang", "--mints", path.join(dir, "mints.json"), "--only", path.join(dir, "team.json"), "--limit", "1", "--before", path.join(dir, "before"), "--rpc", rpc, "--out", out);
  assert.match(stdout, /0 refused, 2 to update\n {2}--limit 1: this stage plans the first 1 of them by address\n/);
  assert.match(stdout, /metaboss-0\.17\.0\.json \(1\)/);
  assert.deepEqual(await read(path.join(out, "mints.json")), [[B, C].sort()[0]]);
  await assert.rejects(fs.stat(path.join(out, "metaboss-0.49.0.json")), { code: "ENOENT" });
});

test("plan writes a new stage folder whole, and never into one that exists", async () => {
  supplies.set(A, 1n);
  const dir = await folder({ "mints.json": [A], [`before/${A}.json`]: snapshot(A), "stage-1/after-1/x.json": {} });
  const args = ["plan", "piggy-girl-gang", "--mints", path.join(dir, "mints.json"), "--before", path.join(dir, "before"), "--rpc", rpc];
  // An existing stage folder keeps what a send left in it.
  await assert.rejects(uris(...args, "--out", path.join(dir, "stage-1")), (err) => err.code === 2 && /stage-1 already exists/.test(err.stderr));
  assert.deepEqual(await fs.readdir(path.join(dir, "stage-1")), ["after-1"]);
  // A new one gets the whole set, and the folder it was written in is gone.
  await uris(...args, "--out", path.join(dir, "stage-2"));
  assert.deepEqual((await fs.readdir(path.join(dir, "stage-2"))).sort(), ["metaboss-0.17.0.json", "mints.json", "plan.json", "rollback"]);
  assert.deepEqual(await fs.readdir(path.join(dir, "stage-2", "rollback")), ["metaboss-0.17.0.json"]);
  // A plan that fails part way, here at plan.json, its last file, leaves no stage folder to send from.
  const failLast = `import fs from "node:fs/promises";
    const write = fs.writeFile;
    fs.writeFile = (file, ...rest) => (String(file).endsWith("plan.json") ? Promise.reject(new Error("no space left")) : write(file, ...rest));`;
  const failing = run(process.execPath, ["--import", `data:text/javascript,${encodeURIComponent(failLast)}`, path.join(REPO, "scripts/uris.mjs"), ...args, "--out", path.join(dir, "stage-3")]);
  await assert.rejects(failing, /no space left/);
  assert.deepEqual((await fs.readdir(dir)).sort(), ["before", "mints.json", "stage-1", "stage-2"]);
});

test("plan refuses a slug vercel.json does not serve, and a collection with no manifest", async () => {
  const dir = await folder({ "mints.json": [A] });
  const args = ["--mints", path.join(dir, "mints.json"), "--before", dir, "--rpc", rpc, "--out", path.join(dir, "plan")];
  await assert.rejects(uris("plan", "piggy-dao", ...args), (err) => err.code === 2 && /does not serve this folder/.test(err.stderr));
  // With pig-mud's manifest read as empty, whatever the repo's own holds.
  const emptyManifest = `import fs from "node:fs/promises";
    const read = fs.readFile;
    fs.readFile = (file, ...rest) => (String(file).endsWith("pig-mud.json.sha256") ? Promise.resolve("") : read(file, ...rest));`;
  const planned = run(process.execPath, ["--import", `data:text/javascript,${encodeURIComponent(emptyManifest)}`, path.join(REPO, "scripts/uris.mjs"), "plan", "pig-mud", ...args]);
  await assert.rejects(planned, (err) => err.code === 2 && /pig-mud\.json\.sha256 lists nothing/.test(err.stderr));
});
