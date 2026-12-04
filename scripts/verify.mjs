// Reads a collection's files back through assets.piggygang.net and checks each one against
// manifests/ (PIG-190).
//
//   pnpm verify <slug> [--only images|json|collection] [--sample <n>] [--origin <url>] [--concurrency <n>]
//
// For every file the manifests list (or a random --sample of n per set), checks HTTP 200, the
// sha256, the content type, the cache lifetime of its kind and Access-Control-Allow-Origin: *.
// A file replaced within the last day can fail the sha256 check while the domain's CDN still
// holds the old copy: purge the assets project's CDN cache, or wait out the day.
import { parseArgs } from "node:util";
import { KINDS, ORIGIN, collectionSlugs, contentTypeOf, inSet, pool, readManifest, readVercelConfig, sample, servedStore, setsOf, sha256, sleep } from "./lib.mjs";

const USAGE = "usage: pnpm verify <slug> [--only images|json|collection] [--sample <n>] [--origin <url>] [--concurrency <n>]";

function fail(message) {
  console.error(message);
  process.exit(2);
}

const { values: opts, positionals } = parseArgs({
  allowPositionals: true,
  options: {
    only: { type: "string", multiple: true },
    sample: { type: "string" },
    origin: { type: "string", default: ORIGIN },
    concurrency: { type: "string", default: "16" },
  },
});

const slugs = collectionSlugs(servedStore(await readVercelConfig()));
const [slug] = positionals;
if (positionals.length !== 1) fail(USAGE);
if (!slugs.includes(slug)) fail(`${slug}: vercel.json does not serve this folder (it serves ${slugs.join(", ")})`);
const kinds = opts.only ?? KINDS;
for (const kind of kinds) if (!KINDS.includes(kind)) fail(`--only ${kind}: expected one of ${KINDS.join(", ")}`);
const size = opts.sample === undefined ? undefined : Number(opts.sample);
if (size !== undefined && !(Number.isInteger(size) && size > 0)) fail("--sample: a whole number above 0");
const concurrency = Number(opts.concurrency);
if (!Number.isInteger(concurrency) || concurrency < 1 || concurrency > 64) fail("--concurrency: a whole number from 1 to 64");
const origin = opts.origin.replace(/\/+$/, "");

const sets = setsOf(slug);
const entries = [];
for (const kind of kinds) {
  const set = sets[kind];
  const listed = [...(await readManifest(set.manifest))].filter(([pathname]) => inSet(set, pathname));
  entries.push(...sample(listed, size).map(([pathname, hash]) => ({ set, pathname, hash })));
}
if (entries.length === 0) fail(`nothing to verify: the manifests list no ${kinds.join(", ")} for ${slug}`);

const problems = [];
let done = 0;
await pool(entries, concurrency, async (entry) => {
  const why = await check(entry);
  if (why.length) problems.push(`${entry.pathname}: ${why.join("; ")}`);
  if (++done % 500 === 0 || done === entries.length) console.log(`  ${done}/${entries.length} read, ${problems.length} with problems`);
});

console.log(`${slug}: ${entries.length - problems.length} of ${entries.length} files match the manifests through ${origin}`);
for (const problem of problems.slice(0, 20)) console.log(`  ${problem}`);
if (problems.length > 20) console.log(`  … and ${problems.length - 20} more`);
process.exitCode = problems.length ? 1 : 0;

async function check({ set, pathname, hash }) {
  let res;
  let bytes;
  for (let attempt = 1; ; attempt++) {
    try {
      res = await fetch(`${origin}/${pathname}`);
      bytes = Buffer.from(await res.arrayBuffer());
      if (res.status < 500 || attempt === 3) break;
    } catch (err) {
      if (attempt === 3) return [`not read: ${err?.cause?.code ?? err?.message}`];
    }
    await sleep(1000 * attempt);
  }
  if (res.status !== 200) return [`HTTP ${res.status}`];
  const why = [];
  if (sha256(bytes) !== hash) why.push("sha256 differs from the manifest");
  const type = res.headers.get("content-type") ?? "";
  if (!type.startsWith(contentTypeOf(set, pathname))) why.push(`content-type ${type}`);
  const cacheControl = res.headers.get("cache-control") ?? "";
  if (!new RegExp(`(^|[ ,])max-age=${set.maxAge}($|[ ,])`).test(cacheControl)) why.push(`cache-control "${cacheControl}", expected max-age=${set.maxAge}`);
  const cors = res.headers.get("access-control-allow-origin");
  if (cors !== "*") why.push(`access-control-allow-origin ${cors}`);
  return why;
}
