//! Reads a collection's files back through assets.piggygang.net and checks each one against
//! manifests/ (PIG-190).
//!
//!   cargo verify <slug> [--only images|json|collection] [--sample <n>] [--origin <url>] [--concurrency <n>]
//!
//! For every file the manifests list (or a random --sample of n per set), checks HTTP 200, the
//! sha256, the content type, cache-control `public, max-age=<its kind's lifetime>` and
//! Access-Control-Allow-Origin: *. Without --only it checks the whole collection, so the manifests
//! must list both its images and its JSON. A file replaced within the last day can fail the sha256
//! check while the domain's CDN still holds the old copy: purge the assets project's CDN cache, or
//! wait out the day.

use std::cell::{Cell, RefCell};

use anyhow::Result;
use reqwest::header::HeaderMap;

use crate::store::{
    Kind, ORIGIN, Set, collection_slugs, content_type_of, in_set, manifests_dir, read_manifest,
    read_vercel_config, served_store, set_of,
};
use crate::util::{
    fail, http_client, network_error, pool, sample, sha256_hex, sleep_ms, whole_number,
};

const USAGE: &str = "usage: cargo verify <slug> [--only images|json|collection] [--sample <n>] [--origin <url>] [--concurrency <n>]";

#[derive(clap::Args)]
pub struct Args {
    /// The collection: a folder vercel.json serves.
    slug: Vec<String>,
    /// images, json or collection; give it more than once for more.
    #[arg(long)]
    only: Vec<String>,
    #[arg(long)]
    sample: Option<String>,
    #[arg(long, default_value = ORIGIN)]
    origin: String,
    #[arg(long, default_value = "16")]
    concurrency: String,
}

struct Entry {
    set: Set,
    pathname: String,
    hash: String,
}

pub async fn run(args: Args) -> Result<i32> {
    let slugs = collection_slugs(&served_store(&read_vercel_config()?)?);
    let [slug] = args.slug.as_slice() else {
        fail(USAGE)
    };
    if !slugs.contains(slug) {
        fail(format!(
            "{slug}: vercel.json does not serve this folder (it serves {})",
            slugs.join(", ")
        ));
    }
    let kinds: Vec<Kind> = if args.only.is_empty() {
        Kind::ALL.to_vec()
    } else {
        args.only
            .iter()
            .map(|name| {
                Kind::parse(name).unwrap_or_else(|| {
                    fail(format!("--only {name}: expected one of {}", Kind::names()))
                })
            })
            .collect()
    };
    let size = args.sample.as_deref().map(|n| {
        whole_number(n)
            .filter(|n| *n > 0)
            .unwrap_or_else(|| fail("--sample: a whole number above 0")) as usize
    });
    let concurrency = whole_number(&args.concurrency)
        .filter(|n| (1..=64).contains(n))
        .unwrap_or_else(|| fail("--concurrency: a whole number from 1 to 64"))
        as usize;
    let origin = args.origin.trim_end_matches('/');

    let mut entries = Vec::new();
    for &kind in &kinds {
        let set = set_of(slug, kind);
        let listed: Vec<(String, String)> = read_manifest(&set.manifest, &manifests_dir())?
            .into_iter()
            .filter(|(pathname, _)| in_set(&set, pathname))
            .collect();
        // A full run stands for the collection: the runbook's preflight takes its exit 0 to mean
        // the art and the JSON are both served, so neither may be missing from the manifests.
        if args.only.is_empty() && kind != Kind::Collection && listed.is_empty() {
            fail(format!(
                "manifests/{} lists no files: a full verify needs {slug}'s images and JSON (--only checks fewer)",
                set.manifest
            ));
        }
        entries.extend(
            sample(listed, size)
                .into_iter()
                .map(|(pathname, hash)| Entry {
                    set: set.clone(),
                    pathname,
                    hash,
                }),
        );
    }
    if entries.is_empty() {
        let names: Vec<&str> = kinds.iter().map(|kind| kind.name()).collect();
        fail(format!(
            "nothing to verify: the manifests list no {} for {slug}",
            names.join(", ")
        ));
    }

    let client = http_client();
    let problems: RefCell<Vec<String>> = RefCell::default();
    let done = Cell::new(0);
    let total = entries.len();
    let (client, entries_ref, problems_ref, done_ref) = (&client, &entries, &problems, &done);
    pool(
        total,
        concurrency,
        || false,
        |i| async move {
            let entry = &entries_ref[i];
            let why = check(client, origin, entry).await;
            if !why.is_empty() {
                problems_ref
                    .borrow_mut()
                    .push(format!("{}: {}", entry.pathname, why.join("; ")));
            }
            done_ref.set(done_ref.get() + 1);
            let done = done_ref.get();
            if done % 500 == 0 || done == total {
                println!(
                    "  {done}/{total} read, {} with problems",
                    problems_ref.borrow().len()
                );
            }
        },
    )
    .await;

    let problems = problems.into_inner();
    println!(
        "{slug}: {} of {total} files match the manifests through {origin}",
        total - problems.len()
    );
    for problem in problems.iter().take(20) {
        println!("  {problem}");
    }
    if problems.len() > 20 {
        println!("  … and {} more", problems.len() - 20);
    }
    Ok(if problems.is_empty() { 0 } else { 1 })
}

/// What is wrong with one file as the domain serves it; nothing if all is well.
async fn check(client: &reqwest::Client, origin: &str, entry: &Entry) -> Vec<String> {
    let url = format!("{origin}/{}", entry.pathname);
    let mut attempt = 1;
    let (status, headers, bytes) = loop {
        let read = async {
            let response = client.get(&url).send().await?;
            let (status, headers) = (response.status().as_u16(), response.headers().clone());
            Ok::<_, reqwest::Error>((status, headers, response.bytes().await?))
        };
        match read.await {
            Ok(read) if read.0 < 500 || attempt == 3 => break read,
            Ok(_) => {}
            Err(err) if attempt == 3 => return vec![format!("not read: {}", network_error(err))],
            Err(_) => {}
        }
        sleep_ms(1000.0 * f64::from(attempt)).await;
        attempt += 1;
    };
    if status != 200 {
        return vec![format!("HTTP {status}")];
    }
    let mut why = Vec::new();
    if sha256_hex(&bytes) != entry.hash {
        why.push("sha256 differs from the manifest".to_string());
    }
    let content_type = header(&headers, "content-type").unwrap_or_default();
    if !content_type_of(&entry.set, &entry.pathname)
        .is_some_and(|expected| media_type(&content_type).eq_ignore_ascii_case(expected))
    {
        why.push(format!("content-type {content_type}"));
    }
    let cache_control = header(&headers, "cache-control").unwrap_or_default();
    let expected = format!("public, max-age={}", entry.set.max_age);
    if directives(&cache_control) != directives(&expected) {
        why.push(format!(
            "cache-control \"{cache_control}\", expected \"{expected}\""
        ));
    }
    let cors = header(&headers, "access-control-allow-origin");
    if cors.as_deref() != Some("*") {
        why.push(format!(
            "access-control-allow-origin {}",
            cors.as_deref().unwrap_or("null")
        ));
    }
    why
}

/// A header as fetch's Headers.get gives it: every value joined with ", ", or None.
fn header(headers: &HeaderMap, name: &str) -> Option<String> {
    let values: Vec<String> = headers
        .get_all(name)
        .iter()
        .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
        .collect();
    (!values.is_empty()).then(|| values.join(", "))
}

/// A content type without its parameters: "application/json" of "application/json; charset=utf-8".
fn media_type(content_type: &str) -> &str {
    content_type.split(';').next().unwrap_or_default().trim()
}

/// A cache-control value's directives, lowercase and sorted, so the same policy compares equal
/// however it is written, and one with any other directive, such as no-store, does not.
fn directives(cache_control: &str) -> Vec<String> {
    let mut directives: Vec<String> = cache_control
        .split(',')
        .map(|directive| directive.trim().to_ascii_lowercase())
        .filter(|directive| !directive.is_empty())
        .collect();
    directives.sort();
    directives
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_content_type_must_be_the_media_type_itself() {
        assert_eq!(
            media_type("application/json; charset=utf-8"),
            "application/json"
        );
        assert_eq!(media_type("image/png"), "image/png");
        assert_ne!(media_type("application/jsonp"), "application/json");
    }

    #[test]
    fn cache_control_must_hold_the_policy_and_nothing_that_undoes_it() {
        let expected = directives("public, max-age=86400");
        assert_eq!(directives("public, max-age=86400"), expected);
        assert_eq!(directives("Max-Age=86400,public"), expected);
        assert_ne!(directives("no-store, public, max-age=86400"), expected);
        assert_ne!(directives("public, max-age=86400, max-age=0"), expected);
        assert_ne!(directives("public, max-age=31536000"), expected);
    }
}
