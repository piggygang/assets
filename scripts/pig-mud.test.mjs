import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import fs from "node:fs/promises";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import { test } from "node:test";
import { promisify } from "node:util";
import { REPO, parseManifest, sha256 } from "./lib.mjs";
import { DESCRIPTION, IMAGE, assetProblems, mudToken, tokenProblems } from "./pig-mud.mjs";

const run = promisify(execFile);

const LIVE = "HM1MP6f13C5NjZHV6WBGgXXPnP9jbu6DyPpKVpCxGuiz";
const BURNED = "CUZGKU6VcbNDJ38GMJbkbN8vU2Rgd7TU18XQRk5wHvp5";
const CREATORS = [
  { address: "5uJo36TpiSjGCjLQXvyqCugZRJAPWs4F97m68hrxV6bJ", share: 0, verified: true },
  { address: "7NsngNMtXJNdHgeK4znQDZ5xVzT2nkGoGRGhMWApejCV", share: 100, verified: false },
];

// Shaped like a Pig Mud in DAS, with the fields the build reads and the dead links it must not copy.
const asset = (id, number, fields = {}) => ({
  id,
  content: {
    json_uri: `https://shdw-drive.genesysgo.net/4BmrpDTtePAebAUXpZSdR2KCM6ziU6eL1wQZa2US8wKx/${number}.json`,
    metadata: { name: `Pig Mud #${number}`, symbol: "PMUD", token_standard: "NonFungible" },
    links: { external_url: "https://piggygang.com" },
  },
  royalty: { basis_points: 500 },
  creators: CREATORS,
  token_info: { supply: 1 },
  ...fields,
});
const named = (metadata) => asset(LIVE, 2, { content: { metadata: { name: "Pig Mud #2", symbol: "PMUD", ...metadata } } });

test("a Pig Mud's JSON has the chain's name, creators and royalty, and our image and link", () => {
  const token = mudToken(asset(LIVE, 2));
  assert.deepEqual(token, {
    name: "Pig Mud #2",
    symbol: "PMUD",
    description: DESCRIPTION,
    image: "https://assets.piggygang.net/pig-mud/images/mud.png",
    external_url: "https://piggygang.net",
    attributes: [],
    seller_fee_basis_points: 500,
    properties: {
      files: [{ uri: IMAGE, type: "image/png" }],
      category: "image",
      creators: [
        { address: "5uJo36TpiSjGCjLQXvyqCugZRJAPWs4F97m68hrxV6bJ", share: 0 },
        { address: "7NsngNMtXJNdHgeK4znQDZ5xVzT2nkGoGRGhMWApejCV", share: 100 },
      ],
    },
  });
  assert.match(token.description, /piggygang\.net/);
  assert.deepEqual(tokenProblems(token), []);
});

test("the generated JSON is held to the link and Metaplex checks", () => {
  const token = mudToken(asset(LIVE, 2, { creators: [CREATORS[0]] }));
  assert.deepEqual(tokenProblems(token), ["properties.creators: expected shares that add up to 100"]);
  const other = mudToken(asset(LIVE, 2));
  other.image = `https://assets.piggygang.net/pig-mud/images/${LIVE}.png`;
  assert.match(tokenProblems(other)[0], /^image is .*, expected https:\/\/assets\.piggygang\.net\/pig-mud\/images\/mud\.png$/);
});

test("only a Pig Mud is taken from DAS", () => {
  assert.deepEqual(assetProblems(asset(LIVE, 2), LIVE), []);
  assert.deepEqual(assetProblems(undefined, LIVE), ["DAS has nothing for it"]);
  assert.match(assetProblems(asset(BURNED, 2), LIVE)[0], /DAS answered with/);
  for (const name of ["Pig Mud", "Pig Mud #", "Pig Mud #02", "Pig Mud #2 ", "Piggy SOL Gang #2", undefined]) {
    assert.match(assetProblems(named({ name }), LIVE)[0], /^its name is/, String(name));
  }
  assert.match(assetProblems(named({ symbol: "PSG" }), LIVE)[0], /^its symbol is "PSG"/);
  assert.match(assetProblems(asset(LIVE, 2, { creators: [{ ...CREATORS[0], verified: false }, CREATORS[1]] }), LIVE)[0], /isn't its verified creator/);
  assert.match(assetProblems(asset(LIVE, 2, { creators: undefined }), LIVE)[0], /isn't its verified creator/);
  assert.deepEqual(assetProblems(asset(LIVE, 2, { royalty: undefined }), LIVE), ["DAS has no royalty for it"]);
});

/** A DAS endpoint holding `assets`. Like the real one, its batch answer is null for those in `notInBatch`. */
async function das(t, assets, notInBatch = []) {
  const server = http.createServer(async (req, res) => {
    let body = "";
    for await (const chunk of req) body += chunk;
    const { method, params } = JSON.parse(body);
    const find = (id) => assets.find((a) => a.id === id) ?? null;
    const result = method === "getAssetBatch" ? params.ids.map((id) => (notInBatch.includes(id) ? null : find(id))) : find(params.id);
    res.setHeader("content-type", "application/json");
    res.end(JSON.stringify(result ? { result } : { error: { code: -32000, message: "Database Error: RecordNotFound Error: Asset not found" } }));
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  t.after(() => server.close());
  return `http://127.0.0.1:${server.address().port}`;
}

async function folder(mints) {
  const dir = await fs.mkdtemp(path.join(os.tmpdir(), "assets-test-"));
  await fs.writeFile(path.join(dir, "mints.json"), JSON.stringify(mints));
  return dir;
}

const build = (dir, rpc, ...args) => run(process.execPath, [path.join(REPO, "scripts/build-pig-mud.mjs"), "--mints", path.join(dir, "mints.json"), "--rpc", rpc, ...args]);
// A burned mint as the public endpoint gives it, and as one that sets the flag and leaves token_info out.
const burned = asset(BURNED, 11, { burnt: false, token_info: { supply: 0 } });
const flagged = asset(BURNED, 11, { burnt: true, token_info: undefined });

test("the build writes a file for every listed mint, burned ones too, that upload takes", async (t) => {
  const dir = await folder([LIVE, BURNED]);
  const rpc = await das(t, [asset(LIVE, 2), burned], [BURNED]);
  const out = path.join(dir, "out");

  const dry = await build(dir, rpc);
  assert.match(dry.stdout, /2 mints, 1 of them burned\n {2}2 files built/);
  assert.deepEqual(await fs.readdir(dir), ["mints.json"]);
  assert.match((await build(dir, await das(t, [asset(LIVE, 2), flagged]))).stdout, /2 mints, 1 of them burned\n {2}2 files built/);

  await build(dir, rpc, "--out", out);
  assert.deepEqual((await fs.readdir(path.join(out, "pig-mud"))).sort(), ["json", "json.sha256"]);
  const written = await fs.readFile(path.join(out, `pig-mud/json/${BURNED}.json`), "utf8");
  assert.equal(written, JSON.stringify(mudToken(burned), null, 2));
  const recorded = parseManifest(await fs.readFile(path.join(out, "pig-mud/json.sha256"), "utf8"));
  assert.deepEqual([...recorded.keys()], [`pig-mud/json/${BURNED}.json`, `pig-mud/json/${LIVE}.json`]);
  assert.equal(recorded.get(`pig-mud/json/${BURNED}.json`), sha256(written));
  await assert.rejects(build(dir, rpc, "--out", out), (err) => err.code === 2 && /already exists/.test(err.stderr));

  await fs.mkdir(path.join(out, "pig-mud/images"));
  await fs.writeFile(path.join(out, "pig-mud/images/mud.png"), "test image");
  const env = { ...process.env };
  delete env.BLOB_READ_WRITE_TOKEN;
  const upload = await run(process.execPath, [path.join(REPO, "scripts/upload.mjs"), "pig-mud", "--from", out, "--dry-run"], { env });
  assert.match(upload.stdout, /pig-mud: 3 files under/);
});

test("a mint DAS doesn't have, or a name used twice, stops the build", async (t) => {
  const dir = await folder([LIVE, BURNED]);
  const out = path.join(dir, "out");
  const stops = (rpc, why) =>
    assert.rejects(build(dir, rpc, "--out", out), (err) => {
      assert.equal(err.code, 1);
      assert.match(err.stdout, why);
      assert.match(err.stdout, /nothing written/);
      return true;
    });
  await stops(await das(t, [asset(LIVE, 2)]), new RegExp(`${BURNED}\\.json: DAS has nothing for it`));
  await stops(await das(t, [asset(LIVE, 2), asset(BURNED, 2)]), new RegExp(`Pig Mud #2 is also ${BURNED}`));
  await assert.rejects(fs.stat(out), { code: "ENOENT" });
});

test("the build refuses a bad mint list and an empty --out", async () => {
  const rpc = "http://127.0.0.1:9";
  await assert.rejects(build(await folder([LIVE, LIVE]), rpc), (err) => err.code === 2 && /lists a mint twice/.test(err.stderr));
  await assert.rejects(build(await folder(["x"]), rpc), (err) => err.code === 2 && /expected a JSON array of mint addresses/.test(err.stderr));
  await assert.rejects(build(await folder([]), rpc), (err) => err.code === 2 && /lists no mints/.test(err.stderr));
  await assert.rejects(build(await folder([LIVE]), rpc, "--out="), (err) => err.code === 2 && /--out is empty/.test(err.stderr));
});
