import assert from "node:assert/strict";
import { test } from "node:test";
import { changedFields, checkUpdates, newUrisFile, planUpdates, supplyOf, toolFor, uriFor } from "./metadata.mjs";

const UA = "7NsngNMtXJNdHgeK4znQDZ5xVzT2nkGoGRGhMWApejCV";

// A snapshot shaped like `metaboss decode mint --full` output.
function snapshot(mint, fields = {}) {
  return {
    key: "MetadataV1",
    update_authority: UA,
    mint,
    name: "Piggy Girl Gang #1",
    symbol: "PGG",
    uri: `https://rk2cjjujjgvqwsmy.public.blob.vercel-storage.com/piggy-girl-gang-json/${mint}.json`,
    seller_fee_basis_points: 500,
    creators: [
      { address: "Pigv3gFWLWJL8QwrFBkdZLe1RYzNJTSJPGEUNVimJjh", verified: true, share: 0 },
      { address: UA, verified: false, share: 100 },
    ],
    primary_sale_happened: true,
    is_mutable: true,
    edition_nonce: 254,
    token_standard: null,
    collection: null,
    uses: null,
    collection_details: null,
    programmable_config: null,
    ...fields,
  };
}

const manifestOf = (...keys) => new Map(keys.map((k) => [`piggy-girl-gang/json/${k}.json`, "0".repeat(64)]));

test("UpdateV1 only for NonFungible; no token standard and FungibleAsset get the legacy instruction", () => {
  assert.equal(toolFor("NonFungible"), "metaboss-0.49.0");
  assert.equal(toolFor(null), "metaboss-0.17.0");
  assert.equal(toolFor("FungibleAsset"), "metaboss-0.17.0");
  for (const other of ["ProgrammableNonFungible", "NonFungibleEdition", "Fungible", undefined]) assert.equal(toolFor(other), undefined);
});

test("each mint gets its JSON on the domain", () => {
  assert.equal(uriFor("piggy-girl-gang", "abc"), "https://assets.piggygang.net/piggy-girl-gang/json/abc.json");
});

test("plan sends each live mint to the Metaboss its token standard needs", () => {
  const snapshots = new Map([
    ["A", snapshot("A", { token_standard: "NonFungible" })],
    ["B", snapshot("B")],
    ["C", snapshot("C", { uri: uriFor("piggy-girl-gang", "C") })],
  ]);
  const supplies = new Map([["A", 1n], ["B", 1n], ["C", 1n]]);
  const { updates, done, burned, refused } = planUpdates({ slug: "piggy-girl-gang", mints: ["A", "B", "C"], snapshots, supplies, manifest: manifestOf("A", "B", "C") });
  assert.deepEqual(refused, []);
  assert.deepEqual(burned, []);
  assert.deepEqual(done, [{ mint: "C" }]);
  assert.deepEqual(updates.map((u) => [u.mint, u.tool, u.to]), [
    ["A", "metaboss-0.49.0", "https://assets.piggygang.net/piggy-girl-gang/json/A.json"],
    ["B", "metaboss-0.17.0", "https://assets.piggygang.net/piggy-girl-gang/json/B.json"],
  ]);
  assert.equal(updates[1].from, snapshots.get("B").uri);
  assert.deepEqual(newUrisFile(updates, "metaboss-0.17.0"), [{ mint_account: "B", new_uri: updates[1].to }]);
  assert.deepEqual(newUrisFile(updates, "metaboss-0.17.0", { rollback: true }), [{ mint_account: "B", new_uri: updates[1].from }]);
});

test("plan leaves burned mints out, whether or not their metadata account is left", () => {
  const snapshots = new Map([["A", snapshot("A")]]);
  const supplies = new Map([["A", 0n], ["B", 0n]]);
  const { updates, burned, refused } = planUpdates({ slug: "piggy-girl-gang", mints: ["A", "B"], snapshots, supplies, manifest: manifestOf("A", "B") });
  assert.deepEqual(updates, []);
  assert.deepEqual(refused, []);
  assert.deepEqual(burned, [{ mint: "A", metadata: "left open" }, { mint: "B", metadata: "closed" }]);
});

test("plan refuses what it can't update as planned", () => {
  const cases = [
    [{ supply: 1n }, /decode it again/],
    [{ supply: null, snap: {} }, /no mint account/],
    [{ supply: 2n, snap: {} }, /supply 2/],
    [{ supply: 1n, snap: { is_mutable: false } }, /immutable/],
    [{ supply: 1n, snap: { token_standard: "ProgrammableNonFungible" } }, /token standard ProgrammableNonFungible/],
    [{ supply: 1n, snap: { mint: "Z" } }, /its snapshot is of Z/],
    [{ supply: 1n, snap: {}, manifest: manifestOf("other") }, /no piggy-girl-gang\/json\/A\.json in the manifest/],
  ];
  for (const [c, why] of cases) {
    const snapshots = c.snap ? new Map([["A", snapshot("A", c.snap)]]) : new Map();
    const result = planUpdates({ slug: "piggy-girl-gang", mints: ["A"], snapshots, supplies: new Map([["A", c.supply]]), manifest: c.manifest ?? manifestOf("A") });
    assert.equal(result.refused.length, 1, String(why));
    assert.match(result.refused[0].why, why);
    assert.deepEqual(result.updates, []);
  }
});

test("plan refuses a list under two update authorities", () => {
  const snapshots = new Map([["A", snapshot("A")], ["B", snapshot("B", { update_authority: "Other1111111111111111111111111111111111111" })]]);
  const { refused } = planUpdates({ slug: "piggy-girl-gang", mints: ["A", "B"], snapshots, supplies: new Map([["A", 1n], ["B", 1n]]), manifest: manifestOf("A", "B") });
  assert.match(refused.at(-1).why, /more than one update authority/);
});

test("a rehearsal maps each fixture to a manifest key", () => {
  const snapshots = new Map([["F1", snapshot("F1")], ["F2", snapshot("F2")]]);
  const keys = new Map([["F1", "K1"]]);
  const { updates, refused } = planUpdates({ slug: "piggy-girl-gang", mints: ["F1", "F2"], snapshots, supplies: new Map([["F1", 1n], ["F2", 1n]]), keys, manifest: manifestOf("K1") });
  assert.deepEqual(updates.map((u) => [u.mint, u.key, u.to]), [["F1", "K1", "https://assets.piggygang.net/piggy-girl-gang/json/K1.json"]]);
  assert.deepEqual(refused, [{ mint: "F2", why: "not in --map" }]);
});

test("check passes a mint whose URI alone moved to the new one", () => {
  const before = snapshot("A");
  const update = { mint: "A", from: before.uri, to: uriFor("piggy-girl-gang", "A"), before };
  const after = (fields) => new Map([["A", { ...before, ...fields }]]);
  const run = (now, supplies = new Map(), options) => checkUpdates([update], now, supplies, options);

  assert.deepEqual(run(after({ uri: update.to })).done, ["A"]);
  assert.deepEqual(run(after({})).pending, ["A"]);
  assert.deepEqual(run(new Map(), new Map([["A", 0n]])).burned, ["A"]);
  assert.deepEqual(run(after({ uri: update.to }), new Map([["A", 0n]])).burned, ["A"]);
  assert.deepEqual(run(new Map(), new Map([["A", 1n]])).unread, ["A"]);
  assert.deepEqual(run(after({ uri: "https://elsewhere.invalid/a.json" })).stop, [{ mint: "A", why: "its URI is now https://elsewhere.invalid/a.json" }]);
  assert.deepEqual(run(after({ uri: update.to, token_standard: "FungibleAsset" })).stop, [{ mint: "A", why: "changed more than the URI: token_standard" }]);
  // A rollback is checked the other way round.
  assert.deepEqual(run(after({}), new Map(), { rollback: true }).done, ["A"]);
  assert.deepEqual(run(after({ uri: update.to }), new Map(), { rollback: true }).pending, ["A"]);
});

test("changedFields ignores the URI and sees inside creators", () => {
  const before = snapshot("A");
  assert.deepEqual(changedFields(before, { ...before, uri: "x" }), []);
  const creators = structuredClone(before.creators);
  creators[0].verified = false;
  assert.deepEqual(changedFields(before, { ...before, creators, name: "other" }), ["creators", "name"]);
  const { uses, ...withoutUses } = before;
  assert.deepEqual(changedFields(before, withoutUses), ["uses"]);
});

test("supplyOf reads an SPL mint's supply", () => {
  const data = Buffer.alloc(82);
  data.writeBigUInt64LE(1n, 36);
  const account = { owner: "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA", data: [data.toString("base64"), "base64"] };
  assert.equal(supplyOf(account), 1n);
  assert.equal(supplyOf(null), null);
  assert.throws(() => supplyOf({ ...account, owner: "11111111111111111111111111111111" }), /not an SPL token mint/);
});
