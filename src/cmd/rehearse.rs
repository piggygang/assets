//! Rehearses the mainnet metadata update (PIG-204) and prints each check the runbook relies on as
//! ok or not ok. It drives `cargo uris` and `cargo send-uris` the way the runbook does, on the
//! fixtures, one collection's fixtures per scenario:
//!
//!   piggy-girl-gang  a holder burns one fixture before the plan (an SPL burn: the metadata account
//!                    stays open) and one after it (burnV1: the account is closed), and another
//!                    fixture's URI changes after the plan. The plan leaves out the first. The send
//!                    reports the second burned and refuses the third, sends neither a transaction
//!                    and exits 3; a re-plan takes the third from its new URI.
//!   piggy-sol-gang   stage 1: the team wallet's ten fixtures alone (--owner, --limit 10). Then the
//!                    rest, stopped part-way with Ctrl-C (it sees what is in flight through and
//!                    exits 130), and killed outright part-way through the next run. A third run
//!                    waits out what the killed one left open and sends the rest, so every fixture
//!                    is updated by exactly one transaction.
//!   pig-mud          an RPC that drops some transactions while answering as if it sent them: they
//!                    expire, the next round sends them again, and the run finishes.
//!   all three        sending each collection's first plan again sends nothing; one mint goes back
//!                    to its old URI (cargo uris --rollback) and forward again; cargo uris --check
//!                    passes for every collection.
//!   copies           on localnet, the copies of real mainnet NFTs that cargo localnet loaded: each
//!                    collection's are updated, which the sender checks byte for byte, keep their
//!                    token standard, and rolled back are byte for byte the accounts mainnet has.
//!
//! Last, it prints the fee and compute of every update it sent.
//!
//!   cargo rehearse [--cluster devnet|localnet]
//!
//! Run `cargo fixtures` first (on localnet, `cargo localnet` before that). This starts by putting
//! every live fixture back on its original URI and clearing runs/<cluster>/, so it can run again:
//! each run burns two of piggy-girl-gang's holder fixtures, and the update authority pays about
//! 0.001 SOL in fees.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use bytes::Bytes;
use regex::Regex;
use serde_json::{Value, json};

use super::fixtures::Fixture;
use super::localnet::MainnetCopy;
use super::{MANIFEST, exit_code, metaboss, metaboss_installed, run_redacted};
use crate::chain::{
    ReadOptions, Row, Rpc, TOKEN_METADATA, UPDATE_METADATA_ACCOUNT_V2, associated_token_address,
    cluster_of, metadata_address, read_nfts, redact, rpc_env, rpc_url,
};
use crate::solana::COMPUTE_BUDGET;
use crate::util::{
    RunOptions, RunResult, Server, address_of_keypair, fail, read_json, repo, respond,
    run as run_command, secret_client, serve, to_fixed, write_json,
};

const SHAPES: [&str; 3] = ["piggy-girl-gang", "piggy-sol-gang", "pig-mud"];
// Priority fees to price the update at, in micro-lamports per compute unit.
const PRIORITIES: [u64; 4] = [0, 20_000, 200_000, 1_000_000];
const CHANGED: &str = "https://example.invalid/changed-after-the-plan.json";

#[derive(clap::Args)]
pub struct Args {
    #[arg(long, default_value = "devnet")]
    cluster: String,
}

/// What `cargo uris` printed and wrote for one plan.
struct PlanRun {
    code: Option<i32>,
    /// done, pending, burned, blocked, missing.
    counts: [usize; 5],
    plan: Value,
    send: Value,
}

impl PlanRun {
    fn pending(&self) -> usize {
        self.counts[1]
    }

    fn updates(&self) -> &[Value] {
        self.send["updates"].as_array().map_or(&[], Vec::as_slice)
    }

    /// Why the plan left `mint` out, if it did.
    fn reason_of(&self, mint: &str) -> Option<&str> {
        self.plan["notPending"]
            .as_array()?
            .iter()
            .find(|x| x["mint"] == mint)?["reason"]
            .as_str()
    }

    /// The counts that are not zero, as "3 done, 1 burned".
    fn summary(&self) -> String {
        let names = ["done", "pending", "burned", "blocked", "missing"];
        let parts: Vec<String> = names
            .iter()
            .zip(self.counts)
            .filter(|(_, n)| *n > 0)
            .map(|(name, n)| format!("{n} {name}"))
            .collect();
        parts.join(", ")
    }
}

/// What `cargo send-uris` printed: how it ended, and its tally when it got to print one.
struct SendRun {
    run: RunResult,
    /// updated, already, burned, refused, notUpdated, sent.
    counts: Option<[usize; 6]>,
}

impl SendRun {
    fn code(&self) -> Option<i32> {
        self.run.code
    }

    fn count(&self, i: usize) -> Option<usize> {
        self.counts.map(|counts| counts[i])
    }

    /// The tally that is not zero, or how the run ended without one.
    fn tally(&self) -> String {
        let Some(counts) = self.counts else {
            let how = self
                .run
                .signal
                .clone()
                .unwrap_or_else(|| format!("exit {}", code_text(self.run.code)));
            return format!("no tally, {how}");
        };
        let names = [
            "updated",
            "already",
            "burned",
            "refused",
            "notUpdated",
            "sent",
        ];
        let parts: Vec<String> = names
            .iter()
            .zip(counts)
            .filter(|(_, n)| *n > 0)
            .map(|(name, n)| format!("{n} {name}"))
            .collect();
        parts.join(", ")
    }
}

const UPDATED: usize = 0;
const BURNED: usize = 2;
const REFUSED: usize = 3;
const SENT: usize = 5;

/// A transaction's fee and compute, and whether it is a URI update, and of which account.
#[derive(Clone)]
struct Tx {
    update: bool,
    metadata: Option<String>,
    fee: u64,
    /// None when the node didn't report computeUnitsConsumed, which it may leave out.
    used: Option<u64>,
    limit: u64,
    signers: usize,
    slot: u64,
}

struct Rehearsal {
    cluster: String,
    url: String,
    rpc: Rpc,
    dir: PathBuf,
    runs: PathBuf,
    authority: String,
    failed: Cell<usize>,
    tx_cache: RefCell<HashMap<String, Tx>>,
}

pub async fn run(args: Args) -> Result<i32> {
    if !matches!(args.cluster.as_str(), "devnet" | "localnet") {
        fail(format!(
            "--cluster {}: the rehearsal runs on devnet or localnet only",
            args.cluster
        ));
    }
    let url = rpc_url(&args.cluster);
    let rpc = Rpc::new(&url);
    let cluster = cluster_of(&rpc, &url).await?;
    if cluster != args.cluster {
        fail(format!("the RPC serves {cluster}, not {}", args.cluster));
    }
    if !metaboss_installed().await {
        fail(
            "the pinned Metaboss, which burns a fixture here, is not installed: bash scripts/install-metaboss.sh",
        );
    }
    // Before anything is reset or deleted: the first burn needs it.
    if !run_command("spl-token", &["--version"], RunOptions::default())
        .await
        .is_ok_and(|result| result.code == Some(0))
    {
        fail(
            "spl-token, which burns a fixture here, is not installed: it comes with the Solana CLI",
        );
    }
    let dir = repo().join(".tools").join(&cluster);
    let runs = repo().join("runs").join(&cluster);
    let fixtures: Vec<Fixture> = read_json(&dir.join("fixtures.json"))?.unwrap_or_default();
    for shape in SHAPES {
        if !fixtures.iter().any(|f| f.shape == shape) {
            fail(format!(
                "no {shape} fixtures on {cluster}: cargo fixtures --cluster {cluster}"
            ));
        }
    }
    let authority = address_of_keypair(&key_file(&dir, "update-authority"))?;
    let r = Rehearsal {
        cluster,
        url,
        rpc,
        dir,
        runs,
        authority,
        failed: Cell::new(0),
        tx_cache: RefCell::default(),
    };
    r.rehearse(&fixtures).await
}

fn key_file(dir: &Path, name: &str) -> PathBuf {
    dir.join("keys").join(format!("{name}-keypair.json"))
}

fn timed_out_text(timed_out: bool) -> &'static str {
    if timed_out {
        "; the RPC hadn't taken two transactions after a minute"
    } else {
        ""
    }
}

fn code_text(code: Option<i32>) -> String {
    code.map_or("null".to_string(), |code| code.to_string())
}

fn uri_of(chain: &HashMap<String, Row>, mint: &str) -> Option<String> {
    chain
        .get(mint)
        .and_then(|row| row.metadata.as_ref())
        .map(|md| md.uri.clone())
}

fn same_bytes(a: Option<&[u8]>, b: Option<&[u8]>) -> bool {
    matches!((a, b), (Some(a), Some(b)) if a == b)
}

/// The URI field of a 2021-layout metadata account: a u32 length at byte 115, then the padded URI.
fn decoded_uri(bytes: &[u8]) -> String {
    let Some(length) = bytes
        .get(115..119)
        .map(|b| u32::from_le_bytes(b.try_into().expect("four bytes")) as usize)
    else {
        return String::new();
    };
    let uri = bytes
        .get(119..(119 + length).min(bytes.len()))
        .unwrap_or_default();
    String::from_utf8_lossy(uri)
        .trim_end_matches('\0')
        .to_string()
}

impl Rehearsal {
    async fn rehearse(&self, fixtures: &[Fixture]) -> Result<i32> {
        let cluster = self.cluster.as_str();
        let out = |shape: &str| self.runs.join(shape);
        let send_file = |shape: &str| out(shape).join("send.json");
        let first_send = |shape: &str| out(shape).join("send.first.json");

        println!(
            "rehearsing on {cluster} as update authority {}",
            self.authority
        );
        let start_slot = self.slot_now().await?;

        // Every live fixture back on its original URI, and no files from an earlier rehearsal.
        if let Err(err) = std::fs::remove_dir_all(&self.runs)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            return Err(err).with_context(|| format!("removing {}", self.runs.display()));
        }
        let mut chain = self.read_fixtures(fixtures).await?;
        let live = |chain: &HashMap<String, Row>, f: &Fixture| {
            chain
                .get(&f.mint)
                .and_then(|row| row.mint_account)
                .is_some_and(|mint| mint.supply == 1)
        };
        let reset: Vec<&Fixture> = fixtures
            .iter()
            .filter(|f| live(&chain, f) && uri_of(&chain, &f.mint) != f.uri)
            .collect();
        if !reset.is_empty() {
            let updates: Vec<Value> =
                reset.iter().map(|f| json!({ "mint": f.mint, "key": f.key, "from": uri_of(&chain, &f.mint), "to": f.uri })).collect();
            let result = self
                .send(
                    &self.write_send(&self.runs, "reset", &updates)?,
                    &[],
                    RunOptions::default(),
                )
                .await?;
            if result.code() != Some(0) {
                fail(format!(
                    "putting the fixtures back failed:\n{}",
                    result.run.out
                ));
            }
        }
        chain = self.read_fixtures(fixtures).await?;
        let all_back = fixtures
            .iter()
            .filter(|f| live(&chain, f))
            .all(|f| uri_of(&chain, &f.mint) == f.uri);
        self.check(
            all_back,
            "every live fixture starts on its original URI",
            &format!("{} put back", reset.len()),
        );

        // piggy-girl-gang: one burned before the plan, one burned after it, one changed after it.
        let pgg = "piggy-girl-gang";
        let mut holders: Vec<&Fixture> = fixtures
            .iter()
            .filter(|f| f.shape == pgg && f.role == "holder" && live(&chain, f))
            .collect();
        holders.sort_by_key(|f| f.n);
        let [spl_burned, v1_burned, ..] = holders.as_slice() else {
            fail(format!(
                "fewer than two live {pgg} holder fixtures are left: cargo fixtures --cluster {cluster} --count 30 {pgg}"
            ))
        };
        let changed = fixtures
            .iter()
            .find(|f| f.shape == pgg && f.role == "team" && live(&chain, f))
            .unwrap_or_else(|| {
                fail(format!(
                    "no live {pgg} team fixture is left: cargo fixtures --cluster {cluster} {pgg}"
                ))
            });
        let ata = associated_token_address(&spl_burned.owner, &spl_burned.mint)?;
        let holder = key_file(&self.dir, "holder").display().to_string();
        let burn = [
            "burn",
            ata.as_str(),
            "1",
            "--owner",
            holder.as_str(),
            "--fee-payer",
            holder.as_str(),
            "-u",
            self.url.as_str(),
        ];
        self.must(
            run_command("spl-token", &burn, RunOptions::default()).await?,
            "spl-token burn",
        );
        let p = self.plan(pgg, &[], None).await?;
        self.check(
            !p.updates()
                .iter()
                .any(|u| u["mint"] == spl_burned.mint.as_str())
                && p.reason_of(&spl_burned.mint) == Some("burned, metadata account still open"),
            "the plan leaves out a burned NFT whose metadata account is still open",
            &format!("{pgg} #{}", spl_burned.n),
        );
        std::fs::copy(send_file(pgg), first_send(pgg))?;
        let planned = p.updates().len();
        self.must(
            self.metaboss(&[
                "burn",
                "asset",
                "-k",
                holder.as_str(),
                "-a",
                v1_burned.mint.as_str(),
            ])
            .await?,
            "metaboss burn asset",
        );
        let change = [
            json!({ "mint": changed.mint, "key": changed.key, "from": changed.uri, "to": CHANGED }),
        ];
        self.must_send(&self.write_send(&out(pgg), "change", &change)?)
            .await?;
        let seen = self.journal_entries(pgg)?.len();
        let mark = self.slot_now().await?;
        let r = self
            .send(&send_file(pgg), &[], RunOptions::default())
            .await?;
        let sent = self.updates_since(mark).await?;
        // What this run sent, failed or not: the chain shows only the updates that succeeded.
        let submitted: Vec<Value> = self.journal_entries(pgg)?.into_iter().skip(seen).collect();
        self.check(
            r.code() == Some(3) && r.count(BURNED) == Some(1) && r.count(REFUSED) == Some(1) && r.count(UPDATED) == planned.checked_sub(2),
            "a send reports an NFT burned after the plan, refuses one whose URI changed since, updates the rest and exits 3",
            &format!("exit {}, {}", code_text(r.code()), r.tally()),
        );
        let skipped = [
            metadata_address(&v1_burned.mint)?,
            metadata_address(&changed.mint)?,
        ];
        let skipped_mints = [v1_burned.mint.as_str(), changed.mint.as_str()];
        self.check(
            Some(sent.len()) == planned.checked_sub(2)
                && !sent
                    .iter()
                    .any(|(_, metadata)| metadata.as_ref().is_some_and(|m| skipped.contains(m)))
                && !submitted.iter().any(|e| {
                    e["event"] == "sent"
                        && e["mint"]
                            .as_str()
                            .is_some_and(|m| skipped_mints.contains(&m))
                }),
            "it sends no transaction for either, and one for each of the rest",
            &format!("{} transactions for {planned} planned", sent.len()),
        );
        self.check(
            r.run.out.contains(&format!(
                "burned {}: burned, metadata account closed",
                v1_burned.mint
            )) && r.run.out.contains(&format!(
                "refused {}: URI changed since the plan",
                changed.mint
            )),
            "and names both, with why",
            "",
        );
        let p = self.plan(pgg, &[], None).await?;
        let record: Vec<Value> =
            read_json(&out(pgg).join("rollback-uris.json"))?.unwrap_or_default();
        self.check(
            p.updates().len() == 1
                && p.updates()[0]["from"] == CHANGED
                && p.reason_of(&v1_burned.mint) == Some("burned, metadata account closed"),
            "a re-plan takes up the changed one from its new URI and reports both burned ones",
            &p.summary(),
        );
        let kept = record
            .iter()
            .find(|m| m["mint"] == changed.mint.as_str())
            .and_then(|m| m["uri"].as_str());
        self.check(
            kept == changed.uri.as_deref(),
            "while rollback-uris.json keeps the URI it had before the first plan",
            "",
        );
        self.must_send(&send_file(pgg)).await?;

        // piggy-sol-gang: stage 1, then the rest stopped twice.
        let psg = "piggy-sol-gang";
        let team = address_of_keypair(&key_file(&self.dir, "team"))?;
        let p = self
            .plan(psg, &["--owner", &team, "--limit", "10"], None)
            .await?;
        let team_mints: Vec<&str> = fixtures
            .iter()
            .filter(|f| f.shape == psg && f.role == "team")
            .map(|f| f.mint.as_str())
            .collect();
        self.check(
            p.updates().len() == 10 && p.updates().iter().all(|u| u["mint"].as_str().is_some_and(|m| team_mints.contains(&m))),
            "stage 1: --owner with --limit 10 plans the team wallet's ten fixtures and nothing else",
            "",
        );
        let r = self
            .send(&send_file(psg), &[], RunOptions::default())
            .await?;
        self.check(
            r.code() == Some(0) && r.count(UPDATED) == Some(10),
            "and a send updates those ten",
            &r.tally(),
        );
        let p = self.plan(psg, &[], None).await?;
        std::fs::copy(send_file(psg), first_send(psg))?;
        let rest: Vec<String> = p
            .updates()
            .iter()
            .filter_map(|u| u["mint"].as_str().map(str::to_string))
            .collect();
        let mark = self.slot_now().await?;
        // Ctrl-C once the cluster's RPC has taken two of the run's transactions, through a proxy
        // that drops none; or after a minute without, which fails the check.
        let (proxy, _, passed) = dropping_proxy(self.url.clone(), |_| false).await?;
        let env = [(rpc_env(cluster), proxy.url.as_str())];
        let (started, timed_out) = (Instant::now(), Cell::new(false));
        let two_out = || out_or_timed_out(&passed, 2, started, &timed_out);
        let interrupted = RunOptions {
            env: &env,
            interrupt_when: Some(&two_out),
            ..RunOptions::default()
        };
        let r = self
            .send(&send_file(psg), &["--rate", "1"], interrupted)
            .await?;
        drop(proxy);
        let after_stop = self.plan(psg, &["--check"], None).await?;
        let updated = rest.len().saturating_sub(after_stop.pending());
        self.check(
            !timed_out.get()
                && r.code() == Some(130)
                && updated > 0
                && updated < rest.len()
                && self.open_in_journal(psg)? == 0,
            "Ctrl-C part-way stops sending, sees the transactions in flight through and exits 130",
            &format!(
                "{updated} of {} updated, exit {}{}",
                rest.len(),
                code_text(r.code()),
                timed_out_text(timed_out.get())
            ),
        );
        // Killed the same way: once the RPC has taken two more.
        let (proxy, _, passed) = dropping_proxy(self.url.clone(), |_| false).await?;
        let env = [(rpc_env(cluster), proxy.url.as_str())];
        let (started, timed_out) = (Instant::now(), Cell::new(false));
        let two_out = || out_or_timed_out(&passed, 2, started, &timed_out);
        let killed = RunOptions {
            env: &env,
            interrupt_when: Some(&two_out),
            signal: libc::SIGKILL,
        };
        let r = self.send(&send_file(psg), &["--rate", "1"], killed).await?;
        drop(proxy);
        let left_open = self.open_in_journal(psg)?;
        self.check(
            !timed_out.get() && r.run.signal.as_deref() == Some("SIGKILL") && left_open > 0,
            "a run killed outright part-way leaves its transactions in flight open in the journal",
            &format!("{left_open} open{}", timed_out_text(timed_out.get())),
        );
        let r = self
            .send(&send_file(psg), &[], RunOptions::default())
            .await?;
        self.check(
            r.code() == Some(0)
                && r.run.out.contains(&format!(
                    "waiting for {left_open} transactions an earlier run left open"
                )),
            "the next run waits for those to land or expire first",
            &r.tally(),
        );
        let p = self.plan(psg, &["--check"], None).await?;
        let per_mint = self.updates_per_mint(&rest, mark).await?;
        self.check(
            p.code == Some(0) && per_mint.iter().all(|&n| n == 1),
            "and finishes the collection with exactly one transaction per fixture across the three runs",
            &per_mint.iter().map(usize::to_string).collect::<Vec<_>>().join(" "),
        );

        // pig-mud: an RPC that drops transactions.
        let mud = "pig-mud";
        let p = self.plan(mud, &[], None).await?;
        std::fs::copy(send_file(mud), first_send(mud))?;
        let total = p.updates().len();
        let (proxy, dropped, _) =
            dropping_proxy(self.url.clone(), move |n| n <= total && n % 3 == 2).await?;
        let env = [(rpc_env(cluster), proxy.url.as_str())];
        let r = self
            .send(
                &send_file(mud),
                &["--retries", "1"],
                RunOptions {
                    env: &env,
                    ..RunOptions::default()
                },
            )
            .await?;
        drop(proxy);
        let dropped = dropped.load(Ordering::SeqCst);
        self.check(
            r.code() == Some(0)
                && dropped > 0
                && r.run.out.contains(&format!("{dropped} to retry"))
                && r.count(UPDATED) == Some(total),
            "transactions an RPC drops expire, and the next round sends them again and finishes",
            &format!("{dropped} of {total} dropped; {}", r.tally()),
        );

        // Each collection's first plan again: nothing to send, by the sender's own count (a
        // transaction that failed would not show on chain as an update).
        let mark = self.slot_now().await?;
        let mut codes = Vec::new();
        let mut reported = Vec::new();
        for shape in SHAPES {
            let r = self
                .send(&first_send(shape), &[], RunOptions::default())
                .await?;
            codes.push(r.code());
            reported.push(r.count(SENT));
        }
        let sent = self.updates_since(mark).await?;
        self.check(
            codes.iter().all(|&code| code == Some(0))
                && reported.iter().all(|&n| n == Some(0))
                && sent.is_empty(),
            "sending each collection's first plan again sends no transaction",
            &format!(
                "exit {}; {} sent",
                codes
                    .iter()
                    .map(|&c| code_text(c))
                    .collect::<Vec<_>>()
                    .join(", "),
                reported
                    .iter()
                    .map(|n| n.map_or("no tally".to_string(), |n| n.to_string()))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        );

        // One mint back to its old URI, and forward again.
        let one = fixtures
            .iter()
            .find(|f| f.shape == psg && f.n == 1)
            .context("no piggy-sol-gang fixture #1")?;
        let one_file = out(psg).join("one.json");
        write_json(&one_file, &[&one.mint])?;
        let one_file_text = one_file.display().to_string();
        let p = self
            .plan(psg, &["--rollback", "--mints", &one_file_text], None)
            .await?;
        self.check(
            p.send["rollback"] == true
                && p.updates().len() == 1
                && p.updates()[0]["to"].as_str() == one.uri.as_deref(),
            "cargo uris --rollback plans one mint back to the URI rollback-uris.json holds for it",
            "",
        );
        let r = self
            .send(&send_file(psg), &[], RunOptions::default())
            .await?;
        chain = self.read_fixtures(fixtures).await?;
        self.check(
            r.code() == Some(0) && uri_of(&chain, &one.mint) == one.uri,
            "sending that puts the old URI back on chain",
            "",
        );
        let p = self.plan(psg, &[], None).await?;
        self.check(
            p.updates().len() == 1 && p.updates()[0]["mint"] == one.mint.as_str(),
            "a re-plan lists it again, alone",
            "",
        );
        self.must_send(&send_file(psg)).await?;

        for shape in SHAPES {
            let p = self.plan(shape, &["--check"], None).await?;
            self.check(
                p.code == Some(0) && p.pending() == 0,
                &format!("{shape}: every live fixture's on-chain URI is its manifest URI"),
                &p.summary(),
            );
        }

        // The copies of mainnet NFTs, on localnet.
        let copies_dir = self.dir.join("copies");
        let copies: Option<Vec<MainnetCopy>> = if cluster == "localnet" {
            read_json(&copies_dir.join("copies.json"))?
        } else {
            None
        };
        if cluster == "localnet" && copies.is_none() {
            println!(
                "# no copies of mainnet NFTs: start the validator with cargo localnet to rehearse them"
            );
        }
        if let Some(copies) = copies {
            let mut original: HashMap<String, Vec<u8>> = HashMap::new();
            for c in &copies {
                let account: Value = read_json(
                    &copies_dir
                        .join("accounts")
                        .join(format!("{}.json", c.metadata)),
                )?
                .unwrap_or_default();
                let data = account["account"]["data"][0]
                    .as_str()
                    .context("a copy's account file without data")?;
                original.insert(c.mint.clone(), BASE64.decode(data)?);
            }
            let mints: Vec<String> = copies.iter().map(|c| c.mint.clone()).collect();
            let mut rows = self.read_rows(&mints).await?;
            let bytes_of = |rows: &HashMap<String, Row>, mint: &str| {
                rows.get(mint).and_then(|row| row.metadata_bytes.clone())
            };
            let off: Vec<&MainnetCopy> = copies
                .iter()
                .filter(|c| {
                    !same_bytes(
                        bytes_of(&rows, &c.mint).as_deref(),
                        original.get(&c.mint).map(Vec::as_slice),
                    )
                })
                .collect();
            if !off.is_empty() {
                let back: Vec<Value> = off
                    .iter()
                    .map(|c| json!({ "mint": c.mint, "key": c.mint, "from": uri_of(&rows, &c.mint), "to": decoded_uri(&original[&c.mint]) }))
                    .collect();
                self.must_send(&self.write_send(&self.runs.join("copies"), "reset", &back)?)
                    .await?;
            }
            let mut slugs: Vec<&str> = Vec::new();
            for c in &copies {
                if !slugs.contains(&c.slug.as_str()) {
                    slugs.push(&c.slug);
                }
            }
            for slug in slugs {
                let mine: Vec<&MainnetCopy> = copies.iter().filter(|c| c.slug == slug).collect();
                let folder = self.runs.join("copies").join(slug);
                let map = copies_dir.join(format!("{slug}.map.json"));
                let target = Some((map.as_path(), folder.as_path()));
                self.plan(slug, &[], target).await?;
                let r = self
                    .send(&folder.join("send.json"), &[], RunOptions::default())
                    .await?;
                rows = self.read_rows(&mints).await?;
                let kept = mine.iter().all(|c| {
                    let row = rows.get(&c.mint);
                    row.and_then(|row| row.metadata.as_ref())
                        .is_some_and(|md| md.token_standard == c.token_standard)
                        && row
                            .and_then(|row| row.metadata_bytes.as_ref())
                            .is_some_and(|bytes| bytes.len() == c.bytes)
                });
                let mut standards: Vec<&str> = Vec::new();
                for c in &mine {
                    let standard = c.token_standard.as_deref().unwrap_or("none");
                    if !standards.contains(&standard) {
                        standards.push(standard);
                    }
                }
                let ok = r.code() == Some(0)
                    && r.count(UPDATED) == Some(mine.len())
                    && kept
                    && self.plan(slug, &["--check"], target).await?.code == Some(0);
                self.check(
                    ok,
                    &format!("{slug} copies of mainnet accounts: each update changes the URI and not one other byte, and keeps the token standard"),
                    &format!("{} updated; token standard {}", mine.len(), standards.join(" and ")),
                );
                self.plan(slug, &["--rollback"], target).await?;
                let r = self
                    .send(&folder.join("send.json"), &[], RunOptions::default())
                    .await?;
                rows = self.read_rows(&mints).await?;
                self.check(
                    r.code() == Some(0)
                        && mine.iter().all(|c| same_bytes(bytes_of(&rows, &c.mint).as_deref(), original.get(&c.mint).map(Vec::as_slice))),
                    &format!("{slug} copies: a rollback leaves every account byte for byte as mainnet has it"),
                    "",
                );
            }
        }

        self.costs(fixtures, start_slot).await?;
        let failed = self.failed.get();
        if failed > 0 {
            println!("\n{failed} checks failed");
        } else {
            println!("\nall checks ok");
        }
        Ok(if failed > 0 { 1 } else { 0 })
    }

    fn check(&self, ok: bool, what: &str, detail: &str) {
        if !ok {
            self.failed.set(self.failed.get() + 1);
        }
        let detail = if detail.is_empty() {
            String::new()
        } else {
            format!(" ({detail})")
        };
        println!("{} - {what}{detail}", if ok { "ok" } else { "not ok" });
    }

    /// `cargo uris` for one collection's fixtures (or the copies, given their map and folder);
    /// reads back its counts, and its files unless --check.
    async fn plan(
        &self,
        shape: &str,
        extra: &[&str],
        target: Option<(&Path, &Path)>,
    ) -> Result<PlanRun> {
        let (map, out_dir) = match target {
            Some((map, out_dir)) => (map.to_path_buf(), out_dir.to_path_buf()),
            None => (
                self.dir.join(format!("{shape}.map.json")),
                self.runs.join(shape),
            ),
        };
        let mut args: Vec<String> = [
            "uris",
            MANIFEST,
            "--cluster",
            &self.cluster,
            "--authority",
            &self.authority,
        ]
        .map(str::to_string)
        .to_vec();
        args.extend([
            "--map".to_string(),
            map.display().to_string(),
            "--out".to_string(),
            out_dir.display().to_string(),
        ]);
        args.extend(extra.iter().map(|arg| arg.to_string()));
        let result = run_command(std::env::current_exe()?, &args, RunOptions::default()).await?;
        static COUNTS: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new("([0-9]+) done, ([0-9]+) pending, ([0-9]+) burned, ([0-9]+) blocked, ([0-9]+) missing").unwrap()
        });
        let Some(m) = COUNTS.captures(&result.out) else {
            fail(format!(
                "cargo uris {shape} exited {}:\n{}",
                code_text(result.code),
                redact(&result.out, &self.url)
            ))
        };
        let counts = [1, 2, 3, 4, 5].map(|i| m[i].parse().unwrap_or(0));
        if extra.contains(&"--check") {
            return Ok(PlanRun {
                code: result.code,
                counts,
                plan: Value::Null,
                send: Value::Null,
            });
        }
        // It prints its counts before it writes its files: 0 or 3 says it wrote them, anything else
        // that the files are an earlier plan's.
        if !matches!(result.code, Some(0 | 3)) {
            fail(format!(
                "cargo uris {shape} exited {}:\n{}",
                code_text(result.code),
                redact(&result.out, &self.url)
            ));
        }
        let plan = read_json(&out_dir.join("plan.json"))?.unwrap_or_default();
        let send = read_json(&out_dir.join("send.json"))?.unwrap_or_default();
        Ok(PlanRun {
            code: result.code,
            counts,
            plan,
            send,
        })
    }

    /// `cargo send-uris` with the rehearsal's update authority; reads back its tally when it got
    /// to print one.
    async fn send(&self, file: &Path, extra: &[&str], opts: RunOptions<'_>) -> Result<SendRun> {
        let mut args = vec![
            "send-uris".to_string(),
            file.display().to_string(),
            "--keypair".to_string(),
        ];
        args.push(
            key_file(&self.dir, "update-authority")
                .display()
                .to_string(),
        );
        args.extend(extra.iter().map(|arg| arg.to_string()));
        let mut result = run_command(std::env::current_exe()?, &args, opts).await?;
        result.out = redact(&result.out, &self.url);
        static TALLY: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new("([0-9]+) updated, ([0-9]+) already at the new URI, ([0-9]+) burned, ([0-9]+) refused, ([0-9]+) not updated; ([0-9]+) transactions sent")
                .unwrap()
        });
        let counts = TALLY
            .captures(&result.out)
            .map(|m| [1, 2, 3, 4, 5, 6].map(|i| m[i].parse().unwrap_or(0)));
        Ok(SendRun {
            run: result,
            counts,
        })
    }

    async fn must_send(&self, file: &Path) -> Result<SendRun> {
        let r = self.send(file, &[], RunOptions::default()).await?;
        if r.code() != Some(0) {
            let shown = file
                .strip_prefix(repo())
                .unwrap_or(file)
                .display()
                .to_string();
            fail(format!(
                "cargo send-uris {shown} exited {}:\n{}",
                code_text(r.code()),
                r.run.out
            ));
        }
        Ok(r)
    }

    /// A send file in cargo uris's format, for updates the rehearsal makes itself.
    fn write_send(&self, folder: &Path, name: &str, updates: &[Value]) -> Result<PathBuf> {
        let file = folder.join(format!("{name}.send.json"));
        write_json(
            &file,
            &json!({ "slug": name, "cluster": self.cluster, "authority": self.authority, "rollback": false, "updates": updates }),
        )?;
        Ok(file)
    }

    /// The Metaboss build, against this cluster, with the RPC URL redacted from what it prints.
    async fn metaboss(&self, args: &[&str]) -> Result<RunResult> {
        let all: Vec<&str> = args
            .iter()
            .copied()
            .chain(["-r", self.url.as_str()])
            .collect();
        run_redacted(metaboss(), &all, &self.url, RunOptions::default()).await
    }

    fn must(&self, result: RunResult, what: &str) -> RunResult {
        if result.code != Some(0) {
            fail(format!(
                "{what} exited {}:\n{}",
                exit_code(&result),
                redact(&result.out, &self.url)
            ));
        }
        result
    }

    /// A collection's journal, entry by entry (none before there is one).
    fn journal_entries(&self, shape: &str) -> Result<Vec<Value>> {
        let file = self.runs.join(shape).join("sent.jsonl");
        let text = match std::fs::read_to_string(&file) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(err) => return Err(err).with_context(|| format!("reading {}", file.display())),
        };
        text.split('\n')
            .filter(|line| !line.is_empty())
            .map(|line| Ok(serde_json::from_str(line)?))
            .collect()
    }

    /// The transactions in a collection's journal that never got an outcome.
    fn open_in_journal(&self, shape: &str) -> Result<usize> {
        let mut open: HashSet<String> = HashSet::new();
        for entry in self.journal_entries(shape)? {
            let signature = entry["signature"].as_str().unwrap_or_default().to_string();
            if entry["event"] == "sent" {
                open.insert(signature);
            } else {
                open.remove(&signature);
            }
        }
        Ok(open.len())
    }

    async fn read_fixtures(&self, fixtures: &[Fixture]) -> Result<HashMap<String, Row>> {
        self.read_rows(&fixtures.iter().map(|f| f.mint.clone()).collect::<Vec<_>>())
            .await
    }

    async fn read_rows(&self, mints: &[String]) -> Result<HashMap<String, Row>> {
        let rows = read_nfts(&self.rpc, mints, ReadOptions::default()).await?;
        Ok(rows
            .into_iter()
            .map(|row| (row.mint.clone(), row))
            .collect())
    }

    async fn slot_now(&self) -> Result<u64> {
        self.rpc
            .call("getSlot", json!([{ "commitment": "confirmed" }]))
            .await?
            .as_u64()
            .context("getSlot: not a slot")
    }

    /// The update authority's successful URI updates after `slot`, with the metadata account each
    /// wrote.
    async fn updates_since(&self, slot: u64) -> Result<Vec<(String, Option<String>)>> {
        let mut signatures = Vec::new();
        let mut before: Option<String> = None;
        loop {
            let mut config = json!({ "limit": 1000, "commitment": "confirmed" });
            if let Some(before) = &before {
                config["before"] = json!(before);
            }
            let page = self
                .rpc
                .call("getSignaturesForAddress", json!([self.authority, config]))
                .await?;
            let page = page
                .as_array()
                .context("getSignaturesForAddress: not a list")?;
            let newer: Vec<&Value> = page
                .iter()
                .filter(|s| s["slot"].as_u64().unwrap_or(0) > slot)
                .collect();
            signatures.extend(
                newer
                    .iter()
                    .filter(|s| s["err"].is_null())
                    .filter_map(|s| s["signature"].as_str().map(str::to_string)),
            );
            if page.len() < 1000 || newer.len() < page.len() {
                break;
            }
            before = page
                .last()
                .and_then(|s| s["signature"].as_str())
                .map(str::to_string);
        }
        let mut updates = Vec::new();
        for signature in signatures {
            let tx = self.transaction(&signature).await?;
            if tx.update {
                updates.push((signature, tx.metadata));
            }
        }
        Ok(updates)
    }

    /// How many successful transactions wrote each mint's metadata account after `slot`.
    async fn updates_per_mint(&self, mints: &[String], slot: u64) -> Result<Vec<usize>> {
        let mut counts = Vec::new();
        for mint in mints {
            let params =
                json!([metadata_address(mint)?, { "limit": 100, "commitment": "confirmed" }]);
            let page = self.rpc.call("getSignaturesForAddress", params).await?;
            let page = page
                .as_array()
                .context("getSignaturesForAddress: not a list")?;
            counts.push(
                page.iter()
                    .filter(|s| s["slot"].as_u64().unwrap_or(0) > slot && s["err"].is_null())
                    .count(),
            );
        }
        Ok(counts)
    }

    /// A transaction's fee and compute, and whether it is a URI update (UpdateMetadataAccountV2),
    /// and of which account.
    async fn transaction(&self, signature: &str) -> Result<Tx> {
        if let Some(tx) = self.tx_cache.borrow().get(signature) {
            return Ok(tx.clone());
        }
        let params = json!([signature, { "encoding": "json", "maxSupportedTransactionVersion": 0, "commitment": "confirmed" }]);
        let tx = self.rpc.call("getTransaction", params).await?;
        let message = &tx["transaction"]["message"];
        let keys: Vec<&str> = message["accountKeys"]
            .as_array()
            .context("getTransaction: no account keys")?
            .iter()
            .filter_map(Value::as_str)
            .collect();
        let instructions = message["instructions"]
            .as_array()
            .context("getTransaction: no instructions")?;
        let program_of = |ix: &Value| {
            ix["programIdIndex"]
                .as_u64()
                .and_then(|i| keys.get(i as usize).copied())
        };
        let data_of = |ix: &Value| {
            bs58::decode(ix["data"].as_str().unwrap_or_default())
                .into_vec()
                .unwrap_or_default()
        };
        let metadata_ixs: Vec<&Value> = instructions
            .iter()
            .filter(|ix| program_of(ix) == Some(TOKEN_METADATA))
            .collect();
        let mut limit = 0;
        for data in instructions
            .iter()
            .filter(|ix| program_of(ix) == Some(COMPUTE_BUDGET))
            .map(data_of)
        {
            if data.first() == Some(&2) && data.len() >= 5 {
                limit = u64::from(u32::from_le_bytes(
                    data[1..5].try_into().expect("four bytes"),
                ));
            }
        }
        let update = metadata_ixs.len() == 1
            && data_of(metadata_ixs[0]).first() == Some(&UPDATE_METADATA_ACCOUNT_V2);
        let metadata = metadata_ixs
            .first()
            .filter(|_| update)
            .and_then(|ix| ix["accounts"][0].as_u64())
            .and_then(|i| keys.get(i as usize))
            .map(|key| key.to_string());
        let result = Tx {
            update,
            metadata,
            fee: tx["meta"]["fee"].as_u64().unwrap_or(0),
            used: tx["meta"]["computeUnitsConsumed"].as_u64(),
            limit,
            signers: tx["transaction"]["signatures"]
                .as_array()
                .map_or(0, Vec::len),
            slot: tx["slot"].as_u64().unwrap_or(0),
        };
        self.tx_cache
            .borrow_mut()
            .insert(signature.to_string(), result.clone());
        Ok(result)
    }

    /// Fee and compute of every URI update this rehearsal landed, by collection, from the journals.
    async fn costs(&self, fixtures: &[Fixture], start_slot: u64) -> Result<()> {
        let mut group_of: HashMap<String, String> = fixtures
            .iter()
            .map(|f| (f.mint.clone(), f.shape.clone()))
            .collect();
        for c in read_json::<Vec<MainnetCopy>>(&self.dir.join("copies").join("copies.json"))?
            .unwrap_or_default()
        {
            group_of.insert(c.mint, format!("{} copies", c.slug));
        }
        let mut updates: Vec<(Tx, String)> = Vec::new();
        for file in journals(&self.runs) {
            let mut mint_of: HashMap<String, String> = HashMap::new();
            let text = std::fs::read_to_string(&file)
                .with_context(|| format!("reading {}", file.display()))?;
            for line in text.split('\n').filter(|line| !line.is_empty()) {
                let entry: Value = serde_json::from_str(line)?;
                let signature = entry["signature"].as_str().unwrap_or_default();
                if entry["event"] == "sent" {
                    mint_of.insert(
                        signature.to_string(),
                        entry["mint"].as_str().unwrap_or_default().to_string(),
                    );
                }
                if entry["event"] != "landed" {
                    continue;
                }
                let tx = self.transaction(signature).await?;
                if tx.update && tx.slot > start_slot {
                    let group = mint_of
                        .get(signature)
                        .and_then(|mint| group_of.get(mint))
                        .cloned()
                        .unwrap_or_else(|| "other".to_string());
                    updates.push((tx, group));
                }
            }
        }
        let range = |mut xs: Vec<u64>| {
            if xs.is_empty() {
                return "none reported".to_string();
            }
            xs.sort_unstable();
            format!(
                "{}–{}, median {}",
                xs[0],
                xs[xs.len() - 1],
                xs[xs.len() / 2]
            )
        };
        let mut signers: Vec<String> = Vec::new();
        for (tx, _) in &updates {
            if !signers.contains(&tx.signers.to_string()) {
                signers.push(tx.signers.to_string());
            }
        }
        println!(
            "\n{} URI updates landed in this rehearsal, each signed by {} key(s):",
            updates.len(),
            signers.join("/")
        );
        let mut groups: Vec<&str> = updates.iter().map(|(_, group)| group.as_str()).collect();
        groups.sort_unstable();
        groups.dedup();
        for group in groups {
            let mine: Vec<&Tx> = updates
                .iter()
                .filter(|(_, g)| g == group)
                .map(|(tx, _)| tx)
                .collect();
            println!(
                "  {group}: {} updates; fee {} lamports; compute used {}",
                mine.len(),
                range(mine.iter().map(|tx| tx.fee).collect()),
                range(mine.iter().filter_map(|tx| tx.used).collect())
            );
        }
        if updates.is_empty() {
            return Ok(());
        }
        let limit = updates.iter().map(|(tx, _)| tx.limit).max().unwrap_or(0);
        let most = updates
            .iter()
            .filter_map(|(tx, _)| tx.used)
            .max()
            .unwrap_or(0);
        // An update the node didn't measure fails the check: its headroom is unknown, not ample.
        let unmeasured = updates.iter().filter(|(tx, _)| tx.used.is_none()).count();
        let detail = match unmeasured {
            0 => format!("{most} of {limit}"),
            n => format!("{most} of {limit}; {n} without computeUnitsConsumed"),
        };
        self.check(
            unmeasured == 0 && most as f64 <= 0.9 * limit as f64,
            "every update used at most 90% of the compute units it asks for",
            &detail,
        );
        println!(
            "  fee per update for a limit of {limit} compute units, by priority (micro-lamports a unit):"
        );
        for price in PRIORITIES {
            let fee = 5000 + (limit * price).div_ceil(1_000_000);
            println!(
                "    {price:>9}  {fee:>6} lamports, {} SOL per 1,000 updates",
                to_fixed((fee * 1000) as f64 / 1e9, 4)
            );
        }
        Ok(())
    }
}

/// Every sent.jsonl under `folder`.
fn journals(folder: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        let path = entry.path();
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            found.extend(journals(&path));
        } else if entry.file_name() == "sent.jsonl" {
            found.push(path);
        }
    }
    found
}

/// An RPC in front of `upstream` that drops the sendTransaction calls `drop(n)` picks (n counts
/// them from 1), answering with the transaction's signature as if it had sent it. Returns the
/// server, how many it dropped, and how many it passed on that `upstream` took: transactions that
/// are out.
async fn dropping_proxy(
    upstream: String,
    drop: impl Fn(usize) -> bool + Send + Sync + 'static,
) -> Result<(Server, Arc<AtomicUsize>, Arc<AtomicUsize>)> {
    let sends = Arc::new(AtomicUsize::new(0));
    let dropped = Arc::new(AtomicUsize::new(0));
    let passed = Arc::new(AtomicUsize::new(0));
    let (client, upstream, drop, count, took) = (
        secret_client(),
        Arc::new(upstream),
        Arc::new(drop),
        dropped.clone(),
        passed.clone(),
    );
    let server = serve(move |request: hyper::Request<Bytes>| {
        let (client, upstream, drop, sends, dropped, passed) = (
            client.clone(),
            upstream.clone(),
            drop.clone(),
            sends.clone(),
            count.clone(),
            took.clone(),
        );
        async move {
            let body = request.into_body();
            let parsed: Value = serde_json::from_slice(&body).unwrap_or_default();
            if parsed["method"] == "sendTransaction"
                && drop(sends.fetch_add(1, Ordering::SeqCst) + 1)
            {
                dropped.fetch_add(1, Ordering::SeqCst);
                let wire = BASE64
                    .decode(parsed["params"][0].as_str().unwrap_or_default())
                    .unwrap_or_default();
                let signature = bs58::encode(wire.get(1..65).unwrap_or_default()).into_string();
                let answer = json!({ "jsonrpc": "2.0", "id": parsed["id"], "result": signature });
                return respond(
                    200,
                    answer.to_string(),
                    &[("content-type", "application/json")],
                );
            }
            match client
                .post(upstream.as_str())
                .header("content-type", "application/json")
                .body(body)
                .send()
                .await
            {
                Ok(up) => {
                    let status = up.status().as_u16();
                    let answer = up.bytes().await.unwrap_or_default();
                    if parsed["method"] == "sendTransaction"
                        && status == 200
                        && serde_json::from_slice::<Value>(&answer)
                            .is_ok_and(|a| a["result"].is_string())
                    {
                        passed.fetch_add(1, Ordering::SeqCst);
                    }
                    respond(status, answer, &[("content-type", "application/json")])
                }
                Err(_) => respond(502, Bytes::new(), &[]),
            }
        }
    })
    .await?;
    Ok((server, dropped, passed))
}

/// Whether to interrupt a send: once the RPC has taken `n` of its transactions, so they are in
/// flight however long the run took to start; or after a minute without, which `timed_out`
/// records, so the scenario's check fails.
fn out_or_timed_out(
    passed: &AtomicUsize,
    n: usize,
    started: Instant,
    timed_out: &Cell<bool>,
) -> bool {
    if passed.load(Ordering::SeqCst) >= n {
        return true;
    }
    if started.elapsed() > Duration::from_secs(60) {
        timed_out.set(true);
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::http_client;

    #[test]
    fn decoded_uri_reads_the_padded_uri_of_a_2021_metadata_account() {
        let mut bytes = vec![0u8; 119];
        bytes[115..119].copy_from_slice(&10u32.to_le_bytes());
        bytes.extend(b"https://x\0");
        assert_eq!(decoded_uri(&bytes), "https://x");
        assert_eq!(decoded_uri(&[0; 10]), "");
    }

    #[tokio::test]
    async fn the_dropping_proxy_answers_for_the_calls_it_drops_and_passes_on_the_rest() {
        let upstream = serve(|_| async {
            respond(200, r#"{"jsonrpc":"2.0","id":1,"result":"upstream"}"#, &[])
        })
        .await
        .unwrap();
        let (proxy, dropped, passed) = dropping_proxy(upstream.url.clone(), |n| n == 1)
            .await
            .unwrap();
        let client = http_client();
        let mut wire = vec![1u8];
        wire.extend([7u8; 64]);
        let send = json!({ "jsonrpc": "2.0", "id": 5, "method": "sendTransaction", "params": [BASE64.encode(&wire)] });
        let answer: Value = serde_json::from_slice(
            &client
                .post(&proxy.url)
                .body(send.to_string())
                .send()
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(answer["result"], bs58::encode([7u8; 64]).into_string());
        assert_eq!(answer["id"], 5);
        let answer: Value = serde_json::from_slice(
            &client
                .post(&proxy.url)
                .body(send.to_string())
                .send()
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(answer["result"], "upstream");
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
        assert_eq!(passed.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn an_interruption_waits_for_transactions_out_and_records_a_timeout() {
        let (passed, timed_out) = (AtomicUsize::new(1), Cell::new(false));
        assert!(!out_or_timed_out(&passed, 2, Instant::now(), &timed_out));
        passed.store(2, Ordering::SeqCst);
        assert!(out_or_timed_out(&passed, 2, Instant::now(), &timed_out));
        assert!(!timed_out.get());
        let long_ago = Instant::now() - Duration::from_secs(61);
        assert!(out_or_timed_out(
            &AtomicUsize::new(0),
            2,
            long_ago,
            &timed_out
        ));
        assert!(timed_out.get());
    }
}
