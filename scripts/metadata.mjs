// What the metadata update decides from what the chain says (PIG-204): where each mint stands
// against the URI it should get, what one run sends, which old URIs a rollback restores, and what
// a rehearsal fixture copies from its mainnet sample. Pure functions: uris.mjs, send-uris.mjs and
// fixtures.mjs do the reading and the signing, and metadata.test.mjs checks these.

// Token Metadata's limit for the on-chain URI, in bytes.
export const MAX_URI_LENGTH = 200;
export const STATUSES = ["done", "pending", "burned", "blocked", "missing"];

/**
 * Where one mint stands against the URI it should get:
 *   done     live, already at the new URI
 *   pending  live, mutable, under the expected authority, at another URI (at `from`, if given)
 *   burned   supply 0; its metadata account may still be open, and would still take an update
 *   blocked  live but not updatable as rehearsed, or (given `from`) at a URI that is neither
 *            `from` nor the new one, so it changed since the plan: a stop condition
 *   missing  no mint account at that address
 */
export function classify(row, { authority, newUri, from }) {
  const mint = row.mintAccount;
  if (!mint) return { status: "missing", reason: "no mint account" };
  if (mint.decimals !== 0 || mint.supply > 1n) return { status: "blocked", reason: "not an NFT mint" };
  if (mint.supply === 0n) {
    return { status: "burned", reason: row.metadata ? "burned, metadata account still open" : "burned, metadata account closed" };
  }
  const md = row.metadata;
  if (!md) return { status: "blocked", reason: "no metadata account" };
  if (md.mint !== row.mint) return { status: "blocked", reason: "the metadata account names another mint" };
  if (md.updateAuthority !== authority) return { status: "blocked", reason: `update authority is ${md.updateAuthority}` };
  if (!md.isMutable) return { status: "blocked", reason: "immutable" };
  if (md.tokenStandard?.startsWith("Programmable")) return { status: "blocked", reason: "programmable NFT, not rehearsed" };
  if (Buffer.byteLength(newUri) > MAX_URI_LENGTH) return { status: "blocked", reason: `new URI is over ${MAX_URI_LENGTH} bytes` };
  if (md.uri === newUri) return { status: "done" };
  if (from !== undefined && md.uri !== from) return { status: "blocked", reason: "URI changed since the plan" };
  return { status: "pending" };
}

/**
 * Sorts each target into a status and picks what one run sends. Each target pairs a manifest key
 * with the chain mint standing for it (the same mint on mainnet) and the URI it should get
 * (newUri), and for a rollback the URI it must have now (from). `rows` are readNfts' rows for
 * those mints in the same order.
 */
export function planUris({ targets, rows, authority, limit = Infinity }) {
  const planned = rows.map((row, i) => {
    const { key, newUri, from } = targets[i];
    // A rollback may restore an empty URI: Token Metadata caps its length, and nothing more.
    if (typeof newUri !== "string") throw new Error(`${key}: no URI to set`);
    return { mint: row.mint, key, ...classify(row, { authority, newUri, from }), uri: row.metadata?.uri ?? null, newUri, slot: row.slot };
  });
  const counts = Object.fromEntries(STATUSES.map((s) => [s, planned.filter((p) => p.status === s).length]));
  const reasons = {};
  for (const p of planned) if (p.reason) reasons[p.reason] = (reasons[p.reason] ?? 0) + 1;
  const pending = planned.filter((p) => p.status === "pending");
  return { planned, counts, reasons, pending, toSend: pending.slice(0, limit) };
}

/**
 * Adds the mints about to be sent to the rollback record ({mint, uri}: the URI before the update).
 * A mint already recorded keeps the URI it had when first planned, so a re-plan after a partial
 * run or a rollback never replaces an old URI with a newer one.
 */
export function mergeRollback(existing, toSend) {
  const rollback = new Map(existing.map((r) => [r.mint, r.uri]));
  for (const p of toSend) if (!rollback.has(p.mint)) rollback.set(p.mint, p.uri);
  return [...rollback].map(([mint, uri]) => ({ mint, uri }));
}

/**
 * Turns targets around for a rollback: each one in the rollback record goes from the URI the
 * update gave it (its newUri) back to the URI recorded for it. Targets not in the record drop out.
 */
export function rollbackTargets(targets, record) {
  const old = new Map(record.map((r) => [r.mint, r.uri]));
  return targets.filter((t) => old.has(t.mint)).map((t) => ({ key: t.key, mint: t.mint, from: t.newUri, newUri: old.get(t.mint) }));
}

/**
 * What fixture number n copies from its mainnet sample: symbol, royalty and creator shares as
 * they are, the name with n for the sample's number, and the URI with the fixture's mint for the
 * sample's and n for a trailing /<number>.json. Each creator becomes the key standing in for it
 * (`standIns`: mainnet address -> stand-in address), unverified: Metaboss mints it so, and the
 * stand-ins for creators verified on mainnet sign afterwards. This is Metaboss's NFT data file.
 */
export function fixtureData(sample, { n, mint, standIns }) {
  const md = sample.metadata;
  const number = /(\d+)$/.exec(md.name)?.[1];
  let uri = md.uri.replaceAll(sample.mint, mint);
  if (number) uri = uri.replace(new RegExp(`/${number}\\.json$`), `/${n}.json`);
  return {
    name: number ? md.name.replace(/\d+$/, String(n)) : md.name,
    symbol: md.symbol,
    uri,
    seller_fee_basis_points: md.sellerFeeBasisPoints,
    creators: (md.creators ?? []).map((c) => {
      if (!standIns[c.address]) throw new Error(`no stand-in for creator ${c.address}`);
      return { address: standIns[c.address], verified: false, share: c.share };
    }),
  };
}

/**
 * What a fixture's metadata account says once its stand-ins have signed. The URI is left out:
 * the rehearsal changes it. The token standard is the one difference from mainnet that cannot be
 * copied: Metaboss mints NonFungible with a master edition, and Piggy Girl Gang's mainnet accounts
 * have neither, which is why localnet also rehearses on copies of real accounts (pnpm localnet).
 */
export function fixtureExpected(sample, data, authority) {
  return {
    updateAuthority: authority,
    name: data.name,
    symbol: data.symbol,
    sellerFeeBasisPoints: data.seller_fee_basis_points,
    creators: data.creators.map((c, i) => ({ ...c, verified: sample.metadata.creators[i].verified })),
    primarySaleHappened: sample.metadata.primarySaleHappened,
    isMutable: sample.metadata.isMutable,
    tokenStandard: "NonFungible",
  };
}

/** The fields where a decoded metadata account differs from `expected`, as "field: is X, expected Y". */
export function mismatches(md, expected) {
  return Object.entries(expected)
    .filter(([field, want]) => JSON.stringify(md[field] ?? null) !== JSON.stringify(want))
    .map(([field, want]) => `${field}: is ${JSON.stringify(md[field] ?? null)}, expected ${JSON.stringify(want)}`);
}
