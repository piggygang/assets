//! Starts a local validator for the rehearsal (PIG-204), running mainnet's Token Metadata program
//! with copies of real mainnet NFTs in it, so the update meets the exact accounts it will meet on
//! mainnet. Devnet fixtures cannot stand in for all of them: Piggy Girl Gang's mints have no master
//! edition and no token standard, a shape nothing mints any more.
//!
//!   cargo localnet
//!
//! It reads each NFT in COPIES from mainnet (MAINNET_RPC_URL, else the public RPC; reads only): the
//! mint, the metadata account, and the master edition if there is one. In each metadata account the
//! update authority is swapped for .tools/localnet/keys/update-authority-keypair.json (made if
//! missing), the key the rehearsal signs with; every other byte stays as on mainnet. The accounts go
//! to .tools/localnet/copies/accounts/, with copies.json and a <slug>.map.json per collection for
//! `cargo uris --map`. Then solana-test-validator runs in the foreground on a fresh ledger in
//! .tools/localnet/ledger, cloning Token Metadata from mainnet as it starts; Ctrl-C stops it, and
//! the next start begins afresh. In another terminal: cargo fixtures --cluster localnet, then
//! cargo rehearse --cluster localnet.

use std::io::ErrorKind;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{MAINNET_AUTHORITY, MANIFEST};
use crate::chain::{
    Rpc, SPL_TOKEN, account_data, cluster_of, decode_metadata, decode_mint, edition_address,
    metadata_address, owner_of, rpc_url,
};
use crate::solana::decode_address;
use crate::store::{Kind, manifests_dir, read_manifest, set_of};
use crate::util::{
    basename, fail, http_client, new_keypair, repo, signal_name, signal_process, write_json,
};

// Picked from a read of every live mint on 2026-12-05, to cover each shape of account there is.
const COPIES: [(&str, &[&str]); 3] = [
    // All 4,416 live mints: no master edition, no token standard, 607-byte metadata.
    (
        "piggy-girl-gang",
        &[
            "xHiFdRaANj314ExfXY2YYprWcK9Mn8dYh1GExg5vgB7",
            "yPuZNggF4AzF4NqZaSWTxGrwnUzSNu5ECLkiABNSR7h",
            "yXQHQBfLmjYHiweQbRVmSBfVdq3JKNBU6CTAcpAUsBd",
            "ygnMdUdG5MQ1gLdBAYLdXnER71zrBnMPjj3QTCNnPhM",
            "yqwaJeYWeMwXzULmcws4QTCpCAERZgMX9jfSxZr3BWi",
            "z4dyXmJT3RTg74gLWTHtyeFVamVby4nQQMLs7cbqxpx",
            "zTdtK89VQ9vymB6YvG4EvokhbBQjufL5YwbyTFQwyH5",
            "zeVXzpHbYnQMzacbN3PBk4x6CuT3q5D7Aq7azoZQA6j",
        ],
    ),
    // 7,825 of 7,841 live mints are NonFungible with a master edition; the other 16, whose URIs
    // were on shdw-drive, have a master edition and no token standard (the last two here).
    (
        "piggy-sol-gang",
        &[
            "CVqmUYDPX4FgVjoTCLASdt4Nz3TUgKEV8KCYoxrwcUuv",
            "688ZXQ49k8numws1xGrisSEfKH7vh9afRuUoMBVbCHPT",
            "F8qpvx7aTxxSmTFK6LTDQgoqLKYfqYRCsCxThQgopFm3",
            "AS6Fbvinh98VNCqV2u7TVYqF6Tf4bTfckSUSPzQoP9BD",
            "HBCaEg7sJq6cdSycdRidALoF4YTrCzd7fLVaSpH2Nszq",
        ],
    ),
    // All 1,995 live mints: NonFungible with a master edition.
    (
        "pig-mud",
        &[
            "HM1MP6f13C5NjZHV6WBGgXXPnP9jbu6DyPpKVpCxGuiz",
            "8DPHJiGdXZNMVQdrfcfDub3R18V4YWy8jsWxcECxfxH3",
            "5ZTfVj9JwNPfWP2JDvrWN2mz93vjT2ZstWqnLdYVTnkY",
        ],
    ),
];
pub const LOCAL: &str = "http://127.0.0.1:8899";
// The validator clones Token Metadata over the public RPC: its URL is on the command line.
const PUBLIC_MAINNET: &str = "https://api.mainnet-beta.solana.com";

#[derive(clap::Args)]
pub struct Args {}

/// A copy of a mainnet NFT, as copies.json records it.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MainnetCopy {
    pub slug: String,
    pub mint: String,
    pub metadata: String,
    pub name: String,
    pub token_standard: Option<String>,
    pub master_edition: bool,
    pub bytes: usize,
}

pub async fn run(_args: Args) -> Result<i32> {
    let client = http_client();
    if healthy(&client).await {
        fail(format!(
            "something already answers on {LOCAL}: stop that validator first"
        ));
    }
    let dir = repo().join(".tools").join("localnet");
    let copies = dir.join("copies");
    let authority = new_keypair(&dir.join("keys").join("update-authority-keypair.json")).await?;

    let mainnet_url = rpc_url("mainnet-beta");
    let mainnet = Rpc::new(&mainnet_url);
    if cluster_of(&mainnet, &mainnet_url).await? != "mainnet-beta" {
        fail("MAINNET_RPC_URL does not serve mainnet-beta");
    }
    // Each copy: its collection, mint, metadata account and master edition (if there is one).
    let mut listed: Vec<(&str, &str, String, String)> = Vec::new();
    for (slug, mints) in COPIES {
        for mint in mints {
            listed.push((slug, mint, metadata_address(mint)?, edition_address(mint)?));
        }
    }
    let keys: Vec<&str> = listed
        .iter()
        .flat_map(|(_, mint, metadata, edition)| [*mint, metadata.as_str(), edition.as_str()])
        .collect();
    let mut accounts: Vec<Value> = Vec::new();
    for chunk in keys.chunks(99) {
        let result = mainnet
            .call(
                "getMultipleAccounts",
                json!([chunk, { "encoding": "base64", "commitment": "finalized" }]),
            )
            .await?;
        let value = result["value"]
            .as_array()
            .context("getMultipleAccounts: no value")?;
        // One value per key, or the accounts below would be matched to the wrong addresses.
        if value.len() != chunk.len() {
            bail!(
                "getMultipleAccounts: {} accounts for {} keys",
                value.len(),
                chunk.len()
            );
        }
        accounts.extend(value.iter().cloned());
    }

    remove_dir_all(&copies)?;
    let own: &[&str] = COPIES
        .iter()
        .find(|(slug, _)| *slug == MANIFEST)
        .map_or(&[], |(_, mints)| mints);
    let mut borrowed = read_manifest(&set_of(MANIFEST, Kind::Json).manifest, &manifests_dir())?
        .keys()
        .map(|pathname| basename(pathname, ".json"))
        .filter(|key| !own.contains(&key.as_str()))
        .collect::<Vec<_>>()
        .into_iter()
        .rev();
    let mut maps: IndexMap<&str, IndexMap<String, String>> = IndexMap::new();
    let mut record: Vec<MainnetCopy> = Vec::new();
    for (i, (slug, mint, metadata, edition)) in listed.iter().enumerate() {
        let (mint_account, metadata_account, edition_account) =
            (&accounts[3 * i], &accounts[3 * i + 1], &accounts[3 * i + 2]);
        let mut data = account_data(metadata_account)?;
        let md = match &data {
            Some(bytes) => decode_metadata(bytes)?,
            None => None,
        };
        let supply = account_data(mint_account)?
            .and_then(|bytes| decode_mint(&bytes))
            .map(|m| m.supply);
        let (Some(md), Some(data), true) = (
            md,
            data.as_mut(),
            owner_of(mint_account) == Some(SPL_TOKEN) && supply == Some(1),
        ) else {
            fail(format!(
                "{slug} {mint} is no longer a live NFT on mainnet; pick another"
            ))
        };
        if md.update_authority != MAINNET_AUTHORITY {
            fail(format!("{slug} {mint} answers to {}", md.update_authority));
        }
        data[1..33].copy_from_slice(&decode_address(&authority)?);
        write_account(&copies, mint, mint_account, None)?;
        write_account(&copies, metadata, metadata_account, Some(data))?;
        if !edition_account.is_null() {
            write_account(&copies, edition, edition_account, None)?;
        }
        let key = if *slug == MANIFEST {
            mint.to_string()
        } else {
            borrowed.next().unwrap_or_else(|| "undefined".to_string())
        };
        maps.entry(slug).or_default().insert(key, mint.to_string());
        record.push(MainnetCopy {
            slug: slug.to_string(),
            mint: mint.to_string(),
            metadata: metadata.clone(),
            name: md.name,
            token_standard: md.token_standard,
            master_edition: !edition_account.is_null(),
            bytes: data.len(),
        });
    }
    for (slug, map) in &maps {
        write_json(&copies.join(format!("{slug}.map.json")), map)?;
    }
    write_json(&copies.join("copies.json"), &record)?;
    for (slug, _) in COPIES {
        let mine: Vec<&MainnetCopy> = record.iter().filter(|c| c.slug == slug).collect();
        let mut shapes: IndexMap<String, usize> = IndexMap::new();
        for c in &mine {
            let edition = if c.master_edition {
                "master edition"
            } else {
                "no master edition"
            };
            let shape = format!(
                "{edition}, {}, {} bytes",
                c.token_standard.as_deref().unwrap_or("no token standard"),
                c.bytes
            );
            *shapes.entry(shape).or_insert(0) += 1;
        }
        let shapes: Vec<String> = shapes
            .iter()
            .map(|(shape, n)| format!("{n} {shape}"))
            .collect();
        println!("{slug}: {} copies ({})", mine.len(), shapes.join("; "));
    }

    let ledger = dir.join("ledger");
    remove_dir_all(&ledger)?;
    let accounts_dir = copies.join("accounts");
    // Set up before the validator starts, so nothing that can fail stands between its start and
    // the code that stops it.
    let mut interrupts = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    let mut terminations =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut validator = match tokio::process::Command::new("solana-test-validator")
        .arg("--reset")
        .arg("--quiet")
        .arg("--ledger")
        .arg(&ledger)
        .args([
            "--url",
            PUBLIC_MAINNET,
            "--clone-upgradeable-program",
            crate::chain::TOKEN_METADATA,
            "--account-dir",
        ])
        .arg(&accounts_dir)
        .stdin(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(err) => fail(format!("solana-test-validator: {err}")),
    };
    // Ctrl-C (or a SIGTERM) stops the validator, and this exits when it has stopped.
    let pid = validator
        .id()
        .context("solana-test-validator has no process id")?;
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = interrupts.recv() => {}
                _ = terminations.recv() => {}
            }
            signal_process(pid, libc::SIGINT);
        }
    });

    let mut up = false;
    for _ in 0..=120 {
        if healthy(&client).await {
            up = true;
            break;
        }
        tokio::select! {
            status = validator.wait() => return Ok(stopped(status?)),
            () = tokio::time::sleep(Duration::from_millis(500)) => {}
        }
    }
    if !up {
        signal_process(pid, libc::SIGINT);
        let _ = validator.wait().await;
        fail(format!("solana-test-validator did not come up on {LOCAL}"));
    }
    let local = Rpc::new(LOCAL);
    let metadatas: Vec<&str> = record.iter().map(|c| c.metadata.as_str()).collect();
    let loaded = local
        .call(
            "getMultipleAccounts",
            json!([metadatas, { "encoding": "base64" }]),
        )
        .await;
    // Every copy, one account per address asked for: otherwise stop the validator, whatever went
    // wrong, so the next start finds the port free.
    let all_there = loaded.as_ref().is_ok_and(|result| {
        result["value"].as_array().is_some_and(|value| {
            value.len() == metadatas.len() && !value.iter().any(Value::is_null)
        })
    });
    if !all_there {
        signal_process(pid, libc::SIGINT);
        let _ = validator.wait().await;
        loaded?;
        fail("the validator is up without some of the copies");
    }
    println!(
        "\nlocalnet is up at {LOCAL} with {} copies of mainnet NFTs, update authority {authority}",
        record.len()
    );
    println!(
        "in another terminal: cargo fixtures --cluster localnet, then cargo rehearse --cluster localnet; Ctrl-C here stops it"
    );
    let status = validator.wait().await?;
    Ok(stopped(status))
}

/// Prints how the validator stopped; returns its exit code, 0 for a signal.
fn stopped(status: ExitStatus) -> i32 {
    let how = match (status.signal(), status.code()) {
        (Some(signal), _) => signal_name(signal),
        (None, code) => format!(
            "exit {}",
            code.map_or("null".to_string(), |c| c.to_string())
        ),
    };
    println!("solana-test-validator stopped ({how})");
    status.code().unwrap_or(0)
}

/// Writes an account as solana-test-validator's --account-dir takes it, with `data` in place of
/// its own if given.
fn write_account(copies: &Path, pubkey: &str, account: &Value, data: Option<&[u8]>) -> Result<()> {
    let own = account_data(account)?.unwrap_or_default();
    let data = data.unwrap_or(&own);
    let file = copies.join("accounts").join(format!("{pubkey}.json"));
    write_json(
        &file,
        &json!({
            "pubkey": pubkey,
            "account": {
                "lamports": account["lamports"],
                "data": [BASE64.encode(data), "base64"],
                "owner": account["owner"],
                "executable": false,
                "rentEpoch": 0,
                "space": data.len(),
            },
        }),
    )
}

fn remove_dir_all(dir: &Path) -> Result<()> {
    match std::fs::remove_dir_all(dir) {
        Err(err) if err.kind() != ErrorKind::NotFound => {
            Err(err).with_context(|| format!("removing {}", dir.display()))
        }
        _ => Ok(()),
    }
}

/// Whether a validator answers getHealth with ok at LOCAL.
pub async fn healthy(client: &reqwest::Client) -> bool {
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "getHealth" });
    let Ok(response) = client
        .post(LOCAL)
        .header("content-type", "application/json")
        .body(body.to_string())
        .send()
        .await
    else {
        return false;
    };
    let Ok(bytes) = response.bytes().await else {
        return false;
    };
    serde_json::from_slice::<Value>(&bytes).is_ok_and(|answer| answer["result"] == "ok")
}
