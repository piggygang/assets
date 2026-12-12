//! Uploads a collection's files to the Blob store behind assets.piggygang.net (PIG-190).
//!
//!   cargo upload <slug> --from <dir> [--only images|json|collection] [--dry-run] [--limit <n>] [--concurrency <n>]
//!
//! <dir> mirrors the store: <dir>/<slug>/images/, <dir>/<slug>/json/ and <dir>/collections/<slug>.json,
//! which is also the layout of the PIG-217 backup. Each file goes to the same path in the store,
//! with the cache lifetime of its kind (MAX_AGE_* in store.rs).
//!
//! A file is skipped when manifests/ already records its sha256 and the store holds a file of that
//! size at its path; everything else is uploaded, replacing what differs. The manifests are saved
//! as uploads land and on Ctrl-C, so a run that stops part-way continues where it left off.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::LazyLock;
use std::sync::atomic::Ordering;
use std::time::Instant;

use anyhow::{Context, Result};
use bytes::Bytes;
use indexmap::IndexMap;
use regex::Regex;

use crate::blob::{Blob, with_retry};
use crate::store::{
    Action, Kind, LocalFile, Manifest, Set, collection_slugs, in_set, local_files, manifests_dir,
    plan, read_manifest, read_vercel_config, served_store, set_of, write_manifest,
};
use crate::util::{
    fail, pool, resolve, sha256_hex, stop_on_ctrl_c, to_fixed, try_pool, whole_number,
};

const USAGE: &str = "usage: cargo upload <slug> --from <dir> [--only images|json|collection] [--dry-run] [--limit <n>] [--concurrency <n>]";

#[derive(clap::Args)]
pub struct Args {
    /// The collection: a folder vercel.json serves.
    slug: Vec<String>,
    /// The folder that mirrors the store.
    #[arg(long)]
    from: Option<String>,
    /// images, json or collection; give it more than once for more.
    #[arg(long)]
    only: Vec<String>,
    #[arg(long)]
    dry_run: bool,
    #[arg(long)]
    limit: Option<String>,
    #[arg(long, default_value = "8")]
    concurrency: String,
}

pub async fn run(args: Args) -> Result<i32> {
    let store = served_store(&read_vercel_config()?)?;
    let slugs = collection_slugs(&store);
    let (Some(from), [slug]) = (
        args.from.as_deref().filter(|f| !f.is_empty()),
        args.slug.as_slice(),
    ) else {
        fail(USAGE)
    };
    if !slugs.contains(slug) {
        fail(format!(
            "{slug}: vercel.json does not serve this folder (it serves {}); add it to the rewrite first",
            slugs.join(", ")
        ));
    }
    let kinds = kinds_of(&args.only);
    let concurrency = whole_number(&args.concurrency)
        .filter(|n| (1..=64).contains(n))
        .unwrap_or_else(|| fail("--concurrency: a whole number from 1 to 64"))
        as usize;
    let limit = match args.limit.as_deref().map(str::trim) {
        None | Some("Infinity" | "+Infinity") => usize::MAX,
        Some(limit) => whole_number(limit)
            .filter(|n| *n > 0)
            .unwrap_or_else(|| fail("--limit: a whole number above 0"))
            as usize,
    };
    let root = resolve(Path::new(from));

    // The token says which store it writes to; refuse one for another store before anything is written.
    let token = std::env::var("BLOB_READ_WRITE_TOKEN")
        .ok()
        .filter(|token| !token.is_empty());
    if token.is_none() && !args.dry_run {
        fail(
            "BLOB_READ_WRITE_TOKEN is not set: copy .env.example to .env.local and paste the store's token",
        );
    }
    static TOKEN_STORE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^vercel_blob_rw_([A-Za-z0-9]+)_").unwrap());
    if let Some(token_store) = token
        .as_deref()
        .and_then(|token| TOKEN_STORE.captures(token))
        .map(|c| c[1].to_string())
        && token_store.to_lowercase() != store.store_id
    {
        fail(format!(
            "BLOB_READ_WRITE_TOKEN is for store {token_store}, but vercel.json serves {}",
            store.store_id
        ));
    }

    let sets: Vec<Set> = kinds.iter().map(|&kind| set_of(slug, kind)).collect();
    let mut files = local_files(&root, slug, &kinds)?;
    if files.is_empty() {
        let names: Vec<&str> = kinds.iter().map(|kind| kind.name()).collect();
        fail(format!(
            "nothing to upload: no {} for {slug} under {}",
            names.join(", "),
            root.display()
        ));
    }
    let hashed: RefCell<Vec<(String, u64)>> = RefCell::new(vec![(String::new(), 0); files.len()]);
    let (files_ref, hashed_ref) = (&files, &hashed);
    try_pool(files.len(), 16, |i| async move {
        let local = &files_ref[i].local;
        let bytes = tokio::fs::read(local)
            .await
            .with_context(|| format!("reading {}", local.display()))?;
        hashed_ref.borrow_mut()[i] = (sha256_hex(&bytes), bytes.len() as u64);
        Ok(())
    })
    .await?;
    for (file, (sha256, size)) in files.iter_mut().zip(hashed.into_inner()) {
        file.sha256 = sha256;
        file.size = size;
    }

    let mut manifests: IndexMap<String, Manifest> = IndexMap::new();
    for set in &sets {
        manifests.insert(
            set.manifest.clone(),
            read_manifest(&set.manifest, &manifests_dir())?,
        );
    }

    // What the store already holds in these sets. Without a token (a dry run) the manifests alone decide.
    let blob = token.as_deref().map(Blob::new);
    let mut stored: Option<HashMap<String, u64>> = None;
    if let Some(blob) = &blob {
        let mut held = HashMap::new();
        for set in &sets {
            let prefix = &set.prefix();
            let mut cursor: Option<String> = None;
            loop {
                let after = cursor.as_deref();
                let page = with_retry(move || blob.list(prefix, after)).await?;
                for listed in page
                    .blobs
                    .into_iter()
                    .filter(|listed| in_set(set, &listed.pathname))
                {
                    held.insert(listed.pathname, listed.size);
                }
                cursor = page
                    .cursor
                    .filter(|cursor| page.has_more && !cursor.is_empty());
                if cursor.is_none() {
                    break;
                }
            }
        }
        stored = Some(held);
    }

    let mut actions: Vec<(&LocalFile, Action)> = Vec::new();
    for set in &sets {
        let in_kind: Vec<&LocalFile> = files.iter().filter(|file| file.kind == set.kind).collect();
        let planned = plan(&in_kind, &manifests[&set.manifest], stored.as_ref());
        actions.extend(in_kind.into_iter().zip(planned));
    }
    let count = |action: Action| actions.iter().filter(|(_, a)| *a == action).count();
    let pending: Vec<&LocalFile> = actions
        .iter()
        .filter(|(_, a)| *a != Action::Skip)
        .map(|(file, _)| *file)
        .collect();
    let to_send: Vec<&LocalFile> = pending.iter().take(limit).copied().collect();
    let local_paths: HashSet<&str> = files.iter().map(|file| file.pathname.as_str()).collect();

    println!("{slug}: {} files under {}", files.len(), root.display());
    match &stored {
        Some(_) => println!(
            "  {} already uploaded, {} new, {} to replace",
            count(Action::Skip),
            count(Action::New),
            count(Action::Replace)
        ),
        None => println!(
            "  {} recorded in the manifests, {} to upload (no token, so the store was not listed)",
            count(Action::Skip),
            count(Action::Upload)
        ),
    }
    if let Some(stored) = &stored {
        let only_stored = stored
            .keys()
            .filter(|pathname| !local_paths.contains(pathname.as_str()))
            .count();
        if only_stored > 0 {
            println!(
                "  {only_stored} files in the store are not under --from; they stay as they are"
            );
        }
        let lost: Vec<&String> = sets
            .iter()
            .flat_map(|set| {
                manifests[&set.manifest].keys().filter(|pathname| {
                    in_set(set, pathname)
                        && !stored.contains_key(*pathname)
                        && !local_paths.contains(pathname.as_str())
                })
            })
            .collect();
        if let Some(first) = lost.first() {
            println!(
                "  {} files in the manifests are missing from the store and from --from, e.g. {first}",
                lost.len()
            );
        }
    }
    let size: u64 = to_send.iter().map(|file| file.size).sum();
    let limited = if to_send.len() < pending.len() {
        format!(" (--limit {limit})")
    } else {
        String::new()
    };
    println!("  {} to send{limited}, {}", to_send.len(), mb(size));
    let Some(blob) = blob.filter(|_| !args.dry_run && !to_send.is_empty()) else {
        return Ok(0);
    };

    let stopping = stop_on_ctrl_c(
        "\nstopping: finishing the uploads in flight, then saving the manifests (Ctrl-C again quits at once)",
    );
    let manifests = RefCell::new(manifests);
    let dirty: RefCell<BTreeSet<String>> = RefCell::default();
    let saved: RefCell<BTreeSet<String>> = RefCell::default();
    let last_save = Cell::new(Instant::now());
    // A manifest stays dirty until it is written, so one that failed to save is tried again.
    let save = || -> Result<()> {
        let names: Vec<String> = dirty.borrow().iter().cloned().collect();
        for name in names {
            write_manifest(&name, &manifests.borrow()[&name], &manifests_dir())?;
            dirty.borrow_mut().remove(&name);
            saved.borrow_mut().insert(name);
        }
        last_save.set(Instant::now());
        Ok(())
    };

    let failures: RefCell<Vec<String>> = RefCell::default();
    let save_error: RefCell<Option<anyhow::Error>> = RefCell::default();
    let done = Cell::new(0);
    let sent = Cell::new(0u64);
    let started = Instant::now();
    let total = to_send.len();
    let (blob, store, to_send, stopping) = (&blob, &store, &to_send, &stopping);
    let (
        manifests_ref,
        dirty_ref,
        failures_ref,
        save,
        save_error_ref,
        done_ref,
        sent_ref,
        last_save_ref,
    ) = (
        &manifests,
        &dirty,
        &failures,
        &save,
        &save_error,
        &done,
        &sent,
        &last_save,
    );
    pool(
        total,
        concurrency,
        || stopping.load(Ordering::SeqCst) || save_error_ref.borrow().is_some(),
        |i| async move {
            let file = to_send[i];
            let set = set_of(slug, file.kind);
            match send(blob, store, file, &set).await {
                Ok(length) => {
                    manifests_ref
                        .borrow_mut()
                        .get_mut(&set.manifest)
                        .expect("a manifest per set")
                        .insert(file.pathname.clone(), file.sha256.clone());
                    dirty_ref.borrow_mut().insert(set.manifest.clone());
                    sent_ref.set(sent_ref.get() + length);
                }
                Err((error, fatal)) => {
                    failures_ref
                        .borrow_mut()
                        .push(format!("{}: {error}", file.pathname));
                    if fatal {
                        stopping.store(true, Ordering::SeqCst);
                    }
                }
            }
            done_ref.set(done_ref.get() + 1);
            if last_save_ref.get().elapsed().as_millis() > 10_000
                && let Err(err) = save()
            {
                save_error_ref.borrow_mut().get_or_insert(err);
            }
            let done = done_ref.get();
            if done % 250 == 0 || done == total {
                let seconds = started.elapsed().as_secs_f64();
                println!(
                    "  {done}/{total}, {} in {} s, {} failed",
                    mb(sent_ref.get()),
                    seconds.round(),
                    failures_ref.borrow().len()
                );
            }
        },
    )
    .await;
    // Every upload that landed goes into its manifest, even after a save failed part-way: the
    // store holds those files now.
    let saved_last = save();
    if let Some(err) = save_error.into_inner() {
        return Err(err);
    }
    saved_last?;

    let stopped = stopping.load(Ordering::SeqCst);
    let failures = failures.into_inner();
    let names: Vec<String> = saved
        .borrow()
        .iter()
        .map(|name| format!("manifests/{name}"))
        .collect();
    println!(
        "{slug}: uploaded {} of {total}{}; {}",
        done.get() - failures.len(),
        if stopped { " (stopped early)" } else { "" },
        if names.is_empty() {
            "no manifest changed".to_string()
        } else {
            format!("saved {}", names.join(", "))
        },
    );
    for failure in failures.iter().take(20) {
        println!("  failed {failure}");
    }
    if failures.len() > 20 {
        println!("  … and {} more", failures.len() - 20);
    }
    Ok(if !failures.is_empty() {
        1
    } else if stopped {
        130
    } else {
        0
    })
}

/// The kinds --only names, or all of them.
fn kinds_of(only: &[String]) -> Vec<Kind> {
    if only.is_empty() {
        return Kind::ALL.to_vec();
    }
    only.iter()
        .map(|name| {
            Kind::parse(name).unwrap_or_else(|| {
                fail(format!("--only {name}: expected one of {}", Kind::names()))
            })
        })
        .collect()
}

/// Uploads one file; returns its length, or why it failed and whether that stops the run.
async fn send(
    blob: &Blob,
    store: &crate::store::Store,
    file: &LocalFile,
    set: &Set,
) -> Result<u64, (String, bool)> {
    let bytes = tokio::fs::read(&file.local)
        .await
        .map_err(|err| (err.to_string(), false))?;
    if sha256_hex(&bytes) != file.sha256 {
        return Err(("the file changed on disk during the run".to_string(), false));
    }
    let length = bytes.len() as u64;
    let bytes = Bytes::from(bytes);
    let put = with_retry(|| {
        blob.put(
            &file.pathname,
            bytes.clone(),
            file.content_type,
            set.max_age,
        )
    })
    .await
    .map_err(|err| (err.to_string(), false))?;
    let Ok(url) = reqwest::Url::parse(&put.url) else {
        return Err(("Invalid URL".to_string(), false));
    };
    let host = match (url.host_str(), url.port()) {
        (Some(host), Some(port)) => format!("{host}:{port}"),
        (Some(host), None) => host.to_string(),
        (None, _) => String::new(),
    };
    if host != store.host || put.pathname != file.pathname {
        return Err((
            format!(
                "stored as {}, expected https://{}/{}",
                put.url, store.host, file.pathname
            ),
            true,
        ));
    }
    Ok(length)
}

fn mb(bytes: u64) -> String {
    format!("{} MB", to_fixed(bytes as f64 / 1e6, 1))
}
