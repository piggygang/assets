//! What the metadata update decides from what the chain says (PIG-204): where each mint stands
//! against the URI it should get, what one run sends, which old URIs a rollback restores, and what
//! a rehearsal fixture copies from its mainnet sample. Pure functions: uris, send-uris and
//! fixtures do the reading and the signing, and the tests below check these.

use std::collections::HashMap;
use std::sync::LazyLock;

use anyhow::{Result, bail};
use indexmap::IndexMap;
use regex::{NoExpand, Regex};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::chain::{Creator, Metadata, Row};

/// Token Metadata's limit for the on-chain URI, in bytes.
pub const MAX_URI_LENGTH: usize = 200;

/// Where one mint stands against the URI it should get.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// Live, already at the new URI.
    Done,
    /// Live, mutable, under the expected authority, at another URI (at `from`, if given).
    Pending,
    /// Supply 0; its metadata account may still be open, and would still take an update.
    Burned,
    /// Live but not updatable as rehearsed, or (given `from`) at a URI that is neither `from` nor
    /// the new one, so it changed since the plan: a stop condition.
    Blocked,
    /// No mint account at that address.
    Missing,
}

impl Status {
    pub const ALL: [Status; 5] = [
        Status::Done,
        Status::Pending,
        Status::Burned,
        Status::Blocked,
        Status::Missing,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Status::Done => "done",
            Status::Pending => "pending",
            Status::Burned => "burned",
            Status::Blocked => "blocked",
            Status::Missing => "missing",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verdict {
    pub status: Status,
    pub reason: Option<String>,
}

fn verdict(status: Status, reason: Option<String>) -> Verdict {
    Verdict { status, reason }
}

/// Where one mint stands against the URI it should get (see Status). `from`, the URI the mint had
/// when planned, is given by send-uris, which refuses a mint that has moved since.
pub fn classify(row: &Row, authority: &str, new_uri: &str, from: Option<&str>) -> Verdict {
    let blocked = |reason: &str| verdict(Status::Blocked, Some(reason.to_string()));
    let Some(mint) = &row.mint_account else {
        return verdict(Status::Missing, Some("no mint account".to_string()));
    };
    if mint.decimals != 0 || mint.supply > 1 {
        return blocked("not an NFT mint");
    }
    if mint.supply == 0 {
        let reason = if row.metadata.is_some() {
            "burned, metadata account still open"
        } else {
            "burned, metadata account closed"
        };
        return verdict(Status::Burned, Some(reason.to_string()));
    }
    let Some(md) = &row.metadata else {
        return blocked("no metadata account");
    };
    if md.mint != row.mint {
        return blocked("the metadata account names another mint");
    }
    if md.update_authority != authority {
        return blocked(&format!("update authority is {}", md.update_authority));
    }
    if !md.is_mutable {
        return blocked("immutable");
    }
    if md
        .token_standard
        .as_deref()
        .is_some_and(|standard| standard.starts_with("Programmable"))
    {
        return blocked("programmable NFT, not rehearsed");
    }
    if new_uri.len() > MAX_URI_LENGTH {
        return blocked(&format!("new URI is over {MAX_URI_LENGTH} bytes"));
    }
    if md.uri == new_uri {
        return verdict(Status::Done, None);
    }
    if from.is_some_and(|from| md.uri != from) {
        return blocked("URI changed since the plan");
    }
    verdict(Status::Pending, None)
}

/// A manifest key with the chain mint standing for it (the same mint on mainnet), the URI it
/// should get, and for a rollback the URI it must have now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub key: String,
    pub mint: String,
    pub new_uri: Option<String>,
    pub from: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Planned {
    pub mint: String,
    pub key: String,
    pub status: Status,
    pub reason: Option<String>,
    /// The URI the mint has now, if it has a metadata account.
    pub uri: Option<String>,
    pub new_uri: String,
    pub slot: u64,
}

pub struct UriPlan {
    pub planned: Vec<Planned>,
    /// How many mints have each status, every status listed.
    pub counts: IndexMap<&'static str, usize>,
    /// How many mints have each reason, in the order first seen.
    pub reasons: IndexMap<String, usize>,
    pub pending: Vec<Planned>,
    /// What one run sends: the first `limit` pending.
    pub to_send: Vec<Planned>,
}

impl UriPlan {
    pub fn count(&self, status: Status) -> usize {
        self.counts[status.name()]
    }
}

/// Sorts each target into a status and picks what one run sends, at most `limit`. `rows` are
/// read_nfts' rows for the targets' mints, in the same order.
pub fn plan_uris(
    targets: &[Target],
    rows: &[Row],
    authority: &str,
    limit: usize,
) -> Result<UriPlan> {
    let mut planned = Vec::with_capacity(rows.len());
    for (row, target) in rows.iter().zip(targets) {
        // A rollback may restore an empty URI: Token Metadata caps its length, and nothing more.
        let Some(new_uri) = &target.new_uri else {
            bail!("{}: no URI to set", target.key)
        };
        let Verdict { status, reason } = classify(row, authority, new_uri, target.from.as_deref());
        planned.push(Planned {
            mint: row.mint.clone(),
            key: target.key.clone(),
            status,
            reason,
            uri: row.metadata.as_ref().map(|md| md.uri.clone()),
            new_uri: new_uri.clone(),
            slot: row.slot,
        });
    }
    let counts = Status::ALL
        .map(|s| (s.name(), planned.iter().filter(|p| p.status == s).count()))
        .into_iter()
        .collect();
    let mut reasons = IndexMap::new();
    for reason in planned.iter().filter_map(|p| p.reason.clone()) {
        *reasons.entry(reason).or_insert(0) += 1;
    }
    let pending: Vec<Planned> = planned
        .iter()
        .filter(|p| p.status == Status::Pending)
        .cloned()
        .collect();
    let to_send = pending.iter().take(limit).cloned().collect();
    Ok(UriPlan {
        planned,
        counts,
        reasons,
        pending,
        to_send,
    })
}

/// A line of rollback-uris.json: a mint and its URI from before its first update.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollbackEntry {
    pub mint: String,
    pub uri: Option<String>,
}

/// Adds the mints about to be sent to the rollback record, each with the URI it has before the
/// update. A mint already recorded keeps the URI it had when first planned, so a re-plan after a
/// partial run or a rollback never replaces an old URI with a newer one.
pub fn merge_rollback(existing: &[RollbackEntry], to_send: &[Planned]) -> Vec<RollbackEntry> {
    let mut rollback: IndexMap<String, Option<String>> = existing
        .iter()
        .map(|r| (r.mint.clone(), r.uri.clone()))
        .collect();
    for p in to_send {
        rollback
            .entry(p.mint.clone())
            .or_insert_with(|| p.uri.clone());
    }
    rollback
        .into_iter()
        .map(|(mint, uri)| RollbackEntry { mint, uri })
        .collect()
}

/// Turns targets around for a rollback: each one in the rollback record goes from the URI the
/// update gave it (its new URI) back to the URI recorded for it. Targets not in the record drop out.
pub fn rollback_targets(targets: &[Target], record: &[RollbackEntry]) -> Vec<Target> {
    let old: HashMap<&str, &Option<String>> =
        record.iter().map(|r| (r.mint.as_str(), &r.uri)).collect();
    targets
        .iter()
        .filter_map(|t| {
            let uri = old.get(t.mint.as_str())?;
            Some(Target {
                key: t.key.clone(),
                mint: t.mint.clone(),
                from: t.new_uri.clone(),
                new_uri: (*uri).clone(),
            })
        })
        .collect()
}

/// Metaboss's NFT data file for a fixture.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct FixtureData {
    pub name: String,
    pub symbol: String,
    pub uri: String,
    pub seller_fee_basis_points: u16,
    pub creators: Vec<Creator>,
}

/// What fixture number n copies from its mainnet sample (`sample_mint`, whose metadata is `md`):
/// symbol, royalty and creator shares as they are, the name with n for the sample's number, and
/// the URI with the fixture's mint for the sample's and n for a trailing /<number>.json. Each
/// creator becomes the key standing in for it (`stand_ins`: mainnet address -> stand-in address),
/// unverified: Metaboss mints it so, and the stand-ins for creators verified on mainnet sign
/// afterwards. This is Metaboss's NFT data file.
pub fn fixture_data(
    sample_mint: &str,
    md: &Metadata,
    n: u32,
    mint: &str,
    stand_ins: &HashMap<String, String>,
) -> Result<FixtureData> {
    static NUMBER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"([0-9]+)$").unwrap());
    let number = NUMBER.captures(&md.name).map(|c| c[1].to_string());
    let mut uri = md.uri.replace(sample_mint, mint);
    let mut name = md.name.clone();
    if let Some(number) = &number {
        let tail = Regex::new(&format!("/{}\\.json$", regex::escape(number)))?;
        uri = tail
            .replace(&uri, NoExpand(&format!("/{n}.json")))
            .into_owned();
        name = NUMBER.replace(&name, NoExpand(&n.to_string())).into_owned();
    }
    let mut creators = Vec::new();
    for c in md.creators.iter().flatten() {
        let Some(stand_in) = stand_ins.get(&c.address) else {
            bail!("no stand-in for creator {}", c.address)
        };
        creators.push(Creator {
            address: stand_in.clone(),
            verified: false,
            share: c.share,
        });
    }
    Ok(FixtureData {
        name,
        symbol: md.symbol.clone(),
        uri,
        seller_fee_basis_points: md.seller_fee_basis_points,
        creators,
    })
}

/// What a fixture's metadata account says once its stand-ins have signed, field by field as
/// Metadata serializes. The URI is left out: the rehearsal changes it. The token standard is the
/// one difference from mainnet that cannot be copied: Metaboss mints NonFungible with a master
/// edition, and Piggy Girl Gang's mainnet accounts have neither, which is why localnet also
/// rehearses on copies of real accounts (cargo localnet).
pub fn fixture_expected(
    sample: &Metadata,
    data: &FixtureData,
    authority: &str,
) -> Vec<(&'static str, Value)> {
    let sample_creators = sample.creators.clone().unwrap_or_default();
    let creators: Vec<Value> = data
        .creators
        .iter()
        .enumerate()
        .map(|(i, c)| json!({ "address": c.address, "verified": sample_creators.get(i).is_some_and(|s| s.verified), "share": c.share }))
        .collect();
    vec![
        ("updateAuthority", json!(authority)),
        ("name", json!(data.name)),
        ("symbol", json!(data.symbol)),
        ("sellerFeeBasisPoints", json!(data.seller_fee_basis_points)),
        ("creators", Value::Array(creators)),
        ("primarySaleHappened", json!(sample.primary_sale_happened)),
        ("isMutable", json!(sample.is_mutable)),
        ("tokenStandard", json!("NonFungible")),
    ]
}

/// The fields where a decoded metadata account differs from `expected`, as "field: is X, expected Y".
pub fn mismatches(md: &Metadata, expected: &[(&'static str, Value)]) -> Vec<String> {
    let md = serde_json::to_value(md).expect("metadata serializes");
    expected
        .iter()
        .filter_map(|(field, want)| {
            let is = md.get(*field).unwrap_or(&Value::Null);
            (is != want).then(|| format!("{field}: is {is}, expected {want}"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chain::Mint;

    const AUTHORITY: &str = "7NsngNMtXJNdHgeK4znQDZ5xVzT2nkGoGRGhMWApejCV";
    const NEW_URI: &str = "https://assets.piggygang.net/piggy-girl-gang/json/M1.json";

    /// A live NFT M1 under AUTHORITY at an old URI; `edit` changes it.
    fn nft(edit: impl FnOnce(&mut Row)) -> Row {
        let mut row = Row {
            mint: "M1".to_string(),
            slot: 7,
            mint_account: Some(Mint {
                supply: 1,
                decimals: 0,
                initialized: true,
            }),
            metadata: Some(Metadata {
                mint: "M1".to_string(),
                update_authority: AUTHORITY.to_string(),
                uri: "https://old.example/M1.json".to_string(),
                is_mutable: true,
                ..Metadata::default()
            }),
            ..Row::default()
        };
        edit(&mut row);
        row
    }

    fn md(row: &mut Row) -> &mut Metadata {
        row.metadata.as_mut().unwrap()
    }

    fn supply(row: &mut Row, supply: u64) {
        row.mint_account.as_mut().unwrap().supply = supply;
    }

    fn reason(verdict: Verdict) -> String {
        verdict.reason.unwrap_or_default()
    }

    #[test]
    fn classify_sorts_a_mint_by_what_the_chain_says() {
        let status = |row: Row| classify(&row, AUTHORITY, NEW_URI, None);
        let pending = verdict(Status::Pending, None);
        assert_eq!(status(nft(|_| {})), pending);
        assert_eq!(
            status(nft(|r| md(r).uri = NEW_URI.to_string())),
            verdict(Status::Done, None)
        );
        assert_eq!(
            status(nft(|r| r.mint_account = None)),
            verdict(Status::Missing, Some("no mint account".to_string()))
        );
        assert_eq!(
            status(nft(|r| supply(r, 0))),
            verdict(
                Status::Burned,
                Some("burned, metadata account still open".to_string())
            )
        );
        let closed = nft(|r| {
            supply(r, 0);
            r.metadata = None;
        });
        assert_eq!(
            status(closed),
            verdict(
                Status::Burned,
                Some("burned, metadata account closed".to_string())
            )
        );
        assert_eq!(reason(status(nft(|r| supply(r, 2)))), "not an NFT mint");
        assert_eq!(
            reason(status(nft(
                |r| r.mint_account.as_mut().unwrap().decimals = 6
            ))),
            "not an NFT mint"
        );
        assert_eq!(
            reason(status(nft(|r| r.metadata = None))),
            "no metadata account"
        );
        assert_eq!(
            reason(status(nft(|r| md(r).mint = "M2".to_string()))),
            "the metadata account names another mint"
        );
        assert_eq!(
            reason(status(
                nft(|r| md(r).update_authority = "Other".to_string())
            )),
            "update authority is Other"
        );
        assert_eq!(
            reason(status(nft(|r| md(r).is_mutable = false))),
            "immutable"
        );
        let programmable =
            nft(|r| md(r).token_standard = Some("ProgrammableNonFungible".to_string()));
        assert_eq!(
            reason(status(programmable)),
            "programmable NFT, not rehearsed"
        );
        let long = format!(
            "https://assets.piggygang.net/{}",
            "x".repeat(MAX_URI_LENGTH)
        );
        assert_eq!(
            reason(classify(&nft(|_| {}), AUTHORITY, &long, None)),
            format!("new URI is over {MAX_URI_LENGTH} bytes")
        );
        for row in [
            nft(|r| md(r).is_mutable = false),
            nft(|r| md(r).update_authority = "Other".to_string()),
        ] {
            assert_eq!(status(row).status, Status::Blocked);
        }
    }

    #[test]
    fn classify_given_the_uri_a_mint_had_when_planned_blocks_one_that_has_changed_since() {
        let from = Some("https://old.example/M1.json");
        let status = |row: Row| classify(&row, AUTHORITY, NEW_URI, from);
        assert_eq!(status(nft(|_| {})), verdict(Status::Pending, None));
        assert_eq!(
            status(nft(|r| md(r).uri = NEW_URI.to_string())),
            verdict(Status::Done, None)
        );
        let moved = nft(|r| md(r).uri = "https://elsewhere.example/M1.json".to_string());
        assert_eq!(
            status(moved),
            verdict(
                Status::Blocked,
                Some("URI changed since the plan".to_string())
            )
        );
        assert_eq!(status(nft(|r| supply(r, 0))).status, Status::Burned);
    }

    fn target(key: &str, mint: &str, new_uri: Option<&str>) -> Target {
        Target {
            key: key.to_string(),
            mint: mint.to_string(),
            new_uri: new_uri.map(str::to_string),
            from: None,
        }
    }

    #[test]
    fn plan_uris_counts_every_status_gives_reasons_and_sends_at_most_limit() {
        let uri =
            |key: &str| format!("https://assets.piggygang.net/piggy-girl-gang/json/{key}.json");
        let targets: Vec<Target> = ["A", "B", "C", "D"]
            .iter()
            .enumerate()
            .map(|(i, key)| target(key, &format!("M{}", i + 1), Some(&uri(key))))
            .collect();
        let with_mint = |mint: &str, edit: fn(&mut Row)| {
            nft(|r| {
                r.mint = mint.to_string();
                md(r).mint = mint.to_string();
                edit(r);
            })
        };
        let rows = [
            with_mint("M1", |_| {}),
            with_mint("M2", |_| {}),
            with_mint("M3", |r| {
                md(r).uri = "https://assets.piggygang.net/piggy-girl-gang/json/C.json".to_string()
            }),
            with_mint("M4", |r| supply(r, 0)),
        ];
        let plan = plan_uris(&targets, &rows, AUTHORITY, 1).unwrap();
        assert_eq!(
            plan.counts
                .iter()
                .map(|(s, n)| (*s, *n))
                .collect::<Vec<_>>(),
            [
                ("done", 1),
                ("pending", 2),
                ("burned", 1),
                ("blocked", 0),
                ("missing", 0)
            ]
        );
        assert_eq!(
            plan.reasons.into_iter().collect::<Vec<_>>(),
            [("burned, metadata account still open".to_string(), 1)]
        );
        let pending: Vec<_> = plan
            .pending
            .iter()
            .map(|p| (p.mint.as_str(), p.key.as_str(), p.new_uri.clone()))
            .collect();
        assert_eq!(pending, [("M1", "A", uri("A")), ("M2", "B", uri("B"))]);
        assert_eq!(
            plan.to_send
                .iter()
                .map(|p| p.mint.as_str())
                .collect::<Vec<_>>(),
            ["M1"]
        );
        assert_eq!(
            plan.planned[0].uri.as_deref(),
            Some("https://old.example/M1.json")
        );
        let error = plan_uris(
            &[target("Z", "M1", None)],
            &[nft(|_| {})],
            AUTHORITY,
            usize::MAX,
        )
        .err()
        .unwrap();
        assert!(error.to_string().contains("Z: no URI to set"));
    }

    fn entry(mint: &str, uri: &str) -> RollbackEntry {
        RollbackEntry {
            mint: mint.to_string(),
            uri: Some(uri.to_string()),
        }
    }

    fn planned(mint: &str, uri: &str) -> Planned {
        let uri = Some(uri.to_string());
        Planned {
            mint: mint.to_string(),
            key: String::new(),
            status: Status::Pending,
            reason: None,
            uri,
            new_uri: String::new(),
            slot: 0,
        }
    }

    #[test]
    fn merge_rollback_keeps_the_first_uri_seen_for_a_mint_and_adds_new_ones() {
        let existing = [entry("M1", "https://old.example/M1.json")];
        let merged = merge_rollback(
            &existing,
            &[
                planned("M1", "https://assets.piggygang.net/x/json/M1.json"),
                planned("M2", "https://old.example/M2.json"),
            ],
        );
        assert_eq!(
            merged,
            [
                entry("M1", "https://old.example/M1.json"),
                entry("M2", "https://old.example/M2.json")
            ]
        );
        assert_eq!(merge_rollback(&[], &[]), []);
    }

    #[test]
    fn rollback_targets_sends_each_recorded_mint_from_its_manifest_uri_back_to_its_old_one() {
        let targets = [
            target(
                "A",
                "M1",
                Some("https://assets.piggygang.net/x/json/A.json"),
            ),
            target(
                "B",
                "M2",
                Some("https://assets.piggygang.net/x/json/B.json"),
            ),
        ];
        let back = rollback_targets(&targets, &[entry("M2", "https://old.example/M2.json")]);
        let expected = Target {
            key: "B".to_string(),
            mint: "M2".to_string(),
            from: Some("https://assets.piggygang.net/x/json/B.json".to_string()),
            new_uri: Some("https://old.example/M2.json".to_string()),
        };
        assert_eq!(back, [expected]);
    }

    #[test]
    fn plan_uris_rolls_a_mint_back_to_an_empty_uri_and_refuses_a_target_with_no_uri_at_all() {
        let targets = rollback_targets(&[target("A", "M1", Some(NEW_URI))], &[entry("M1", "")]);
        let plan = plan_uris(
            &targets,
            &[nft(|r| md(r).uri = NEW_URI.to_string())],
            AUTHORITY,
            usize::MAX,
        )
        .unwrap();
        let pending: Vec<_> = plan
            .pending
            .iter()
            .map(|p| (p.mint.as_str(), p.uri.as_deref(), p.new_uri.as_str()))
            .collect();
        assert_eq!(pending, [("M1", Some(NEW_URI), "")]);
        let error = plan_uris(
            &[target("A", "M1", None)],
            &[nft(|_| {})],
            AUTHORITY,
            usize::MAX,
        )
        .err()
        .unwrap();
        assert!(error.to_string().contains("A: no URI to set"));
    }

    // The mainnet samples' shapes, as decode_metadata gives them.
    const PSG_MINT: &str = "CVqmUYDPX4FgVjoTCLASdt4Nz3TUgKEV8KCYoxrwcUuv";

    fn psg() -> Metadata {
        Metadata {
            name: "#6545".to_string(),
            symbol: "PSG".to_string(),
            uri: format!(
                "https://pub-b1a45763f0a64d8fa271f66f5514a561.r2.dev/old/metadata/{PSG_MINT}.json"
            ),
            seller_fee_basis_points: 500,
            creators: Some(vec![
                Creator {
                    address: "Pigv3gFWLWJL8QwrFBkdZLe1RYzNJTSJPGEUNVimJjh".to_string(),
                    verified: true,
                    share: 0,
                },
                Creator {
                    address: AUTHORITY.to_string(),
                    verified: false,
                    share: 100,
                },
            ]),
            primary_sale_happened: false,
            is_mutable: true,
            ..Metadata::default()
        }
    }

    fn mud() -> Metadata {
        Metadata {
            name: "Pig Mud #2".to_string(),
            symbol: "PMUD".to_string(),
            uri: "https://shdw-drive.genesysgo.net/4BmrpDTtePAebAUXpZSdR2KCM6ziU6eL1wQZa2US8wKx/2.json".to_string(),
            ..psg()
        }
    }

    fn stand_ins() -> HashMap<String, String> {
        [
            ("Pigv3gFWLWJL8QwrFBkdZLe1RYzNJTSJPGEUNVimJjh", "StandIn111"),
            (AUTHORITY, "DevnetUA111"),
        ]
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .into()
    }

    #[test]
    fn fixture_data_copies_a_sample_with_the_fixtures_number_and_mint_and_stand_ins_for_its_creators()
     {
        let data = fixture_data(PSG_MINT, &psg(), 7, "FixtureMint7", &stand_ins()).unwrap();
        assert_eq!(
            data,
            FixtureData {
                name: "#7".to_string(),
                symbol: "PSG".to_string(),
                uri: "https://pub-b1a45763f0a64d8fa271f66f5514a561.r2.dev/old/metadata/FixtureMint7.json".to_string(),
                seller_fee_basis_points: 500,
                creators: vec![
                    Creator { address: "StandIn111".to_string(), verified: false, share: 0 },
                    Creator { address: "DevnetUA111".to_string(), verified: false, share: 100 },
                ],
            }
        );
        let json = serde_json::to_string(&data).unwrap();
        assert!(
            json.starts_with(r##"{"name":"#7","symbol":"PSG","uri":"##)
                && json.contains(r#""seller_fee_basis_points":500"#)
        );
        let mud = fixture_data(
            "HM1MP6f13C5NjZHV6WBGgXXPnP9jbu6DyPpKVpCxGuiz",
            &mud(),
            12,
            "FixtureMint12",
            &stand_ins(),
        )
        .unwrap();
        assert_eq!(mud.name, "Pig Mud #12");
        assert_eq!(
            mud.uri,
            "https://shdw-drive.genesysgo.net/4BmrpDTtePAebAUXpZSdR2KCM6ziU6eL1wQZa2US8wKx/12.json"
        );
        let error = fixture_data(PSG_MINT, &psg(), 1, "X", &HashMap::new()).unwrap_err();
        assert!(error.to_string().contains("no stand-in for creator"));
    }

    #[test]
    fn fixture_expected_verifies_the_creators_verified_on_mainnet_and_mismatches_names_what_differs()
     {
        let data = fixture_data(PSG_MINT, &psg(), 7, "FixtureMint7", &stand_ins()).unwrap();
        let expected = fixture_expected(&psg(), &data, "DevnetUA111");
        let creators = &expected
            .iter()
            .find(|(field, _)| *field == "creators")
            .unwrap()
            .1;
        assert_eq!(
            creators,
            &json!([{ "address": "StandIn111", "verified": true, "share": 0 }, { "address": "DevnetUA111", "verified": false, "share": 100 }])
        );
        let md = Metadata {
            update_authority: "DevnetUA111".to_string(),
            mint: "FixtureMint7".to_string(),
            name: data.name.clone(),
            symbol: data.symbol.clone(),
            uri: data.uri.clone(),
            seller_fee_basis_points: 500,
            creators: Some(vec![
                Creator {
                    address: "StandIn111".to_string(),
                    verified: true,
                    share: 0,
                },
                Creator {
                    address: "DevnetUA111".to_string(),
                    verified: false,
                    share: 100,
                },
            ]),
            primary_sale_happened: false,
            is_mutable: true,
            edition_nonce: Some(255),
            token_standard: Some("NonFungible".to_string()),
            ..Metadata::default()
        };
        assert!(mismatches(&md, &expected).is_empty());
        let mut unsigned = md.clone();
        unsigned.creators.as_mut().unwrap()[0].verified = false;
        let fields: Vec<String> = mismatches(&unsigned, &expected)
            .iter()
            .map(|m| m.split(':').next().unwrap().to_string())
            .collect();
        assert_eq!(fields, ["creators"]);
        let no_standard = Metadata {
            token_standard: None,
            ..md
        };
        assert_eq!(
            mismatches(&no_standard, &expected),
            [r#"tokenStandard: is null, expected "NonFungible""#]
        );
    }
}
