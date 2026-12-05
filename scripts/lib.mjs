// What the scripts share: the store layout, the cache policy, the manifests and small file helpers.
import { spawn } from "node:child_process";
import { createHash } from "node:crypto";
import fs from "node:fs/promises";
import path from "node:path";
import { getAddressDecoder } from "@solana/kit";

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

/** Reads a JSON file, or returns `fallback` when there is none. */
export async function readJson(file, fallback) {
  const text = await fs.readFile(file, "utf8").catch(missingAsNull);
  return text === null ? fallback : JSON.parse(text);
}

/** Writes a JSON file whole or not at all: a stopped run never leaves half a file. */
export async function writeJson(file, value) {
  await fs.mkdir(path.dirname(file), { recursive: true });
  await fs.writeFile(`${file}.tmp`, `${JSON.stringify(value, null, 2)}\n`);
  await fs.rename(`${file}.tmp`, file);
}

/** The address of a Solana CLI keypair file: the last 32 of its 64 bytes are the public key. */
export async function addressOfKeypair(file) {
  const bytes = Uint8Array.from(JSON.parse(await fs.readFile(file, "utf8")));
  if (bytes.length !== 64) throw new Error(`${file}: not a keypair file`);
  return getAddressDecoder().decode(bytes.subarray(32));
}

/** Makes a keypair file, readable by its owner only, unless there is one; returns its address. */
export async function newKeypair(file) {
  if (!(await fs.stat(file).catch(missingAsNull))) {
    await fs.mkdir(path.dirname(file), { recursive: true });
    const { code, out } = await run("solana-keygen", ["new", "--no-bip39-passphrase", "--silent", "--outfile", file]);
    if (code !== 0) throw new Error(`solana-keygen new exited ${code}:\n${out}`);
    await fs.chmod(file, 0o600);
  }
  return addressOfKeypair(file);
}

/**
 * Runs a command and collects what it prints, stdout and stderr together. `interruptAfter`
 * (ms) sends it `signal` (SIGINT, what Ctrl-C sends, unless told otherwise); `env` adds to the
 * environment it inherits. Resolves with the exit code, or the signal that ended it.
 */
export function run(command, args, { cwd, env, interruptAfter, signal = "SIGINT" } = {}) {
  return new Promise((resolve, reject) => {
    const child = spawn(command, args, { cwd, env: env && { ...process.env, ...env }, stdio: ["ignore", "pipe", "pipe"] });
    let out = "";
    child.stdout.on("data", (chunk) => (out += chunk));
    child.stderr.on("data", (chunk) => (out += chunk));
    const timer = interruptAfter && setTimeout(() => child.kill(signal), interruptAfter);
    child.on("error", reject);
    child.on("close", (code, signal) => {
      clearTimeout(timer);
      resolve({ code, signal, out: out.replaceAll("\r", "\n") });
    });
  });
}
