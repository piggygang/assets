// Reads Token Metadata NFTs straight from the chain, and encodes the one instruction the URI
// update sends (PIG-204). Each read is a JSON-RPC getMultipleAccounts over mints and their
// metadata accounts side by side, so a mint and its metadata are seen at one slot. Nothing in
// this file signs or sends a transaction: send-uris.mjs does.
import { address, getAddressDecoder, getAddressEncoder, getProgramDerivedAddress } from "@solana/kit";
import { pool, sleep } from "./lib.mjs";

export const TOKEN_METADATA = "metaqbxxUerdq28cj1RbAWkYQm3ybzjb6a8bt518x1s";
export const SPL_TOKEN = "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA";
export const ASSOCIATED_TOKEN = "ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL";

// getGenesisHash names the cluster an RPC serves, whatever its URL says. A local test validator
// makes a new genesis each time, so "localnet" is any other cluster served from this machine.
export const GENESIS = {
  "mainnet-beta": "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d",
  devnet: "EtWTRABZaYq6iMfeYKouRu166VU2xqa1wcaWoxPkrZBG",
};
export const CLUSTERS = ["mainnet-beta", "devnet", "localnet"];
const DEFAULT_RPC = {
  "mainnet-beta": "https://api.mainnet-beta.solana.com",
  devnet: "https://api.devnet.solana.com",
  localnet: "http://127.0.0.1:8899",
};
// .env.local may name a paid RPC per cluster; its URL often carries an API key.
export const RPC_ENV = { "mainnet-beta": "MAINNET_RPC_URL", devnet: "DEVNET_RPC_URL", localnet: "LOCALNET_RPC_URL" };

export function rpcUrl(cluster) {
  return process.env[RPC_ENV[cluster]] || DEFAULT_RPC[cluster];
}

/** Takes an RPC URL, and any API key in it, out of text before it is printed. */
export function redact(text, url) {
  const { origin, pathname, search } = new URL(url);
  let out = text.replaceAll(url, "<rpc>");
  if (search) out = out.replaceAll(search, "?<redacted>");
  if (pathname.length > 8) out = out.replaceAll(pathname, "/<redacted>");
  return out.replace(/(api[-_]?key=)[^\s&"')]+/gi, "$1<redacted>").replaceAll(origin, "<rpc>");
}

const TOKEN_STANDARDS = ["NonFungible", "FungibleAsset", "Fungible", "NonFungibleEdition", "ProgrammableNonFungible", "ProgrammableNonFungibleEdition"];
const USE_METHODS = ["Burn", "Multiple", "Single"];
const METADATA_V1 = 4;
// Token Metadata's UpdateMetadataAccountV2, and the sizes it pads name, symbol and URI out to.
export const UPDATE_METADATA_ACCOUNT_V2 = 15;
const PADDED = { name: 32, symbol: 10, uri: 200 };
const ACCOUNTS_PER_CALL = 100;

/** A JSON-RPC caller. Errors never include the URL, which may carry an API key. */
export function rpc(url) {
  let id = 0;
  return async function call(method, params = []) {
    for (let attempt = 1; ; attempt++) {
      let res;
      try {
        res = await fetch(url, {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ jsonrpc: "2.0", id: ++id, method, params }),
        });
      } catch (err) {
        if (attempt === 6) throw new Error(`${method}: ${err.cause?.code ?? err.message}`);
        await sleep(500 * 2 ** attempt);
        continue;
      }
      if ((res.status === 429 || res.status >= 500) && attempt < 6) {
        await sleep(Number(res.headers.get("retry-after")) * 1000 || 500 * 2 ** attempt);
        continue;
      }
      if (!res.ok) throw new Error(`${method}: HTTP ${res.status}`);
      const body = await res.json();
      // An error the node answers with (rpcCode) means it did this attempt and refused it, so a
      // sendTransaction refused on its first attempt was not sent. On a later attempt (retried),
      // an earlier one may have reached the node and sent it all the same.
      if (body.error) throw Object.assign(new Error(`${method}: ${body.error.message}`), { rpcCode: body.error.code, retried: attempt > 1 });
      return body.result;
    }
  };
}

/** The cluster an RPC serves: devnet, mainnet-beta, localnet, or a description of something else. */
export async function clusterOf(call, url) {
  const hash = await call("getGenesisHash");
  const known = Object.keys(GENESIS).find((name) => GENESIS[name] === hash);
  if (known) return known;
  if (["127.0.0.1", "localhost", "[::1]"].includes(new URL(url).hostname)) return "localnet";
  return `an unknown cluster (genesis ${hash})`;
}

const encoder = getAddressEncoder();
const decoder = getAddressDecoder();

/** The associated token account holding `owner`'s tokens of `mint`. */
export async function associatedTokenAddress(owner, mint) {
  const [ata] = await getProgramDerivedAddress({
    programAddress: address(ASSOCIATED_TOKEN),
    seeds: [encoder.encode(address(owner)), encoder.encode(address(SPL_TOKEN)), encoder.encode(address(mint))],
  });
  return ata;
}

export async function metadataAddress(mint) {
  const [pda] = await getProgramDerivedAddress({
    programAddress: address(TOKEN_METADATA),
    seeds: ["metadata", encoder.encode(address(TOKEN_METADATA)), encoder.encode(address(mint))],
  });
  return pda;
}

/** An SPL Token mint: supply and decimals are all an NFT check needs. */
export function decodeMint(bytes) {
  if (bytes.length < 46) return null;
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  return { supply: view.getBigUint64(36, true), decimals: bytes[44], initialized: bytes[45] === 1 };
}

/** A Token Metadata account, decoded as far as its uses field; null for anything else. */
export function decodeMetadata(bytes) {
  return metadataLayout(bytes)?.md ?? null;
}

/**
 * A Token Metadata account decoded (md), and where each field sits in `bytes` (spans[field] is
 * [start, end), length prefixes and option tags included). burnV1 leaves a 1-byte stub (key
 * Uninitialized) where the account was, which is null like a closed account. Accounts from 2021
 * end in zero padding, so their later optional fields read as absent; one too short to hold an
 * optional field at all gets an empty span at its end.
 */
export function metadataLayout(bytes) {
  if (bytes.length < 2 || bytes[0] !== METADATA_V1) return null;
  const r = reader(bytes);
  const md = {};
  const spans = { key: [0, 1] };
  const field = (name, read) => {
    const start = r.at();
    md[name] = read();
    spans[name] = [start, r.at()];
  };
  r.u8();
  field("updateAuthority", r.pubkey);
  field("mint", r.pubkey);
  field("name", r.string);
  field("symbol", r.string);
  field("uri", r.string);
  field("sellerFeeBasisPoints", r.u16);
  field("creators", () => r.option(() => r.vec(() => ({ address: r.pubkey(), verified: r.bool(), share: r.u8() }))));
  field("primarySaleHappened", r.bool);
  field("isMutable", r.bool);
  field("editionNonce", () => r.option(r.u8));
  field("tokenStandard", () => r.option(() => TOKEN_STANDARDS[r.u8()] ?? "unknown"));
  field("collection", () => r.option(() => ({ verified: r.bool(), key: r.pubkey() })));
  field("uses", () => r.option(() => ({ useMethod: USE_METHODS[r.u8()] ?? "unknown", remaining: Number(r.u64()), total: Number(r.u64()) })));
  return { md, spans };
}

/**
 * The data of an UpdateMetadataAccountV2 instruction that changes the account's URI and nothing
 * else. `bytes` is the metadata account as just read: name, symbol, royalty, creators, collection
 * and uses are copied from it byte for byte, and the new update authority, primary-sale flag and
 * mutability are left out (None), which keeps them. UpdateV1, what Metaboss sends, needs a master
 * edition, which Piggy Girl Gang's mints do not have, and without one it would set their token
 * standard; this instruction touches neither.
 */
export function updateUriData(bytes, newUri) {
  const layout = metadataLayout(bytes);
  if (!layout) throw new Error("not a metadata account");
  const { name, symbol, uri, sellerFeeBasisPoints, creators, collection, uses } = layout.spans;
  const copy = ([start, end]) => bytes.subarray(start, end);
  const optional = (span) => (span[0] === span[1] ? Uint8Array.of(0) : copy(span));
  return Buffer.concat([
    Uint8Array.of(UPDATE_METADATA_ACCOUNT_V2, 1), // Some(data)
    copy([name[0], symbol[1]]),
    borshString(newUri, PADDED.uri),
    copy([sellerFeeBasisPoints[0], creators[1]]),
    optional(collection),
    optional(uses),
    Uint8Array.of(0, 0, 0), // no new update authority, primary-sale flag or mutability
  ]);
}

/**
 * The account as it must read once updateUriData()'s instruction has run. The program writes the
 * account afresh in the same size: name, symbol and URI padded with NUL bytes to 32, 10 and 200
 * bytes, everything else as it was, and zeros after. Throws if the new URI would not fit.
 */
export function afterUriUpdate(bytes, newUri) {
  const { spans } = metadataLayout(bytes);
  const value = ([start, end]) => bytes.subarray(start + 4, end);
  const image = Buffer.concat([
    bytes.subarray(0, spans.name[0]),
    borshString(value(spans.name), PADDED.name, true),
    borshString(value(spans.symbol), PADDED.symbol, true),
    borshString(newUri, PADDED.uri, true),
    bytes.subarray(spans.uri[1]),
  ]);
  if (image.length <= bytes.length) return Buffer.concat([image, Buffer.alloc(bytes.length - image.length)]);
  if (image.subarray(bytes.length).some((b) => b !== 0)) throw new Error("the account is too small for the new URI");
  return image.subarray(0, bytes.length);
}

/**
 * What an update changed besides the URI: [] when `after` is exactly afterUriUpdate(before,
 * newUri), else one line per field that differs, such as `tokenStandard: is "FungibleAsset",
 * expected null`.
 */
export function uriUpdateProblems(before, after, newUri) {
  const expected = afterUriUpdate(before, newUri);
  if (!after) return ["the account is gone"];
  if (Buffer.compare(Buffer.from(after), expected) === 0) return [];
  if (after.length !== expected.length) return [`the account is ${after.length} bytes, expected ${expected.length}`];
  const want = metadataLayout(expected);
  const got = metadataLayout(after);
  if (!got) return ["the account is no longer a metadata account"];
  const fields = new Set();
  for (let i = 0; i < expected.length; i++) {
    if (after[i] === expected[i]) continue;
    const [name] = Object.entries(want.spans).find(([, [start, end]]) => i >= start && i < end) ?? ["the bytes after the uses field"];
    fields.add(name);
  }
  return [...fields].map((name) => {
    if (!(name in want.md)) return `${name}: differ`;
    const [is, was] = [JSON.stringify(got.md[name]), JSON.stringify(want.md[name])];
    return is === was ? `${name}: same value, different bytes` : `${name}: is ${is}, expected ${was}`;
  });
}

/** A Borsh string: u32 length, then the bytes; padded with NULs to `size` if `pad`, else at most `size`. */
function borshString(text, size, pad = false) {
  const value = typeof text === "string" ? Buffer.from(text, "utf8") : Buffer.from(text);
  if (!pad && value.length > size) throw new Error(`over ${size} bytes: ${text}`);
  const length = pad ? Math.max(size, value.length) : value.length;
  const out = Buffer.alloc(4 + length);
  out.writeUInt32LE(length);
  value.copy(out, 4);
  return out;
}

function reader(bytes) {
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  let at = 0;
  const take = (n) => {
    if (at + n > bytes.length) throw new Error("metadata account ends early");
    const start = at;
    at += n;
    return start;
  };
  const r = {
    at: () => at,
    u8: () => bytes[take(1)],
    u16: () => view.getUint16(take(2), true),
    u32: () => view.getUint32(take(4), true),
    u64: () => view.getBigUint64(take(8), true),
    bool: () => r.u8() === 1,
    pubkey: () => decoder.decode(bytes.subarray(take(32), at)),
    // Fixed-width fields are padded with NUL bytes, which are not part of the value.
    string: () => {
      const length = r.u32();
      return new TextDecoder().decode(bytes.subarray(take(length), at)).replace(/\0+$/, "");
    },
    vec: (item) => Array.from({ length: r.u32() }, item),
    option: (value) => (at < bytes.length && r.u8() === 1 ? value() : null),
  };
  return r;
}

/**
 * Reads each mint and its metadata account. Rows come back in the order of `mints`. With
 * minContextSlot the RPC answers from that slot or later, so a read after a landed update sees it.
 */
export async function readNfts(call, mints, { commitment = "confirmed", concurrency = 4, minContextSlot } = {}) {
  const metas = await Promise.all(mints.map(metadataAddress));
  const perCall = ACCOUNTS_PER_CALL / 2;
  const chunks = [];
  for (let i = 0; i < mints.length; i += perCall) chunks.push(i);
  const rows = new Array(mints.length);
  await pool(chunks, concurrency, async (start) => {
    const slice = mints.slice(start, start + perCall);
    const keys = slice.flatMap((mint, j) => [mint, metas[start + j]]);
    const { context, value } = await call("getMultipleAccounts", [keys, { encoding: "base64", commitment, ...(minContextSlot && { minContextSlot }) }]);
    slice.forEach((mint, j) => {
      const mintAccount = value[2 * j];
      const metadataAccount = value[2 * j + 1];
      const metadataBytes = metadataAccount ? Buffer.from(metadataAccount.data[0], "base64") : null;
      rows[start + j] = {
        mint,
        slot: context.slot,
        mintAccount: mintAccount?.owner === SPL_TOKEN ? decodeMint(Buffer.from(mintAccount.data[0], "base64")) : null,
        metadataAddress: metas[start + j],
        metadataLength: metadataBytes?.length ?? 0,
        metadataBytes: metadataAccount?.owner === TOKEN_METADATA ? metadataBytes : null,
        metadata: metadataAccount?.owner === TOKEN_METADATA ? decodeMetadata(metadataBytes) : null,
      };
    });
  });
  return rows;
}

/** The mints a wallet holds exactly one token of (a stage-1 run takes the team wallet's own NFTs). */
export async function mintsHeldBy(call, owner) {
  const { value } = await call("getTokenAccountsByOwner", [owner, { programId: SPL_TOKEN }, { encoding: "jsonParsed", commitment: "confirmed" }]);
  return new Set(value.map((a) => a.account.data.parsed.info).filter((info) => info.tokenAmount.amount === "1").map((info) => info.mint));
}
