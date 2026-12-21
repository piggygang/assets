// What upload.mjs and verify.mjs share: the store layout, the cache policy and the manifests.
import { createHash } from "node:crypto";
import fs from "node:fs/promises";
import path from "node:path";

export const REPO = path.resolve(import.meta.dirname, "..");
export const MANIFESTS = path.join(REPO, "manifests");
export const ORIGIN = "https://assets.piggygang.net";

// How long a CDN or browser may keep a file, in seconds (PIG-184). Art never changes under its
// key, so it keeps a year; JSON can be rebuilt, so it keeps a day. Set per file at upload: the
// rewrite passes the store's header through.
export const MAX_AGE = { images: 31_536_000, json: 86_400, collection: 86_400 };

const IMAGE_TYPES = { ".png": "image/png", ".jpg": "image/jpeg", ".jpeg": "image/jpeg", ".gif": "image/gif", ".webp": "image/webp" };
const JSON_TYPES = { ".json": "application/json" };

export const KINDS = ["images", "json", "collection"];

// A file name in the store: a mint, an art id or a plain name such as mud.png. No folders,
// dot files, spaces or upper-case extensions.
const FILE_NAME = /^[A-Za-z0-9][A-Za-z0-9._-]*$/;

/** Reads vercel.json from the repo. */
export async function readVercelConfig() {
  return JSON.parse(await fs.readFile(path.join(REPO, "vercel.json"), "utf8"));
}

/**
 * The store the rewrite serves and the top-level folders it lets through, from vercel.json, so
 * the scripts can never upload somewhere the domain does not serve.
 */
export function servedStore(config) {
  const rules = (config.rewrites ?? []).filter((r) => /^\/:prefix\(/.test(r.source));
  if (rules.length !== 1) throw new Error("vercel.json: expected exactly one /:prefix(...)/:path* rewrite");
  const [rule] = rules;
  const folders = /^\/:prefix\(([a-z0-9-]+(?:\|[a-z0-9-]+)*)\)\/:path\*$/.exec(rule.source);
  const destination = /^https:\/\/([a-z0-9]+)\.public\.blob\.vercel-storage\.com\/:prefix\/:path\*$/.exec(rule.destination);
  if (!folders || !destination) throw new Error(`vercel.json: unexpected rewrite ${JSON.stringify(rule)}`);
  return {
    storeId: destination[1],
    host: `${destination[1]}.public.blob.vercel-storage.com`,
    folders: new Set(folders[1].split("|")),
  };
}

/** The collection slugs the domain serves: every served folder except collections/. */
export function collectionSlugs(store) {
  return [...store.folders].filter((f) => f !== "collections");
}

/** A collection's file sets: where each lives (the same path locally and in the store) and its manifest. */
export function setsOf(slug) {
  return {
    images: { kind: "images", folder: `${slug}/images`, types: IMAGE_TYPES, maxAge: MAX_AGE.images, manifest: `${slug}.images.sha256` },
    json: { kind: "json", folder: `${slug}/json`, types: JSON_TYPES, maxAge: MAX_AGE.json, manifest: `${slug}.json.sha256` },
    collection: { kind: "collection", file: `collections/${slug}.json`, types: JSON_TYPES, maxAge: MAX_AGE.collection, manifest: "collections.sha256" },
  };
}

/** Whether a store path belongs to a set. */
export function inSet(set, pathname) {
  if (set.file) return pathname === set.file;
  return pathname.startsWith(set.folder + "/") && !pathname.slice(set.folder.length + 1).includes("/");
}

/** The content type a store path is served with, or undefined if the set does not take it. */
export function contentTypeOf(set, pathname) {
  return set.types[path.extname(pathname)];
}

/**
 * Lists the files of the given kinds under root, which mirrors the store
 * (root/<slug>/images/…, root/<slug>/json/…, root/collections/<slug>.json).
 * Anything unexpected in those folders is an error rather than something to skip silently.
 */
export async function localFiles(root, slug, kinds) {
  const sets = setsOf(slug);
  const files = [];
  const problems = [];
  for (const kind of kinds) {
    const set = sets[kind];
    if (set.file) {
      const stat = await fs.stat(path.join(root, set.file)).catch(missingAsNull);
      if (stat?.isFile()) files.push({ set, pathname: set.file, local: path.join(root, set.file), contentType: contentTypeOf(set, set.file) });
      else if (stat) problems.push(`${set.file}: not a file`);
      continue;
    }
    const entries = await fs.readdir(path.join(root, set.folder), { withFileTypes: true }).catch(missingAsNull);
    for (const entry of entries ?? []) {
      if (entry.name === ".DS_Store") continue;
      const pathname = `${set.folder}/${entry.name}`;
      const contentType = contentTypeOf(set, pathname);
      if (!entry.isFile()) problems.push(`${pathname}: not a file`);
      else if (!FILE_NAME.test(entry.name) || !contentType) problems.push(`${pathname}: unexpected name for ${kind}`);
      else files.push({ set, pathname, local: path.join(root, pathname), contentType });
    }
  }
  if (problems.length) {
    const shown = problems.slice(0, 20).join("\n  ");
    throw new Error(`unexpected files under ${root}:\n  ${shown}${problems.length > 20 ? `\n  … and ${problems.length - 20} more` : ""}`);
  }
  return files.sort((a, b) => compare(a.pathname, b.pathname));
}

function missingAsNull(err) {
  if (err.code === "ENOENT") return null;
  throw err;
}

export function sha256(bytes) {
  return createHash("sha256").update(bytes).digest("hex");
}

// Manifests are sha256sum's text format, one line per file, sorted by store path: the format of
// the PIG-217 backup's manifests, so `diff` compares the two and `shasum -a 256 -c` checks a copy.
const LINE = /^([0-9a-f]{64}) {2}(\S+)$/;

export function parseManifest(text, name = "manifest") {
  const entries = new Map();
  text.split("\n").forEach((line, i) => {
    if (line === "") return;
    const m = LINE.exec(line);
    if (!m) throw new Error(`${name}:${i + 1}: not a sha256sum line`);
    if (entries.has(m[2])) throw new Error(`${name}:${i + 1}: ${m[2]} is listed twice`);
    entries.set(m[2], m[1]);
  });
  return entries;
}

export function formatManifest(entries) {
  return [...entries]
    .sort(([a], [b]) => compare(a, b))
    .map(([pathname, hash]) => `${hash}  ${pathname}\n`)
    .join("");
}

export async function readManifest(name, dir = MANIFESTS) {
  const text = await fs.readFile(path.join(dir, name), "utf8").catch(missingAsNull);
  return text === null ? new Map() : parseManifest(text, name);
}

export async function writeManifest(name, entries, dir = MANIFESTS) {
  const file = path.join(dir, name);
  await fs.mkdir(dir, { recursive: true });
  await fs.writeFile(file + ".tmp", formatManifest(entries));
  await fs.rename(file + ".tmp", file);
}

/** The images on the domain that a token's or a collection's JSON links, as store paths. */
export function linkedImages(json) {
  const files = json?.properties?.files;
  const urls = [json?.image, ...(Array.isArray(files) ? files.map((file) => file?.uri) : [])];
  const ours = urls.filter((url) => typeof url === "string" && url.startsWith(`${ORIGIN}/`));
  return [...new Set(ours)].map((url) => url.slice(ORIGIN.length + 1));
}

/** The images among these store paths that the manifests don't list, by the manifest each belongs in. */
export async function imagesNotUploaded(pathnames) {
  const byManifest = new Map();
  for (const pathname of new Set(pathnames)) {
    const { manifest } = setsOf(pathname.split("/")[0]).images;
    if (!byManifest.has(manifest)) byManifest.set(manifest, []);
    byManifest.get(manifest).push(pathname);
  }
  const missing = new Map();
  for (const [name, listed] of byManifest) {
    const manifest = await readManifest(name);
    const absent = listed.filter((pathname) => !manifest.has(pathname));
    if (absent.length) missing.set(name, absent);
  }
  return missing;
}

// Beside the json/ that `pnpm build-json` and `pnpm build-pig-mud` write: the sha256 of each file they checked.
export const BUILD_MANIFEST = "json.sha256";

/**
 * The JSON paths under root that aren't as the build checked them: changed, added or removed
 * since. None for a tree no build wrote, such as the PIG-217 backup.
 */
export async function changedSinceBuild(root, slug, files) {
  const name = `${slug}/${BUILD_MANIFEST}`;
  const text = await fs.readFile(path.join(root, name), "utf8").catch(missingAsNull);
  if (text === null) return [];
  const built = parseManifest(text, name);
  const found = new Map(files.map((file) => [file.pathname, file.sha256]));
  return [...new Set([...built.keys(), ...found.keys()])].filter((p) => built.get(p) !== found.get(p)).sort(compare);
}

/**
 * Writes built JSON as the folder dest, whole or not at all: json/, json.sha256 and, given a report,
 * report.json. Each file has its store pathname and its text as `built`. The build goes into a new
 * folder beside dest, which then takes its name.
 */
export async function writeBuild(dest, files, report) {
  await fs.mkdir(path.dirname(dest), { recursive: true });
  const tmp = await fs.mkdtemp(path.join(path.dirname(dest), `.${path.basename(dest)}-`));
  try {
    await fs.mkdir(path.join(tmp, "json"));
    await pool(files, 16, (file) => fs.writeFile(path.join(tmp, "json", path.basename(file.pathname)), file.built));
    await fs.writeFile(path.join(tmp, BUILD_MANIFEST), formatManifest(files.map((file) => [file.pathname, sha256(file.built)])));
    if (report) await fs.writeFile(path.join(tmp, "report.json"), JSON.stringify(report, null, 2) + "\n");
    await fs.rename(tmp, dest);
  } catch (err) {
    await fs.rm(tmp, { recursive: true, force: true });
    throw err;
  }
}

/** Reads a JSON array of mint addresses, such as the indexer's mint lists. `what` names it in errors. */
export async function readMintList(file, what) {
  let list;
  try {
    list = JSON.parse(await fs.readFile(file, "utf8"));
  } catch (err) {
    throw new Error(`${what}: ${err.code === "ENOENT" ? `${file} not found` : err.message}`);
  }
  if (!Array.isArray(list) || !list.every((m) => typeof m === "string" && /^[1-9A-HJ-NP-Za-km-z]{32,44}$/.test(m))) throw new Error(`${what}: expected a JSON array of mint addresses`);
  if (new Set(list).size !== list.length) throw new Error(`${what}: lists a mint twice`);
  return list;
}

/**
 * Decides what to upload. A file is skipped only when the manifest already has its sha256 and
 * the store holds a file of the same size at its path; anything else is uploaded, replacing
 * what is there. With stored = null (no token, a dry run) the manifest alone decides.
 */
export function plan(files, manifest, stored) {
  return files.map((file) => {
    const remote = stored?.get(file.pathname);
    const recorded = manifest.get(file.pathname) === file.sha256;
    if (recorded && (stored === null || remote?.size === file.size)) return { ...file, action: "skip" };
    if (stored === null) return { ...file, action: "upload" };
    return { ...file, action: remote ? "replace" : "new" };
  });
}

/** Byte order for ASCII paths, the order sha256sum manifests are sorted in. */
export function compare(a, b) {
  return a < b ? -1 : a > b ? 1 : 0;
}

/** Runs fn over items with at most `size` running at once; stops taking new items once stop() is true. */
export async function pool(items, size, fn, stop = () => false) {
  let next = 0;
  const workers = Array.from({ length: Math.min(size, items.length) }, async () => {
    while (next < items.length && !stop()) await fn(items[next++]);
  });
  await Promise.all(workers);
}

export const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

/** Picks n items at random (all of them when n is undefined or not smaller). */
export function sample(items, n) {
  if (n === undefined || n >= items.length) return items;
  const copy = [...items];
  for (let i = 0; i < n; i++) {
    const j = i + Math.floor(Math.random() * (copy.length - i));
    [copy[i], copy[j]] = [copy[j], copy[i]];
  }
  return copy.slice(0, n);
}
