import assert from "node:assert/strict";
import fs from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { test } from "node:test";
import { MAX_AGE, collectionSlugs, formatManifest, inSet, localFiles, parseManifest, plan, readVercelConfig, servedStore, setsOf } from "./lib.mjs";

async function tree(files) {
  const root = await fs.mkdtemp(path.join(os.tmpdir(), "assets-test-"));
  for (const [name, body] of Object.entries(files)) {
    await fs.mkdir(path.dirname(path.join(root, name)), { recursive: true });
    await fs.writeFile(path.join(root, name), body);
  }
  return root;
}

test("vercel.json serves the four collections and collections/ from one store", async () => {
  const store = servedStore(await readVercelConfig());
  assert.equal(store.storeId, "rk2cjjujjgvqwsmy");
  assert.equal(store.host, "rk2cjjujjgvqwsmy.public.blob.vercel-storage.com");
  assert.deepEqual([...store.folders].sort(), ["collections", "pig-mud", "piggy-gang", "piggy-girl-gang", "piggy-sol-gang"]);
  assert.deepEqual(collectionSlugs(store).sort(), ["pig-mud", "piggy-gang", "piggy-girl-gang", "piggy-sol-gang"]);
});

test("vercel.json adds CORS and no Cache-Control: lifetimes come from the store", async () => {
  const config = await readVercelConfig();
  const keys = (config.headers ?? []).flatMap((rule) => rule.headers.map((h) => h.key.toLowerCase()));
  assert.ok(keys.includes("access-control-allow-origin"));
  assert.ok(!keys.includes("cache-control"));
  assert.equal(config.redirects, undefined);
});

test("servedStore refuses a rewrite it cannot read", () => {
  assert.throws(() => servedStore({ rewrites: [] }), /exactly one/);
  assert.throws(() => servedStore({ rewrites: [{ source: "/:prefix(a|b)/:path*", destination: "https://cdn.invalid/:prefix/:path*" }] }), /unexpected rewrite/);
});

test("images keep a year, JSON a day", () => {
  assert.equal(MAX_AGE.images, 365 * 24 * 60 * 60);
  assert.equal(MAX_AGE.json, 24 * 60 * 60);
  assert.equal(MAX_AGE.collection, 24 * 60 * 60);
});

test("manifests round-trip in sha256sum format, sorted by path", () => {
  const a = "a".repeat(64);
  const b = "b".repeat(64);
  const text = formatManifest(new Map([["pig-mud/json/B.json", b], ["pig-mud/json/A.json", a]]));
  assert.equal(text, `${a}  pig-mud/json/A.json\n${b}  pig-mud/json/B.json\n`);
  assert.deepEqual(parseManifest(text), new Map([["pig-mud/json/A.json", a], ["pig-mud/json/B.json", b]]));
  assert.equal(formatManifest(new Map()), "");
});

test("a manifest with a malformed or repeated line is an error", () => {
  const a = "a".repeat(64);
  assert.throws(() => parseManifest(`${a} pig-mud/json/A.json\n`), /not a sha256sum line/);
  assert.throws(() => parseManifest(`${a.toUpperCase()}  pig-mud/json/A.json\n`), /not a sha256sum line/);
  assert.throws(() => parseManifest(`${a}  pig-mud/json/A.json\n${a}  pig-mud/json/A.json\n`), /twice/);
});

test("localFiles maps a folder that mirrors the store", async () => {
  const root = await tree({
    "pig-mud/images/mud.png": "png",
    "pig-mud/images/.DS_Store": "",
    "pig-mud/json/HM1MP6f13C5NjZHV6WBGgXXPnP9jbu6DyPpKVpCxGuiz.json": "{}",
    "collections/pig-mud.json": "{}",
    "collections/piggy-gang.json": "{}",
    "piggy-gang/images/000816fbf7d5fb7d2ddb.png": "png",
  });
  const all = await localFiles(root, "pig-mud", ["images", "json", "collection"]);
  assert.deepEqual(
    all.map((f) => [f.pathname, f.contentType]),
    [
      ["collections/pig-mud.json", "application/json"],
      ["pig-mud/images/mud.png", "image/png"],
      ["pig-mud/json/HM1MP6f13C5NjZHV6WBGgXXPnP9jbu6DyPpKVpCxGuiz.json", "application/json"],
    ],
  );
  assert.equal(all[1].local, path.join(root, "pig-mud/images/mud.png"));
  assert.deepEqual((await localFiles(root, "pig-mud", ["images"])).map((f) => f.pathname), ["pig-mud/images/mud.png"]);
  assert.deepEqual(await localFiles(root, "piggy-sol-gang", ["images", "json", "collection"]), []);
});

test("localFiles refuses names the store should not get", async () => {
  const bad = ["pig-mud/images/mud.PNG", "pig-mud/images/mud copy.png", "pig-mud/images/mud.json", "pig-mud/json/a.json.part", "pig-mud/images/old/mud.png", "pig-mud/json/.hidden.json"];
  for (const name of bad) {
    const root = await tree({ [name]: "x" });
    await assert.rejects(localFiles(root, "pig-mud", ["images", "json"]), /unexpected files/, name);
  }
});

test("plan skips only what the manifest records and the store holds at that size", () => {
  const { json } = setsOf("pig-mud");
  const file = (key, sha256) => ({ set: json, pathname: `pig-mud/json/${key}.json`, sha256, size: 10 });
  const files = [file("same", "1"), file("changed", "2"), file("new", "3"), file("resized", "4"), file("deleted", "5")];
  const manifest = new Map([
    ["pig-mud/json/same.json", "1"],
    ["pig-mud/json/changed.json", "0"],
    ["pig-mud/json/resized.json", "4"],
    ["pig-mud/json/deleted.json", "5"],
  ]);
  const stored = new Map([
    ["pig-mud/json/same.json", { size: 10 }],
    ["pig-mud/json/changed.json", { size: 10 }],
    ["pig-mud/json/resized.json", { size: 9 }],
  ]);
  assert.deepEqual(plan(files, manifest, stored).map((a) => a.action), ["skip", "replace", "new", "replace", "new"]);
  // Without a listing of the store (a dry run without a token) the manifest alone decides.
  assert.deepEqual(plan(files, manifest, null).map((a) => a.action), ["skip", "upload", "upload", "skip", "skip"]);
});

test("each set keeps to its own folder", () => {
  const { images, collection } = setsOf("pig-mud");
  assert.ok(inSet(images, "pig-mud/images/mud.png"));
  assert.ok(!inSet(images, "pig-mud/images/old/mud.png"));
  assert.ok(!inSet(images, "pig-mud/json/a.json"));
  assert.ok(!inSet(images, "pig-mud-2/images/mud.png"));
  assert.ok(inSet(collection, "collections/pig-mud.json"));
  assert.ok(!inSet(collection, "collections/pig-mud.json.bak"));
});
