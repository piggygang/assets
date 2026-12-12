//! Mints the fixtures for the metadata-update rehearsal (PIG-204): Token Metadata NFTs shaped like
//! each collection's mainnet tokens, so the update meets accounts like the ones it will meet on
//! mainnet. Devnet, or the local validator (cargo localnet) to try the steps without devnet SOL.
//!
//!   cargo fixtures [--cluster devnet|localnet] [--count <n>] [<slug> ...]
//!
//! Each collection (all three by default) copies one live mainnet NFT, read and never signed:
//! symbol, royalty and creator shares as they are, its name and URI with the fixture's number and
//! mint (fixture_data() in metadata.rs). The keys only the team holds get stand-ins in
//! .tools/<cluster>/keys/, made when missing:
//!
//!   update-authority-keypair.json        mints every fixture, so it is their update authority, and
//!                                        stays an unverified creator with share 100, as on mainnet
//!   creator-<mainnet address>-keypair.json  the creator verified on mainnet; it signs each fixture
//!                                        after the mint (`metaboss sign one`)
//!   team-keypair.json, holder-keypair.json  hold fixtures 1-10 and 11-n of each collection, so a
//!                                        stage-1 pick (--owner) and a holder's burn can be rehearsed
//!
//! Every fixture stands in for one mint of the piggy-girl-gang manifest, the only one uploaded so
//! far, and .tools/<cluster>/<slug>.map.json records which, for `cargo uris --map`. Each fixture's
//! mint keypair is made and recorded in .tools/<cluster>/fixtures.json before its mint is sent, so
//! a rerun goes on from the chain: it mints what is not there, signs what is unsigned and checks
//! every fixture against its sample. The update authority pays for everything (0.02 SOL a fixture,
//! mostly rent and Token Metadata's 0.01 SOL creation fee); on localnet it is airdropped what it needs.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use anyhow::{Context, Result, bail};
use indexmap::IndexMap;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{
    MAINNET_AUTHORITY, MANIFEST, exit_code, indent, metaboss, metaboss_installed, run_redacted,
};
use crate::chain::{ReadOptions, Row, Rpc, cluster_of, mints_held_by, read_nfts, rpc_url};
use crate::metadata::{fixture_data, fixture_expected, mismatches};
use crate::store::{Kind, ORIGIN, manifests_dir, read_manifest, set_of};
use crate::util::{
    RunOptions, basename, display_path, fail, new_keypair, read_json, repo, sleep_ms, sol,
    try_pool, whole_number, write_json,
};

const USAGE: &str = "usage: cargo fixtures [--cluster devnet|localnet] [--count <n>] [<slug> ...]";
/// One live mainnet NFT per collection, whose account each fixture copies.
pub const SAMPLES: [(&str, &str); 3] = [
    (
        "piggy-sol-gang",
        "CVqmUYDPX4FgVjoTCLASdt4Nz3TUgKEV8KCYoxrwcUuv",
    ),
    (
        "piggy-girl-gang",
        "Dk1cJAAYPMa6Y39Qs31Jo8EofTJqJFFE62FXDdtyRQmN",
    ),
    ("pig-mud", "HM1MP6f13C5NjZHV6WBGgXXPnP9jbu6DyPpKVpCxGuiz"),
];
const TEAM_FIXTURES: u32 = 10;
const LAMPORTS: u64 = 1_000_000_000;
// What the update authority pays per fixture, rounded up: rent for the mint, token, metadata and
// edition accounts, Token Metadata's creation fee and the transaction fee.
const PER_FIXTURE: u64 = LAMPORTS / 40;
// Keys that sign (the stand-ins, and the holder for burns) are topped up to this from the authority.
const TOP_UP: u64 = LAMPORTS / 100;
const CONCURRENCY: usize = 3;

#[derive(clap::Args)]
pub struct Args {
    /// The collections to make fixtures of (all three by default).
    shapes: Vec<String>,
    #[arg(long, default_value = "devnet")]
    cluster: String,
    #[arg(long, default_value = "20")]
    count: String,
}

/// A fixture, as .tools/<cluster>/fixtures.json records it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Fixture {
    pub shape: String,
    pub n: u32,
    pub mint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uri: Option<String>,
    /// The piggy-girl-gang manifest mint it stands in for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// team or holder: which key holds it.
    pub role: String,
    pub owner: String,
}

/// A key in .tools/<cluster>/keys/.
struct Key {
    name: String,
    file: PathBuf,
    address: String,
}

pub async fn run(args: Args) -> Result<i32> {
    if !matches!(args.cluster.as_str(), "devnet" | "localnet") {
        fail(format!(
            "--cluster {}: fixtures are made on devnet or localnet only\n{USAGE}",
            args.cluster
        ));
    }
    let count = whole_number(&args.count)
        .filter(|n| (1..=100).contains(n))
        .unwrap_or_else(|| fail("--count: a whole number from 1 to 100")) as u32;
    let shapes: Vec<String> = if args.shapes.is_empty() {
        SAMPLES.iter().map(|(shape, _)| shape.to_string()).collect()
    } else {
        args.shapes
    };
    for shape in &shapes {
        if sample_mint(shape).is_none() {
            let names: Vec<&str> = SAMPLES.iter().map(|(shape, _)| *shape).collect();
            fail(format!(
                "{shape}: no mainnet sample; expected one of {}",
                names.join(", ")
            ));
        }
    }

    let url = rpc_url(&args.cluster);
    let rpc = Rpc::new(&url);
    let cluster = cluster_of(&rpc, &url).await?;
    if cluster != args.cluster {
        fail(format!("the RPC serves {cluster}, not {}", args.cluster));
    }
    if !metaboss_installed().await {
        fail("the pinned Metaboss is not installed: bash scripts/install-metaboss.sh");
    }
    let dir = repo().join(".tools").join(&cluster);

    // Each sample as mainnet has it now: the shape must still be the one the stand-ins replace.
    let mainnet_url = rpc_url("mainnet-beta");
    let mainnet = Rpc::new(&mainnet_url);
    if cluster_of(&mainnet, &mainnet_url).await? != "mainnet-beta" {
        fail("MAINNET_RPC_URL does not serve mainnet-beta");
    }
    let sample_mints: Vec<String> = shapes
        .iter()
        .filter_map(|shape| sample_mint(shape))
        .map(str::to_string)
        .collect();
    let mut samples: IndexMap<String, Row> = IndexMap::new();
    for (shape, row) in shapes
        .iter()
        .zip(read_nfts(&mainnet, &sample_mints, ReadOptions::default()).await?)
    {
        let Some(md) = row
            .metadata
            .as_ref()
            .filter(|_| row.mint_account.is_some_and(|mint| mint.supply == 1))
        else {
            fail(format!(
                "{shape}: sample {} is no longer a live NFT on mainnet; pick another",
                row.mint
            ))
        };
        if md.update_authority != MAINNET_AUTHORITY {
            fail(format!(
                "{shape}: sample {} answers to {}",
                row.mint, md.update_authority
            ));
        }
        samples.insert(shape.clone(), row);
    }
    let sample = |shape: &str| samples[shape].metadata.as_ref().expect("a live sample");

    let authority = key(&dir, "update-authority").await?;
    let team = key(&dir, "team").await?;
    let holder = key(&dir, "holder").await?;
    // mainnet creator -> the key standing in for it; the update authority stands in for itself.
    let mut stand_ins: IndexMap<String, Key> = IndexMap::new();
    for row in samples.values() {
        for c in row
            .metadata
            .iter()
            .flat_map(|md| md.creators.iter().flatten())
        {
            if c.address != MAINNET_AUTHORITY && !stand_ins.contains_key(&c.address) {
                stand_ins.insert(
                    c.address.clone(),
                    key(&dir, &format!("creator-{}", c.address)).await?,
                );
            }
        }
    }
    let stand_in_of = |address: &str| {
        if address == MAINNET_AUTHORITY {
            Some(&authority)
        } else {
            stand_ins.get(address)
        }
    };
    let mut stand_in_addresses: HashMap<String, String> =
        HashMap::from([(MAINNET_AUTHORITY.to_string(), authority.address.clone())]);
    stand_in_addresses.extend(
        stand_ins
            .iter()
            .map(|(mainnet, k)| (mainnet.clone(), k.address.clone())),
    );
    let data_of = |r: &Fixture| {
        fixture_data(
            sample_mint(&r.shape).expect("a sample"),
            sample(&r.shape),
            r.n,
            &r.mint,
            &stand_in_addresses,
        )
    };

    // Record every fixture, mint keypair included, before anything is sent. Each stands in for a
    // manifest mint no other fixture has, so there must be a free one for each fixture still
    // without one, made now or recorded by an earlier run, before anything is minted.
    let records_file = dir.join("fixtures.json");
    let mut records: Vec<Fixture> = read_json(&records_file)?.unwrap_or_default();
    let used: HashSet<String> = records.iter().filter_map(|r| r.key.clone()).collect();
    let manifest = set_of(MANIFEST, Kind::Json).manifest;
    let free: Vec<String> = read_manifest(&manifest, &manifests_dir())?
        .keys()
        .map(|pathname| basename(pathname, ".json"))
        .filter(|key| !used.contains(key))
        .collect();
    let new = shapes
        .iter()
        .map(|shape| {
            (1..=count)
                .filter(|&n| !records.iter().any(|r| &r.shape == shape && r.n == n))
                .count()
        })
        .sum::<usize>();
    let keyless = records
        .iter()
        .filter(|r| shapes.contains(&r.shape) && r.key.is_none())
        .count();
    let needed = new + keyless;
    if free.len() < needed {
        fail(format!(
            "manifests/{manifest} has {} mints no fixture stands in for, and {needed} fixtures need one",
            free.len()
        ));
    }
    let mut free_keys = free.into_iter();
    for r in records
        .iter_mut()
        .filter(|r| shapes.contains(&r.shape) && r.key.is_none())
    {
        r.key = free_keys.next();
    }
    for shape in &shapes {
        for n in 1..=count {
            if records.iter().any(|r| &r.shape == shape && r.n == n) {
                continue;
            }
            let (role, owner) = if n <= TEAM_FIXTURES {
                ("team", &team)
            } else {
                ("holder", &holder)
            };
            let mint = new_keypair(&mint_file(&dir, shape, n)).await?;
            let data = fixture_data(
                sample_mint(shape).expect("a sample"),
                sample(shape),
                n,
                &mint,
                &stand_in_addresses,
            )?;
            records.push(Fixture {
                shape: shape.clone(),
                n,
                mint,
                name: Some(data.name),
                uri: Some(data.uri),
                key: free_keys.next(),
                role: role.to_string(),
                owner: owner.address.clone(),
            });
            records.sort_by_key(|r| {
                (
                    SAMPLES
                        .iter()
                        .position(|(s, _)| *s == r.shape)
                        .map_or(-1, |i| i as i64),
                    r.n,
                )
            });
            write_json(&records_file, &records)?;
        }
    }
    for r in records
        .iter_mut()
        .filter(|r| shapes.contains(&r.shape) && r.uri.as_deref().is_none_or(str::is_empty))
    {
        let data = data_of(r)?;
        (r.name, r.uri) = (Some(data.name), Some(data.uri));
    }
    write_json(&records_file, &records)?;
    let wanted: Vec<Fixture> = records
        .into_iter()
        .filter(|r| shapes.contains(&r.shape))
        .collect();
    let mints: Vec<String> = wanted.iter().map(|r| r.mint.clone()).collect();

    let rows = read_nfts(&rpc, &mints, ReadOptions::default()).await?;
    let to_mint: Vec<&Fixture> = wanted
        .iter()
        .zip(&rows)
        .filter(|(_, row)| row.mint_account.is_none())
        .map(|(r, _)| r)
        .collect();
    let mut payees: Vec<&Key> = Vec::new();
    for k in stand_ins.values() {
        if k.address != authority.address && !payees.iter().any(|p| p.address == k.address) {
            payees.push(k);
        }
    }
    payees.push(&holder);
    let start_balance = balance(&rpc, &authority.address).await?;
    let mut top_ups = Vec::new();
    for k in &payees {
        top_ups.push(if balance(&rpc, &k.address).await? < TOP_UP / 2 {
            TOP_UP
        } else {
            0
        });
    }
    let need = to_mint.len() as u64 * PER_FIXTURE + top_ups.iter().sum::<u64>();
    if start_balance < need {
        if cluster == "localnet" {
            airdrop(&rpc, &authority.address, need - start_balance + LAMPORTS).await?;
        } else {
            fail(format!(
                "{} holds {} SOL; {} fixtures and the top-ups need about {}. Send it devnet SOL (https://faucet.solana.com) and run this again.",
                authority.address,
                sol(start_balance as f64),
                to_mint.len(),
                sol(need as f64)
            ));
        }
    }
    let before = balance(&rpc, &authority.address).await?;
    for (k, &top_up) in payees.iter().zip(&top_ups) {
        if top_up > 0 {
            let amount = sol(top_up as f64);
            let file = authority.file.display().to_string();
            let transfer = [
                "transfer",
                "--from",
                &file,
                "--fee-payer",
                &file,
                "--allow-unfunded-recipient",
                "--commitment",
                "confirmed",
                &k.address,
                &amount,
            ];
            solana(&transfer, &url, &authority).await?;
            println!("  sent {amount} SOL to {} {}", k.name, k.address);
        }
    }

    let failures: RefCell<Vec<String>> = RefCell::default();
    if !to_mint.is_empty() {
        println!("minting {} fixtures on {cluster}", to_mint.len());
    }
    let (to_mint_ref, failures_ref, dir_ref, url_ref, authority_ref, data_of_ref) =
        (&to_mint, &failures, &dir, &url, &authority, &data_of);
    let sample_ref = &sample;
    try_pool(to_mint.len(), CONCURRENCY, |i| async move {
        let r = to_mint_ref[i];
        let data_file = dir_ref
            .join("nft-data")
            .join(format!("{}-{}.json", r.shape, r.n));
        write_json(&data_file, &data_of_ref(r)?)?;
        let mut args = vec![
            "mint".to_string(),
            "one".to_string(),
            "-r".to_string(),
            url_ref.clone(),
            "-k".to_string(),
            authority_ref.file.display().to_string(),
            "-d".to_string(),
            data_file.display().to_string(),
            "-R".to_string(),
            r.owner.clone(),
            "--mint-path".to_string(),
            mint_file(dir_ref, &r.shape, r.n).display().to_string(),
        ];
        // The data file has no primary-sale flag: Metaboss sets it only when told to.
        if sample_ref(&r.shape).primary_sale_happened {
            args.push("--primary-sale-happened".to_string());
        }
        let result = run_redacted(metaboss(), &args, url_ref, RunOptions::default()).await?;
        static MINTED: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r#"Mint account: "?([1-9A-HJ-NP-Za-km-z]{32,44})"#).unwrap()
        });
        let minted = MINTED.captures(&result.out).map(|c| c[1].to_string());
        if result.code == Some(0) && minted.as_deref() == Some(r.mint.as_str()) {
            println!("  minted {} #{} {}", r.shape, r.n, r.mint);
        } else {
            let failure = format!(
                "{} #{} {}: metaboss mint one exited {}\n{}",
                r.shape,
                r.n,
                r.mint,
                exit_code(&result),
                indent(&result.out)
            );
            failures_ref.borrow_mut().push(failure);
        }
        Ok(())
    })
    .await?;

    // The stand-ins sign for the creators verified on mainnet.
    let rows = read_nfts(&rpc, &mints, ReadOptions::default()).await?;
    let mut to_sign: Vec<(&Fixture, &Key)> = Vec::new();
    for (r, row) in wanted.iter().zip(&rows) {
        let Some(md) = &row.metadata else { continue };
        for (j, c) in sample(&r.shape).creators.iter().flatten().enumerate() {
            let signed = md
                .creators
                .as_ref()
                .and_then(|creators| creators.get(j))
                .is_some_and(|creator| creator.verified);
            if c.verified && !signed {
                to_sign.push((
                    r,
                    stand_in_of(&c.address).context("a stand-in for every creator")?,
                ));
            }
        }
    }
    if !to_sign.is_empty() {
        println!(
            "signing {} fixtures as their stand-in creators",
            to_sign.len()
        );
    }
    let to_sign_ref = &to_sign;
    try_pool(to_sign.len(), CONCURRENCY, |i| async move {
        let (r, signer) = to_sign_ref[i];
        let file = signer.file.display().to_string();
        let args = ["sign", "one", "-r", url_ref, "-k", &file, "-a", &r.mint];
        let result = run_redacted(metaboss(), &args, url_ref, RunOptions::default()).await?;
        if result.code == Some(0) {
            println!("  signed {} #{} as {}", r.shape, r.n, signer.name);
        } else {
            let failure = format!(
                "{} #{} {}: metaboss sign one exited {}\n{}",
                r.shape,
                r.n,
                r.mint,
                exit_code(&result),
                indent(&result.out)
            );
            failures_ref.borrow_mut().push(failure);
        }
        Ok(())
    })
    .await?;

    // Check every fixture against its sample, and write the maps the planner reads.
    let rows = read_nfts(&rpc, &mints, ReadOptions::default()).await?;
    let held_by_team = mints_held_by(&rpc, &team.address).await?;
    let held_by_holder = mints_held_by(&rpc, &holder.address).await?;
    let mut failures = failures.into_inner();
    for shape in &shapes {
        let mine: Vec<(&Fixture, &Row)> = wanted
            .iter()
            .zip(&rows)
            .filter(|(r, _)| &r.shape == shape)
            .collect();
        let (mut ready, mut burned, mut original, mut new, mut other) = (0, 0, 0, 0, 0);
        for (r, row) in &mine {
            let data = data_of(r)?;
            let label = format!("{shape} #{} {}", r.n, r.mint);
            let Some(mint) = row.mint_account else {
                failures.push(format!("{label}: not minted"));
                continue;
            };
            if mint.supply == 0 {
                burned += 1;
                continue;
            }
            let Some(md) = &row.metadata else {
                failures.push(format!("{label}: no metadata account"));
                continue;
            };
            let mut wrong = mismatches(
                md,
                &fixture_expected(sample(shape), &data, &authority.address),
            );
            let held = if r.role == "team" {
                &held_by_team
            } else {
                &held_by_holder
            };
            if !held.contains(&r.mint) {
                wrong.push(format!("not held by the {} key {}", r.role, r.owner));
            }
            if wrong.is_empty() {
                ready += 1;
            } else {
                failures.push(format!("{label}:\n{}", indent(&wrong.join("\n"))));
            }
            let at_origin = format!(
                "{ORIGIN}/{MANIFEST}/json/{}.json",
                r.key.as_deref().unwrap_or("undefined")
            );
            if Some(&md.uri) == r.uri.as_ref() {
                original += 1;
            } else if md.uri == at_origin {
                new += 1;
            } else {
                other += 1;
            }
        }
        let map: IndexMap<String, String> = mine
            .iter()
            .map(|(r, _)| {
                (
                    r.key.clone().unwrap_or_else(|| "undefined".to_string()),
                    r.mint.clone(),
                )
            })
            .collect();
        write_json(&dir.join(format!("{shape}.map.json")), &map)?;
        println!(
            "{shape}: {} fixtures, {ready} ready, {burned} burned; URIs {original} original, {new} at {ORIGIN}, {other} other",
            mine.len()
        );
    }
    let spent = before as f64 - balance(&rpc, &authority.address).await? as f64;
    if !to_mint.is_empty() {
        println!(
            "the update authority spent {} SOL, {} per fixture minted",
            sol(spent),
            sol(spent / to_mint.len() as f64)
        );
    }
    println!(
        "\nupdate authority {}; plan a collection's run with",
        authority.address
    );
    let place = display_path(&dir);
    for shape in &shapes {
        println!(
            "  cargo uris {MANIFEST} --cluster {cluster} --authority {} --map {place}/{shape}.map.json --out runs/{cluster}/{shape}",
            authority.address
        );
    }
    if samples
        .get("piggy-girl-gang")
        .and_then(|row| row.metadata.as_ref())
        .is_some_and(|md| md.token_standard.is_none())
    {
        println!(
            "note: Piggy Girl Gang's mainnet accounts have no master edition and no token standard, which a fixture cannot copy; cargo localnet loads copies of real ones"
        );
    }
    if !failures.is_empty() {
        eprintln!("\n{} problems:\n{}", failures.len(), failures.join("\n"));
        return Ok(1);
    }
    Ok(0)
}

fn sample_mint(shape: &str) -> Option<&'static str> {
    SAMPLES
        .iter()
        .find(|(s, _)| *s == shape)
        .map(|(_, mint)| *mint)
}

/// A key in .tools/<cluster>/keys/, made if missing.
async fn key(dir: &Path, name: &str) -> Result<Key> {
    let file = dir.join("keys").join(format!("{name}-keypair.json"));
    let address = new_keypair(&file).await?;
    Ok(Key {
        name: name.to_string(),
        file,
        address,
    })
}

fn mint_file(dir: &Path, shape: &str, n: u32) -> PathBuf {
    dir.join("mints").join(format!("{shape}-{n}-keypair.json"))
}

async fn balance(rpc: &Rpc, address: &str) -> Result<u64> {
    let result = rpc
        .call(
            "getBalance",
            json!([address, { "commitment": "confirmed" }]),
        )
        .await?;
    result["value"].as_u64().context("getBalance: no value")
}

async fn airdrop(rpc: &Rpc, address: &str, lamports: u64) -> Result<()> {
    let signature = rpc
        .call(
            "requestAirdrop",
            json!([address, lamports, { "commitment": "confirmed" }]),
        )
        .await?;
    for _ in 0..60 {
        let result = rpc
            .call("getSignatureStatuses", json!([[signature]]))
            .await?;
        let status = &result["value"][0];
        if !status["err"].is_null() {
            bail!("airdrop failed: {}", status["err"]);
        }
        if matches!(
            status["confirmationStatus"].as_str(),
            Some("confirmed" | "finalized")
        ) {
            return Ok(());
        }
        sleep_ms(500.0).await;
    }
    bail!("airdrop not confirmed after 30 s")
}

/// Runs the Solana CLI against this cluster as the update authority.
async fn solana(args: &[&str], url: &str, authority: &Key) -> Result<String> {
    let file = authority.file.display().to_string();
    let all: Vec<&str> = args
        .iter()
        .copied()
        .chain(["-u", url, "-k", &file])
        .collect();
    let result = run_redacted("solana", &all, url, RunOptions::default()).await?;
    if result.code != Some(0) {
        bail!(
            "solana {} exited {}:\n{}",
            args[0],
            exit_code(&result),
            indent(&result.out)
        );
    }
    Ok(result.out)
}
