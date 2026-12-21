import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import fs from "node:fs/promises";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import { test } from "node:test";
import { promisify } from "node:util";
import { REPO } from "./lib.mjs";

const run = promisify(execFile);

// No token, so the script never touches the network: it plans from the manifests alone.
async function dryRun(...args) {
  const env = { ...process.env };
  delete env.BLOB_READ_WRITE_TOKEN;
  return run(process.execPath, [path.join(REPO, "scripts/upload.mjs"), ...args, "--dry-run"], { env });
}

async function tree(files) {
  const root = await fs.mkdtemp(path.join(os.tmpdir(), "assets-test-"));
  for (const [name, body] of Object.entries(files)) {
    await fs.mkdir(path.dirname(path.join(root, name)), { recursive: true });
    await fs.writeFile(path.join(root, name), body);
  }
  return root;
}

test("a dry run without a token plans every file not in the manifests", async () => {
  const root = await tree({
    "pig-mud/images/mud.png": "test image",
    "pig-mud/json/test-1.json": '{"name":"test"}',
    "collections/pig-mud.json": '{"name":"test collection"}',
  });
  const { stdout } = await dryRun("pig-mud", "--from", root);
  assert.match(stdout, /pig-mud: 3 files under/);
  assert.match(stdout, /0 recorded in the manifests, 3 to upload/);
  assert.match(stdout, /3 to send, 0\.0 MB/);

  const images = await dryRun("pig-mud", "--from", root, "--only", "images");
  assert.match(images.stdout, /pig-mud: 1 files under/);
});

test("upload refuses a slug vercel.json does not serve", async () => {
  const root = await tree({ "piggy-dao/images/a.png": "x" });
  await assert.rejects(dryRun("piggy-dao", "--from", root), (err) => err.code === 2 && /does not serve this folder/.test(err.stderr));
});

const MUD = "https://assets.piggygang.net/pig-mud/images/mud.png";
const mudJson = JSON.stringify({ name: "test", image: MUD, properties: { files: [{ uri: MUD }] } });

test("JSON that links an image nobody uploaded is refused", async () => {
  const root = await tree({ "pig-mud/images/mud.png": "test image", "pig-mud/json/test-1.json": mudJson.replaceAll("mud.png", "not-uploaded.png") });
  const refused = (err) => err.code === 2 && /links 1 images that aren't in manifests\/pig-mud\.images\.sha256, e\.g\. pig-mud\/images\/not-uploaded\.png/.test(err.stderr);
  await assert.rejects(dryRun("pig-mud", "--from", root), refused);
  await assert.rejects(dryRun("pig-mud", "--from", root, "--only", "json"), refused);
  const broken = await tree({ "pig-mud/json/test-1.json": "{" });
  await assert.rejects(dryRun("pig-mud", "--from", broken), (err) => err.code === 2 && /pig-mud\/json\/test-1\.json: /.test(err.stderr));
});

/** Uploads root to a Blob API on this machine, with the repo's manifests left unwritten. Returns the paths put, in order. */
async function uploadTo(t, root, accepts, ...args) {
  const put = [];
  const server = http.createServer(async (req, res) => {
    for await (const _ of req);
    const pathname = new URL(req.url, "http://localhost").searchParams.get("pathname");
    res.setHeader("content-type", "application/json");
    if (req.method !== "PUT") return res.end(JSON.stringify({ blobs: [], hasMore: false }));
    put.push(pathname);
    if (accepts(pathname)) return res.end(JSON.stringify({ url: `https://rk2cjjujjgvqwsmy.public.blob.vercel-storage.com/${pathname}`, pathname }));
    res.statusCode = 403;
    res.end(JSON.stringify({ error: { code: "forbidden", message: "refused" } }));
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  t.after(() => server.close());
  const noManifests = `import fs from "node:fs/promises";
    fs.writeFile = async () => {};
    fs.rename = async () => {};`;
  const env = { ...process.env, BLOB_READ_WRITE_TOKEN: "vercel_blob_rw_rk2cjjujjgvqwsmy_test", VERCEL_BLOB_API_URL: `http://127.0.0.1:${server.address().port}` };
  const command = ["--import", `data:text/javascript,${encodeURIComponent(noManifests)}`, path.join(REPO, "scripts/upload.mjs"), "pig-mud", "--from", root, ...args];
  const { code = 0, stdout } = await run(process.execPath, command, { env }).catch((err) => err);
  return { put, code, stdout };
}

test("images go up before the JSON, and a failed image holds the JSON back", async (t) => {
  const root = await tree({ "pig-mud/images/mud.png": "test image", "pig-mud/json/test-1.json": mudJson, "pig-mud/json/test-2.json": mudJson });

  const sent = await uploadTo(t, root, () => true, "--only", "json", "--only", "images");
  assert.equal(sent.code, 0);
  assert.equal(sent.put[0], "pig-mud/images/mud.png");
  assert.deepEqual(sent.put.slice(1).sort(), ["pig-mud/json/test-1.json", "pig-mud/json/test-2.json"]);
  assert.match(sent.stdout, /uploaded 3 of 3; saved manifests\/pig-mud\.images\.sha256, manifests\/pig-mud\.json\.sha256/);

  const held = await uploadTo(t, root, (pathname) => !pathname.endsWith(".png"));
  assert.equal(held.code, 1);
  assert.deepEqual(held.put, ["pig-mud/images/mud.png"]);
  assert.match(held.stdout, /uploaded 0 of 3; no manifest changed\n {2}2 JSON files not sent, because 1 images failed/);
});
