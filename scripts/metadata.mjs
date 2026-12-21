// What uris.mjs plans and checks for the on-chain URI update (PIG-204). Metaboss reads and writes
// the chain; these functions only work on its snapshots (`metaboss decode mint --full`), on the
// manifests and on mint supplies, so the tests need no network.
import { ORIGIN, setsOf, sleep } from "./lib.mjs";

// Which Metaboss sends a mint's update, by the token standard in its snapshot. 0.49.0 sends UpdateV1,
// which for a NonFungible changes only the URI. A mint with no token standard (all of Piggy Girl
// Gang, 16 Piggy SOL Gang) gets 0.17.0's UpdateMetadataAccountV2 instead: UpdateV1 would refuse one
// without a master edition and set NonFungible on one with. FungibleAsset is what the devnet fixtures
// standing in for Piggy Girl Gang get, since the program no longer creates metadata without one.
export const TOOLS = { NonFungible: "metaboss-0.49.0", FungibleAsset: "metaboss-0.17.0" };
const NO_STANDARD = "metaboss-0.17.0";

/** The Metaboss binary for a token standard, or undefined for one the update doesn't handle. */
export function toolFor(tokenStandard) {
  return tokenStandard === null ? NO_STANDARD : TOOLS[tokenStandard];
}

/** The URI a mint gets: its per-token JSON on assets.piggygang.net, under its manifest key. */
export function uriFor(slug, key) {
  return `${ORIGIN}/${setsOf(slug).json.folder}/${key}.json`;
}

/**
 * Decides what each mint of the list gets. `snapshots` maps a mint to its metadata as Metaboss
 * decoded it (none for a mint whose metadata account is gone), `supplies` maps it to its supply
 * (null when there is no mint account), `keys` to its manifest key (the mint itself, or a fixture's
 * stand-in key in a rehearsal) and `manifest` holds the collection's JSON store paths.
 * Returns the updates to send, the mints already done or burned, and the refused ones with why.
 */
export function planUpdates({ slug, mints, snapshots, supplies, keys = new Map(), manifest }) {
  const updates = [];
  const done = [];
  const burned = [];
  const refused = [];
  const folder = setsOf(slug).json.folder;
  for (const mint of mints) {
    const before = snapshots.get(mint);
    const supply = supplies.get(mint);
    const key = keys.size ? keys.get(mint) : mint;
    const refuse = (why) => refused.push({ mint, why });
    if (supply === null || supply === undefined) refuse("no mint account");
    else if (supply === 0n) burned.push({ mint, metadata: before ? "left open" : "closed" });
    else if (supply !== 1n) refuse(`supply ${supply}: not an NFT`);
    else if (!before) refuse("live, but --before has no snapshot of it: decode it again");
    else if (before.mint !== mint) refuse(`its snapshot is of ${before.mint}`);
    else if (key === undefined) refuse("not in --map");
    else if (!manifest.has(`${folder}/${key}.json`)) refuse(`no ${folder}/${key}.json in the manifest`);
    else if (!before.is_mutable) refuse("immutable");
    else if (!toolFor(before.token_standard)) refuse(`token standard ${before.token_standard}`);
    else {
      const to = uriFor(slug, key);
      if (before.uri === to) done.push({ mint });
      else updates.push({ mint, key, tool: toolFor(before.token_standard), from: before.uri, to, before });
    }
  }
  const authorities = new Set(updates.map((u) => u.before.update_authority));
  if (authorities.size > 1) refused.push({ mint: "*", why: `more than one update authority: ${[...authorities].join(", ")}` });
  return { updates, done, burned, refused };
}

/** Metaboss's new-URIs file (`update uri-all -u`) for the updates one tool sends. */
export function newUrisFile(updates, tool, { rollback = false } = {}) {
  return updates.filter((u) => u.tool === tool).map((u) => ({ mint_account: u.mint, new_uri: rollback ? u.from : u.to }));
}

/**
 * Compares each planned mint's metadata now with its snapshot from the plan. A mint is done when
 * its URI is the target (the new URI, or the old one for a rollback) and nothing else changed;
 * pending while it still has the URI it started from. A mint burned since the plan is only
 * reported, whether or not its metadata account is left. Anything else is a stop.
 */
export function checkUpdates(updates, after, supplies, { rollback = false } = {}) {
  const result = { done: [], pending: [], burned: [], unread: [], stop: [] };
  for (const u of updates) {
    const now = after.get(u.mint);
    const [target, start] = rollback ? [u.from, u.to] : [u.to, u.from];
    if (supplies.get(u.mint) === 0n) {
      result.burned.push(u.mint);
      continue;
    }
    if (!now) {
      result.unread.push(u.mint);
      continue;
    }
    const changed = changedFields(u.before, now);
    if (changed.length) result.stop.push({ mint: u.mint, why: `changed more than the URI: ${changed.join(", ")}` });
    else if (now.uri === target) result.done.push(u.mint);
    else if (now.uri === start) result.pending.push(u.mint);
    else result.stop.push({ mint: u.mint, why: `its URI is now ${now.uri}` });
  }
  return result;
}

/** The fields other than the URI whose values differ between two snapshots of one mint. */
export function changedFields(before, after) {
  const names = new Set([...Object.keys(before), ...Object.keys(after)]);
  names.delete("uri");
  return [...names].sort().filter((name) => JSON.stringify(before[name]) !== JSON.stringify(after[name]));
}

const TOKEN_PROGRAMS = new Set(["TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA", "TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb"]);

/** A mint's supply from its account as getMultipleAccounts returns it (base64), or null without one. */
export function supplyOf(account) {
  if (!account) return null;
  const data = Buffer.from(account.data[0], "base64");
  if (!TOKEN_PROGRAMS.has(account.owner) || data.length < 82) throw new Error("not an SPL token mint");
  return data.readBigUInt64LE(36);
}

/** Reads the supply of each mint over JSON-RPC, 100 accounts a request. */
export async function readSupplies(rpc, mints) {
  const supplies = new Map();
  for (let i = 0; i < mints.length; i += 100) {
    const chunk = mints.slice(i, i + 100);
    const accounts = await call(rpc, "getMultipleAccounts", [chunk, { encoding: "base64", commitment: "confirmed" }]);
    chunk.forEach((mint, j) => {
      try {
        supplies.set(mint, supplyOf(accounts.value[j]));
      } catch (err) {
        throw new Error(`${mint}: ${err.message}`);
      }
    });
  }
  return supplies;
}

/** One JSON-RPC call, tried again while the endpoint is rate-limiting or failing. */
export async function call(rpc, method, params) {
  for (let attempt = 1; ; attempt++) {
    let failure;
    try {
      const res = await fetch(rpc, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ jsonrpc: "2.0", id: 1, method, params }) });
      if (res.ok) {
        const body = await res.json();
        if (body.error) throw new Error(`${method}: ${body.error.message}`);
        return body.result;
      }
      failure = `${method}: HTTP ${res.status}`;
      if (res.status !== 429 && res.status < 500) throw new Error(failure);
    } catch (err) {
      if (err.message.startsWith(`${method}:`)) throw err;
      failure = `${method}: ${err.cause?.code ?? err.message}`;
    }
    if (attempt === 4) throw new Error(failure);
    await sleep(1000 * 2 ** attempt);
  }
}
