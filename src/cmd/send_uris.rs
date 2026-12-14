//! Sends the URI updates a plan lists (PIG-204): Token Metadata's UpdateMetadataAccountV2, one
//! transaction per mint, signed by the update authority. It is the one tool here that signs on
//! mainnet-beta, and only the runbook's operator runs it there (docs/metadata-update-runbook.md).
//!
//!   cargo send-uris <send.json> --keypair <update authority keypair> [--priority <micro-lamports>]
//!                   [--rate <per second>] [--retries <n>] [--release <mint>] [--yes]
//!
//! <send.json> is what `cargo uris` wrote: each mint with the URI it had when planned (from) and
//! the URI it gets (to). Mints go 50 at a time. Each one's accounts are read again first and sorted
//! with classify() in metadata.rs: one already at its new URI is skipped, a burned one reported
//! and skipped, and one that changed since the plan, or is not this key's to change, is refused.
//! The rest get a transaction each, whose instruction copies the account's name, symbol, royalty,
//! creators, collection and uses byte for byte (update_uri_data() in chain.rs), so the URI is all
//! it can change. Once the 50 have landed or expired, each account is read back and must be its
//! old bytes with the new URI in place (after_uri_update()); anything else stops the run at once.
//! What did not land is sent again in the next round, --retries rounds at most (default 2).
//!
//! --priority is the fee per compute unit in micro-lamports (default 0). Each transaction asks for
//! COMPUTE_UNITS and pays 5,000 lamports plus priority × COMPUTE_UNITS / 10^6. --rate caps the
//! transactions sent per second, retries of a send included (default 5). Each transaction gets
//! its blockhash in its turn, right before it goes out, however long it waited for that turn. On
//! mainnet-beta it asks before sending, unless --yes.
//!
//! Each transaction goes into sent.jsonl beside the plan before it is sent, with the account's
//! bytes as read, synced to disk, and its outcome after: a landing only once the account has been
//! read back and checked. Ctrl-C stops sending, waits for the transactions in flight and exits
//! 130. A run killed outright can leave some open in the journal; the next run waits for those to
//! land or expire before it reads anything, so no mint is sent twice, and checks each one that
//! landed as its run would have. Running a plan again sends only what is still at its old URI.
//!
//! A STOP stays in the journal: forward plans from that folder stop with exit 4 until the mint's
//! rollback has landed and checked clean. A mint burned since can never get that rollback: once
//! the operator knows why its update changed more than the URI, --release <mint> lets forward
//! plans past it, after checking on chain that it is burned, and journals the release.
//!
//! Exit: 0 every mint is at its new URI, or burned; 1 some are not, after the last round; 2 nothing
//! sent (arguments, cluster, key, balance, not confirmed); 3 some mints refused; 4 stopped because
//! an update changed more than the URI, in this run or in an earlier one whose mint has not been
//! rolled back since (a rollback plan still goes out); 130 stopped by Ctrl-C.

use std::cell::{Cell, RefCell};
use std::io::{ErrorKind, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use indexmap::IndexMap;
use serde_json::{Map, Value, json};

use crate::chain::{
    CLUSTERS, ReadOptions, Row, Rpc, RpcError, TOKEN_METADATA, after_uri_update, cluster_of,
    read_nfts, redact, rpc_url, update_uri_data, uri_update_problems,
};
use crate::metadata::{Status, classify};
use crate::solana::{
    AccountMeta, Instruction, Keypair, Pubkey, decode_address, set_compute_unit_limit,
    set_compute_unit_price, sign_v0,
};
use crate::util::{
    display_path, fail, now_iso, read_json, resolve, sleep_ms, sol, stop_on_ctrl_c, sync_folder_of,
    try_pool_until, whole_number,
};

const USAGE: &str = "usage: cargo send-uris <send.json> --keypair <file> [--priority <micro-lamports>] [--rate <per second>] [--retries <n>] [--release <mint>] [--yes]";
// UpdateMetadataAccountV2 used 30,749–34,119 units in the localnet rehearsal of 2026-12-05:
// 30,749–32,550 on fixtures, 32,968–34,119 on copies of mainnet accounts of all three
// collections (cargo rehearse prints the range, and fails above 90% of this).
pub const COMPUTE_UNITS: u32 = 45_000;
const BASE_FEE: u64 = 5_000; // lamports per signature
// A guard against a typo: 5,000,000 micro-lamports a unit is 0.000225 SOL a transaction.
const MAX_PRIORITY: i64 = 5_000_000;
const CHUNK: usize = 50;
const SEND_CONCURRENCY: usize = 4;
const BLOCKHASH_AGE: Duration = Duration::from_secs(15);

#[derive(clap::Args)]
pub struct Args {
    /// The send.json cargo uris wrote.
    plan: Vec<String>,
    /// The update authority's keypair file.
    #[arg(long)]
    keypair: Option<String>,
    #[arg(long, default_value = "0")]
    priority: String,
    #[arg(long, default_value = "5")]
    rate: String,
    #[arg(long, default_value = "2")]
    retries: String,
    /// A mint whose recorded STOP forward plans may go past: burned since, so no rollback can land.
    #[arg(long, value_name = "mint")]
    release: Vec<String>,
    #[arg(long)]
    yes: bool,
}

/// One update of the plan, and what became of it.
struct Update {
    mint: String,
    from: String,
    to: String,
    fate: Option<Fate>,
    reason: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Fate {
    Updated,
    Already,
    Burned,
    Refused,
    NotUpdated,
    NotSent,
}

impl Fate {
    fn name(self) -> &'static str {
        match self {
            Fate::Updated => "updated",
            Fate::Already => "already",
            Fate::Burned => "burned",
            Fate::Refused => "refused",
            Fate::NotUpdated => "not updated",
            Fate::NotSent => "not sent",
        }
    }
}

/// What became of a chunk's mints, or a round's.
#[derive(Default)]
struct Counts {
    sent: usize,
    updated: usize,
    already: usize,
    burned: usize,
    refused: usize,
    retry: usize,
}

impl Counts {
    fn finish(&mut self, update: &mut Update, fate: Fate, reason: Option<String>) {
        update.fate = Some(fate);
        update.reason = reason;
        match fate {
            Fate::Updated => self.updated += 1,
            Fate::Already => self.already += 1,
            Fate::Burned => self.burned += 1,
            Fate::Refused => self.refused += 1,
            Fate::NotUpdated | Fate::NotSent => {}
        }
    }

    fn add(&mut self, other: &Counts) {
        self.sent += other.sent;
        self.updated += other.updated;
        self.already += other.already;
        self.burned += other.burned;
        self.refused += other.refused;
        self.retry += other.retry;
    }

    fn describe(&self) -> String {
        let parts = [
            (self.sent, "sent"),
            (self.updated, "updated"),
            (self.already, "already"),
            (self.burned, "burned"),
            (self.refused, "refused"),
            (self.retry, "to retry"),
        ];
        let text = parts
            .iter()
            .filter(|(n, _)| *n > 0)
            .map(|(n, what)| format!("{n} {what}"))
            .collect::<Vec<_>>()
            .join(", ");
        if text.is_empty() {
            "nothing to do".to_string()
        } else {
            text
        }
    }
}

/// How a sent transaction ended.
#[derive(Clone, Debug)]
enum Outcome {
    /// Confirmed without an error.
    Landed { slot: Option<u64> },
    /// Confirmed with an error: it paid its fee and changed nothing.
    Failed { error: String, slot: Option<u64> },
    /// The chain went past its last valid block height without it.
    Expired,
}

impl Outcome {
    fn event(&self) -> &'static str {
        match self {
            Outcome::Landed { .. } => "landed",
            Outcome::Failed { .. } => "failed",
            Outcome::Expired => "expired",
        }
    }

    fn slot(&self) -> Option<u64> {
        match self {
            Outcome::Landed { slot } | Outcome::Failed { slot, .. } => *slot,
            Outcome::Expired => None,
        }
    }

    /// A journal entry for the transaction `signature` that ended so, with `problems` if any.
    fn entry(&self, signature: &str, problems: &[String]) -> Value {
        let mut entry = Map::new();
        entry.insert("signature".into(), json!(signature));
        entry.insert("event".into(), json!(self.event()));
        if let Outcome::Failed { error, .. } = self {
            entry.insert("error".into(), json!(error));
        }
        if let Some(slot) = self.slot() {
            entry.insert("slot".into(), json!(slot));
        }
        if !problems.is_empty() {
            entry.insert("problems".into(), json!(problems));
        }
        Value::Object(entry)
    }
}

/// A mint about to be sent: its account as read, and the URI it gets.
struct Item {
    index: usize,
    mint: String,
    to: String,
    metadata_address: String,
    bytes: Vec<u8>,
}

struct Sent {
    item: usize,
    signature: String,
    last_valid_block_height: u64,
    /// The node refused it at the first attempt, so it was not sent: why.
    rejected: Option<String>,
}

/// A transaction the journal says an earlier run sent, without an outcome.
struct OpenTransaction {
    mint: String,
    to: String,
    signature: String,
    last_valid_block_height: u64,
    before: Vec<u8>,
}

struct Halt {
    mint: String,
    problems: Vec<String>,
}

/// What a chunk's sending came to besides its counts.
struct Chunk {
    counts: Counts,
    paid: usize,
    halts: Vec<Halt>,
}

/// What sending needs: the RPC, the key, the journal, the fee instructions and the pace.
struct Sender {
    rpc: Rpc,
    url: String,
    keypair: Keypair,
    journal_file: PathBuf,
    /// Whether this run has synced the journal's folder yet.
    folder_synced: Cell<bool>,
    budget: Vec<Instruction>,
    pace: Pace,
    blockhash: RefCell<Option<(Instant, Pubkey, u64)>>,
}

pub async fn run(args: Args) -> Result<i32> {
    let (Some(keypair_file), [plan_arg]) = (
        args.keypair.as_deref().filter(|k| !k.is_empty()),
        args.plan.as_slice(),
    ) else {
        fail(USAGE)
    };
    let priority = whole_number(&args.priority)
        .filter(|p| (0..=MAX_PRIORITY).contains(p))
        .unwrap_or_else(|| {
            fail(format!(
                "--priority: a whole number of micro-lamports from 0 to {MAX_PRIORITY}"
            ))
        }) as u64;
    let rate = args
        .rate
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|r| *r > 0.0 && *r <= 50.0)
        .unwrap_or_else(|| fail("--rate: transactions per second, above 0 and at most 50"));
    let retries = whole_number(&args.retries)
        .filter(|r| (0..=10).contains(r))
        .unwrap_or_else(|| fail("--retries: a whole number from 0 to 10"));

    let plan_file = resolve(Path::new(plan_arg));
    let plan: Value = read_json(&plan_file)?.unwrap_or(Value::Null);
    let wanted = plan["cluster"]
        .as_str()
        .filter(|c| CLUSTERS.contains(c))
        .unwrap_or_else(|| not_a_plan(plan_arg));
    let authority = plan["authority"]
        .as_str()
        .filter(|a| !a.is_empty())
        .unwrap_or_else(|| not_a_plan(plan_arg));
    // Every update must name its mint, the URI it had when planned and the one it gets: without
    // `from`, a mint that changed since the plan would not be refused.
    let field = |u: &Value, name: &str| u[name].as_str().map(str::to_string);
    let updates: Vec<Update> = plan["updates"]
        .as_array()
        .and_then(|list| {
            list.iter()
                .map(|u| {
                    Some(Update {
                        mint: field(u, "mint")?,
                        from: field(u, "from")?,
                        to: field(u, "to")?,
                        fate: None,
                        reason: None,
                    })
                })
                .collect()
        })
        .unwrap_or_else(|| not_a_plan(plan_arg));
    let mut mints: Vec<&str> = updates.iter().map(|u| u.mint.as_str()).collect();
    mints.sort_unstable();
    mints.dedup();
    if mints.len() != updates.len() {
        fail(format!("{plan_arg}: a mint is listed twice"));
    }
    let slug = plan["slug"].as_str().unwrap_or("undefined");
    let rollback = plan["rollback"].as_bool().unwrap_or(false);

    let url = rpc_url(wanted);
    let rpc = Rpc::new(&url);
    let cluster = cluster_of(&rpc, &url).await?;
    if cluster != wanted {
        fail(format!(
            "the plan is for {wanted}, and the RPC serves {cluster}"
        ));
    }
    let keypair = Keypair::read(Path::new(keypair_file))?;
    if keypair.address != authority {
        fail(format!(
            "--keypair is {}, and the plan is for update authority {authority}",
            keypair.address
        ));
    }

    let per_transaction = BASE_FEE + (u64::from(COMPUTE_UNITS) * priority).div_ceil(1_000_000);
    let mut budget = vec![set_compute_unit_limit(COMPUTE_UNITS)];
    if priority > 0 {
        budget.push(set_compute_unit_price(priority));
    }
    let sender = Sender {
        rpc,
        url,
        keypair,
        journal_file: plan_file
            .parent()
            .unwrap_or(Path::new("/"))
            .join("sent.jsonl"),
        folder_synced: Cell::new(false),
        budget,
        pace: Pace::new(rate),
        blockhash: RefCell::new(None),
    };

    // Transactions an earlier run sent and did not see through. Each one that landed gets the
    // check that run did not get to: its account must be the bytes it was sent for, with the new URI.
    let earlier = sender.open_transactions()?;
    if !earlier.is_empty() {
        println!(
            "waiting for {} transactions an earlier run left open to land or expire",
            earlier.len()
        );
        let open: Vec<(&str, u64)> = earlier
            .iter()
            .map(|e| (e.signature.as_str(), e.last_valid_block_height))
            .collect();
        let outcomes = sender.settle(&open, true).await?;
        let tally = ["landed", "failed", "expired"].map(|event| {
            format!(
                "{} {event}",
                outcomes.values().filter(|o| o.event() == event).count()
            )
        });
        println!("  {}", tally.join(", "));
        let landed: Vec<(&OpenTransaction, &Outcome)> = earlier
            .iter()
            .filter_map(|e| {
                outcomes
                    .get(&e.signature)
                    .filter(|o| o.event() == "landed")
                    .map(|o| (e, o))
            })
            .collect();
        let slot = landed
            .iter()
            .filter_map(|(_, o)| o.slot())
            .max()
            .unwrap_or(0);
        let after = sender
            .read_back(
                &landed
                    .iter()
                    .map(|(e, _)| e.mint.clone())
                    .collect::<Vec<_>>(),
                slot,
            )
            .await?;
        let mut stops = String::new();
        for ((e, outcome), row) in landed.iter().zip(&after) {
            let problems = uri_update_problems(&e.before, row.metadata_bytes.as_deref(), &e.to)?;
            sender.journal(outcome.entry(&e.signature, &problems))?;
            if !problems.is_empty() {
                stops.push_str(&format!(
                    "\nSTOP: the update of {} changed more than its URI:\n  {}",
                    e.mint,
                    problems.join("\n  ")
                ));
            }
        }
        if !stops.is_empty() {
            eprintln!(
                "{stops}\nNothing was sent. Roll that mint back and find out why before going on."
            );
            return Ok(4);
        }
    }

    // A STOP an earlier run journaled holds every forward plan from this folder until that mint's
    // rollback has landed and checked clean: the run may have died between the journal and the
    // message. A rollback plan still goes out.
    if rollback && !args.release.is_empty() {
        fail("--release goes with a forward plan: a rollback plan is never held back");
    }
    if !rollback {
        let shown = display_path(&sender.journal_file);
        let mut recorded = recorded_problems(&read_journal(&sender.journal_file)?, &shown)?;
        // A held mint burned since can never get the rollback that would clear it, so --release
        // clears it instead, once the operator knows why its update changed more than the URI.
        let mut release = args.release.clone();
        release.sort_unstable();
        release.dedup();
        if let Some(mint) = release.iter().find(|mint| !recorded.contains_key(*mint)) {
            fail(format!("--release {mint}: {shown} records no STOP for it"));
        }
        if !release.is_empty() {
            let rows = read_nfts(&sender.rpc, &release, ReadOptions::default()).await?;
            for (mint, row) in release.iter().zip(&rows) {
                let verdict = classify(row, &sender.keypair.address, "", None);
                if verdict.status != Status::Burned {
                    fail(format!(
                        "--release {mint}: it is not burned, so roll it back instead"
                    ));
                }
            }
            for mint in &release {
                sender.journal(json!({ "event": "released", "mint": mint }))?;
                recorded.shift_remove(mint);
                println!("released the STOP recorded for {mint}, which has been burned since");
            }
        }
        if !recorded.is_empty() {
            for (mint, problems) in &recorded {
                eprintln!(
                    "\nSTOP: an earlier run's update of {mint} changed more than its URI:\n  {}",
                    problems.join("\n  ")
                );
            }
            eprintln!(
                "Nothing was sent. Roll that mint back and find out why before going on. A forward plan here sends again once that rollback has landed and checked clean. A mint burned since can't be rolled back: once you know why, send with --release <mint>."
            );
            return Ok(4);
        }
    }

    let most = (updates.len() as u64 * per_transaction) as f64;
    let address = sender.keypair.address.clone();
    println!(
        "{slug}{} on {cluster}: {} updates as {address}, priority {priority} micro-lamports a unit, {rate} a second; {} SOL in fees if each lands once",
        if rollback { " rollback" } else { "" },
        updates.len(),
        sol(most),
    );
    if updates.is_empty() {
        return Ok(0);
    }
    let balance = sender
        .rpc
        .call(
            "getBalance",
            json!([address, { "commitment": "confirmed" }]),
        )
        .await?["value"]
        .as_f64()
        .context("getBalance: no value")?;
    if balance < most * 1.2 + BASE_FEE as f64 {
        fail(format!(
            "{address} holds {} SOL, and this run may need {}",
            sol(balance),
            sol(most * 1.2)
        ));
    }
    if cluster == "mainnet-beta" && !args.yes {
        if !std::io::stdin().is_terminal() {
            fail("on mainnet-beta, answer the prompt in a terminal or pass --yes");
        }
        print!(
            "Send {} URI updates on mainnet-beta? Type yes to go on: ",
            updates.len()
        );
        std::io::stdout().flush()?;
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if answer.trim() != "yes" {
            fail("nothing sent");
        }
    }

    let stopping = stop_on_ctrl_c(
        "\nstopping: nothing more is sent; waiting for the transactions in flight (Ctrl-C again quits now)",
    );
    let stopped = || stopping.load(Ordering::SeqCst);
    let mut updates = updates;
    let mut halts: Vec<Halt> = Vec::new();
    let (mut spent_sent, mut spent_paid) = (0, 0);
    let mut round = 1;
    while round <= retries + 1 && !stopped() && halts.is_empty() {
        let todo: Vec<usize> = (0..updates.len())
            .filter(|&i| updates[i].fate.is_none())
            .collect();
        if todo.is_empty() {
            break;
        }
        let mut tally = Counts::default();
        println!("round {round}: {} mints", todo.len());
        let mut i = 0;
        while i < todo.len() && !stopped() && halts.is_empty() {
            let end = (i + CHUNK).min(todo.len());
            let chunk = sender
                .run_chunk(&mut updates, &todo[i..end], &stopping)
                .await?;
            tally.add(&chunk.counts);
            spent_sent += chunk.counts.sent;
            spent_paid += chunk.paid;
            halts.extend(chunk.halts);
            println!("  {end}/{}: {}", todo.len(), chunk.counts.describe());
            i += CHUNK;
        }
        if round > 1 || tally.retry > 0 {
            println!("  round {round}: {}", tally.describe());
        }
        round += 1;
    }

    let stopped = stopped();
    for u in updates.iter_mut().filter(|u| u.fate.is_none()) {
        u.fate = Some(if stopped || !halts.is_empty() {
            Fate::NotSent
        } else {
            Fate::NotUpdated
        });
    }
    let count = |fate: Fate| updates.iter().filter(|u| u.fate == Some(fate)).count();
    println!(
        "\n{slug} on {cluster}: {} updated, {} already at the new URI, {} burned, {} refused, {} not updated; {spent_sent} transactions sent, {spent_paid} paid for, {} SOL",
        count(Fate::Updated),
        count(Fate::Already),
        count(Fate::Burned),
        count(Fate::Refused),
        count(Fate::NotUpdated) + count(Fate::NotSent),
        sol((spent_paid as u64 * per_transaction) as f64),
    );
    for fate in [Fate::Burned, Fate::Refused, Fate::NotUpdated] {
        let these: Vec<&Update> = updates.iter().filter(|u| u.fate == Some(fate)).collect();
        for u in these.iter().take(20) {
            let reason = u
                .reason
                .as_deref()
                .filter(|r| !r.is_empty())
                .map(|r| format!(": {r}"))
                .unwrap_or_default();
            println!("  {} {}{reason}", fate.name(), u.mint);
        }
        if these.len() > 20 {
            println!("  … and {} more {}", these.len() - 20, fate.name());
        }
    }
    if count(Fate::NotSent) > 0 {
        println!(
            "  {} not sent yet: run the same plan again to go on",
            count(Fate::NotSent)
        );
    }
    for halt in &halts {
        eprintln!(
            "\nSTOP: the update of {} changed more than its URI:\n  {}",
            halt.mint,
            halt.problems.join("\n  ")
        );
    }
    if !halts.is_empty() {
        eprintln!("Nothing more was sent. Roll that mint back and find out why before going on.");
    }
    println!("journal: {}", display_path(&sender.journal_file));
    Ok(if !halts.is_empty() {
        4
    } else if stopped {
        130
    } else if count(Fate::Refused) > 0 {
        3
    } else if count(Fate::NotUpdated) > 0 {
        1
    } else {
        0
    })
}

fn not_a_plan(arg: &str) -> ! {
    fail(format!("{arg}: not a send.json from cargo uris"))
}

/// The mints whose latest landing in the journal `text` changed more than the URI, each with what
/// changed. A later landing of the same mint that checked clean, such as its rollback, clears it,
/// as does a later release (--release, for a mint burned since).
fn recorded_problems(text: &str, shown: &str) -> Result<IndexMap<String, Vec<String>>> {
    let mut mint_of: IndexMap<String, String> = IndexMap::new();
    let mut recorded: IndexMap<String, Vec<String>> = IndexMap::new();
    for line in text.split('\n').filter(|line| !line.is_empty()) {
        let entry: Value = serde_json::from_str(line)
            .with_context(|| format!("{shown}: a line that is not JSON"))?;
        let signature = entry["signature"].as_str().unwrap_or_default();
        match entry["event"].as_str() {
            Some("sent") => {
                if let Some(mint) = entry["mint"].as_str() {
                    mint_of.insert(signature.to_string(), mint.to_string());
                }
            }
            Some("landed") => {
                let Some(mint) = mint_of.get(signature) else {
                    continue;
                };
                let problems: Vec<String> = entry["problems"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|p| p.as_str().map(str::to_string))
                    .collect();
                if problems.is_empty() {
                    recorded.shift_remove(mint);
                } else {
                    recorded.insert(mint.clone(), problems);
                }
            }
            Some("released") => {
                if let Some(mint) = entry["mint"].as_str() {
                    recorded.shift_remove(mint);
                }
            }
            _ => {}
        }
    }
    Ok(recorded)
}

/// The journal's text, empty when there is none yet. An append that broke off (a crash, a full
/// disk) leaves the last line unfinished, and its entry never took effect: a sent line is written
/// before its transaction is sent, and a transaction whose outcome line broke off is still open,
/// so the next run settles it again. That line is cut from the file, so the next entry starts a
/// line of its own; an unreadable line anywhere else is still an error.
fn read_journal(file: &Path) -> Result<String> {
    let shown = display_path(file);
    let mut bytes = match std::fs::read(file) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == ErrorKind::NotFound => Vec::new(),
        Err(err) => return Err(err).with_context(|| format!("reading {shown}")),
    };
    if bytes.last().is_some_and(|&byte| byte != b'\n') {
        let whole = bytes
            .iter()
            .rposition(|&byte| byte == b'\n')
            .map_or(0, |i| i + 1);
        std::fs::OpenOptions::new()
            .write(true)
            .open(file)
            .and_then(|journal| journal.set_len(whole as u64))
            .with_context(|| format!("writing {shown}"))?;
        bytes.truncate(whole);
    }
    String::from_utf8(bytes).with_context(|| format!("{shown}: not UTF-8"))
}

impl Sender {
    /// Reads, sends and checks one chunk of mints (indexes into `updates`); returns what became
    /// of them.
    async fn run_chunk(
        &self,
        updates: &mut [Update],
        chunk: &[usize],
        stopping: &AtomicBool,
    ) -> Result<Chunk> {
        let mut counts = Counts::default();
        let mints: Vec<String> = chunk.iter().map(|&i| updates[i].mint.clone()).collect();
        let rows = read_nfts(&self.rpc, &mints, ReadOptions::default()).await?;
        let mut go = Vec::new();
        for (&index, row) in chunk.iter().zip(rows) {
            let u = &mut updates[index];
            let verdict = classify(&row, &self.keypair.address, &u.to, Some(&u.from));
            match verdict.status {
                Status::Done => {
                    counts.finish(u, Fate::Already, None);
                    continue;
                }
                Status::Burned => {
                    counts.finish(u, Fate::Burned, verdict.reason);
                    continue;
                }
                Status::Pending => {}
                Status::Blocked | Status::Missing => {
                    counts.finish(u, Fate::Refused, verdict.reason);
                    continue;
                }
            }
            let bytes = row.metadata_bytes.unwrap_or_default();
            if let Err(err) = after_uri_update(&bytes, &u.to) {
                counts.finish(u, Fate::Refused, Some(err.to_string()));
                continue;
            }
            go.push(Item {
                index,
                mint: u.mint.clone(),
                to: u.to.clone(),
                metadata_address: row.metadata_address,
                bytes,
            });
        }

        let sent: RefCell<Vec<Sent>> = RefCell::new(Vec::new());
        let stopped = || stopping.load(Ordering::SeqCst);
        let (go_ref, sent_ref) = (&go, &sent);
        try_pool_until(go.len(), SEND_CONCURRENCY, stopped, |k| async move {
            if let Some(s) = self.send(go_ref, k, stopped).await? {
                sent_ref.borrow_mut().push(s);
            }
            Ok(())
        })
        .await?;
        let sent = sent.into_inner();
        if sent.is_empty() {
            return Ok(Chunk {
                counts,
                paid: 0,
                halts: Vec::new(),
            });
        }
        counts.sent = sent.len();

        let open: Vec<(&str, u64)> = sent
            .iter()
            .filter(|s| s.rejected.is_none())
            .map(|s| (s.signature.as_str(), s.last_valid_block_height))
            .collect();
        let outcomes = self.settle(&open, false).await?;
        let paid = outcomes
            .values()
            .filter(|o| matches!(o, Outcome::Landed { .. } | Outcome::Failed { .. }))
            .count();
        let slot = outcomes
            .values()
            .filter_map(Outcome::slot)
            .max()
            .unwrap_or(0);
        let after = self
            .read_back(
                &sent
                    .iter()
                    .map(|s| go[s.item].mint.clone())
                    .collect::<Vec<_>>(),
                slot,
            )
            .await?;
        let mut checked = Vec::new();
        let mut halts = Vec::new();
        for (s, row) in sent.iter().zip(&after) {
            let item = &go[s.item];
            let now = row.metadata_bytes.as_deref();
            let outcome = outcomes.get(&s.signature);
            let problems = uri_update_problems(&item.bytes, now, &item.to)?;
            let landed = matches!(outcome, Some(Outcome::Landed { .. }));
            if let Some(outcome) = outcome.filter(|_| landed) {
                checked.push(outcome.entry(&s.signature, &problems));
            }
            let u = &mut updates[item.index];
            if problems.is_empty() {
                counts.finish(u, Fate::Updated, None);
                continue;
            }
            let unchanged = now == Some(item.bytes.as_slice());
            if unchanged && !landed {
                u.reason = Some(match (&s.rejected, outcome) {
                    (Some(error), _) => error.clone(),
                    (None, Some(Outcome::Failed { error, .. })) => format!("failed: {error}"),
                    (None, Some(Outcome::Expired)) => "expired".to_string(),
                    _ => "not landed".to_string(),
                });
                counts.retry += 1;
                continue;
            }
            let problems = if unchanged {
                vec!["it landed, and the account did not change".to_string()]
            } else {
                problems
            };
            halts.push(Halt {
                mint: u.mint.clone(),
                problems,
            });
        }
        for entry in checked {
            self.journal(entry)?;
        }
        Ok(Chunk {
            counts,
            paid,
            halts,
        })
    }

    /// Signs and sends one update in its turn (Pace), journaled first with the account's bytes as
    /// read; None when the run stopped before it went out. A node that refuses it at the first
    /// attempt means it was not sent.
    async fn send(
        &self,
        go: &[Item],
        k: usize,
        stopped: impl Fn() -> bool,
    ) -> Result<Option<Sent>> {
        let item = &go[k];
        let instruction = Instruction {
            program: decode_address(TOKEN_METADATA)?,
            accounts: vec![
                AccountMeta {
                    pubkey: decode_address(&item.metadata_address)?,
                    signer: false,
                    writable: true,
                },
                AccountMeta {
                    pubkey: self.keypair.pubkey,
                    signer: true,
                    writable: false,
                },
            ],
            data: update_uri_data(&item.bytes, &item.to)?,
        };
        let mut instructions = self.budget.clone();
        instructions.push(instruction);
        // Everything from the blockhash to the journal happens in the turn, so the transaction
        // goes out with a blockhash at most BLOCKHASH_AGE old however long it waited for the turn,
        // and a slow read holds the turns after it back rather than bunching them up.
        let turn = self.pace.turn(&stopped).await;
        if stopped() {
            return Ok(None);
        }
        let (blockhash, last_valid_block_height) = self.latest_blockhash().await?;
        // Ctrl-C may have come during the read.
        if stopped() {
            return Ok(None);
        }
        let signed = sign_v0(&self.keypair, &instructions, &blockhash)?;
        let signature = signed.signature;
        self.journal(json!({
            "event": "sent",
            "mint": item.mint,
            "to": item.to,
            "signature": signature,
            "lastValidBlockHeight": last_valid_block_height,
            "before": BASE64.encode(&item.bytes),
        }))?;
        let params = json!([BASE64.encode(&signed.wire), { "encoding": "base64", "preflightCommitment": "confirmed" }]);
        turn.sent();
        let mut rejected = None;
        // A retry of the send takes a turn of its own, so no retry goes out past --rate either.
        match self
            .rpc
            .call_with("sendTransaction", params, || self.pace.go())
            .await
        {
            Ok(_) => {}
            Err(err) if err.code.is_some() && !err.retried => {
                let error = redact(&err.message, &self.url);
                self.journal(
                    json!({ "event": "rejected", "signature": signature, "error": error }),
                )?;
                rejected = Some(error);
            }
            // The call failed on the way, or was refused only when tried again, so the transaction
            // may or may not be out: settle() finds out.
            Err(_) => {}
        }
        Ok(Some(Sent {
            item: k,
            signature,
            last_valid_block_height,
            rejected,
        }))
    }

    /// Waits until each transaction (signature, last valid block height) has landed (confirmed),
    /// failed on chain or expired (the chain is past its last valid block height without it), and
    /// returns the outcomes by signature. It journals failures and expiries; the caller journals a
    /// landing once it has read the account back and checked it. `history` looks past the recent
    /// status cache, for transactions of an earlier run.
    async fn settle(
        &self,
        sent: &[(&str, u64)],
        history: bool,
    ) -> Result<IndexMap<String, Outcome>> {
        let mut open: IndexMap<&str, u64> = sent.iter().copied().collect();
        let mut outcomes = IndexMap::new();
        while !open.is_empty() {
            // The height before the statuses: a transaction still unconfirmed in statuses read
            // after the chain passed its last valid block height can no longer land.
            let height = self
                .rpc
                .call("getBlockHeight", json!([{ "commitment": "confirmed" }]))
                .await?;
            let height = height
                .as_u64()
                .context("getBlockHeight: not a block height")?;
            let signatures: Vec<&str> = open.keys().copied().collect();
            for batch in signatures.chunks(256) {
                let result = self
                    .rpc
                    .call(
                        "getSignatureStatuses",
                        json!([batch, { "searchTransactionHistory": history }]),
                    )
                    .await?;
                let statuses = result["value"]
                    .as_array()
                    .context("getSignatureStatuses: no value")?;
                for (status, signature) in statuses.iter().zip(batch) {
                    if !matches!(
                        status["confirmationStatus"].as_str(),
                        Some("confirmed" | "finalized")
                    ) {
                        continue;
                    }
                    let slot = status["slot"].as_u64();
                    let outcome = if status["err"].is_null() {
                        Outcome::Landed { slot }
                    } else {
                        Outcome::Failed {
                            error: status["err"].to_string(),
                            slot,
                        }
                    };
                    outcomes.insert(signature.to_string(), outcome);
                    open.shift_remove(signature);
                }
            }
            let expired: Vec<&str> = open
                .iter()
                .filter(|(_, last)| height > **last)
                .map(|(signature, _)| *signature)
                .collect();
            for signature in expired {
                outcomes.insert(signature.to_string(), Outcome::Expired);
                open.shift_remove(signature);
            }
            if !open.is_empty() {
                sleep_ms(1000.0).await;
            }
        }
        for (signature, outcome) in &outcomes {
            if !matches!(outcome, Outcome::Landed { .. }) {
                self.journal(outcome.entry(signature, &[]))?;
            }
        }
        Ok(outcomes)
    }

    /// Reads the chunk again, from the slot its last update landed in or later.
    async fn read_back(&self, mints: &[String], min_context_slot: u64) -> Result<Vec<Row>> {
        let mut attempt = 1;
        loop {
            let opts = ReadOptions {
                min_context_slot: Some(min_context_slot),
                ..ReadOptions::default()
            };
            match read_nfts(&self.rpc, mints, opts).await {
                Ok(rows) => return Ok(rows),
                Err(err) => {
                    // -32016: the minimum context slot has not been reached yet.
                    let early = err
                        .downcast_ref::<RpcError>()
                        .is_some_and(|e| e.code == Some(-32016));
                    if !early || attempt == 20 {
                        return Err(err);
                    }
                    sleep_ms(500.0).await;
                }
            }
            attempt += 1;
        }
    }

    /// The journal's transactions without an outcome: sent by a run that was killed or crashed.
    fn open_transactions(&self) -> Result<Vec<OpenTransaction>> {
        let shown = display_path(&self.journal_file);
        let text = read_journal(&self.journal_file)?;
        let mut open: IndexMap<String, Value> = IndexMap::new();
        for line in text.split('\n').filter(|line| !line.is_empty()) {
            let entry: Value = serde_json::from_str(line)
                .with_context(|| format!("{shown}: a line that is not JSON"))?;
            let signature = entry["signature"].as_str().unwrap_or_default().to_string();
            if entry["event"] == "sent" {
                open.insert(signature, entry);
            } else {
                open.shift_remove(&signature);
            }
        }
        open.into_iter()
            .map(|(signature, e)| {
                let text = |name: &str| {
                    e[name]
                        .as_str()
                        .map(str::to_string)
                        .ok_or_else(|| anyhow!("{shown}: {signature} was sent without {name}"))
                };
                Ok(OpenTransaction {
                    mint: text("mint")?,
                    to: text("to")?,
                    last_valid_block_height: e["lastValidBlockHeight"].as_u64().ok_or_else(
                        || anyhow!("{shown}: {signature} was sent without lastValidBlockHeight"),
                    )?,
                    before: BASE64
                        .decode(text("before")?)
                        .with_context(|| format!("{shown}: {signature}'s before is not base64"))?,
                    signature,
                })
            })
            .collect()
    }

    /// Appends an entry to the journal, stamped with the time. A `sent` entry is on disk before
    /// this returns, since its transaction goes out next: after a crash of the machine, not only of
    /// this process, the next run must still find it, to wait for it and check what it changed. The
    /// first one of a run also syncs the folder, where a journal this run created has its entry.
    fn journal(&self, entry: Value) -> Result<()> {
        let durable = entry["event"] == "sent";
        let mut line = Map::new();
        line.insert("at".into(), json!(now_iso()));
        if let Value::Object(fields) = entry {
            line.extend(fields);
        }
        let text = format!("{}\n", Value::Object(line));
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.journal_file)
            .with_context(|| format!("writing {}", display_path(&self.journal_file)))?;
        file.write_all(text.as_bytes())
            .with_context(|| format!("writing {}", display_path(&self.journal_file)))?;
        if durable {
            file.sync_data()
                .with_context(|| format!("writing {}", display_path(&self.journal_file)))?;
            if !self.folder_synced.get() {
                sync_folder_of(&self.journal_file)
                    .with_context(|| format!("writing {}", display_path(&self.journal_file)))?;
                self.folder_synced.set(true);
            }
        }
        Ok(())
    }

    /// A recent blockhash and its last valid block height. One read serves every transaction for
    /// BLOCKHASH_AGE.
    async fn latest_blockhash(&self) -> Result<(Pubkey, u64)> {
        if let Some((at, hash, height)) = *self.blockhash.borrow()
            && at.elapsed() <= BLOCKHASH_AGE
        {
            return Ok((hash, height));
        }
        let result = self
            .rpc
            .call("getLatestBlockhash", json!([{ "commitment": "confirmed" }]))
            .await?;
        let hash = decode_address(
            result["value"]["blockhash"]
                .as_str()
                .context("getLatestBlockhash: no blockhash")?,
        )?;
        let height = result["value"]["lastValidBlockHeight"]
            .as_u64()
            .context("getLatestBlockhash: no lastValidBlockHeight")?;
        *self.blockhash.borrow_mut() = Some((Instant::now(), hash, height));
        Ok((hash, height))
    }
}

/// The pace of sends, --rate a second at most. One transaction at a time has the turn, first come
/// first served; a turn starts no sooner than 1/rate after the last transaction went out, and ends
/// as its own transaction goes out. What happens in a turn before that, such as reading a
/// blockhash, holds the turns after it back however long it takes, rather than bunching them up.
struct Pace {
    gap: Duration,
    turn: tokio::sync::Mutex<()>,
    last: Cell<Option<tokio::time::Instant>>,
}

/// The turn to send. Dropped without `sent()`, as when the run stopped, it counts no send.
struct Turn<'a> {
    last: &'a Cell<Option<tokio::time::Instant>>,
    _held: tokio::sync::MutexGuard<'a, ()>,
}

impl Pace {
    fn new(rate: f64) -> Pace {
        Pace {
            gap: Duration::from_secs_f64(1.0 / rate),
            turn: tokio::sync::Mutex::new(()),
            last: Cell::new(None),
        }
    }

    /// Waits for the turns taken before this one, then until 1/rate after the last transaction
    /// went out; not for that gap once the run has stopped, since nothing goes out in the turn.
    async fn turn(&self, stopped: impl Fn() -> bool) -> Turn<'_> {
        let held = self.turn.lock().await;
        if let Some(last) = self.last.get()
            && !stopped()
        {
            tokio::time::sleep_until(last + self.gap).await;
        }
        Turn {
            last: &self.last,
            _held: held,
        }
    }

    /// Takes a turn and goes at once: a retry of a transaction already signed and journaled,
    /// which goes out even after the run stopped.
    async fn go(&self) {
        self.turn(|| false).await.sent();
    }
}

impl Turn<'_> {
    /// Ends the turn as its transaction goes out.
    fn sent(self) {
        self.last.set(Some(tokio::time::Instant::now()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_describe_what_became_of_a_chunk_in_the_order_of_the_js() {
        assert_eq!(Counts::default().describe(), "nothing to do");
        let counts = Counts {
            sent: 3,
            updated: 2,
            already: 0,
            burned: 1,
            refused: 0,
            retry: 1,
        };
        assert_eq!(counts.describe(), "3 sent, 2 updated, 1 burned, 1 to retry");
    }

    #[test]
    fn a_journal_line_that_broke_off_is_cut_and_one_in_the_middle_is_not() {
        let file = std::env::temp_dir().join(format!("sent-{}.jsonl", fastrand::u64(..)));
        assert_eq!(read_journal(&file).unwrap(), "");
        let whole = "{\"event\":\"sent\",\"signature\":\"A\"}\n";
        std::fs::write(&file, format!("{whole}{{\"event\":\"land")).unwrap();
        assert_eq!(read_journal(&file).unwrap(), whole);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), whole);
        std::fs::write(&file, "{\"event\":\"se").unwrap();
        assert_eq!(read_journal(&file).unwrap(), "");
        std::fs::write(&file, format!("{{\"ev\n{whole}")).unwrap();
        assert_eq!(read_journal(&file).unwrap(), format!("{{\"ev\n{whole}"));
        std::fs::remove_file(&file).unwrap();
    }

    #[test]
    fn a_journal_entry_lists_an_outcome_as_the_js_spread_it() {
        let failed = Outcome::Failed {
            error: r#"{"InstructionError":[2,{"Custom":7}]}"#.to_string(),
            slot: Some(9),
        };
        assert_eq!(
            failed.entry("Sig", &[]).to_string(),
            r#"{"signature":"Sig","event":"failed","error":"{\"InstructionError\":[2,{\"Custom\":7}]}","slot":9}"#
        );
        let landed = Outcome::Landed { slot: Some(5) }.entry("Sig", &["uri: differ".to_string()]);
        assert_eq!(
            landed.to_string(),
            r#"{"signature":"Sig","event":"landed","slot":5,"problems":["uri: differ"]}"#
        );
        assert_eq!(
            Outcome::Expired.entry("Sig", &[]).to_string(),
            r#"{"signature":"Sig","event":"expired"}"#
        );
    }

    #[test]
    fn a_landing_with_problems_holds_until_a_later_landing_of_that_mint_checks_clean() {
        let journal = |lines: &[&str]| lines.join("\n") + "\n";
        let mut lines = vec![
            r#"{"event":"sent","mint":"A","signature":"s1","to":"https://new/A"}"#,
            r#"{"event":"sent","mint":"B","signature":"s2","to":"https://new/B"}"#,
            r#"{"signature":"s1","event":"landed","slot":5,"problems":["name: differ"]}"#,
            r#"{"signature":"s2","event":"landed","slot":5}"#,
        ];
        let held = |lines: &[&str]| {
            recorded_problems(&journal(lines), "sent.jsonl")
                .unwrap()
                .into_iter()
                .collect::<Vec<_>>()
        };
        let a = vec![("A".to_string(), vec!["name: differ".to_string()])];
        assert_eq!(held(&lines), a);
        // A rollback of A that expired, or one not yet settled, changes nothing.
        lines.extend([
            r#"{"event":"sent","mint":"A","signature":"s3","to":"https://old/A"}"#,
            r#"{"signature":"s3","event":"expired"}"#,
            r#"{"event":"sent","mint":"A","signature":"s4","to":"https://old/A"}"#,
        ]);
        assert_eq!(held(&lines), a);
        lines.push(r#"{"signature":"s4","event":"landed","slot":9}"#);
        assert_eq!(held(&lines), []);
        assert_eq!(held(&[]), []);
    }

    #[test]
    fn a_release_clears_the_stop_recorded_for_that_mint_and_no_other() {
        let journal = [
            r#"{"event":"sent","mint":"A","signature":"s1","to":"https://new/A"}"#,
            r#"{"event":"sent","mint":"B","signature":"s2","to":"https://new/B"}"#,
            r#"{"signature":"s1","event":"landed","slot":5,"problems":["name: differ"]}"#,
            r#"{"signature":"s2","event":"landed","slot":5,"problems":["symbol: differ"]}"#,
            r#"{"event":"released","mint":"A"}"#,
        ]
        .join("\n");
        let held: Vec<String> = recorded_problems(&journal, "sent.jsonl")
            .unwrap()
            .into_keys()
            .collect();
        assert_eq!(held, ["B"]);
    }

    /// A send as send() makes it: a turn, a read that takes `read` ms (the blockhash), then out.
    async fn send_in_a_turn(pace: &Pace, read: u64, out: &RefCell<Vec<tokio::time::Instant>>) {
        let turn = pace.turn(|| false).await;
        tokio::time::sleep(Duration::from_millis(read)).await;
        turn.sent();
        out.borrow_mut().push(tokio::time::Instant::now());
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn a_slow_blockhash_read_holds_the_next_sends_back_rather_than_bunching_them() {
        // 4 a second. The first read takes 300 ms: paced before its read, as before, the second
        // send would have gone out at 250 ms, 50 ms before the first.
        let (pace, out) = (Pace::new(4.0), RefCell::new(Vec::new()));
        let start = tokio::time::Instant::now();
        tokio::join!(
            send_in_a_turn(&pace, 300, &out),
            send_in_a_turn(&pace, 0, &out),
            send_in_a_turn(&pace, 0, &out),
            send_in_a_turn(&pace, 0, &out),
        );
        let after: Vec<u128> = out
            .borrow()
            .iter()
            .map(|at| (*at - start).as_millis())
            .collect();
        assert_eq!(after, [300, 550, 800, 1050]);
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn a_retry_takes_a_turn_and_a_turn_given_up_counts_no_send() {
        let (pace, out) = (Pace::new(4.0), RefCell::new(Vec::new()));
        let start = tokio::time::Instant::now();
        // A send that stopped in its turn: the next turn need not wait for it.
        drop(pace.turn(|| false).await);
        send_in_a_turn(&pace, 0, &out).await;
        // A retry waits its turn as a send does, and the send after it waits for the retry.
        pace.go().await;
        out.borrow_mut().push(tokio::time::Instant::now());
        send_in_a_turn(&pace, 0, &out).await;
        // Once the run has stopped, a turn starts without waiting the gap.
        let stopped_turn = pace.turn(|| true).await;
        out.borrow_mut().push(tokio::time::Instant::now());
        drop(stopped_turn);
        let after: Vec<u128> = out
            .borrow()
            .iter()
            .map(|at| (*at - start).as_millis())
            .collect();
        assert_eq!(after, [0, 250, 500, 500]);
    }
}
