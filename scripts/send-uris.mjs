// Sends the URI updates a plan lists (PIG-204): Token Metadata's UpdateMetadataAccountV2, one
// transaction per mint, signed by the update authority. It is the one script here that signs on
// mainnet-beta, and only the runbook's operator runs it there (docs/metadata-update-runbook.md).
//
//   pnpm send-uris <send.json> --keypair <update authority keypair> [--priority <micro-lamports>]
//                  [--rate <per second>] [--retries <n>] [--yes]
//
// <send.json> is what `pnpm uris` wrote: each mint with the URI it had when planned (from) and the
// URI it gets (to). Mints go 50 at a time. Each one's accounts are read again first and sorted
// with classify() in metadata.mjs: one already at its new URI is skipped, a burned one reported
// and skipped, and one that changed since the plan, or is not this key's to change, is refused.
// The rest get a transaction each, whose instruction copies the account's name, symbol, royalty,
// creators, collection and uses byte for byte (updateUriData() in chain.mjs), so the URI is all
// it can change. Once the 50 have landed or expired, each account is read back and must be its
// old bytes with the new URI in place (afterUriUpdate()); anything else stops the run at once.
// What did not land is sent again in the next round, --retries rounds at most (default 2).
//
// --priority is the fee per compute unit in micro-lamports (default 0). Each transaction asks for
// COMPUTE_UNITS and pays 5,000 lamports plus priority × COMPUTE_UNITS / 10^6. --rate caps the
// transactions sent per second (default 5). On mainnet-beta it asks before sending, unless --yes.
//
// Each transaction goes into sent.jsonl beside the plan before it is sent, with the account's bytes
// as read, and its outcome after: a landing only once the account has been read back and checked.
// Ctrl-C stops sending, waits for the transactions in flight and exits 130. A run killed outright
// can leave some open in the journal; the next run waits for those to land or expire before it
// reads anything, so no mint is sent twice, and checks each one that landed as its run would have.
// Running a plan again sends only what is still at its old URI.
//
// Exit: 0 every mint is at its new URI, or burned; 1 some are not, after the last round; 2 nothing
// sent (arguments, cluster, key, balance, not confirmed); 3 some mints refused; 4 stopped because
// an update changed more than the URI; 130 stopped by Ctrl-C.
import fs from "node:fs/promises";
import path from "node:path";
import readline from "node:readline/promises";
import { parseArgs } from "node:util";
import {
  AccountRole,
  address,
  appendTransactionMessageInstructions,
  createKeyPairSignerFromBytes,
  createTransactionMessage,
  getBase64EncodedWireTransaction,
  getSignatureFromTransaction,
  pipe,
  setTransactionMessageFeePayerSigner,
  setTransactionMessageLifetimeUsingBlockhash,
  signTransactionMessageWithSigners,
} from "@solana/kit";
import { afterUriUpdate, CLUSTERS, clusterOf, readNfts, redact, rpc, rpcUrl, TOKEN_METADATA, updateUriData, uriUpdateProblems } from "./chain.mjs";
import { pool, readJson, sleep } from "./lib.mjs";
import { classify } from "./metadata.mjs";

const USAGE = "usage: pnpm send-uris <send.json> --keypair <file> [--priority <micro-lamports>] [--rate <per second>] [--retries <n>] [--yes]";
const COMPUTE_BUDGET = address("ComputeBudget111111111111111111111111111111");
// UpdateMetadataAccountV2 used 30,749–34,119 units in the localnet rehearsal of 2026-12-05:
// 30,749–32,550 on fixtures, 32,968–34,119 on copies of mainnet accounts of all three
// collections (pnpm rehearse prints the range, and fails above 90% of this).
const COMPUTE_UNITS = 45_000;
const BASE_FEE = 5_000; // lamports per signature
// A guard against a typo: 5,000,000 micro-lamports a unit is 0.000225 SOL a transaction.
const MAX_PRIORITY = 5_000_000;
const CHUNK = 50;
const SEND_CONCURRENCY = 4;
const BLOCKHASH_AGE = 15_000;
const LAMPORTS = 1_000_000_000;

function fail(message) {
  console.error(message);
  process.exit(2);
}

const { values: opts, positionals } = parseArgs({
  allowPositionals: true,
  options: {
    keypair: { type: "string" },
    priority: { type: "string", default: "0" },
    rate: { type: "string", default: "5" },
    retries: { type: "string", default: "2" },
    yes: { type: "boolean", default: false },
  },
});
if (positionals.length !== 1 || !opts.keypair) fail(USAGE);
const priority = Number(opts.priority);
const rate = Number(opts.rate);
const retries = Number(opts.retries);
if (!Number.isInteger(priority) || priority < 0 || priority > MAX_PRIORITY) fail(`--priority: a whole number of micro-lamports from 0 to ${MAX_PRIORITY}`);
if (!(rate > 0 && rate <= 50)) fail("--rate: transactions per second, above 0 and at most 50");
if (!Number.isInteger(retries) || retries < 0 || retries > 10) fail("--retries: a whole number from 0 to 10");

const planFile = path.resolve(positionals[0]);
const plan = await readJson(planFile, null);
if (!Array.isArray(plan?.updates) || !CLUSTERS.includes(plan.cluster) || !plan.authority) fail(`${positionals[0]}: not a send.json from pnpm uris`);
if (new Set(plan.updates.map((u) => u.mint)).size !== plan.updates.length) fail(`${positionals[0]}: a mint is listed twice`);
const journalFile = path.join(path.dirname(planFile), "sent.jsonl");

const url = rpcUrl(plan.cluster);
const call = rpc(url);
const cluster = await clusterOf(call, url);
if (cluster !== plan.cluster) fail(`the plan is for ${plan.cluster}, and the RPC serves ${cluster}`);
const secret = Uint8Array.from(JSON.parse(await fs.readFile(opts.keypair, "utf8")));
const signer = await createKeyPairSignerFromBytes(secret);
secret.fill(0);
if (signer.address !== plan.authority) fail(`--keypair is ${signer.address}, and the plan is for update authority ${plan.authority}`);

const perTransaction = BASE_FEE + Math.ceil((COMPUTE_UNITS * priority) / 1e6);
const budget = [{ programAddress: COMPUTE_BUDGET, data: littleEndian(2, COMPUTE_UNITS, 4) }];
if (priority) budget.push({ programAddress: COMPUTE_BUDGET, data: littleEndian(3, priority, 8) });

// Transactions an earlier run sent and did not see through. Each one that landed gets the check
// that run did not get to: its account must be the bytes it was sent for, with the new URI.
const earlier = await openTransactions();
if (earlier.length) {
  console.log(`waiting for ${earlier.length} transactions an earlier run left open to land or expire`);
  const outcomes = await settle(earlier, { history: true });
  console.log(`  ${["landed", "failed", "expired"].map((e) => `${[...outcomes.values()].filter((o) => o.event === e).length} ${e}`).join(", ")}`);
  const landed = earlier.filter((e) => outcomes.get(e.signature).event === "landed");
  const after = await readBack(landed.map((e) => e.mint), Math.max(0, ...landed.map((e) => outcomes.get(e.signature).slot)));
  const stops = [];
  for (const [i, e] of landed.entries()) {
    const problems = uriUpdateProblems(Buffer.from(e.before, "base64"), after[i].metadataBytes, e.to);
    await journal({ signature: e.signature, ...outcomes.get(e.signature), ...(problems.length && { problems }) });
    if (problems.length) stops.push(`\nSTOP: the update of ${e.mint} changed more than its URI:\n  ${problems.join("\n  ")}`);
  }
  if (stops.length) {
    console.error(`${stops.join("")}\nNothing was sent. Roll that mint back and find out why before going on.`);
    process.exit(4);
  }
}

const updates = plan.updates;
const most = updates.length * perTransaction;
console.log(
  `${plan.slug}${plan.rollback ? " rollback" : ""} on ${cluster}: ${updates.length} updates as ${signer.address}, ` +
    `priority ${priority} micro-lamports a unit, ${rate} a second; ${sol(most)} SOL in fees if each lands once`,
);
if (updates.length === 0) process.exit(0);
const balance = (await call("getBalance", [signer.address, { commitment: "confirmed" }])).value;
if (balance < most * 1.2 + BASE_FEE) fail(`${signer.address} holds ${sol(balance)} SOL, and this run may need ${sol(most * 1.2)}`);
if (cluster === "mainnet-beta" && !opts.yes) {
  if (!process.stdin.isTTY) fail("on mainnet-beta, answer the prompt in a terminal or pass --yes");
  const prompt = readline.createInterface({ input: process.stdin, output: process.stdout });
  const answer = await prompt.question(`Send ${updates.length} URI updates on mainnet-beta? Type yes to go on: `);
  prompt.close();
  if (answer.trim() !== "yes") fail("nothing sent");
}

let stopping = false;
process.on("SIGINT", () => {
  if (stopping) process.exit(130);
  stopping = true;
  console.log("\nstopping: nothing more is sent; waiting for the transactions in flight (Ctrl-C again quits now)");
});

const state = updates.map((u) => ({ ...u, result: null, reason: null }));
const halts = [];
const spent = { sent: 0, paid: 0 };
let blockhash = null;
let nextSend = 0;
for (let round = 1; round <= retries + 1 && !stopping && !halts.length; round++) {
  const todo = state.filter((u) => !u.result);
  if (!todo.length) break;
  const tally = { sent: 0, updated: 0, already: 0, burned: 0, refused: 0, retry: 0 };
  console.log(`round ${round}: ${todo.length} mints`);
  for (let i = 0; i < todo.length && !stopping && !halts.length; i += CHUNK) {
    const counts = await runChunk(todo.slice(i, i + CHUNK));
    for (const [k, n] of Object.entries(counts)) tally[k] += n;
    console.log(`  ${Math.min(i + CHUNK, todo.length)}/${todo.length}: ${describe(counts)}`);
  }
  if (round > 1 || tally.retry) console.log(`  round ${round}: ${describe(tally)}`);
}

const left = state.filter((u) => !u.result);
for (const u of left) u.result = stopping || halts.length ? "not sent" : "not updated";
const count = (result) => state.filter((u) => u.result === result).length;
console.log(
  `\n${plan.slug} on ${cluster}: ${count("updated")} updated, ${count("already")} already at the new URI, ${count("burned")} burned, ` +
    `${count("refused")} refused, ${count("not updated") + count("not sent")} not updated; ` +
    `${spent.sent} transactions sent, ${spent.paid} paid for, ${sol(spent.paid * perTransaction)} SOL`,
);
for (const result of ["burned", "refused", "not updated"]) {
  const these = state.filter((u) => u.result === result);
  for (const u of these.slice(0, 20)) console.log(`  ${result} ${u.mint}${u.reason ? `: ${u.reason}` : ""}`);
  if (these.length > 20) console.log(`  … and ${these.length - 20} more ${result}`);
}
if (count("not sent")) console.log(`  ${count("not sent")} not sent yet: run the same plan again to go on`);
for (const halt of halts) console.error(`\nSTOP: the update of ${halt.mint} changed more than its URI:\n  ${halt.problems.join("\n  ")}`);
if (halts.length) console.error("Nothing more was sent. Roll that mint back and find out why before going on.");
const shown = path.relative(process.cwd(), journalFile);
console.log(`journal: ${shown.startsWith("..") ? journalFile : shown}`);
process.exit(halts.length ? 4 : stopping ? 130 : count("refused") ? 3 : count("not updated") ? 1 : 0);

/** Reads, sends and checks one chunk of mints; returns what became of them. */
async function runChunk(list) {
  const counts = { sent: 0, updated: 0, already: 0, burned: 0, refused: 0, retry: 0 };
  const rows = await readNfts(call, list.map((u) => u.mint));
  const go = [];
  list.forEach((u, i) => {
    const row = rows[i];
    const { status, reason } = classify(row, { authority: signer.address, newUri: u.to, from: u.from });
    if (status === "done") return finish(u, "already", null, counts);
    if (status === "burned") return finish(u, "burned", reason, counts);
    if (status !== "pending") return finish(u, "refused", reason, counts);
    try {
      afterUriUpdate(row.metadataBytes, u.to);
    } catch (err) {
      return finish(u, "refused", err.message, counts);
    }
    go.push({ u, row });
  });

  const sent = [];
  await pool(
    go,
    SEND_CONCURRENCY,
    async (item) => {
      await paced();
      if (!stopping) sent.push(await send(item));
    },
    () => stopping,
  );
  if (!sent.length) return counts;
  counts.sent = sent.length;
  spent.sent += sent.length;

  const outcomes = await settle(sent.filter((s) => !s.rejected));
  for (const o of outcomes.values()) if (o.event === "landed" || o.event === "failed") spent.paid++;
  const slot = Math.max(0, ...[...outcomes.values()].map((o) => o.slot ?? 0));
  const after = await readBack(
    sent.map((s) => s.item.u.mint),
    slot,
  );
  const checked = [];
  sent.forEach((s, i) => {
    const { u, row } = s.item;
    const now = after[i].metadataBytes;
    const outcome = outcomes.get(s.signature);
    const problems = uriUpdateProblems(row.metadataBytes, now, u.to);
    if (outcome?.event === "landed") checked.push({ signature: s.signature, ...outcome, ...(problems.length && { problems }) });
    if (!problems.length) return finish(u, "updated", null, counts);
    const unchanged = now && Buffer.compare(Buffer.from(now), Buffer.from(row.metadataBytes)) === 0;
    if (unchanged && outcome?.event !== "landed") {
      u.reason = s.rejected ? s.error : outcome?.event === "failed" ? `failed: ${outcome.error}` : outcome?.event === "expired" ? "expired" : "not landed";
      counts.retry++;
      return;
    }
    halts.push({ mint: u.mint, problems: unchanged ? ["it landed, and the account did not change"] : problems });
  });
  for (const entry of checked) await journal(entry);
  return counts;
}

function finish(u, result, reason, counts) {
  u.result = result;
  u.reason = reason;
  counts[result]++;
}

/**
 * Signs and sends one update, journaled first with the account's bytes as read. A node that
 * refuses it at the first attempt means it was not sent.
 */
async function send(item) {
  const { u, row } = item;
  const lifetime = await latestBlockhash();
  const instruction = {
    programAddress: address(TOKEN_METADATA),
    accounts: [
      { address: address(row.metadataAddress), role: AccountRole.WRITABLE },
      { address: signer.address, role: AccountRole.READONLY_SIGNER, signer },
    ],
    data: updateUriData(row.metadataBytes, u.to),
  };
  const message = pipe(
    createTransactionMessage({ version: 0 }),
    (m) => setTransactionMessageFeePayerSigner(signer, m),
    (m) => setTransactionMessageLifetimeUsingBlockhash(lifetime, m),
    (m) => appendTransactionMessageInstructions([...budget, instruction], m),
  );
  const transaction = await signTransactionMessageWithSigners(message);
  const signature = getSignatureFromTransaction(transaction);
  const lastValidBlockHeight = Number(lifetime.lastValidBlockHeight);
  await journal({ event: "sent", mint: u.mint, to: u.to, signature, lastValidBlockHeight, before: row.metadataBytes.toString("base64") });
  try {
    await call("sendTransaction", [getBase64EncodedWireTransaction(transaction), { encoding: "base64", preflightCommitment: "confirmed" }]);
  } catch (err) {
    const error = redact(err.message, url);
    if (err.rpcCode !== undefined && !err.retried) {
      await journal({ event: "rejected", signature, error });
      return { item, signature, lastValidBlockHeight, rejected: true, error };
    }
    // The call failed on the way, or was refused only when tried again, so the transaction may
    // or may not be out: settle() finds out.
  }
  return { item, signature, lastValidBlockHeight };
}

/**
 * Waits until each transaction has landed (confirmed), failed on chain or expired (the chain is
 * past its last valid block height without it), and returns the outcomes by signature. It
 * journals failures and expiries; the caller journals a landing once it has read the account
 * back and checked it. `history` looks past the recent status cache, for transactions of an
 * earlier run.
 */
async function settle(sent, { history = false } = {}) {
  const open = new Map(sent.map((s) => [s.signature, s]));
  const outcomes = new Map();
  while (open.size) {
    // The height before the statuses: a transaction still unconfirmed in statuses read after the
    // chain passed its last valid block height can no longer land.
    const height = await call("getBlockHeight", [{ commitment: "confirmed" }]);
    const signatures = [...open.keys()];
    for (let i = 0; i < signatures.length; i += 256) {
      const { value } = await call("getSignatureStatuses", [signatures.slice(i, i + 256), { searchTransactionHistory: history }]);
      value.forEach((status, j) => {
        if (!status || !["confirmed", "finalized"].includes(status.confirmationStatus)) return;
        const signature = signatures[i + j];
        outcomes.set(signature, status.err ? { event: "failed", error: JSON.stringify(status.err), slot: status.slot } : { event: "landed", slot: status.slot });
        open.delete(signature);
      });
    }
    for (const [signature, s] of open) {
      if (height <= s.lastValidBlockHeight) continue;
      outcomes.set(signature, { event: "expired" });
      open.delete(signature);
    }
    if (open.size) await sleep(1000);
  }
  for (const [signature, outcome] of outcomes) if (outcome.event !== "landed") await journal({ signature, ...outcome });
  return outcomes;
}

/** Reads the chunk again, from the slot its last update landed in or later. */
async function readBack(mints, minContextSlot) {
  for (let attempt = 1; ; attempt++) {
    try {
      return await readNfts(call, mints, { minContextSlot: minContextSlot || undefined });
    } catch (err) {
      if (err.rpcCode !== -32016 || attempt === 20) throw err; // minimum context slot not reached yet
      await sleep(500);
    }
  }
}

/** The journal's transactions without an outcome: sent by a run that was killed or crashed. */
async function openTransactions() {
  const text = await fs.readFile(journalFile, "utf8").catch((err) => (err.code === "ENOENT" ? "" : Promise.reject(err)));
  const open = new Map();
  for (const line of text.split("\n").filter(Boolean)) {
    const entry = JSON.parse(line);
    if (entry.event === "sent") open.set(entry.signature, entry);
    else open.delete(entry.signature);
  }
  return [...open.values()];
}

async function journal(entry) {
  await fs.appendFile(journalFile, `${JSON.stringify({ at: new Date().toISOString(), ...entry })}\n`);
}

async function latestBlockhash() {
  if (!blockhash || Date.now() - blockhash.at > BLOCKHASH_AGE) {
    const { value } = await call("getLatestBlockhash", [{ commitment: "confirmed" }]);
    blockhash = { at: Date.now(), lifetime: { blockhash: value.blockhash, lastValidBlockHeight: BigInt(value.lastValidBlockHeight) } };
  }
  return blockhash.lifetime;
}

/** Waits for this transaction's turn, so no more than --rate go out a second. */
async function paced() {
  const now = Date.now();
  const at = Math.max(nextSend, now);
  nextSend = at + 1000 / rate;
  if (at > now) await sleep(at - now);
}

/** A compute-budget instruction: its tag, then a u32 or u64 value. */
function littleEndian(tag, value, size) {
  const data = Buffer.alloc(1 + size);
  data[0] = tag;
  if (size === 4) data.writeUInt32LE(value, 1);
  else data.writeBigUInt64LE(BigInt(value), 1);
  return data;
}

function describe(counts) {
  return Object.entries(counts)
    .filter(([, n]) => n)
    .map(([k, n]) => `${n} ${k === "retry" ? "to retry" : k}`)
    .join(", ") || "nothing to do";
}

function sol(lamports) {
  return (lamports / LAMPORTS).toFixed(6);
}
