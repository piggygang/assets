import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import fs from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { test } from "node:test";
import { promisify } from "node:util";
import { REPO, parseManifest, readManifest, sha256 } from "./lib.mjs";

const run = promisify(execFile);
const buildJson = (...args) => run(process.execPath, [path.join(REPO, "scripts/build-json.mjs"), ...args]);

// Two Piggy Girl Gang mints whose images are on record in the manifest.
const [A, B] = [...(await readManifest("piggy-girl-gang.images.sha256")).keys()].slice(0, 2).map((p) => path.basename(p, ".png"));

function source(key, fields = {}) {
  const image = `https://rk2cjjujjgvqwsmy.public.blob.vercel-storage.com/piggy-girl-gang-images/${key}.png`;
  return JSON.stringify(
    {
      name: "#1",
      symbol: "PGG",
      description: "Piggy Girl Gang",
      image,
      external_url: "https://piggygang.net",
      attributes: [{ trait_type: "Body", value: "Pink" }],
      seller_fee_basis_points: 500,
      properties: { files: [{ uri: image, type: "image/png" }], category: "image" },
      ...fields,
    },
    null,
    2,
  );
}

async function tree(files) {
  const root = await fs.mkdtemp(path.join(os.tmpdir(), "assets-test-"));
  for (const [name, body] of Object.entries(files)) {
    await fs.mkdir(path.dirname(path.join(root, name)), { recursive: true });
    await fs.writeFile(path.join(root, name), body);
  }
  return root;
}

test("without --out a build only reports what would change", async () => {
  const root = await tree({ [`piggy-girl-gang/json/${A}.json`]: source(A), [`piggy-girl-gang/json/${B}.json`]: source(B) });
  const { stdout } = await buildJson("piggy-girl-gang", "--from", root);
  assert.match(stdout, /piggy-girl-gang: 2 files under/);
  assert.match(stdout, /2 to change, 0 already as built/);
  assert.match(stdout, /image: 2 × https:\/\/rk2cjjujjgvqwsmy\S+\/piggy-girl-gang-images\/… → https:\/\/assets\.piggygang\.net\/piggy-girl-gang\/images\/…/);
  assert.doesNotMatch(stdout, /external_url|aren't in manifests|wrote/);
  assert.deepEqual(await fs.readdir(root), ["piggy-girl-gang"]);
});

test("--out writes a tree that upload takes, its manifest and the report", async () => {
  const root = await tree({ [`piggy-girl-gang/json/${A}.json`]: source(A) });
  const out = path.join(root, "out");
  await buildJson("piggy-girl-gang", "--from", root, "--out", out);
  const dest = path.join(out, "piggy-girl-gang");
  assert.deepEqual(await fs.readdir(out), ["piggy-girl-gang"]);
  assert.deepEqual((await fs.readdir(dest)).sort(), ["json", "json.sha256", "report.json"]);

  const pathname = `piggy-girl-gang/json/${A}.json`;
  const built = await fs.readFile(path.join(out, pathname), "utf8");
  assert.equal(built, source(A).replaceAll("https://rk2cjjujjgvqwsmy.public.blob.vercel-storage.com/piggy-girl-gang-images/", "https://assets.piggygang.net/piggy-girl-gang/images/"));
  assert.deepEqual(parseManifest(await fs.readFile(path.join(dest, "json.sha256"), "utf8")), new Map([[pathname, sha256(built)]]));
  const report = JSON.parse(await fs.readFile(path.join(dest, "report.json"), "utf8"));
  assert.equal(report.changed, 1);
  assert.deepEqual(report.changes[pathname].map((c) => c.path), ["image", "properties.files[0].uri"]);

  // Building the built files again changes nothing, and never into the same folder.
  const again = await buildJson("piggy-girl-gang", "--from", out);
  assert.match(again.stdout, /0 to change, 1 already as built/);
  await assert.rejects(buildJson("piggy-girl-gang", "--from", root, "--out", out), (err) => err.code === 2 && /already exists/.test(err.stderr));
});

test("upload takes a build's JSON only as the build checked it", async () => {
  const root = await tree({ [`piggy-girl-gang/json/${A}.json`]: source(A), [`piggy-girl-gang/json/${B}.json`]: source(B) });
  const out = path.join(root, "out");
  await buildJson("piggy-girl-gang", "--from", root, "--out", out);
  const env = { ...process.env };
  delete env.BLOB_READ_WRITE_TOKEN;
  const upload = () => run(process.execPath, [path.join(REPO, "scripts/upload.mjs"), "piggy-girl-gang", "--from", out, "--only", "json", "--dry-run"], { env });
  assert.match((await upload()).stdout, /2 to upload/);

  const file = path.join(out, `piggy-girl-gang/json/${A}.json`);
  const built = await fs.readFile(file);
  const refused = (err) => err.code === 2 && err.stderr.includes(`1 files aren't as piggy-girl-gang/json.sha256 records them, e.g. piggy-girl-gang/json/`);
  await fs.writeFile(file, source(A));
  await assert.rejects(upload(), refused, "changed");
  await fs.rm(file);
  await assert.rejects(upload(), refused, "removed");
  await fs.writeFile(file, built);
  await fs.writeFile(path.join(out, "piggy-girl-gang/json/added.json"), built);
  await assert.rejects(upload(), refused, "added");
});

test("an empty --out is refused, not taken for a dry run", async () => {
  const root = await tree({ [`piggy-girl-gang/json/${A}.json`]: source(A) });
  await assert.rejects(buildJson("piggy-girl-gang", "--from", root, "--out="), (err) => err.code === 2 && /--out is empty/.test(err.stderr));
});

test("one bad file stops the build, and nothing is written", async () => {
  const root = await tree({
    [`piggy-girl-gang/json/${A}.json`]: source(A),
    [`piggy-girl-gang/json/${B}.json`]: source(B, { image: "https://shdw-drive.genesysgo.net/abc/1.png" }),
  });
  const out = path.join(root, "out");
  await assert.rejects(buildJson("piggy-girl-gang", "--from", root, "--out", out), (err) => {
    assert.equal(err.code, 1);
    assert.match(err.stdout, new RegExp(`${B}\\.json: no place on the domain`));
    assert.match(err.stdout, /nothing written/);
    return true;
  });
  await assert.rejects(fs.stat(out), { code: "ENOENT" });
});

test("a build says which linked images aren't uploaded yet", async () => {
  const key = "11111111111111111111111111111111";
  const root = await tree({ [`piggy-girl-gang/json/${key}.json`]: source(key) });
  const { stdout } = await buildJson("piggy-girl-gang", "--from", root);
  assert.match(stdout, /1 linked images aren't in manifests\/piggy-girl-gang\.images\.sha256/);
});

test("build-json refuses a slug vercel.json does not serve, and an empty source", async () => {
  const root = await tree({ "piggy-dao/json/a.json": "{}" });
  await assert.rejects(buildJson("piggy-dao", "--from", root), (err) => err.code === 2 && /does not serve this folder/.test(err.stderr));
  await assert.rejects(buildJson("piggy-girl-gang", "--from", root), (err) => err.code === 2 && /nothing to build/.test(err.stderr));
});
