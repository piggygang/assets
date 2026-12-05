import assert from "node:assert/strict";
import { test } from "node:test";
import { classify, fixtureData, fixtureExpected, MAX_URI_LENGTH, mergeRollback, mismatches, planUris, rollbackTargets } from "./metadata.mjs";

const AUTHORITY = "7NsngNMtXJNdHgeK4znQDZ5xVzT2nkGoGRGhMWApejCV";
const NEW_URI = "https://assets.piggygang.net/piggy-girl-gang/json/M1.json";

function nft({ mint = "M1", supply = 1n, decimals = 0, metadata = {} } = {}) {
  return {
    mint,
    slot: 7,
    mintAccount: supply === null ? null : { supply, decimals, initialized: true },
    metadata:
      metadata === null
        ? null
        : { mint, updateAuthority: AUTHORITY, uri: "https://old.example/M1.json", isMutable: true, tokenStandard: null, ...metadata },
  };
}

test("classify sorts a mint by what the chain says", () => {
  const status = (row, newUri = NEW_URI) => classify(row, { authority: AUTHORITY, newUri });
  assert.deepEqual(status(nft()), { status: "pending" });
  assert.deepEqual(status(nft({ metadata: { uri: NEW_URI } })), { status: "done" });
  assert.deepEqual(status(nft({ supply: null })), { status: "missing", reason: "no mint account" });
  assert.deepEqual(status(nft({ supply: 0n })), { status: "burned", reason: "burned, metadata account still open" });
  assert.deepEqual(status(nft({ supply: 0n, metadata: null })), { status: "burned", reason: "burned, metadata account closed" });
  assert.equal(status(nft({ supply: 2n })).reason, "not an NFT mint");
  assert.equal(status(nft({ decimals: 6 })).reason, "not an NFT mint");
  assert.equal(status(nft({ metadata: null })).reason, "no metadata account");
  assert.equal(status(nft({ metadata: { mint: "M2" } })).reason, "the metadata account names another mint");
  assert.equal(status(nft({ metadata: { updateAuthority: "Other" } })).reason, "update authority is Other");
  assert.equal(status(nft({ metadata: { isMutable: false } })).reason, "immutable");
  assert.equal(status(nft({ metadata: { tokenStandard: "ProgrammableNonFungible" } })).reason, "programmable NFT, not rehearsed");
  assert.equal(status(nft(), `https://assets.piggygang.net/${"x".repeat(MAX_URI_LENGTH)}`).reason, `new URI is over ${MAX_URI_LENGTH} bytes`);
  for (const row of [nft({ metadata: { isMutable: false } }), nft({ metadata: { updateAuthority: "Other" } })]) assert.equal(status(row).status, "blocked");
});

test("classify, given the URI a mint had when planned, blocks one that has changed since", () => {
  const from = "https://old.example/M1.json";
  const status = (row) => classify(row, { authority: AUTHORITY, newUri: NEW_URI, from });
  assert.deepEqual(status(nft()), { status: "pending" });
  assert.deepEqual(status(nft({ metadata: { uri: NEW_URI } })), { status: "done" });
  assert.deepEqual(status(nft({ metadata: { uri: "https://elsewhere.example/M1.json" } })), { status: "blocked", reason: "URI changed since the plan" });
  assert.equal(status(nft({ supply: 0n })).status, "burned");
});

test("planUris counts every status, gives reasons and sends at most --limit", () => {
  const uri = (key) => `https://assets.piggygang.net/piggy-girl-gang/json/${key}.json`;
  const targets = ["A", "B", "C", "D"].map((key, i) => ({ key, mint: `M${i + 1}`, newUri: uri(key) }));
  const rows = [
    nft({ mint: "M1" }),
    nft({ mint: "M2" }),
    nft({ mint: "M3", metadata: { uri: uri("C") } }),
    nft({ mint: "M4", supply: 0n }),
  ];
  const { planned, counts, reasons, pending, toSend } = planUris({ targets, rows, authority: AUTHORITY, limit: 1 });
  assert.deepEqual(counts, { done: 1, pending: 2, burned: 1, blocked: 0, missing: 0 });
  assert.deepEqual(reasons, { "burned, metadata account still open": 1 });
  assert.deepEqual(
    pending.map((p) => [p.mint, p.key, p.newUri]),
    [
      ["M1", "A", uri("A")],
      ["M2", "B", uri("B")],
    ],
  );
  assert.deepEqual(toSend.map((p) => p.mint), ["M1"]);
  assert.equal(planned[0].uri, "https://old.example/M1.json");
  assert.throws(() => planUris({ targets: [{ key: "Z", mint: "M1" }], rows: [nft()], authority: AUTHORITY }), /Z: no URI to set/);
});

test("mergeRollback keeps the first URI seen for a mint and adds new ones", () => {
  const existing = [{ mint: "M1", uri: "https://old.example/M1.json" }];
  const merged = mergeRollback(existing, [
    { mint: "M1", uri: "https://assets.piggygang.net/x/json/M1.json" },
    { mint: "M2", uri: "https://old.example/M2.json" },
  ]);
  assert.deepEqual(merged, [
    { mint: "M1", uri: "https://old.example/M1.json" },
    { mint: "M2", uri: "https://old.example/M2.json" },
  ]);
  assert.deepEqual(mergeRollback([], []), []);
});

test("rollbackTargets sends each recorded mint from its manifest URI back to its old one", () => {
  const targets = [
    { key: "A", mint: "M1", newUri: "https://assets.piggygang.net/x/json/A.json" },
    { key: "B", mint: "M2", newUri: "https://assets.piggygang.net/x/json/B.json" },
  ];
  assert.deepEqual(rollbackTargets(targets, [{ mint: "M2", uri: "https://old.example/M2.json" }]), [
    { key: "B", mint: "M2", from: "https://assets.piggygang.net/x/json/B.json", newUri: "https://old.example/M2.json" },
  ]);
});

test("planUris rolls a mint back to an empty URI, and refuses a target with no URI at all", () => {
  const targets = rollbackTargets([{ key: "A", mint: "M1", newUri: NEW_URI }], [{ mint: "M1", uri: "" }]);
  const { pending } = planUris({ targets, rows: [nft({ metadata: { uri: NEW_URI } })], authority: AUTHORITY });
  assert.deepEqual(pending.map((p) => [p.mint, p.uri, p.newUri]), [["M1", NEW_URI, ""]]);
  assert.throws(() => planUris({ targets: [{ key: "A", mint: "M1", newUri: null }], rows: [nft()], authority: AUTHORITY }), /A: no URI to set/);
});

// The mainnet samples' shapes, as decodeMetadata gives them.
const UA = AUTHORITY;
const PSG = {
  mint: "CVqmUYDPX4FgVjoTCLASdt4Nz3TUgKEV8KCYoxrwcUuv",
  metadata: {
    name: "#6545",
    symbol: "PSG",
    uri: "https://pub-b1a45763f0a64d8fa271f66f5514a561.r2.dev/old/metadata/CVqmUYDPX4FgVjoTCLASdt4Nz3TUgKEV8KCYoxrwcUuv.json",
    sellerFeeBasisPoints: 500,
    creators: [
      { address: "Pigv3gFWLWJL8QwrFBkdZLe1RYzNJTSJPGEUNVimJjh", verified: true, share: 0 },
      { address: UA, verified: false, share: 100 },
    ],
    primarySaleHappened: false,
    isMutable: true,
  },
};
const MUD = {
  mint: "HM1MP6f13C5NjZHV6WBGgXXPnP9jbu6DyPpKVpCxGuiz",
  metadata: { ...PSG.metadata, name: "Pig Mud #2", symbol: "PMUD", uri: "https://shdw-drive.genesysgo.net/4BmrpDTtePAebAUXpZSdR2KCM6ziU6eL1wQZa2US8wKx/2.json" },
};
const STAND_INS = { Pigv3gFWLWJL8QwrFBkdZLe1RYzNJTSJPGEUNVimJjh: "StandIn111", [UA]: "DevnetUA111" };

test("fixtureData copies a sample with the fixture's number and mint, and stand-ins for its creators", () => {
  const data = fixtureData(PSG, { n: 7, mint: "FixtureMint7", standIns: STAND_INS });
  assert.deepEqual(data, {
    name: "#7",
    symbol: "PSG",
    uri: "https://pub-b1a45763f0a64d8fa271f66f5514a561.r2.dev/old/metadata/FixtureMint7.json",
    seller_fee_basis_points: 500,
    creators: [
      { address: "StandIn111", verified: false, share: 0 },
      { address: "DevnetUA111", verified: false, share: 100 },
    ],
  });
  const mud = fixtureData(MUD, { n: 12, mint: "FixtureMint12", standIns: STAND_INS });
  assert.equal(mud.name, "Pig Mud #12");
  assert.equal(mud.uri, "https://shdw-drive.genesysgo.net/4BmrpDTtePAebAUXpZSdR2KCM6ziU6eL1wQZa2US8wKx/12.json");
  assert.throws(() => fixtureData(PSG, { n: 1, mint: "X", standIns: {} }), /no stand-in for creator/);
});

test("fixtureExpected verifies the creators verified on mainnet, and mismatches names what differs", () => {
  const data = fixtureData(PSG, { n: 7, mint: "FixtureMint7", standIns: STAND_INS });
  const expected = fixtureExpected(PSG, data, "DevnetUA111");
  assert.deepEqual(expected.creators, [
    { address: "StandIn111", verified: true, share: 0 },
    { address: "DevnetUA111", verified: false, share: 100 },
  ]);
  const md = { ...expected, uri: data.uri, mint: "FixtureMint7", editionNonce: 255, collection: null };
  assert.deepEqual(mismatches(md, expected), []);
  const unsigned = { ...md, creators: [{ ...md.creators[0], verified: false }, md.creators[1]] };
  assert.deepEqual(mismatches(unsigned, expected).map((m) => m.split(":")[0]), ["creators"]);
  assert.deepEqual(mismatches({ ...md, tokenStandard: null }, expected), ['tokenStandard: is null, expected "NonFungible"']);
});
