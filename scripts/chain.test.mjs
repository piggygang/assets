import assert from "node:assert/strict";
import { test } from "node:test";
import {
  afterUriUpdate,
  associatedTokenAddress,
  clusterOf,
  decodeMetadata,
  decodeMint,
  GENESIS,
  metadataAddress,
  metadataLayout,
  redact,
  rpc,
  UPDATE_METADATA_ACCOUNT_V2,
  updateUriData,
  uriUpdateProblems,
} from "./chain.mjs";

// Real mainnet accounts, read on 2026-12-05: Piggy Girl Gang #1310 (its mint and metadata) and
// Piggy Sol Gang #6545's metadata. Both metadata accounts are the 607-byte layout from 2021.
const PGG_MINT_ACCOUNT =
  "AQAAAAXR6i7jTsclflP6d+yjjJq1JVGbE7of2UkA8bvEvD7AAQAAAAAAAAAAAQEAAAAF0eou407HJX5T+nfso4yatSVRmxO6H9lJ" +
  "APG7xLw+wA==";
const PGG_METADATA =
  "BF7AvoXyrGBr52DfJKyN2ONc8oVchirwXmW4PPZdGygavVDn70Uy3hllt3jH5i2UjAQVojv7xVzKWMSCaEAzG2kgAAAAIzEzMTAA" +
  "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAKAAAAUEdHAAAAAAAAAMgAAABodHRwczovL3JrMmNqanVqamd2cXdzbXkucHVibGlj" +
  "LmJsb2IudmVyY2VsLXN0b3JhZ2UuY29tL3BpZ2d5LWdpcmwtZ2FuZy1qc29uL0RrMWNKQUFZUE1hNlkzOVFzMzFKbzhFb2ZUSnFK" +
  "RkZFNjJGWERkdHlSUW1OLmpzb24AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA" +
  "AAAAAAAAAAAAAAAAAAAAAAAAAPQBAQIAAAAF0eou407HJX5T+nfso4yatSVRmxO6H9lJAPG7xLw+wAEAXsC+hfKsYGvnYN8krI3Y" +
  "41zyhVyGKvBeZbg89l0bKBoAZAABAf8AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA" +
  "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA" +
  "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA" +
  "AAAAAAAAAA==";
const PSG_METADATA =
  "BF7AvoXyrGBr52DfJKyN2ONc8oVchirwXmW4PPZdGygaqtP1q4HxRlZ/ShLxSQU0ufXqNu87fWe8w6gzhKKKfwEgAAAAIzY1NDUA" +
  "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAKAAAAUFNHAAAAAAAAAMgAAABodHRwczovL3B1Yi1iMWE0NTc2M2YwYTY0ZDhmYTI3" +
  "MWY2NmY1NTE0YTU2MS5yMi5kZXYvb2xkL21ldGFkYXRhL0NWcW1VWURQWDRGZ1Zqb1RDTEFTZHQ0TnozVFVnS0VWOEtDWW94cndj" +
  "VXV2Lmpzb24AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA" +
  "AAAAAAAAAAAAAAAAAAAAAAAAAPQBAQIAAAAF0eou407HJX5T+nfso4yatSVRmxO6H9lJAPG7xLw+wAEAXsC+hfKsYGvnYN8krI3Y" +
  "41zyhVyGKvBeZbg89l0bKBoAZAABAfwBAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA" +
  "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA" +
  "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA" +
  "AAAAAAAAAA==";
const PGG_MINT = "Dk1cJAAYPMa6Y39Qs31Jo8EofTJqJFFE62FXDdtyRQmN";
const PGG_METADATA_ADDRESS = "EeXZ1TeLuBTfDh3VA1uMx1b7WD13984Pf28xQ7fZE3gM";
const AUTHORITY = "7NsngNMtXJNdHgeK4znQDZ5xVzT2nkGoGRGhMWApejCV";
const bytes = (b64) => Buffer.from(b64, "base64");

test("decodeMetadata reads a Piggy Girl Gang account: no token standard, no collection", () => {
  const md = decodeMetadata(bytes(PGG_METADATA));
  assert.equal(bytes(PGG_METADATA).length, 607);
  assert.deepEqual(md, {
    updateAuthority: AUTHORITY,
    mint: PGG_MINT,
    name: "#1310",
    symbol: "PGG",
    uri: `https://rk2cjjujjgvqwsmy.public.blob.vercel-storage.com/piggy-girl-gang-json/${PGG_MINT}.json`,
    sellerFeeBasisPoints: 500,
    creators: [
      { address: "Pigv3gFWLWJL8QwrFBkdZLe1RYzNJTSJPGEUNVimJjh", verified: true, share: 0 },
      { address: AUTHORITY, verified: false, share: 100 },
    ],
    primarySaleHappened: false,
    isMutable: true,
    editionNonce: 255,
    tokenStandard: null,
    collection: null,
    uses: null,
  });
});

test("decodeMetadata reads a Piggy Sol Gang account as NonFungible, padding stripped", () => {
  const md = decodeMetadata(bytes(PSG_METADATA));
  assert.equal(md.tokenStandard, "NonFungible");
  assert.equal(md.name, "#6545");
  assert.equal(md.symbol, "PSG");
  assert.equal(md.uri, `https://pub-b1a45763f0a64d8fa271f66f5514a561.r2.dev/old/metadata/${md.mint}.json`);
  assert.ok(!md.uri.includes("\0") && !md.name.includes("\0"));
});

test("decodeMetadata returns null for a burnV1 stub, a closed account and other account kinds", () => {
  assert.equal(decodeMetadata(Uint8Array.of(0)), null);
  assert.equal(decodeMetadata(new Uint8Array(0)), null);
  const edition = bytes(PGG_METADATA);
  edition[0] = 6; // a master edition's key
  assert.equal(decodeMetadata(edition), null);
});

test("decodeMetadata refuses an account that ends inside a field", () => {
  assert.throws(() => decodeMetadata(bytes(PGG_METADATA).subarray(0, 100)), /ends early/);
});

test("decodeMint reads supply and decimals", () => {
  assert.deepEqual(decodeMint(bytes(PGG_MINT_ACCOUNT)), { supply: 1n, decimals: 0, initialized: true });
  assert.equal(decodeMint(new Uint8Array(10)), null);
});

test("metadataAddress and associatedTokenAddress derive the program addresses", async () => {
  assert.equal(await metadataAddress(PGG_MINT), PGG_METADATA_ADDRESS);
  // checked against `spl-token address --token <mint> --owner <owner>`
  assert.equal(
    await associatedTokenAddress("Bcaaak4Lsui9PuGmS5tuhtF5ytDxRUPcKAmtH4365vFe", "94rPfXFW5yVyWw1yLSVNZvpnKqsgtqeTKijQ92DBUVTF"),
    "7jdxc3sCKZikEcaqJ2Q6m2PaXWTpBSCeg2QZEJS8TcWL",
  );
});

test("clusterOf goes by the genesis hash, and calls anything else on this machine localnet", async () => {
  const answering = (hash) => async (method) => {
    assert.equal(method, "getGenesisHash");
    return hash;
  };
  assert.equal(await clusterOf(answering(GENESIS.devnet), "https://example.invalid"), "devnet");
  assert.equal(await clusterOf(answering(GENESIS["mainnet-beta"]), "http://127.0.0.1:8899"), "mainnet-beta");
  assert.equal(await clusterOf(answering("abc"), "http://127.0.0.1:8899"), "localnet");
  assert.match(await clusterOf(answering("abc"), "https://rpc.example.invalid"), /unknown cluster/);
});

test("rpc marks a refusal that answers a retry, since an earlier attempt may have got through", async (t) => {
  const answers = [];
  t.mock.method(globalThis, "fetch", async () => answers.shift());
  const refusal = () => Response.json({ jsonrpc: "2.0", id: 1, error: { code: -32002, message: "This transaction has already been processed" } });
  const call = rpc("https://rpc.example.invalid");
  answers.push(refusal());
  await assert.rejects(call("sendTransaction"), { rpcCode: -32002, retried: false });
  answers.push(new Response("", { status: 503, headers: { "retry-after": "0.001" } }), refusal());
  await assert.rejects(call("sendTransaction"), { rpcCode: -32002, retried: true });
});

test("redact takes an RPC URL and its API key out of text", () => {
  const key = "0000-not-a-real-key-1111";
  const helius = `https://devnet.helius-rpc.com/?api-key=${key}`;
  assert.equal(redact(`error sending request for url (${helius})`, helius), "error sending request for url (<rpc>)");
  assert.ok(!redact(`GET https://devnet.helius-rpc.com/?api-key=${key} failed`, `https://devnet.helius-rpc.com?api-key=${key}`).includes(key));
  const path = "https://x.solana-mainnet.quiknode.pro/abcdef0123456789/";
  assert.ok(!redact(`${path} timed out`, path).includes("abcdef0123456789"));
  assert.equal(redact("api.devnet.solana.com said no", "https://api.devnet.solana.com"), "api.devnet.solana.com said no");
});

test("metadataLayout says where each field of a 2021 account sits", () => {
  const { spans } = metadataLayout(bytes(PGG_METADATA));
  assert.deepEqual(spans.name, [65, 101]); // u32 length 32, then the padded name
  assert.deepEqual(spans.uri, [115, 319]); // u32 length 200, then the padded URI
  assert.deepEqual(spans.creators, [321, 394]);
  assert.deepEqual(spans.tokenStandard, [398, 399]); // None: one byte
  assert.deepEqual(metadataLayout(bytes(PSG_METADATA)).spans.tokenStandard, [398, 400]); // Some(NonFungible)
});

const NEW_URI = `https://assets.piggygang.net/piggy-girl-gang/json/${PGG_MINT}.json`;

test("updateUriData sends the new URI with every other field as the account has it", () => {
  for (const account of [bytes(PGG_METADATA), bytes(PSG_METADATA)]) {
    const { spans } = metadataLayout(account);
    const data = updateUriData(account, NEW_URI);
    const uri = Buffer.from(NEW_URI);
    let at = 0;
    const take = (n) => data.subarray(at, (at += n));
    assert.deepEqual([...take(2)], [UPDATE_METADATA_ACCOUNT_V2, 1]); // the instruction, Some(DataV2)
    assert.deepEqual(take(50), account.subarray(65, 115)); // name and symbol, NUL padding and all
    assert.equal(take(4).readUInt32LE(), uri.length);
    assert.deepEqual(take(uri.length), uri);
    assert.deepEqual(take(75), account.subarray(319, 394)); // royalty and the creators, verified flags included
    assert.deepEqual(take(2), account.subarray(spans.collection[0], spans.uses[1])); // no collection, no uses
    assert.deepEqual([...take(3)], [0, 0, 0]); // update authority, primary sale and mutability: unchanged
    assert.equal(at, data.length);
  }
  assert.throws(() => updateUriData(bytes(PGG_METADATA), `https://assets.piggygang.net/${"x".repeat(200)}`), /over 200 bytes/);
  assert.throws(() => updateUriData(Uint8Array.of(0), NEW_URI), /not a metadata account/);
});

test("afterUriUpdate is the account with its URI field, and only that, replaced", () => {
  const before = bytes(PGG_METADATA);
  const after = afterUriUpdate(before, NEW_URI);
  assert.equal(after.length, before.length);
  assert.deepEqual(after.subarray(0, 115), before.subarray(0, 115));
  assert.deepEqual(after.subarray(319), before.subarray(319));
  assert.equal(after.readUInt32LE(115), 200);
  assert.equal(decodeMetadata(after).uri, NEW_URI);
  assert.deepEqual({ ...decodeMetadata(after), uri: null }, { ...decodeMetadata(before), uri: null });
});

test("uriUpdateProblems names whatever an update changed besides the URI", () => {
  const before = bytes(PGG_METADATA);
  const after = afterUriUpdate(before, NEW_URI);
  assert.deepEqual(uriUpdateProblems(before, after, NEW_URI), []);
  const fungible = Buffer.from(after);
  fungible.set([1, 1], 398); // Some(FungibleAsset), as UpdateV1 without an edition leaves it
  assert.ok(uriUpdateProblems(before, fungible, NEW_URI).includes('tokenStandard: is "FungibleAsset", expected null'));
  assert.deepEqual(uriUpdateProblems(before, afterUriUpdate(before, `${NEW_URI}?v=2`), NEW_URI), [`uri: is "${NEW_URI}?v=2", expected "${NEW_URI}"`]);
  assert.deepEqual(uriUpdateProblems(before, Buffer.concat([after, Buffer.alloc(72)]), NEW_URI), ["the account is 679 bytes, expected 607"]);
  assert.deepEqual(uriUpdateProblems(before, null, NEW_URI), ["the account is gone"]);
  assert.deepEqual(uriUpdateProblems(before, before, NEW_URI), [`uri: is "${decodeMetadata(before).uri}", expected "${NEW_URI}"`]);
});
