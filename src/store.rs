//! The store's layout and the manifests that record it (PIG-190): which folders the domain serves,
//! where each kind of file lives, how long it may be cached, and what an upload sends.

use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use anyhow::{Context, Result, bail};
use indexmap::IndexMap;
use regex::Regex;
use serde_json::Value;

use crate::util::{repo, write_atomically};

pub const ORIGIN: &str = "https://assets.piggygang.net";

/// How long a CDN or browser may keep a file, in seconds (PIG-184). Art never changes under its
/// key, so it keeps a year; JSON can be rebuilt, so it keeps a day. Set per file at upload: the
/// rewrite passes the store's header through.
pub const MAX_AGE_IMAGES: u64 = 31_536_000;
pub const MAX_AGE_JSON: u64 = 86_400;
pub const MAX_AGE_COLLECTION: u64 = 86_400;

const IMAGE_TYPES: &[(&str, &str)] = &[
    (".png", "image/png"),
    (".jpg", "image/jpeg"),
    (".jpeg", "image/jpeg"),
    (".gif", "image/gif"),
    (".webp", "image/webp"),
];
const JSON_TYPES: &[(&str, &str)] = &[(".json", "application/json")];

/// A file name in the store: a mint, an art id or a plain name such as mud.png. No folders, dot
/// files, spaces or upper-case extensions.
static FILE_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._-]*$").unwrap());

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Images,
    Json,
    Collection,
}

impl Kind {
    pub const ALL: [Kind; 3] = [Kind::Images, Kind::Json, Kind::Collection];

    pub fn name(self) -> &'static str {
        match self {
            Kind::Images => "images",
            Kind::Json => "json",
            Kind::Collection => "collection",
        }
    }

    pub fn parse(name: &str) -> Option<Kind> {
        Kind::ALL.into_iter().find(|kind| kind.name() == name)
    }

    pub fn names() -> String {
        Kind::ALL.map(Kind::name).join(", ")
    }
}

/// Where a set's files live: in a folder, or a set of one file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Place {
    Folder(String),
    File(String),
}

/// One of a collection's file sets: where its files live (the same path locally and in the
/// store), the types it takes, their cache lifetime and its manifest.
#[derive(Clone, Debug)]
pub struct Set {
    pub kind: Kind,
    pub place: Place,
    pub types: &'static [(&'static str, &'static str)],
    pub max_age: u64,
    pub manifest: String,
}

impl Set {
    /// The prefix that lists the set in the store.
    pub fn prefix(&self) -> String {
        match &self.place {
            Place::Folder(folder) => format!("{folder}/"),
            Place::File(file) => file.clone(),
        }
    }
}

/// A collection's file sets.
pub fn set_of(slug: &str, kind: Kind) -> Set {
    match kind {
        Kind::Images => Set {
            kind,
            place: Place::Folder(format!("{slug}/images")),
            types: IMAGE_TYPES,
            max_age: MAX_AGE_IMAGES,
            manifest: format!("{slug}.images.sha256"),
        },
        Kind::Json => Set {
            kind,
            place: Place::Folder(format!("{slug}/json")),
            types: JSON_TYPES,
            max_age: MAX_AGE_JSON,
            manifest: format!("{slug}.json.sha256"),
        },
        Kind::Collection => Set {
            kind,
            place: Place::File(format!("collections/{slug}.json")),
            types: JSON_TYPES,
            max_age: MAX_AGE_COLLECTION,
            manifest: "collections.sha256".to_string(),
        },
    }
}

/// Whether a store path belongs to a set.
pub fn in_set(set: &Set, pathname: &str) -> bool {
    match &set.place {
        Place::File(file) => pathname == file,
        Place::Folder(folder) => pathname
            .strip_prefix(folder.as_str())
            .and_then(|rest| rest.strip_prefix('/'))
            .is_some_and(|name| !name.contains('/')),
    }
}

/// The content type a store path is served with, or None if the set does not take it.
pub fn content_type_of(set: &Set, pathname: &str) -> Option<&'static str> {
    let extension = extname(pathname);
    set.types
        .iter()
        .find(|(ext, _)| *ext == extension)
        .map(|(_, content_type)| *content_type)
}

/// The extension of a path's last part, dot included, as Node's path.extname gives it: "" for
/// none, and for a name whose only dot leads it.
pub fn extname(pathname: &str) -> &str {
    let name = pathname.rsplit('/').next().unwrap_or(pathname);
    match name.rfind('.') {
        Some(at) if at > 0 => &name[at..],
        _ => "",
    }
}

/// The store the rewrite serves and the top-level folders it lets through.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Store {
    pub store_id: String,
    pub host: String,
    pub folders: Vec<String>,
}

pub fn read_vercel_config() -> Result<Value> {
    let file = repo().join("vercel.json");
    let text =
        std::fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?;
    serde_json::from_str(&text).context("vercel.json: not valid JSON")
}

/// The store the rewrite serves and the top-level folders it lets through, from vercel.json, so
/// the tools can never upload somewhere the domain does not serve.
pub fn served_store(config: &Value) -> Result<Store> {
    static SOURCE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^/:prefix\(([a-z0-9-]+(?:\|[a-z0-9-]+)*)\)/:path\*$").unwrap()
    });
    static DESTINATION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^https://([a-z0-9]+)\.public\.blob\.vercel-storage\.com/:prefix/:path\*$")
            .unwrap()
    });
    let field = |rule: &Value, name: &str| {
        rule.get(name)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let rewrites = config
        .get("rewrites")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let rules: Vec<&Value> = rewrites
        .iter()
        .filter(|rule| field(rule, "source").starts_with("/:prefix("))
        .collect();
    let [rule] = rules.as_slice() else {
        bail!("vercel.json: expected exactly one /:prefix(...)/:path* rewrite")
    };
    let (source, destination) = (field(rule, "source"), field(rule, "destination"));
    let (Some(folders), Some(store)) =
        (SOURCE.captures(&source), DESTINATION.captures(&destination))
    else {
        bail!(
            "vercel.json: unexpected rewrite {}",
            serde_json::to_string(rule)?
        );
    };
    let mut unique: Vec<String> = Vec::new();
    for folder in folders[1].split('|') {
        if !unique.iter().any(|f| f == folder) {
            unique.push(folder.to_string());
        }
    }
    Ok(Store {
        store_id: store[1].to_string(),
        host: format!("{}.public.blob.vercel-storage.com", &store[1]),
        folders: unique,
    })
}

/// The collection slugs the domain serves: every served folder except collections/.
pub fn collection_slugs(store: &Store) -> Vec<String> {
    store
        .folders
        .iter()
        .filter(|folder| *folder != "collections")
        .cloned()
        .collect()
}

/// A file to upload: its set, its store path, where it is on disk and its content type; its
/// sha256 and size once read.
#[derive(Clone, Debug)]
pub struct LocalFile {
    pub kind: Kind,
    pub pathname: String,
    pub local: PathBuf,
    pub content_type: &'static str,
    pub sha256: String,
    pub size: u64,
}

/// Lists the files of the given kinds under root, which mirrors the store
/// (root/<slug>/images/…, root/<slug>/json/…, root/collections/<slug>.json).
/// Anything unexpected in those folders is an error rather than something to skip silently.
pub fn local_files(root: &Path, slug: &str, kinds: &[Kind]) -> Result<Vec<LocalFile>> {
    let mut files = Vec::new();
    let mut problems = Vec::new();
    for &kind in kinds {
        let set = set_of(slug, kind);
        let file = |pathname: String, content_type| LocalFile {
            kind,
            local: root.join(&pathname),
            pathname,
            content_type,
            sha256: String::new(),
            size: 0,
        };
        match &set.place {
            Place::File(name) => match std::fs::metadata(root.join(name)) {
                Ok(stat) if stat.is_file() => {
                    files.push(file(
                        name.clone(),
                        content_type_of(&set, name).expect("a collection is JSON"),
                    ));
                }
                Ok(_) => problems.push(format!("{name}: not a file")),
                Err(err) if err.kind() == ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(err)
                        .with_context(|| format!("reading {}", root.join(name).display()));
                }
            },
            Place::Folder(folder) => {
                let mut entries = match std::fs::read_dir(root.join(folder)) {
                    Ok(entries) => entries.collect::<std::io::Result<Vec<_>>>()?,
                    Err(err) if err.kind() == ErrorKind::NotFound => Vec::new(),
                    Err(err) => {
                        return Err(err)
                            .with_context(|| format!("reading {}", root.join(folder).display()));
                    }
                };
                // By name, as Node's readdir lists them, so problems come in the same order.
                entries.sort_by_key(|entry| entry.file_name());
                for entry in entries {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if name == ".DS_Store" {
                        continue;
                    }
                    let pathname = format!("{folder}/{name}");
                    let content_type = content_type_of(&set, &pathname);
                    if !entry.file_type()?.is_file() {
                        problems.push(format!("{pathname}: not a file"));
                    } else if let (true, Some(content_type)) =
                        (FILE_NAME.is_match(&name), content_type)
                    {
                        files.push(file(pathname, content_type));
                    } else {
                        problems.push(format!("{pathname}: unexpected name for {}", kind.name()));
                    }
                }
            }
        }
    }
    if !problems.is_empty() {
        let shown = problems
            .iter()
            .take(20)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n  ");
        let more = if problems.len() > 20 {
            format!("\n  … and {} more", problems.len() - 20)
        } else {
            String::new()
        };
        bail!(
            "unexpected files under {}:\n  {shown}{more}",
            root.display()
        );
    }
    files.sort_by(|a, b| a.pathname.cmp(&b.pathname));
    Ok(files)
}

/// A manifest: store path -> sha256, in the order of its file.
pub type Manifest = IndexMap<String, String>;

pub fn manifests_dir() -> PathBuf {
    repo().join("manifests")
}

/// Manifests are sha256sum's text format, one line per file, sorted by store path: the format of
/// the PIG-217 backup's manifests, so `diff` compares the two and `shasum -a 256 -c` checks a copy.
pub fn parse_manifest(text: &str, name: &str) -> Result<Manifest> {
    static LINE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^([0-9a-f]{64}) {2}(\S+)$").unwrap());
    let mut entries = Manifest::new();
    for (i, line) in text.split('\n').enumerate() {
        if line.is_empty() {
            continue;
        }
        let Some(m) = LINE.captures(line) else {
            bail!("{name}:{}: not a sha256sum line", i + 1)
        };
        if entries.contains_key(&m[2]) {
            bail!("{name}:{}: {} is listed twice", i + 1, &m[2]);
        }
        entries.insert(m[2].to_string(), m[1].to_string());
    }
    Ok(entries)
}

pub fn format_manifest(entries: &Manifest) -> String {
    let mut sorted: Vec<(&String, &String)> = entries.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(b.0));
    sorted
        .into_iter()
        .map(|(pathname, hash)| format!("{hash}  {pathname}\n"))
        .collect()
}

pub fn read_manifest(name: &str, dir: &Path) -> Result<Manifest> {
    match std::fs::read_to_string(dir.join(name)) {
        Ok(text) => parse_manifest(&text, name),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(Manifest::new()),
        Err(err) => Err(err).with_context(|| format!("reading {}", dir.join(name).display())),
    }
}

pub fn write_manifest(name: &str, entries: &Manifest, dir: &Path) -> Result<()> {
    write_atomically(&dir.join(name), format_manifest(entries).as_bytes())
}

/// What an upload does with a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Skip,
    /// A dry run without a token: it would be uploaded.
    Upload,
    New,
    Replace,
}

/// Decides what to upload. A file is skipped only when the manifest already has its sha256 and
/// the store holds a file of the same size at its path; anything else is uploaded, replacing what
/// is there. With stored = None (no token, a dry run) the manifest alone decides.
pub fn plan(
    files: &[&LocalFile],
    manifest: &Manifest,
    stored: Option<&HashMap<String, u64>>,
) -> Vec<Action> {
    files
        .iter()
        .map(|file| {
            let remote = stored.and_then(|stored| stored.get(&file.pathname));
            let recorded = manifest.get(&file.pathname) == Some(&file.sha256);
            match stored {
                _ if recorded && (stored.is_none() || remote == Some(&file.size)) => Action::Skip,
                None => Action::Upload,
                Some(_) if remote.is_some() => Action::Replace,
                Some(_) => Action::New,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(files: &[(&str, &str)]) -> PathBuf {
        let root = std::env::temp_dir().join(format!("assets-test-{}", fastrand::u64(..)));
        for (name, body) in files {
            let file = root.join(name);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, body).unwrap();
        }
        root
    }

    #[test]
    fn vercel_json_serves_the_four_collections_and_collections_from_one_store() {
        let store = served_store(&read_vercel_config().unwrap()).unwrap();
        assert_eq!(store.store_id, "rk2cjjujjgvqwsmy");
        assert_eq!(
            store.host,
            "rk2cjjujjgvqwsmy.public.blob.vercel-storage.com"
        );
        let mut folders = store.folders.clone();
        folders.sort();
        assert_eq!(
            folders,
            [
                "collections",
                "pig-mud",
                "piggy-gang",
                "piggy-girl-gang",
                "piggy-sol-gang"
            ]
        );
        let mut slugs = collection_slugs(&store);
        slugs.sort();
        assert_eq!(
            slugs,
            ["pig-mud", "piggy-gang", "piggy-girl-gang", "piggy-sol-gang"]
        );
    }

    #[test]
    fn vercel_json_adds_cors_and_no_cache_control_lifetimes_come_from_the_store() {
        let config = read_vercel_config().unwrap();
        let keys: Vec<String> = config["headers"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|rule| {
                rule["headers"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|h| h["key"].as_str().unwrap().to_lowercase())
            })
            .collect();
        assert!(keys.contains(&"access-control-allow-origin".to_string()));
        assert!(!keys.contains(&"cache-control".to_string()));
        assert_eq!(config.get("redirects"), None);
    }

    #[test]
    fn served_store_refuses_a_rewrite_it_cannot_read() {
        let error = |config: Value| served_store(&config).unwrap_err().to_string();
        assert!(error(serde_json::json!({ "rewrites": [] })).contains("exactly one"));
        let other = serde_json::json!({ "rewrites": [{ "source": "/:prefix(a|b)/:path*", "destination": "https://cdn.invalid/:prefix/:path*" }] });
        assert!(error(other).contains("unexpected rewrite"));
    }

    #[test]
    fn images_keep_a_year_json_a_day() {
        assert_eq!(MAX_AGE_IMAGES, 365 * 24 * 60 * 60);
        assert_eq!(MAX_AGE_JSON, 24 * 60 * 60);
        assert_eq!(MAX_AGE_COLLECTION, 24 * 60 * 60);
    }

    #[test]
    fn manifests_round_trip_in_sha256sum_format_sorted_by_path() {
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        let entries: Manifest = [
            ("pig-mud/json/B.json".to_string(), b.clone()),
            ("pig-mud/json/A.json".to_string(), a.clone()),
        ]
        .into();
        let text = format_manifest(&entries);
        assert_eq!(
            text,
            format!("{a}  pig-mud/json/A.json\n{b}  pig-mud/json/B.json\n")
        );
        let parsed = parse_manifest(&text, "manifest").unwrap();
        assert_eq!(
            parsed.into_iter().collect::<Vec<_>>(),
            [
                ("pig-mud/json/A.json".to_string(), a),
                ("pig-mud/json/B.json".to_string(), b)
            ]
        );
        assert_eq!(format_manifest(&Manifest::new()), "");
    }

    #[test]
    fn a_manifest_with_a_malformed_or_repeated_line_is_an_error() {
        let a = "a".repeat(64);
        let error = |text: String| parse_manifest(&text, "manifest").unwrap_err().to_string();
        assert!(error(format!("{a} pig-mud/json/A.json\n")).contains("not a sha256sum line"));
        assert!(
            error(format!("{}  pig-mud/json/A.json\n", a.to_uppercase()))
                .contains("not a sha256sum line")
        );
        assert!(
            error(format!(
                "{a}  pig-mud/json/A.json\n{a}  pig-mud/json/A.json\n"
            ))
            .contains("twice")
        );
    }

    #[test]
    fn local_files_maps_a_folder_that_mirrors_the_store() {
        let root = tree(&[
            ("pig-mud/images/mud.png", "png"),
            ("pig-mud/images/.DS_Store", ""),
            (
                "pig-mud/json/HM1MP6f13C5NjZHV6WBGgXXPnP9jbu6DyPpKVpCxGuiz.json",
                "{}",
            ),
            ("collections/pig-mud.json", "{}"),
            ("collections/piggy-gang.json", "{}"),
            ("piggy-gang/images/000816fbf7d5fb7d2ddb.png", "png"),
        ]);
        let all = local_files(&root, "pig-mud", &Kind::ALL).unwrap();
        assert_eq!(
            all.iter()
                .map(|f| (f.pathname.as_str(), f.content_type))
                .collect::<Vec<_>>(),
            [
                ("collections/pig-mud.json", "application/json"),
                ("pig-mud/images/mud.png", "image/png"),
                (
                    "pig-mud/json/HM1MP6f13C5NjZHV6WBGgXXPnP9jbu6DyPpKVpCxGuiz.json",
                    "application/json"
                ),
            ]
        );
        assert_eq!(all[1].local, root.join("pig-mud/images/mud.png"));
        let images = local_files(&root, "pig-mud", &[Kind::Images]).unwrap();
        assert_eq!(
            images
                .iter()
                .map(|f| f.pathname.as_str())
                .collect::<Vec<_>>(),
            ["pig-mud/images/mud.png"]
        );
        assert!(
            local_files(&root, "piggy-sol-gang", &Kind::ALL)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn local_files_refuses_names_the_store_should_not_get() {
        for name in [
            "pig-mud/images/mud.PNG",
            "pig-mud/images/mud copy.png",
            "pig-mud/images/mud.json",
            "pig-mud/json/a.json.part",
            "pig-mud/images/old/mud.png",
            "pig-mud/json/.hidden.json",
        ] {
            let root = tree(&[(name, "x")]);
            let error = local_files(&root, "pig-mud", &[Kind::Images, Kind::Json])
                .unwrap_err()
                .to_string();
            assert!(error.contains("unexpected files"), "{name}");
        }
    }

    #[test]
    fn plan_skips_only_what_the_manifest_records_and_the_store_holds_at_that_size() {
        let file = |key: &str, sha256: &str| LocalFile {
            kind: Kind::Json,
            pathname: format!("pig-mud/json/{key}.json"),
            local: PathBuf::new(),
            content_type: "application/json",
            sha256: sha256.to_string(),
            size: 10,
        };
        let files = [
            file("same", "1"),
            file("changed", "2"),
            file("new", "3"),
            file("resized", "4"),
            file("deleted", "5"),
        ];
        let files: Vec<&LocalFile> = files.iter().collect();
        let manifest: Manifest = [
            ("same", "1"),
            ("changed", "0"),
            ("resized", "4"),
            ("deleted", "5"),
        ]
        .map(|(k, h)| (format!("pig-mud/json/{k}.json"), h.to_string()))
        .into();
        let stored: HashMap<String, u64> = [("same", 10), ("changed", 10), ("resized", 9)]
            .map(|(k, size)| (format!("pig-mud/json/{k}.json"), size))
            .into();
        use Action::*;
        assert_eq!(
            plan(&files, &manifest, Some(&stored)),
            [Skip, Replace, New, Replace, New]
        );
        // Without a listing of the store (a dry run without a token) the manifest alone decides.
        assert_eq!(
            plan(&files, &manifest, None),
            [Skip, Upload, Upload, Skip, Skip]
        );
    }

    #[test]
    fn each_set_keeps_to_its_own_folder() {
        let (images, collection) = (
            set_of("pig-mud", Kind::Images),
            set_of("pig-mud", Kind::Collection),
        );
        assert!(in_set(&images, "pig-mud/images/mud.png"));
        assert!(!in_set(&images, "pig-mud/images/old/mud.png"));
        assert!(!in_set(&images, "pig-mud/json/a.json"));
        assert!(!in_set(&images, "pig-mud-2/images/mud.png"));
        assert!(in_set(&collection, "collections/pig-mud.json"));
        assert!(!in_set(&collection, "collections/pig-mud.json.bak"));
    }

    #[test]
    fn extname_reads_extensions_as_node_does() {
        assert_eq!(extname("pig-mud/images/mud.png"), ".png");
        assert_eq!(extname("pig-mud/json/.hidden.json"), ".json");
        assert_eq!(extname("pig-mud/json/.hidden"), "");
        assert_eq!(extname("pig-mud/json/README"), "");
    }
}
