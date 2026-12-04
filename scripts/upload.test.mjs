import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import fs from "node:fs/promises";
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
