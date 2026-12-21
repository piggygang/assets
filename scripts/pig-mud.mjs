// The metadata JSON of a Pig Mud (PIG-200). Its old hosts are dead, so there is no source file to
// rebuild: each file is generated from what DAS has for the mint. These functions work on one DAS
// asset, so the tests need no network.
import { ORIGIN } from "./lib.mjs";
import { SITE, linkProblems, metaplexProblems } from "./token-json.mjs";

export const SLUG = "pig-mud";
export const DESCRIPTION = "Straight out of the mud. Part of the Piggy Gang: piggygang.net";

// Every Pig Mud shares one image, so its key is not the mint.
const IMAGE_KEY = "mud";
export const IMAGE = `${ORIGIN}/${SLUG}/images/${IMAGE_KEY}.png`;

// What the chain says of every Pig Mud (the indexer's config/mainnet-beta/collections.toml).
const SYMBOL = "PMUD";
const VERIFIED_CREATOR = "5uJo36TpiSjGCjLQXvyqCugZRJAPWs4F97m68hrxV6bJ";
const NAME = /^Pig Mud #[1-9][0-9]*$/;

/** What stops a DAS asset from being taken as the Pig Mud with this mint. */
export function assetProblems(asset, mint) {
  if (!asset) return ["DAS has nothing for it"];
  const { name, symbol } = asset.content?.metadata ?? {};
  const problems = [];
  if (asset.id !== mint) problems.push(`DAS answered with ${asset.id}`);
  if (typeof name !== "string" || !NAME.test(name)) problems.push(`its name is ${JSON.stringify(name)}, expected "Pig Mud #N"`);
  if (symbol !== SYMBOL) problems.push(`its symbol is ${JSON.stringify(symbol)}, expected "${SYMBOL}"`);
  if (!asset.creators?.some((c) => c.address === VERIFIED_CREATOR && c.verified === true)) problems.push(`${VERIFIED_CREATOR} isn't its verified creator`);
  if (!Number.isInteger(asset.royalty?.basis_points)) problems.push("DAS has no royalty for it");
  return problems;
}

/** The JSON: the name, symbol, royalty and creators the chain has, and the image and links on our domains. */
export function mudToken(asset) {
  return {
    name: asset.content.metadata.name,
    symbol: asset.content.metadata.symbol,
    description: DESCRIPTION,
    image: IMAGE,
    external_url: SITE,
    attributes: [],
    seller_fee_basis_points: asset.royalty.basis_points,
    properties: {
      files: [{ uri: IMAGE, type: "image/png" }],
      category: "image",
      creators: asset.creators.map(({ address, share }) => ({ address, share })),
    },
  };
}

/** What the generated JSON gets wrong, by the checks `pnpm build-json` makes. */
export function tokenProblems(token) {
  return [...linkProblems(token, SLUG, IMAGE_KEY), ...metaplexProblems(token)];
}
