//! Plans and checks a collection's on-chain metadata URIs against its manifest (PIG-204).
//!
//!   cargo uris <slug> --cluster <mainnet-beta|devnet|localnet> --authority <pubkey>
//!              [--owner <wallet>] [--mints <file>] [--limit <n>] [--map <file>] [--out <dir>]
//!              [--rollback] [--check]
//!
//! Every JSON file in manifests/<slug>.json.sha256 is served at https://assets.piggygang.net/<path>,
//! so its mint should point there. This reads each mint and its metadata account from the chain
//! (reads only: it never signs or sends) and sorts it into done, pending, burned, blocked or
//! missing (classify() in metadata.rs). It then writes, under --out (runs/<cluster>/<slug>):
//!
//!   send.json           what `cargo send-uris` sends: the pending mints, at most --limit, each
//!                       with its URI now (from) and its manifest URI (to)
//!   rollback-uris.json  every mint planned here, with its URI from before its first update. It
//!                       only grows, so a re-plan after a partial run never loses an old URI; after
//!                       a mainnet run it is data of record, committed with the run
//!   plan.json           the counts, and every mint that is burned, blocked or missing, with why
//!
//! Run it again after a send to see what is left. --check writes nothing and exits 1 while any
//! live mint is pending. Any blocked or missing mint exits 3, because the runbook stops there.
//! --rollback plans the way back instead: the mints in rollback-uris.json (narrowed by --mints)
//! go from their manifest URI back to the recorded one, and one at any other URI is blocked. It
//! writes send.json and plan.json and leaves the record as it is. It refuses --owner: what a wallet
//! holds can change between the plan, the send and the check, and a rollback must keep to the
//! mints it set out to put back, from plan to check.
//!
//! The RPC comes from MAINNET_RPC_URL, DEVNET_RPC_URL or LOCALNET_RPC_URL in .env.local, else the
//! public endpoint; the chain it answers for must be --cluster. --owner keeps the mints a wallet
//! holds (stage 1), --mints the ones listed in a JSON array. --map points manifest mints at other
//! chain mints ({"<manifest mint>": "<mint>"}), which is how devnet fixtures stand in for mainnet NFTs.

use std::collections::HashSet;
use std::path::PathBuf;

use anyhow::{Context, Result};
use indexmap::IndexMap;
use serde_json::json;

use crate::chain::{CLUSTERS, ReadOptions, Rpc, cluster_of, mints_held_by, read_nfts, rpc_url};
use crate::metadata::{RollbackEntry, Status, Target, merge_rollback, plan_uris, rollback_targets};
use crate::store::{Kind, ORIGIN, manifests_dir, read_manifest, set_of};
use crate::util::{
    basename, display_path, fail, file_name, now_iso, read_json, repo, resolve, whole_number,
    write_json,
};

const USAGE: &str = "usage: cargo uris <slug> --cluster <mainnet-beta|devnet|localnet> --authority <pubkey> [--owner <wallet>] [--mints <file>] [--limit <n>] [--map <file>] [--out <dir>] [--rollback] [--check]";

#[derive(clap::Args)]
pub struct Args {
    /// The collection whose JSON manifest says where each mint should point.
    slug: Vec<String>,
    #[arg(long)]
    cluster: Option<String>,
    /// The update authority the mints should be under.
    #[arg(long)]
    authority: Option<String>,
    #[arg(long)]
    owner: Option<String>,
    #[arg(long)]
    mints: Option<String>,
    #[arg(long)]
    limit: Option<String>,
    #[arg(long)]
    map: Option<String>,
    #[arg(long)]
    out: Option<String>,
    #[arg(long)]
    rollback: bool,
    #[arg(long)]
    check: bool,
}

pub async fn run(args: Args) -> Result<i32> {
    let nonempty = |value: &Option<String>| value.clone().filter(|v| !v.is_empty());
    let (Some(wanted), Some(authority), [slug]) = (
        nonempty(&args.cluster),
        nonempty(&args.authority),
        args.slug.as_slice(),
    ) else {
        fail(USAGE)
    };
    if !CLUSTERS.contains(&wanted.as_str()) {
        fail(format!(
            "--cluster {wanted}: expected one of {}",
            CLUSTERS.join(", ")
        ));
    }
    if args.rollback && args.owner.is_some() {
        fail(
            "--rollback takes --mints, not --owner: what a wallet holds can change between the plan, the send and the check, and a rollback must keep to the same mints throughout",
        );
    }
    let limit = match args.limit.as_deref() {
        None => usize::MAX,
        Some(limit) => whole_number(limit)
            .filter(|n| *n > 0)
            .unwrap_or_else(|| fail("--limit: a whole number above 0"))
            as usize,
    };

    // The manifest says which files the domain serves: a mint without its JSON there gets no URI.
    let set = set_of(slug, Kind::Json);
    let manifest = read_manifest(&set.manifest, &manifests_dir())?;
    if manifest.is_empty() {
        fail(format!(
            "manifests/{} is missing or empty: upload {slug}'s JSON first",
            set.manifest
        ));
    }
    let mut served: IndexMap<String, String> = IndexMap::new();
    for pathname in manifest.keys() {
        served.insert(basename(pathname, ".json"), format!("{ORIGIN}/{pathname}"));
    }

    let url = rpc_url(&wanted);
    let rpc = Rpc::new(&url);
    let cluster = cluster_of(&rpc, &url).await?;
    if cluster != wanted {
        fail(format!("the RPC serves {cluster}, not {wanted}"));
    }

    // Which manifest mints to look at, the chain mint standing for each, and the URI it should get.
    let mut targets: Vec<Target> = served
        .iter()
        .map(|(key, uri)| Target {
            key: key.clone(),
            mint: key.clone(),
            new_uri: Some(uri.clone()),
            from: None,
        })
        .collect();
    if let Some(map_file) = &args.map {
        let text =
            std::fs::read_to_string(map_file).with_context(|| format!("reading {map_file}"))?;
        let map: IndexMap<String, String> = serde_json::from_str(&text)
            .with_context(|| format!("{map_file}: not a JSON object of mints"))?;
        let unknown: Vec<&String> = map
            .keys()
            .filter(|key| !served.contains_key(*key))
            .collect();
        if let Some(first) = unknown.first() {
            fail(format!(
                "{map_file}: {} keys are not in manifests/{}, e.g. {first}",
                unknown.len(),
                set.manifest
            ));
        }
        targets = map
            .iter()
            .map(|(key, mint)| Target {
                key: key.clone(),
                mint: mint.clone(),
                new_uri: served.get(key).cloned(),
                from: None,
            })
            .collect();
    }
    let out = resolve(
        &args
            .out
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or_else(|| repo().join("runs").join(&cluster).join(slug)),
    );
    let place = display_path(&out);
    let rollback_file = out.join("rollback-uris.json");
    if args.rollback {
        let Some(record) = read_json::<Vec<RollbackEntry>>(&rollback_file)? else {
            fail(format!(
                "{place}/rollback-uris.json: no rollback record, so nothing to roll back"
            ))
        };
        targets = rollback_targets(&targets, &record);
    }
    if let Some(mints_file) = &args.mints {
        let text =
            std::fs::read_to_string(mints_file).with_context(|| format!("reading {mints_file}"))?;
        let wanted: HashSet<String> = serde_json::from_str(&text)
            .with_context(|| format!("{mints_file}: not a JSON array of mints"))?;
        targets.retain(|target| wanted.contains(&target.mint));
    }
    if let Some(owner) = &args.owner {
        let held = mints_held_by(&rpc, owner).await?;
        targets.retain(|target| held.contains(&target.mint));
    }
    if targets.is_empty() {
        fail(format!(
            "no mints to plan: check --map, --mints and --owner{}",
            if args.rollback {
                ", and the rollback record"
            } else {
                ""
            }
        ));
    }

    let mints: Vec<String> = targets.iter().map(|target| target.mint.clone()).collect();
    let rows = read_nfts(&rpc, &mints, ReadOptions::default()).await?;
    let plan = plan_uris(&targets, &rows, &authority, limit)?;
    let slots = [
        plan.planned
            .iter()
            .map(|p| p.slot)
            .min()
            .unwrap_or_default(),
        plan.planned
            .iter()
            .map(|p| p.slot)
            .max()
            .unwrap_or_default(),
    ];
    let mut standards: IndexMap<String, usize> = IndexMap::new();
    for row in rows
        .iter()
        .filter(|row| row.mint_account.is_some_and(|mint| mint.supply == 1))
    {
        let Some(md) = &row.metadata else { continue };
        *standards
            .entry(
                md.token_standard
                    .clone()
                    .unwrap_or_else(|| "no token standard".to_string()),
            )
            .or_insert(0) += 1;
    }

    let mapped = args
        .map
        .as_deref()
        .map(|map| format!(" (chain mints from {})", file_name(map)))
        .unwrap_or_default();
    let what = format!(
        "{slug}{mapped}{}",
        if args.rollback { ", rollback," } else { "" }
    );
    println!(
        "{what} on {cluster}: {} mints read at slots {}–{}",
        plan.planned.len(),
        slots[0],
        slots[1]
    );
    println!(
        "  {} done, {} pending, {} burned, {} blocked, {} missing",
        plan.count(Status::Done),
        plan.count(Status::Pending),
        plan.count(Status::Burned),
        plan.count(Status::Blocked),
        plan.count(Status::Missing)
    );
    for (reason, n) in &plan.reasons {
        println!("    {n} {reason}");
    }
    for p in plan
        .planned
        .iter()
        .filter(|p| matches!(p.status, Status::Blocked | Status::Missing))
        .take(10)
    {
        println!(
            "  {} {}: {}",
            p.status.name(),
            p.mint,
            p.reason.as_deref().unwrap_or_default()
        );
    }
    let live: Vec<String> = standards
        .iter()
        .map(|(standard, n)| format!("{n} {standard}"))
        .collect();
    println!(
        "  live: {}",
        if live.is_empty() {
            "none".to_string()
        } else {
            live.join(", ")
        }
    );

    if !args.check {
        // The rollback record before the plan: a send.json that exists always has its mints' old
        // URIs saved, even if this stops between the two writes.
        let mut recorded = String::new();
        if !args.rollback {
            let existing = read_json::<Vec<RollbackEntry>>(&rollback_file)?.unwrap_or_default();
            let rollback = merge_rollback(&existing, &plan.to_send);
            write_json(&rollback_file, &rollback)?;
            recorded = format!(" and rollback-uris.json ({} mints)", rollback.len());
        }
        let updates: Vec<_> = plan
            .to_send
            .iter()
            .map(|p| json!({ "mint": p.mint, "key": p.key, "from": p.uri, "to": p.new_uri }))
            .collect();
        let send = json!({
            "slug": slug,
            "cluster": cluster,
            "authority": authority,
            "rollback": args.rollback,
            "planned": now_iso(),
            "slots": slots,
            "updates": updates,
        });
        write_json(&out.join("send.json"), &send)?;
        let not_pending: Vec<_> = plan
            .planned
            .iter()
            .filter(|p| p.reason.is_some())
            .map(|p| json!({ "mint": p.mint, "key": p.key, "status": p.status.name(), "reason": p.reason, "uri": p.uri }))
            .collect();
        let summary = json!({
            "slug": slug,
            "cluster": cluster,
            "authority": authority,
            "rollback": args.rollback,
            "slots": slots,
            "planned": plan.planned.len(),
            "counts": plan.counts,
            "reasons": plan.reasons,
            "sent": plan.to_send.len(),
            "notPending": not_pending,
        });
        write_json(&out.join("plan.json"), &summary)?;
        let limited = if plan.to_send.len() < plan.pending.len() {
            format!(", --limit {limit}")
        } else {
            String::new()
        };
        println!(
            "  wrote {place}/send.json ({} updates{limited}){recorded}",
            plan.to_send.len()
        );
    }
    if plan.count(Status::Pending) == 0
        && plan.count(Status::Blocked) == 0
        && plan.count(Status::Missing) == 0
    {
        if args.rollback {
            println!("  every live mint is back at its recorded URI");
        } else {
            println!("  every live mint points at {ORIGIN}");
        }
    }

    Ok(
        if plan.count(Status::Blocked) > 0 || plan.count(Status::Missing) > 0 {
            3
        } else if args.check && plan.count(Status::Pending) > 0 {
            1
        } else {
            0
        },
    )
}
