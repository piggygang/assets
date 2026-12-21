import assert from "node:assert/strict";
import { test } from "node:test";
import { diff, formatToken, imageOnDomain, linkProblems, metaplexProblems, parseSource, rebuild, strayChanges } from "./token-json.mjs";

const KEY = "114SUTfmU4iDXw73DVrsTshzUyvVifNiRyvoCfa1kAn";
const PGG_OLD = `https://rk2cjjujjgvqwsmy.public.blob.vercel-storage.com/piggy-girl-gang-images/${KEY}.png`;
const PGG_NEW = `https://assets.piggygang.net/piggy-girl-gang/images/${KEY}.png`;

// Shaped like the Piggy Girl Gang JSON in the store.
const token = (fields = {}) => ({
  name: "#1934",
  symbol: "PGG",
  description: "Piggy Girl Gang",
  image: PGG_OLD,
  external_url: "https://piggygang.xyz",
  attributes: [{ trait_type: "Name", value: "#1934" }, { trait_type: "Clothes", value: "Teal Dress" }],
  seller_fee_basis_points: 500,
  collection: { name: "Piggy Girl Gang" },
  properties: { files: [{ uri: PGG_OLD, type: "image/png" }], category: "image" },
  ...fields,
});

test("each old image host maps to its collection's folder on the domain", () => {
  assert.equal(imageOnDomain(PGG_OLD), PGG_NEW);
  assert.equal(
    imageOnDomain("https://pub-b1a45763f0a64d8fa271f66f5514a561.r2.dev/old/images/AS1spA4Md764zTDkGtqfSLeipjvgJqzPQfDD5hrBTUmC.png"),
    "https://assets.piggygang.net/piggy-sol-gang/images/AS1spA4Md764zTDkGtqfSLeipjvgJqzPQfDD5hrBTUmC.png",
  );
  assert.equal(imageOnDomain("https://piggysolgang.s3.amazonaws.com/metadata/000816fbf7d5fb7d2ddb.png"), "https://assets.piggygang.net/piggy-gang/images/000816fbf7d5fb7d2ddb.png");
  assert.equal(imageOnDomain(PGG_NEW), PGG_NEW);
});

test("an image with no place on the domain is an error", () => {
  const bad = [
    "https://shdw-drive.genesysgo.net/abc/1.png",
    "https://piggysolgang.s3.amazonaws.com/metadata/old/1.png",
    "https://piggysolgang.s3.amazonaws.com/metadata/1.png?v=2",
    "https://piggysolgang.s3.amazonaws.com/metadata/1.json",
    "https://assets.piggygang.net.evil.example/piggy-gang/images/1.png",
    "",
    undefined,
    [PGG_OLD],
    [PGG_NEW],
  ];
  for (const url of bad) assert.throws(() => imageOnDomain(url), /no place on the domain/, String(url));
});

test("rebuild changes the links and nothing else", () => {
  const source = token({ description: "See https://piggygang.xyz/mud or PiggyGang.xyz" });
  const before = structuredClone(source);
  const built = rebuild(source);
  assert.deepEqual(source, before);
  assert.deepEqual(diff(source, built), [
    { path: "description", from: source.description, to: "See https://piggygang.net/mud or piggygang.net" },
    { path: "image", from: PGG_OLD, to: PGG_NEW },
    { path: "external_url", from: "https://piggygang.xyz", to: "https://piggygang.net" },
    { path: "properties.files[0].uri", from: PGG_OLD, to: PGG_NEW },
  ]);
  assert.deepEqual(Object.keys(built), Object.keys(source));
  assert.deepEqual(strayChanges(diff(source, built)), []);
  // A built file builds to itself, so the store's copy can be the source again.
  assert.deepEqual(diff(built, rebuild(built)), []);
});

test("diff sees every kind of change, and only the link fields may have one", () => {
  const before = token();
  const cases = [
    [{ name: "#1935" }, "name"],
    [{ seller_fee_basis_points: 0 }, "seller_fee_basis_points"],
    [{ seller_fee_basis_points: "500" }, "seller_fee_basis_points"],
    [{ attributes: before.attributes.slice(0, 1) }, "attributes[1]"],
    [{ collection: undefined }, "collection"],
    [{ properties: { ...before.properties, files: [{ uri: PGG_OLD, type: "image/jpeg" }] } }, "properties.files[0].type"],
    [{ properties: { ...before.properties, creators: [] } }, "properties.creators"],
  ];
  for (const [fields, path] of cases) assert.deepEqual(strayChanges(diff(before, token(fields))).map((c) => c.path), [path]);
});

test("a source is taken only if it is written back byte for byte", () => {
  const text = formatToken(token());
  assert.deepEqual(parseSource(text), token());
  for (const other of [`${text}\n`, JSON.stringify(token()), text.replace('"symbol": "PGG"', '"symbol": "PGG",\n  "symbol": "PGG"'), text.replace("500", "500.0")]) {
    assert.throws(() => parseSource(other), /two-space format/);
  }
  assert.throws(() => parseSource("{"), SyntaxError);
});

test("a link off our domains is a problem wherever it is", () => {
  const built = rebuild(token());
  assert.deepEqual(linkProblems(built, "piggy-girl-gang", KEY), []);
  assert.match(linkProblems(built, "piggy-girl-gang", "other")[0], /^image is .*, expected .*\/other\.png$/);
  assert.match(linkProblems(built, "piggy-gang", KEY)[0], /^image is /);
  const links = { "https://x.com/piggysolgang": /links/, "Art: ipfs://abc": /links/, "https://piggygang.net.evil.example/": /links/, "[site](//example.org/info)": /links \/\/example\.org\/info$/, "[site](https:example.org)": /links https:example\.org$/, "piggygang.xyz": /names piggygang\.xyz/ };
  for (const [value, why] of Object.entries(links)) {
    const problems = linkProblems({ ...built, attributes: [{ trait_type: "Link", value }] }, "piggy-girl-gang", KEY);
    assert.equal(problems.length, 1, value);
    assert.match(problems[0], why);
    assert.match(problems[0], /^attributes\[0\]\.value /);
  }
  // A URL field is parsed whole, so its host can't hide behind what the text scan stops at.
  for (const url of ["https://example.org/a.mp4", "https:example.org/a.mp4", "https:/example.org/a.mp4", "https://piggygang.net\t.example.org/a.mp4", "https://piggygang.net(.example.org/a.mp4", "//example.org/a.mp4"]) {
    assert.deepEqual(linkProblems({ ...built, animation_url: url }, "piggy-girl-gang", KEY), [`animation_url still links ${url}`]);
  }
  assert.deepEqual(linkProblems({ ...built, animation_url: "https://assets.piggygang.net/a.mp4" }, "piggy-girl-gang", KEY), []);
  for (const description of ["https://piggygang.net/mud", "[site](//piggygang.net/mud)", "art // code"]) {
    assert.deepEqual(linkProblems({ ...built, description }, "piggy-girl-gang", KEY), [], description);
  }
});

test("a built file meets the Metaplex standard", () => {
  assert.deepEqual(metaplexProblems(rebuild(token())), []);
  // Piggy Gang: creators in properties, no collection, and the old pig's art as a second file.
  const files = [...token().properties.files, { uri: "https://assets.piggygang.net/piggy-sol-gang/images/a.png", type: "image/png" }];
  const creators = [{ address: "5VPGC9GwjG8FtCTigFmCzWY4Wk6qLGayNrxtJj1TYm6U", share: 100 }];
  assert.deepEqual(metaplexProblems(token({ collection: undefined, properties: { files, creators, category: "image" } })), []);
  // The standard's optional fields.
  const cdn = [{ ...token().properties.files[0], cdn: false }];
  assert.deepEqual(metaplexProblems(token({ animation_url: "https://assets.piggygang.net/a.mp4", properties: { files: cdn, category: "image" } })), []);
});

test("each break with the Metaplex standard is named", () => {
  const { properties } = token();
  const cases = [
    [{ name: "" }, /^name:/],
    [{ symbol: "ELEVENCHARS" }, /^symbol:/],
    [{ description: undefined }, /^description:/],
    [{ external_url: "piggygang.net" }, /^external_url:/],
    [{ animation_url: 42 }, /^animation_url:/],
    [{ seller_fee_basis_points: 10_001 }, /^seller_fee_basis_points:/],
    [{ attributes: undefined }, /^attributes:/],
    [{ attributes: [{ traitType: "Body", value: "Pink" }] }, /^attributes\[0\]\.trait_type:/],
    [{ attributes: [{ trait_type: "Body", traitVal: "Pink" }] }, /^attributes\[0\]\.value:/],
    [{ properties: { ...properties, category: "png" } }, /^properties\.category:/],
    [{ properties: { ...properties, files: [] } }, /^properties\.files:/],
    [{ properties: { ...properties, files: [{ uri: PGG_OLD }] } }, /^properties\.files\[0\]\.type:/],
    [{ properties: { ...properties, files: [{ uri: PGG_OLD, type: ["image/png"] }] } }, /^properties\.files\[0\]\.type:/],
    [{ properties: { ...properties, files: [{ uri: PGG_OLD, type: "image/png", cdn: "yes" }] } }, /^properties\.files\[0\]\.cdn:/],
    [{ properties: { ...properties, creators: [{ address: ["5VPGC9GwjG8FtCTigFmCzWY4Wk6qLGayNrxtJj1TYm6U"], share: 100 }] } }, /^properties\.creators: expected addresses/],
    [{ properties: { ...properties, creators: [{ address: "5VPGC9GwjG8FtCTigFmCzWY4Wk6qLGayNrxtJj1TYm6U", share: 99 }] } }, /^properties\.creators: .*100$/],
  ];
  for (const [fields, why] of cases) {
    const problems = metaplexProblems(token(fields));
    assert.equal(problems.length, 1, `${why}: ${problems}`);
    assert.match(problems[0], why);
  }
  assert.deepEqual(metaplexProblems([]), ["not a JSON object"]);
});
