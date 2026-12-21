// What build-json.mjs changes in a token's metadata JSON, and how it checks the result (PIG-191).
// These functions work on one file's text or parsed JSON, so the tests need no files or network.
import { ORIGIN } from "./lib.mjs";

export const SITE = "https://piggygang.net";

// The hosts the art has lived on, and the collection whose images/ folder has the same file names
// on the domain. Piggy Gang's JSON links two images: its own, and the Piggy SOL Gang it came from.
const MOVED = [
  ["https://rk2cjjujjgvqwsmy.public.blob.vercel-storage.com/piggy-girl-gang-images/", "piggy-girl-gang"],
  ["https://pub-b1a45763f0a64d8fa271f66f5514a561.r2.dev/old/images/", "piggy-sol-gang"],
  ["https://piggysolgang.s3.amazonaws.com/metadata/", "piggy-gang"],
];
const ON_DOMAIN = new RegExp(`^${ORIGIN.replaceAll(".", "\\.")}/[a-z0-9-]+/images/[A-Za-z0-9]+\\.png$`);

/** An image's URL on the domain. One that is already there stays; one from an unknown host is an error. */
export function imageOnDomain(url) {
  const [folder, slug] = MOVED.find(([folder]) => typeof url === "string" && url.startsWith(folder)) ?? [];
  const moved = folder ? `${ORIGIN}/${slug}/images/${url.slice(folder.length)}` : url;
  if (matches(ON_DOMAIN, moved)) return moved;
  throw new Error(`no place on the domain for the image ${JSON.stringify(url)}`);
}

/**
 * Parses a source file. Only a file that JSON.stringify writes back byte for byte is taken (all
 * three collections' are), so the built file differs from its source in the changed values alone.
 */
export function parseSource(text) {
  const token = JSON.parse(text);
  if (formatToken(token) !== text) throw new Error("not in JSON.stringify's two-space format, so building it would change more than its links");
  return token;
}

export function formatToken(token) {
  return JSON.stringify(token, null, 2);
}

/** The token with its links on piggygang.net and assets.piggygang.net, and everything else as it was. */
export function rebuild(token) {
  const built = structuredClone(token);
  built.external_url = SITE;
  built.image = imageOnDomain(token.image);
  for (const file of built.properties?.files ?? []) file.uri = imageOnDomain(file.uri);
  if (typeof token.description === "string") built.description = token.description.replace(/piggygang\.xyz/gi, "piggygang.net");
  return built;
}

/** Every value that differs between two parsed files, as { path, from, to }. */
export function diff(from, to, path = "") {
  if (Object.is(from, to)) return [];
  const nested = isObject(from) && isObject(to) && Array.isArray(from) === Array.isArray(to);
  if (!nested) return [{ path, from, to }];
  const keys = new Set([...Object.keys(from), ...Object.keys(to)]);
  return [...keys].flatMap((key) => diff(from[key], to[key], Array.isArray(from) ? `${path}[${key}]` : path ? `${path}.${key}` : key));
}

const MAY_CHANGE = /^(external_url|image|description|properties\.files\[\d+\]\.uri)$/;

/** The changes outside the four fields the build may touch. */
export function strayChanges(changes) {
  return changes.filter((change) => !MAY_CHANGE.test(change.path));
}

// The fields a reader takes as one URL, and links inside any other text: scheme://…, //host/… (which
// takes the page's scheme) and https:host, which URL parsers read as https://host.
const URL_FIELD = /^(image|animation_url|external_url|properties\.files\[\d+\]\.uri)$/;
const LINK = /(?:\bhttps?:|(?:\b[a-z][a-z0-9+.-]*:)?\/\/)[^\s"'<>()]+/gi;

/** What a built file still gets wrong: its own image, or a link off piggygang.net. */
export function linkProblems(built, slug, key) {
  const problems = [];
  const own = `${ORIGIN}/${slug}/images/${key}.png`;
  if (built.image !== own) problems.push(`image is ${built.image}, expected ${own}`);
  for (const { path, value } of strings(built)) {
    if (/piggygang\.xyz/i.test(value)) problems.push(`${path} still names piggygang.xyz`);
    for (const url of URL_FIELD.test(path) ? [value] : value.match(LINK) ?? []) {
      const absolute = url.startsWith("//") ? `https:${url}` : url;
      const origin = URL.canParse(absolute) ? new URL(absolute).origin : null;
      if (origin !== ORIGIN && origin !== SITE) problems.push(`${path} still links ${url}`);
    }
  }
  return problems;
}

const CATEGORIES = ["image", "video", "audio", "vr", "html"];
const ADDRESS = /^[1-9A-HJ-NP-Za-km-z]{32,44}$/;
const MIME_TYPE = /^[a-z]+\/[a-z0-9.+-]+$/;

/**
 * What the file gets wrong by Metaplex's token metadata JSON standard for an NFT, plus the fields
 * marketplaces still read from its first version (symbol, seller_fee_basis_points, creators).
 */
export function metaplexProblems(token) {
  if (!isObject(token) || Array.isArray(token)) return ["not a JSON object"];
  const problems = [];
  const expect = (ok, what) => ok || problems.push(what);
  const text = (value) => typeof value === "string" && value !== "";
  const { name, symbol, description, image, animation_url, external_url, attributes, properties, seller_fee_basis_points: fee } = token;

  expect(text(name), "name: expected text");
  expect(symbol === undefined || (text(symbol) && symbol.length <= 10), "symbol: expected 1 to 10 characters");
  expect(text(description), "description: expected text");
  expect(isUrl(image), "image: expected an https URL");
  expect(animation_url === undefined || isUrl(animation_url), "animation_url: expected an https URL");
  expect(external_url === undefined || isUrl(external_url), "external_url: expected an https URL");
  expect(fee === undefined || (Number.isInteger(fee) && fee >= 0 && fee <= 10_000), "seller_fee_basis_points: expected a whole number from 0 to 10000");

  expect(Array.isArray(attributes), "attributes: expected a list");
  for (const [i, trait] of Array.isArray(attributes) ? attributes.entries() : []) {
    expect(text(trait?.trait_type), `attributes[${i}].trait_type: expected text`);
    expect(text(trait?.value) || Number.isFinite(trait?.value), `attributes[${i}].value: expected text or a number`);
  }

  const files = properties?.files;
  expect(CATEGORIES.includes(properties?.category), `properties.category: expected one of ${CATEGORIES.join(", ")}`);
  expect(Array.isArray(files) && files.some((file) => file?.uri === image), "properties.files: expected a list with the image in it");
  for (const [i, file] of Array.isArray(files) ? files.entries() : []) {
    expect(isUrl(file?.uri), `properties.files[${i}].uri: expected an https URL`);
    expect(matches(MIME_TYPE, file?.type), `properties.files[${i}].type: expected a MIME type`);
    expect(file?.cdn === undefined || typeof file.cdn === "boolean", `properties.files[${i}].cdn: expected true or false`);
  }

  const creators = properties?.creators;
  if (creators !== undefined) {
    const list = Array.isArray(creators) ? creators : [];
    expect(list.length > 0 && list.every((c) => matches(ADDRESS, c?.address) && Number.isInteger(c?.share) && c.share >= 0), "properties.creators: expected addresses with whole shares");
    expect(list.reduce((sum, c) => sum + c?.share, 0) === 100, "properties.creators: expected shares that add up to 100");
  }
  return problems;
}

/** RegExp.test alone would turn a one-item list into its text and pass it. */
function matches(pattern, value) {
  return typeof value === "string" && pattern.test(value);
}

function isUrl(value) {
  return typeof value === "string" && URL.canParse(value) && new URL(value).protocol === "https:";
}

function isObject(value) {
  return typeof value === "object" && value !== null;
}

function strings(value, path = "") {
  if (typeof value === "string") return [{ path, value }];
  if (!isObject(value)) return [];
  return Object.entries(value).flatMap(([key, inner]) => strings(inner, Array.isArray(value) ? `${path}[${key}]` : path ? `${path}.${key}` : key));
}
