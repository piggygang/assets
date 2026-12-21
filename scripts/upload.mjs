// Uploads a collection's files to the Blob store behind assets.piggygang.net (PIG-190).
//
//   pnpm upload <slug> --from <dir> [--only images|json|collection] [--dry-run] [--limit <n>] [--concurrency <n>]
//
// <dir> mirrors the store: <dir>/<slug>/images/, <dir>/<slug>/json/ and <dir>/collections/<slug>.json,
// which is also the layout of the PIG-217 backup. Each file goes to the same path in the store, with
// the cache lifetime of its kind (MAX_AGE in lib.mjs).
//
// A file is skipped when manifests/ already records its sha256 and the store holds a file of that
// size at its path; everything else is uploaded, replacing what differs. The manifests are saved as
// uploads land and on Ctrl-C, so a run that stops part-way continues where it left off.
//
// Images go first, and JSON follows only once every image of the run is up. JSON that links an image on
// the domain is refused when the manifests don't list that image and this run doesn't send it.
//
// When <dir> comes from a build, JSON that isn't byte for byte what the build checked is refused.
import fs from "node:fs/promises";
import path from "node:path";
import { parseArgs } from "node:util";
import { BlobServiceNotAvailable, BlobServiceRateLimited, BlobUnknownError, list, put } from "@vercel/blob";
import { BUILD_MANIFEST, KINDS, changedSinceBuild, collectionSlugs, imagesNotUploaded, inSet, linkedImages, localFiles, plan, pool, readManifest, readVercelConfig, servedStore, setsOf, sha256, sleep, writeManifest } from "./lib.mjs";

const USAGE = "usage: pnpm upload <slug> --from <dir> [--only images|json|collection] [--dry-run] [--limit <n>] [--concurrency <n>]";

function fail(message) {
  console.error(message);
  process.exit(2);
}

const { values: opts, positionals } = parseArgs({
  allowPositionals: true,
  options: {
    from: { type: "string" },
    only: { type: "string", multiple: true },
    "dry-run": { type: "boolean", default: false },
    limit: { type: "string" },
    concurrency: { type: "string", default: "8" },
  },
});

const store = servedStore(await readVercelConfig());
const slugs = collectionSlugs(store);
const [slug] = positionals;
if (positionals.length !== 1 || !opts.from) fail(USAGE);
if (!slugs.includes(slug)) fail(`${slug}: vercel.json does not serve this folder (it serves ${slugs.join(", ")}); add it to the rewrite first`);
for (const kind of opts.only ?? []) if (!KINDS.includes(kind)) fail(`--only ${kind}: expected one of ${KINDS.join(", ")}`);
const kinds = KINDS.filter((kind) => !opts.only || opts.only.includes(kind));
const concurrency = Number(opts.concurrency);
if (!Number.isInteger(concurrency) || concurrency < 1 || concurrency > 64) fail("--concurrency: a whole number from 1 to 64");
const limit = opts.limit === undefined ? Infinity : Number(opts.limit);
if (!(limit === Infinity || (Number.isInteger(limit) && limit > 0))) fail("--limit: a whole number above 0");
const dryRun = opts["dry-run"];
const root = path.resolve(opts.from);

// The token says which store it writes to; refuse one for another store before anything is written.
const token = process.env.BLOB_READ_WRITE_TOKEN;
if (!token && !dryRun) fail("BLOB_READ_WRITE_TOKEN is not set: copy .env.example to .env.local and paste the store's token");
const tokenStore = token && /^vercel_blob_rw_([A-Za-z0-9]+)_/.exec(token)?.[1];
if (tokenStore && tokenStore.toLowerCase() !== store.storeId) fail(`BLOB_READ_WRITE_TOKEN is for store ${tokenStore}, but vercel.json serves ${store.storeId}`);

const sets = setsOf(slug);
const files = await localFiles(root, slug, kinds);
if (files.length === 0) fail(`nothing to upload: no ${kinds.join(", ")} for ${slug} under ${root}`);
await pool(files, 16, async (file) => {
  const bytes = await fs.readFile(file.local);
  file.sha256 = sha256(bytes);
  file.size = bytes.length;
  if (file.set.kind === "images") return;
  try {
    file.images = linkedImages(JSON.parse(bytes));
  } catch (err) {
    fail(`${file.pathname}: ${err.message}`);
  }
});

// JSON from build-json goes up only as the build checked it. A change later in the run is caught before its put().
if (kinds.includes("json")) {
  const changed = await changedSinceBuild(root, slug, files.filter((f) => f.set.kind === "json"));
  if (changed.length) fail(`${changed.length} files aren't as ${slug}/${BUILD_MANIFEST} records them, e.g. ${changed[0]}: build the JSON again into a new folder`);
}

// No JSON goes up before the images it links: they are in the manifests, or in this run and sent first.
const sending = new Set(files.filter((f) => f.set.kind === "images").map((f) => f.pathname));
for (const [name, images] of await imagesNotUploaded(files.flatMap((f) => f.images ?? []).filter((p) => !sending.has(p)))) {
  fail(`the JSON links ${images.length} images that aren't in manifests/${name}, e.g. ${images[0]}: upload them first`);
}

const manifests = new Map();
for (const kind of kinds) manifests.set(sets[kind].manifest, await readManifest(sets[kind].manifest));

// What the store already holds in these sets. Without a token (a dry run) the manifests alone decide.
let stored = null;
if (token) {
  stored = new Map();
  for (const kind of kinds) {
    const set = sets[kind];
    let cursor;
    do {
      const page = await withRetry(() => list({ prefix: set.file ?? `${set.folder}/`, cursor, limit: 1000 }));
      for (const blob of page.blobs) if (inSet(set, blob.pathname)) stored.set(blob.pathname, blob);
      cursor = page.hasMore ? page.cursor : undefined;
    } while (cursor);
  }
}

const actions = kinds.flatMap((kind) => {
  const set = sets[kind];
  return plan(files.filter((f) => f.set.kind === kind), manifests.get(set.manifest), stored);
});
const count = (action) => actions.filter((a) => a.action === action).length;
const pending = actions.filter((a) => a.action !== "skip");
const toSend = pending.slice(0, limit);
const localPaths = new Set(files.map((f) => f.pathname));

console.log(`${slug}: ${files.length} files under ${root}`);
console.log(
  stored
    ? `  ${count("skip")} already uploaded, ${count("new")} new, ${count("replace")} to replace`
    : `  ${count("skip")} recorded in the manifests, ${count("upload")} to upload (no token, so the store was not listed)`,
);
if (stored) {
  const onlyStored = [...stored.keys()].filter((p) => !localPaths.has(p));
  if (onlyStored.length) console.log(`  ${onlyStored.length} files in the store are not under --from; they stay as they are`);
  const lost = kinds.flatMap((kind) => [...manifests.get(sets[kind].manifest).keys()].filter((p) => inSet(sets[kind], p) && !stored.has(p) && !localPaths.has(p)));
  if (lost.length) console.log(`  ${lost.length} files in the manifests are missing from the store and from --from, e.g. ${lost[0]}`);
}
console.log(`  ${toSend.length} to send${toSend.length < pending.length ? ` (--limit ${limit})` : ""}, ${mb(toSend.reduce((sum, a) => sum + a.size, 0))}`);
if (dryRun || toSend.length === 0) process.exit(0);

let stopping = false;
process.on("SIGINT", () => {
  if (stopping) process.exit(130);
  stopping = true;
  console.log("\nstopping: finishing the uploads in flight, then saving the manifests (Ctrl-C again quits at once)");
});

const dirty = new Set();
const saved = new Set();
let saving = null;
let lastSave = Date.now();
function save() {
  saving ??= (async () => {
    const names = [...dirty];
    dirty.clear();
    for (const name of names) {
      await writeManifest(name, manifests.get(name));
      saved.add(name);
    }
    lastSave = Date.now();
  })().finally(() => (saving = null));
  return saving;
}

const failures = [];
let done = 0;
let sent = 0;
const started = Date.now();
const imagesToSend = toSend.filter((a) => a.set.kind === "images");
const jsonToSend = toSend.filter((a) => a.set.kind !== "images");
await pool(imagesToSend, concurrency, send, () => stopping);
const imagesFailed = failures.length;
if (!imagesFailed) await pool(jsonToSend, concurrency, send, () => stopping);
await saving;
await save();

const names = [...saved].sort().map((name) => `manifests/${name}`).join(", ");
console.log(`${slug}: uploaded ${done - failures.length} of ${toSend.length}${stopping ? " (stopped early)" : ""}; ${names ? `saved ${names}` : "no manifest changed"}`);
if (imagesFailed && jsonToSend.length) console.log(`  ${jsonToSend.length} JSON files not sent, because ${imagesFailed} images failed`);
for (const failure of failures.slice(0, 20)) console.log(`  failed ${failure}`);
if (failures.length > 20) console.log(`  … and ${failures.length - 20} more`);
process.exitCode = failures.length ? 1 : stopping ? 130 : 0;

async function send(action) {
  try {
    const bytes = await fs.readFile(action.local);
    if (sha256(bytes) !== action.sha256) throw new Error("the file changed on disk during the run");
    const result = await withRetry(() =>
      put(action.pathname, bytes, {
        access: "public",
        addRandomSuffix: false,
        allowOverwrite: true,
        contentType: action.contentType,
        cacheControlMaxAge: action.set.maxAge,
      }),
    );
    if (new URL(result.url).host !== store.host || result.pathname !== action.pathname) {
      throw Object.assign(new Error(`stored as ${result.url}, expected https://${store.host}/${action.pathname}`), { fatal: true });
    }
    manifests.get(action.set.manifest).set(action.pathname, action.sha256);
    dirty.add(action.set.manifest);
    sent += bytes.length;
  } catch (err) {
    failures.push(`${action.pathname}: ${err?.message ?? err}`);
    if (err?.fatal) stopping = true;
  }
  done++;
  if (Date.now() - lastSave > 10_000) await save();
  if (done % 250 === 0 || done === toSend.length) {
    const seconds = (Date.now() - started) / 1000;
    console.log(`  ${done}/${toSend.length}, ${mb(sent)} in ${Math.round(seconds)} s, ${failures.length} failed`);
  }
}

async function withRetry(fn) {
  for (let attempt = 1; ; attempt++) {
    try {
      return await fn();
    } catch (err) {
      const limited = err instanceof BlobServiceRateLimited;
      const transient = limited || err instanceof BlobServiceNotAvailable || err instanceof BlobUnknownError || isNetworkError(err);
      if (!transient || attempt === 5) throw err;
      await sleep(limited && err.retryAfter > 0 ? err.retryAfter * 1000 : 500 * 2 ** attempt);
    }
  }
}

function isNetworkError(err) {
  return /fetch failed|ECONNRESET|ETIMEDOUT|EAI_AGAIN|ENOTFOUND|UND_ERR|socket hang up/i.test(`${err?.message} ${err?.code} ${err?.cause?.code}`);
}

function mb(bytes) {
  return `${(bytes / 1e6).toFixed(1)} MB`;
}
