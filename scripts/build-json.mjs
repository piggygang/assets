// Rebuilds a collection's metadata JSON with its links on our domains (PIG-191).
//
//   pnpm build-json <slug> --from <dir> [--out <dir>]
//
// <dir> mirrors the store, so the source is <from>/<slug>/json/<key>.json: the PIG-217 backup, or a
// copy of what the store holds. In each file, external_url becomes https://piggygang.net, image and
// properties.files[].uri move to assets.piggygang.net, and piggygang.xyz in the description becomes
// piggygang.net. Every other byte stays as it was.
//
// Without --out it's a dry run: it builds and checks every file, prints the report and writes nothing.
// With --out it also writes <out>/<slug>/, whole or not at all: json/ for `pnpm upload <slug> --from
// <out> --only json`, json.sha256 (what this build checked, which that upload holds the files to) and
// report.json (each file's changes). It never writes into a folder that exists, where files of an earlier build could be left.
//
// A file with an image on an unknown host, a link that isn't on our domains, a change outside those
// fields or a break with the Metaplex JSON standard is listed, and then nothing is written (exit 1).
import fs from "node:fs/promises";
import path from "node:path";
import { parseArgs } from "node:util";
import { BUILD_MANIFEST, ORIGIN, collectionSlugs, formatManifest, localFiles, pool, readManifest, readVercelConfig, servedStore, setsOf, sha256 } from "./lib.mjs";
import { diff, formatToken, linkProblems, metaplexProblems, parseSource, rebuild, strayChanges } from "./token-json.mjs";

const USAGE = "usage: pnpm build-json <slug> --from <dir> [--out <dir>]";

function fail(message) {
  console.error(message);
  process.exit(2);
}

const { values: opts, positionals } = parseArgs({
  allowPositionals: true,
  options: { from: { type: "string" }, out: { type: "string" } },
});

const slugs = collectionSlugs(servedStore(await readVercelConfig()));
const [slug] = positionals;
if (positionals.length !== 1 || !opts.from) fail(USAGE);
if (!slugs.includes(slug)) fail(`${slug}: vercel.json does not serve this folder (it serves ${slugs.join(", ")})`);
if (opts.out === "") fail(`--out is empty: name a folder, or leave it out for a dry run\n${USAGE}`);
const dest = opts.out === undefined ? null : path.resolve(opts.out, slug);
if (dest && (await fs.stat(dest).catch(() => null))) fail(`--out: ${dest} already exists; build into a new folder`);

const root = path.resolve(opts.from);
const files = await localFiles(root, slug, ["json"]);
if (files.length === 0) fail(`nothing to build: no JSON for ${slug} under ${root}`);

const problems = [];
await pool(files, 16, async (file) => {
  const key = path.basename(file.pathname, ".json");
  try {
    const source = parseSource(await fs.readFile(file.local, "utf8"));
    const token = rebuild(source);
    file.built = formatToken(token);
    file.changes = diff(source, token);
    file.images = new Set([token.image, ...(token.properties?.files ?? []).map((f) => f.uri)]);
    const stray = strayChanges(file.changes).map((change) => `${change.path} would change`);
    for (const why of [...stray, ...linkProblems(token, slug, key), ...metaplexProblems(token)]) problems.push(`${file.pathname}: ${why}`);
  } catch (err) {
    problems.push(`${file.pathname}: ${err.message}`);
  }
});

console.log(`${slug}: ${files.length} files under ${root}`);
if (problems.length) {
  for (const problem of problems.sort().slice(0, 20)) console.log(`  ${problem}`);
  if (problems.length > 20) console.log(`  … and ${problems.length - 20} more`);
  console.log("nothing written");
  process.exit(1);
}

const changed = files.filter((file) => file.changes.length);
const fields = summarize(changed.flatMap((file) => file.changes));
const missing = await imagesNotUploaded(files);
console.log(`  ${changed.length} to change, ${files.length - changed.length} already as built`);
for (const { field, from, to, count } of fields) console.log(`  ${field}: ${count} × ${from} → ${to}`);
console.log("  nothing else changes, and every file passes the Metaplex checks");
for (const [name, count] of missing) console.log(`  ${count} linked images aren't in manifests/${name}: upload them before this JSON`);
if (!dest) process.exit(0);

await writeBuild();
console.log(`wrote ${dest}: json/ (${files.length} files), ${BUILD_MANIFEST}, report.json`);

/** Counts the changes by field and by what was replaced with what, with file names left out of URLs. */
function summarize(changes) {
  const groups = new Map();
  for (const change of changes) {
    const field = change.path.replace(/\[\d+\]/g, "[]");
    const [from, to] = [change.from, change.to].map((v) => (/^(image|properties)/.test(field) ? v.replace(/[^/]+$/, "…") : JSON.stringify(v)));
    const id = JSON.stringify([field, from, to]);
    const group = groups.get(id) ?? { field, from, to, count: 0 };
    group.count++;
    groups.set(id, group);
  }
  return [...groups.values()].sort((a, b) => b.count - a.count || (a.field < b.field ? -1 : 1));
}

/** How many of the linked images each images manifest doesn't list, for the manifests that lack some. */
async function imagesNotUploaded(files) {
  const byManifest = new Map();
  for (const url of new Set(files.flatMap((file) => [...file.images]))) {
    const pathname = url.slice(ORIGIN.length + 1);
    const { manifest } = setsOf(pathname.split("/")[0]).images;
    if (!byManifest.has(manifest)) byManifest.set(manifest, []);
    byManifest.get(manifest).push(pathname);
  }
  const counts = [];
  for (const [name, pathnames] of byManifest) {
    const listed = await readManifest(name);
    const count = pathnames.filter((pathname) => !listed.has(pathname)).length;
    if (count) counts.push([name, count]);
  }
  return counts;
}

/** Writes the build into a new folder beside its destination, which then takes its name. */
async function writeBuild() {
  await fs.mkdir(path.dirname(dest), { recursive: true });
  const tmp = await fs.mkdtemp(path.join(path.dirname(dest), `.${slug}-`));
  try {
    await fs.mkdir(path.join(tmp, "json"));
    await pool(files, 16, (file) => fs.writeFile(path.join(tmp, "json", path.basename(file.pathname)), file.built));
    await fs.writeFile(path.join(tmp, BUILD_MANIFEST), formatManifest(files.map((file) => [file.pathname, sha256(file.built)])));
    const report = { slug, files: files.length, changed: changed.length, fields, changes: Object.fromEntries(changed.map((file) => [file.pathname, file.changes])) };
    await fs.writeFile(path.join(tmp, "report.json"), JSON.stringify(report, null, 2) + "\n");
    await fs.rename(tmp, dest);
  } catch (err) {
    await fs.rm(tmp, { recursive: true, force: true });
    throw err;
  }
}
