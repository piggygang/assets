//! Reads Token Metadata NFTs straight from the chain, and encodes the one instruction the URI
//! update sends (PIG-204). Each read is a JSON-RPC getMultipleAccounts over mints and their
//! metadata accounts side by side, so a mint and its metadata are seen at one slot. Nothing in
//! this file signs or sends a transaction: send-uris does.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::fmt;
use std::sync::LazyLock;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use regex::Regex;
use serde::Serialize;
use serde_json::{Value, json};

use crate::solana::{decode_address, encode_address, find_program_address};
use crate::util::{
    fail, is_https_or_local, network_error, on_this_machine, secret_client, sleep_ms, try_pool,
};

pub const TOKEN_METADATA: &str = "metaqbxxUerdq28cj1RbAWkYQm3ybzjb6a8bt518x1s";
pub const SPL_TOKEN: &str = "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA";
pub const ASSOCIATED_TOKEN: &str = "ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL";

/// getGenesisHash names the cluster an RPC serves, whatever its URL says. A local test validator
/// makes a new genesis each time, so "localnet" is any other cluster served from this machine.
pub const GENESIS: [(&str, &str); 2] = [
    (
        "mainnet-beta",
        "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d",
    ),
    ("devnet", "EtWTRABZaYq6iMfeYKouRu166VU2xqa1wcaWoxPkrZBG"),
];
pub const CLUSTERS: [&str; 3] = ["mainnet-beta", "devnet", "localnet"];

fn default_rpc(cluster: &str) -> &'static str {
    match cluster {
        "mainnet-beta" => "https://api.mainnet-beta.solana.com",
        "devnet" => "https://api.devnet.solana.com",
        _ => "http://127.0.0.1:8899",
    }
}

/// The variable in .env.local that may name a paid RPC for a cluster; its URL often carries an
/// API key.
pub fn rpc_env(cluster: &str) -> &'static str {
    match cluster {
        "mainnet-beta" => "MAINNET_RPC_URL",
        "devnet" => "DEVNET_RPC_URL",
        _ => "LOCALNET_RPC_URL",
    }
}

/// The RPC URL for a cluster: its variable in .env.local, else the public endpoint. A set one must
/// be https, or a validator on this machine: plain http would send its API key in the clear.
pub fn rpc_url(cluster: &str) -> String {
    let name = rpc_env(cluster);
    match std::env::var(name).ok().filter(|url| !url.is_empty()) {
        None => default_rpc(cluster).to_string(),
        Some(url) if is_https_or_local(&url) => url,
        Some(_) => fail(format!(
            "{name} must be an https:// URL (plain http:// only to this machine)"
        )),
    }
}

/// Takes an RPC URL, and any API key in it, out of text before it is printed.
pub fn redact(text: &str, url: &str) -> String {
    static API_KEY: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(?i)(api[-_]?key=)[^\s&"')]+"#).unwrap());
    let mut out = text.replace(url, "<rpc>");
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return out;
    };
    if let Some(query) = parsed.query().filter(|q| !q.is_empty()) {
        out = out.replace(&format!("?{query}"), "?<redacted>");
    }
    if parsed.path().len() > 8 {
        out = out.replace(parsed.path(), "/<redacted>");
    }
    let out = API_KEY.replace_all(&out, "${1}<redacted>");
    out.replace(&parsed.origin().ascii_serialization(), "<rpc>")
}

const TOKEN_STANDARDS: [&str; 6] = [
    "NonFungible",
    "FungibleAsset",
    "Fungible",
    "NonFungibleEdition",
    "ProgrammableNonFungible",
    "ProgrammableNonFungibleEdition",
];
const USE_METHODS: [&str; 3] = ["Burn", "Multiple", "Single"];
const METADATA_V1: u8 = 4;
/// Token Metadata's UpdateMetadataAccountV2, and the sizes it pads name, symbol and URI out to.
pub const UPDATE_METADATA_ACCOUNT_V2: u8 = 15;
const PADDED_NAME: usize = 32;
const PADDED_SYMBOL: usize = 10;
const PADDED_URI: usize = 200;
const ACCOUNTS_PER_CALL: usize = 100;

/// An error from an RPC call. `code` is the JSON-RPC error code when the node answered with one:
/// it did the call and refused it. `retried` says the answer came to a later attempt, so an
/// earlier one may have reached the node all the same.
#[derive(Debug)]
pub struct RpcError {
    pub message: String,
    pub code: Option<i64>,
    pub retried: bool,
}

impl fmt::Display for RpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RpcError {}

/// A JSON-RPC caller. Errors never include the URL, which may carry an API key.
pub struct Rpc {
    url: String,
    client: reqwest::Client,
    id: Cell<u64>,
}

impl Rpc {
    pub fn new(url: &str) -> Rpc {
        Rpc {
            url: url.to_string(),
            client: secret_client(),
            id: Cell::new(0),
        }
    }

    /// Calls `method`. A network failure, HTTP 429 or a 5xx is tried again, six attempts in all,
    /// after what retry-after asks or 1, 2, 4, 8, 16 s.
    pub async fn call(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.call_with(method, params, || async {}).await
    }

    /// `call`, awaiting `before_retry` right before each attempt after the first: send-uris holds
    /// a retried sendTransaction to --rate with it, as it holds the first attempt.
    pub async fn call_with<F: Future<Output = ()>>(
        &self,
        method: &str,
        params: Value,
        before_retry: impl Fn() -> F,
    ) -> Result<Value, RpcError> {
        let plain = |message: String| RpcError {
            message,
            code: None,
            retried: false,
        };
        for attempt in 1u32.. {
            if attempt > 1 {
                before_retry().await;
            }
            let backoff = 500.0 * f64::from(2u32.pow(attempt));
            self.id.set(self.id.get() + 1);
            let body = json!({ "jsonrpc": "2.0", "id": self.id.get(), "method": method, "params": params });
            let request = self
                .client
                .post(&self.url)
                .header("content-type", "application/json")
                .body(body.to_string());
            let response = match request.send().await {
                Ok(response) => response,
                Err(err) => {
                    if attempt == 6 {
                        return Err(plain(format!("{method}: {}", network_error(err))));
                    }
                    sleep_ms(backoff).await;
                    continue;
                }
            };
            let status = response.status().as_u16();
            if (status == 429 || status >= 500) && attempt < 6 {
                sleep_ms(retry_after_ms(response.headers()).unwrap_or(backoff)).await;
                continue;
            }
            if !response.status().is_success() {
                return Err(plain(format!("{method}: HTTP {status}")));
            }
            let bytes = response
                .bytes()
                .await
                .map_err(|err| plain(format!("{method}: {}", network_error(err))))?;
            let mut body: Value = serde_json::from_slice(&bytes)
                .map_err(|_| plain(format!("{method}: the answer is not JSON")))?;
            // An error the node answers with (code) means it did this attempt and refused it, so a
            // sendTransaction refused on its first attempt was not sent. On a later attempt (retried),
            // an earlier one may have reached the node and sent it all the same.
            if let Some(error) = body.get("error").filter(|e| !e.is_null()) {
                let message = error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                return Err(RpcError {
                    // The node's own words: they could quote the URL, API key and all.
                    message: redact(&format!("{method}: {message}"), &self.url),
                    code: error.get("code").and_then(Value::as_i64),
                    retried: attempt > 1,
                });
            }
            return Ok(body
                .get_mut("result")
                .map(Value::take)
                .unwrap_or(Value::Null));
        }
        unreachable!("the loop returns by the sixth attempt")
    }
}

/// What a retry-after header asks to wait, in milliseconds, if it names a time: at most
/// MAX_RETRY_AFTER_MS, since a longer wait would stall the run, and a huge one is no Duration.
fn retry_after_ms(headers: &reqwest::header::HeaderMap) -> Option<f64> {
    let seconds: f64 = headers
        .get("retry-after")?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()?;
    (seconds.is_finite() && seconds != 0.0)
        .then_some((seconds.max(0.0) * 1000.0).min(MAX_RETRY_AFTER_MS))
}

const MAX_RETRY_AFTER_MS: f64 = 60_000.0;

/// The cluster an RPC serves: devnet, mainnet-beta, localnet, or a description of something else.
pub async fn cluster_of(rpc: &Rpc, url: &str) -> Result<String> {
    let hash = rpc.call("getGenesisHash", json!([])).await?;
    Ok(cluster_named(hash.as_str().unwrap_or_default(), url))
}

/// The cluster with genesis `hash`, served at `url`.
pub fn cluster_named(hash: &str, url: &str) -> String {
    if let Some((name, _)) = GENESIS.iter().find(|(_, genesis)| *genesis == hash) {
        return name.to_string();
    }
    if reqwest::Url::parse(url).is_ok_and(|url| on_this_machine(&url)) {
        return "localnet".to_string();
    }
    format!("an unknown cluster (genesis {hash})")
}

/// The associated token account holding `owner`'s tokens of `mint`.
pub fn associated_token_address(owner: &str, mint: &str) -> Result<String> {
    let seeds = [
        decode_address(owner)?,
        decode_address(SPL_TOKEN)?,
        decode_address(mint)?,
    ];
    let program = decode_address(ASSOCIATED_TOKEN)?;
    Ok(encode_address(&find_program_address(
        &[&seeds[0], &seeds[1], &seeds[2]],
        &program,
    )?))
}

pub fn metadata_address(mint: &str) -> Result<String> {
    let program = decode_address(TOKEN_METADATA)?;
    let mint = decode_address(mint)?;
    Ok(encode_address(&find_program_address(
        &[b"metadata", &program, &mint],
        &program,
    )?))
}

/// A mint's master edition account, whether or not it has one.
pub fn edition_address(mint: &str) -> Result<String> {
    let program = decode_address(TOKEN_METADATA)?;
    let mint = decode_address(mint)?;
    Ok(encode_address(&find_program_address(
        &[b"metadata", &program, &mint, b"edition"],
        &program,
    )?))
}

/// An SPL Token mint: supply and decimals are all an NFT check needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mint {
    pub supply: u64,
    pub decimals: u8,
    pub initialized: bool,
}

pub fn decode_mint(bytes: &[u8]) -> Option<Mint> {
    if bytes.len() < 46 {
        return None;
    }
    let supply = u64::from_le_bytes(bytes[36..44].try_into().expect("eight bytes"));
    Some(Mint {
        supply,
        decimals: bytes[44],
        initialized: bytes[45] == 1,
    })
}

/// A Token Metadata account as far as its uses field. It serializes with camelCase names and null
/// for a field the account leaves out, as a problem names it (`tokenStandard: is "FungibleAsset",
/// expected null`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Metadata {
    pub update_authority: String,
    pub mint: String,
    pub name: String,
    pub symbol: String,
    pub uri: String,
    pub seller_fee_basis_points: u16,
    pub creators: Option<Vec<Creator>>,
    pub primary_sale_happened: bool,
    pub is_mutable: bool,
    pub edition_nonce: Option<u8>,
    pub token_standard: Option<String>,
    pub collection: Option<Collection>,
    pub uses: Option<Uses>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct Creator {
    pub address: String,
    pub verified: bool,
    pub share: u8,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Collection {
    pub verified: bool,
    pub key: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Uses {
    pub use_method: String,
    pub remaining: u64,
    pub total: u64,
}

/// [start, end) of a field in the account's bytes, length prefixes and option tags included.
pub type Span = (usize, usize);

/// A metadata account decoded (md), and where each field sits (spans, in the account's order,
/// named as md's fields serialize, after the key byte).
pub struct Layout {
    pub md: Metadata,
    pub spans: Vec<(&'static str, Span)>,
}

impl Layout {
    pub fn span(&self, name: &str) -> Span {
        self.spans
            .iter()
            .find(|(field, _)| *field == name)
            .map(|(_, span)| *span)
            .expect("a metadata field")
    }
}

/// A Token Metadata account decoded; None for anything else.
pub fn decode_metadata(bytes: &[u8]) -> Result<Option<Metadata>> {
    Ok(metadata_layout(bytes)?.map(|layout| layout.md))
}

/// A Token Metadata account decoded, and where each field sits in `bytes`. burnV1 leaves a 1-byte
/// stub (key Uninitialized) where the account was, which is None like a closed account. Accounts
/// from 2021 end in zero padding, so their later optional fields read as absent; one too short to
/// hold an optional field at all gets an empty span at its end.
pub fn metadata_layout(bytes: &[u8]) -> Result<Option<Layout>> {
    if bytes.len() < 2 || bytes[0] != METADATA_V1 {
        return Ok(None);
    }
    let mut r = Reader { bytes, at: 1 };
    let mut spans = vec![("key", (0, 1))];
    let mut field = |name: &'static str, start: usize, end: usize| spans.push((name, (start, end)));
    macro_rules! read {
        ($name:literal, $value:expr) => {{
            let start = r.at;
            let value = $value;
            field($name, start, r.at);
            value
        }};
    }
    let update_authority = read!("updateAuthority", r.pubkey()?);
    let mint = read!("mint", r.pubkey()?);
    let name = read!("name", r.string()?);
    let symbol = read!("symbol", r.string()?);
    let uri = read!("uri", r.string()?);
    let seller_fee_basis_points = read!("sellerFeeBasisPoints", r.u16()?);
    let creators = read!("creators", {
        if r.option()? {
            let count = r.u32()?;
            let mut creators = Vec::new();
            for _ in 0..count {
                creators.push(Creator {
                    address: r.pubkey()?,
                    verified: r.bool()?,
                    share: r.u8()?,
                });
            }
            Some(creators)
        } else {
            None
        }
    });
    let primary_sale_happened = read!("primarySaleHappened", r.bool()?);
    let is_mutable = read!("isMutable", r.bool()?);
    let edition_nonce = read!(
        "editionNonce",
        if r.option()? { Some(r.u8()?) } else { None }
    );
    let token_standard = read!("tokenStandard", {
        if r.option()? {
            Some(
                TOKEN_STANDARDS
                    .get(usize::from(r.u8()?))
                    .copied()
                    .unwrap_or("unknown")
                    .to_string(),
            )
        } else {
            None
        }
    });
    let collection = read!(
        "collection",
        if r.option()? {
            Some(Collection {
                verified: r.bool()?,
                key: r.pubkey()?,
            })
        } else {
            None
        }
    );
    let uses = read!("uses", {
        if r.option()? {
            let use_method = USE_METHODS
                .get(usize::from(r.u8()?))
                .copied()
                .unwrap_or("unknown")
                .to_string();
            Some(Uses {
                use_method,
                remaining: r.u64()?,
                total: r.u64()?,
            })
        } else {
            None
        }
    });
    let md = Metadata {
        update_authority,
        mint,
        name,
        symbol,
        uri,
        seller_fee_basis_points,
        creators,
        primary_sale_happened,
        is_mutable,
        edition_nonce,
        token_standard,
        collection,
        uses,
    };
    Ok(Some(Layout { md, spans }))
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.at + n > self.bytes.len() {
            bail!("metadata account ends early");
        }
        let taken = &self.bytes[self.at..self.at + n];
        self.at += n;
        Ok(taken)
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into()?))
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into()?))
    }

    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into()?))
    }

    fn bool(&mut self) -> Result<bool> {
        Ok(self.u8()? == 1)
    }

    fn pubkey(&mut self) -> Result<String> {
        Ok(encode_address(self.take(32)?))
    }

    /// Fixed-width fields are padded with NUL bytes, which are not part of the value.
    fn string(&mut self) -> Result<String> {
        let length = self.u32()? as usize;
        let text = String::from_utf8_lossy(self.take(length)?);
        Ok(text
            .strip_prefix('\u{feff}')
            .unwrap_or(&text)
            .trim_end_matches('\0')
            .to_string())
    }

    /// An option's tag: Some when there is a byte left and it is 1. At the end of the account
    /// the option is None and nothing is read.
    fn option(&mut self) -> Result<bool> {
        Ok(self.at < self.bytes.len() && self.u8()? == 1)
    }
}

/// The data of an UpdateMetadataAccountV2 instruction that changes the account's URI and nothing
/// else. `bytes` is the metadata account as just read: name, symbol, royalty, creators, collection
/// and uses are copied from it byte for byte, and the new update authority, primary-sale flag and
/// mutability are left out (None), which keeps them. UpdateV1, what Metaboss sends, needs a master
/// edition, which Piggy Girl Gang's mints do not have, and without one it would set their token
/// standard; this instruction touches neither.
pub fn update_uri_data(bytes: &[u8], new_uri: &str) -> Result<Vec<u8>> {
    let Some(layout) = metadata_layout(bytes)? else {
        bail!("not a metadata account")
    };
    let copy = |(start, end): Span| &bytes[start..end];
    let optional = |span: Span| {
        if span.0 == span.1 {
            vec![0]
        } else {
            copy(span).to_vec()
        }
    };
    let mut data = vec![UPDATE_METADATA_ACCOUNT_V2, 1]; // Some(data)
    data.extend(copy((layout.span("name").0, layout.span("symbol").1)));
    data.extend(borsh_string(new_uri.as_bytes(), PADDED_URI, false)?);
    data.extend(copy((
        layout.span("sellerFeeBasisPoints").0,
        layout.span("creators").1,
    )));
    data.extend(optional(layout.span("collection")));
    data.extend(optional(layout.span("uses")));
    data.extend([0, 0, 0]); // no new update authority, primary-sale flag or mutability
    Ok(data)
}

/// The account as it must read once update_uri_data()'s instruction has run. The program writes
/// the account afresh in the same size: name, symbol and URI padded with NUL bytes to 32, 10 and
/// 200 bytes, everything else as it was, and zeros after. Fails if the new URI would not fit.
pub fn after_uri_update(bytes: &[u8], new_uri: &str) -> Result<Vec<u8>> {
    let Some(layout) = metadata_layout(bytes)? else {
        bail!("not a metadata account")
    };
    let value = |name: &str| {
        let (start, end) = layout.span(name);
        &bytes[start + 4..end]
    };
    let mut image = bytes[..layout.span("name").0].to_vec();
    image.extend(borsh_string(value("name"), PADDED_NAME, true)?);
    image.extend(borsh_string(value("symbol"), PADDED_SYMBOL, true)?);
    image.extend(borsh_string(new_uri.as_bytes(), PADDED_URI, true)?);
    image.extend(&bytes[layout.span("uri").1..]);
    if image.len() <= bytes.len() {
        image.resize(bytes.len(), 0);
        return Ok(image);
    }
    if image[bytes.len()..].iter().any(|&b| b != 0) {
        bail!("the account is too small for the new URI");
    }
    image.truncate(bytes.len());
    Ok(image)
}

/// What an update changed besides the URI: none when `after` is exactly after_uri_update(before,
/// new_uri), else one line per field that differs, such as `tokenStandard: is "FungibleAsset",
/// expected null`.
pub fn uri_update_problems(
    before: &[u8],
    after: Option<&[u8]>,
    new_uri: &str,
) -> Result<Vec<String>> {
    let expected = after_uri_update(before, new_uri)?;
    let Some(after) = after else {
        return Ok(vec!["the account is gone".to_string()]);
    };
    if after == expected.as_slice() {
        return Ok(Vec::new());
    }
    if after.len() != expected.len() {
        return Ok(vec![format!(
            "the account is {} bytes, expected {}",
            after.len(),
            expected.len()
        )]);
    }
    let want = metadata_layout(&expected)?
        .ok_or_else(|| anyhow!("the expected account is not a metadata account"))?;
    let Some(got) = metadata_layout(after)? else {
        return Ok(vec![
            "the account is no longer a metadata account".to_string(),
        ]);
    };
    let mut fields: Vec<&str> = Vec::new();
    for i in (0..expected.len()).filter(|&i| after[i] != expected[i]) {
        let name = want
            .spans
            .iter()
            .find(|(_, (start, end))| i >= *start && i < *end)
            .map_or("the bytes after the uses field", |(name, _)| name);
        if !fields.contains(&name) {
            fields.push(name);
        }
    }
    let (want_md, got_md) = (
        serde_json::to_value(&want.md)?,
        serde_json::to_value(&got.md)?,
    );
    Ok(fields
        .into_iter()
        .map(|name| match (got_md.get(name), want_md.get(name)) {
            (Some(is), Some(was)) if is == was => format!("{name}: same value, different bytes"),
            (Some(is), Some(was)) => format!("{name}: is {is}, expected {was}"),
            _ => format!("{name}: differ"),
        })
        .collect())
}

/// A Borsh string: u32 length, then the bytes; padded with NULs to `size` if `pad`, else at most
/// `size` long.
fn borsh_string(value: &[u8], size: usize, pad: bool) -> Result<Vec<u8>> {
    if !pad && value.len() > size {
        bail!("over {size} bytes: {}", String::from_utf8_lossy(value));
    }
    let length = if pad {
        size.max(value.len())
    } else {
        value.len()
    };
    let mut out = Vec::with_capacity(4 + length);
    out.extend(u32::try_from(length)?.to_le_bytes());
    out.extend(value);
    out.resize(4 + length, 0);
    Ok(out)
}

/// One mint and its metadata account, as read at `slot`.
#[derive(Clone, Debug, Default)]
pub struct Row {
    pub mint: String,
    pub slot: u64,
    pub mint_account: Option<Mint>,
    pub metadata_address: String,
    pub metadata_bytes: Option<Vec<u8>>,
    pub metadata: Option<Metadata>,
}

pub struct ReadOptions {
    pub commitment: &'static str,
    pub concurrency: usize,
    /// The RPC answers from this slot or later, so a read after a landed update sees it.
    pub min_context_slot: Option<u64>,
}

impl Default for ReadOptions {
    fn default() -> Self {
        ReadOptions {
            commitment: "confirmed",
            concurrency: 4,
            min_context_slot: None,
        }
    }
}

/// Reads each mint and its metadata account. Rows come back in the order of `mints`.
pub async fn read_nfts(rpc: &Rpc, mints: &[String], opts: ReadOptions) -> Result<Vec<Row>> {
    let metas = mints
        .iter()
        .map(|mint| metadata_address(mint))
        .collect::<Result<Vec<_>>>()?;
    let per_call = ACCOUNTS_PER_CALL / 2;
    let chunks: Vec<usize> = (0..mints.len()).step_by(per_call).collect();
    let rows: RefCell<Vec<Option<Row>>> = RefCell::new(vec![None; mints.len()]);
    let (rows_ref, metas, opts, chunks) = (&rows, &metas, &opts, &chunks);
    try_pool(chunks.len(), opts.concurrency, |c| async move {
        let start = chunks[c];
        let slice = &mints[start..(start + per_call).min(mints.len())];
        let keys: Vec<&str> = slice
            .iter()
            .enumerate()
            .flat_map(|(j, mint)| [mint.as_str(), metas[start + j].as_str()])
            .collect();
        let mut config = json!({ "encoding": "base64", "commitment": opts.commitment });
        if let Some(slot) = opts.min_context_slot.filter(|&slot| slot > 0) {
            config["minContextSlot"] = json!(slot);
        }
        let result = rpc
            .call("getMultipleAccounts", json!([keys, config]))
            .await?;
        let slot = result["context"]["slot"]
            .as_u64()
            .context("getMultipleAccounts: no context slot")?;
        let value = result["value"]
            .as_array()
            .context("getMultipleAccounts: no value")?;
        // One value per key, null for an account that does not exist: a short answer is no read.
        if value.len() != keys.len() {
            bail!(
                "getMultipleAccounts: {} accounts for {} keys",
                value.len(),
                keys.len()
            );
        }
        for (j, mint) in slice.iter().enumerate() {
            let (mint_account, metadata_account) = (&value[2 * j], &value[2 * j + 1]);
            let metadata_bytes = account_data(metadata_account)?;
            let ours = owner_of(metadata_account) == Some(TOKEN_METADATA);
            let row = Row {
                mint: mint.clone(),
                slot,
                mint_account: if owner_of(mint_account) == Some(SPL_TOKEN) {
                    decode_mint(&account_data(mint_account)?.unwrap_or_default())
                } else {
                    None
                },
                metadata_address: metas[start + j].clone(),
                metadata: if ours {
                    decode_metadata(metadata_bytes.as_deref().unwrap_or_default())?
                } else {
                    None
                },
                metadata_bytes: if ours { metadata_bytes } else { None },
            };
            rows_ref.borrow_mut()[start + j] = Some(row);
        }
        Ok(())
    })
    .await?;
    Ok(rows
        .into_inner()
        .into_iter()
        .map(|row| row.expect("every chunk was read"))
        .collect())
}

/// The owner of an account from getMultipleAccounts, None for no account.
pub fn owner_of(account: &Value) -> Option<&str> {
    account.get("owner").and_then(Value::as_str)
}

/// The bytes of an account from getMultipleAccounts (base64 encoding), None for no account.
pub fn account_data(account: &Value) -> Result<Option<Vec<u8>>> {
    if account.is_null() {
        return Ok(None);
    }
    let data = account["data"][0]
        .as_str()
        .context("an account without base64 data")?;
    Ok(Some(
        STANDARD
            .decode(data)
            .context("an account's data is not base64")?,
    ))
}

/// The mints a wallet holds exactly one token of (a stage-1 run takes the team wallet's own NFTs).
pub async fn mints_held_by(rpc: &Rpc, owner: &str) -> Result<HashSet<String>> {
    let params = json!([owner, { "programId": SPL_TOKEN }, { "encoding": "jsonParsed", "commitment": "confirmed" }]);
    let result = rpc.call("getTokenAccountsByOwner", params).await?;
    let accounts = result["value"].as_array().cloned().unwrap_or_default();
    Ok(accounts
        .iter()
        .map(|a| &a["account"]["data"]["parsed"]["info"])
        .filter(|info| info["tokenAmount"]["amount"] == "1")
        .filter_map(|info| info["mint"].as_str().map(str::to_string))
        .collect())
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::util::{respond, serve};

    // Real mainnet accounts, read on 2026-12-05: Piggy Girl Gang #1310 (its mint and metadata) and
    // Piggy Sol Gang #6545's metadata. Both metadata accounts are the 607-byte layout from 2021.
    const PGG_MINT_ACCOUNT: &str = concat!(
        "AQAAAAXR6i7jTsclflP6d+yjjJq1JVGbE7of2UkA8bvEvD7AAQAAAAAAAAAAAQEAAAAF0eou407HJX5T+nfso4yatSVRmxO6H9lJ",
        "APG7xLw+wA==",
    );
    pub const PGG_METADATA: &str = concat!(
        "BF7AvoXyrGBr52DfJKyN2ONc8oVchirwXmW4PPZdGygavVDn70Uy3hllt3jH5i2UjAQVojv7xVzKWMSCaEAzG2kgAAAAIzEzMTAA",
        "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAKAAAAUEdHAAAAAAAAAMgAAABodHRwczovL3JrMmNqanVqamd2cXdzbXkucHVibGlj",
        "LmJsb2IudmVyY2VsLXN0b3JhZ2UuY29tL3BpZ2d5LWdpcmwtZ2FuZy1qc29uL0RrMWNKQUFZUE1hNlkzOVFzMzFKbzhFb2ZUSnFK",
        "RkZFNjJGWERkdHlSUW1OLmpzb24AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
        "AAAAAAAAAAAAAAAAAAAAAAAAAPQBAQIAAAAF0eou407HJX5T+nfso4yatSVRmxO6H9lJAPG7xLw+wAEAXsC+hfKsYGvnYN8krI3Y",
        "41zyhVyGKvBeZbg89l0bKBoAZAABAf8AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
        "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
        "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
        "AAAAAAAAAA==",
    );
    const PSG_METADATA: &str = concat!(
        "BF7AvoXyrGBr52DfJKyN2ONc8oVchirwXmW4PPZdGygaqtP1q4HxRlZ/ShLxSQU0ufXqNu87fWe8w6gzhKKKfwEgAAAAIzY1NDUA",
        "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAKAAAAUFNHAAAAAAAAAMgAAABodHRwczovL3B1Yi1iMWE0NTc2M2YwYTY0ZDhmYTI3",
        "MWY2NmY1NTE0YTU2MS5yMi5kZXYvb2xkL21ldGFkYXRhL0NWcW1VWURQWDRGZ1Zqb1RDTEFTZHQ0TnozVFVnS0VWOEtDWW94cndj",
        "VXV2Lmpzb24AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
        "AAAAAAAAAAAAAAAAAAAAAAAAAPQBAQIAAAAF0eou407HJX5T+nfso4yatSVRmxO6H9lJAPG7xLw+wAEAXsC+hfKsYGvnYN8krI3Y",
        "41zyhVyGKvBeZbg89l0bKBoAZAABAfwBAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
        "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
        "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
        "AAAAAAAAAA==",
    );
    const PGG_MINT: &str = "Dk1cJAAYPMa6Y39Qs31Jo8EofTJqJFFE62FXDdtyRQmN";
    const PGG_METADATA_ADDRESS: &str = "EeXZ1TeLuBTfDh3VA1uMx1b7WD13984Pf28xQ7fZE3gM";
    const AUTHORITY: &str = "7NsngNMtXJNdHgeK4znQDZ5xVzT2nkGoGRGhMWApejCV";
    pub const NEW_URI: &str = "https://assets.piggygang.net/piggy-girl-gang/json/Dk1cJAAYPMa6Y39Qs31Jo8EofTJqJFFE62FXDdtyRQmN.json";

    pub fn account(b64: &str) -> Vec<u8> {
        STANDARD.decode(b64).unwrap()
    }

    fn decoded(b64: &str) -> Metadata {
        decode_metadata(&account(b64)).unwrap().unwrap()
    }

    #[test]
    fn decode_metadata_reads_a_piggy_girl_gang_account_no_token_standard_no_collection() {
        assert_eq!(account(PGG_METADATA).len(), 607);
        let creator = |address: &str, verified, share| Creator {
            address: address.to_string(),
            verified,
            share,
        };
        assert_eq!(
            decoded(PGG_METADATA),
            Metadata {
                update_authority: AUTHORITY.to_string(),
                mint: PGG_MINT.to_string(),
                name: "#1310".to_string(),
                symbol: "PGG".to_string(),
                uri: format!(
                    "https://rk2cjjujjgvqwsmy.public.blob.vercel-storage.com/piggy-girl-gang-json/{PGG_MINT}.json"
                ),
                seller_fee_basis_points: 500,
                creators: Some(vec![
                    creator("Pigv3gFWLWJL8QwrFBkdZLe1RYzNJTSJPGEUNVimJjh", true, 0),
                    creator(AUTHORITY, false, 100)
                ]),
                primary_sale_happened: false,
                is_mutable: true,
                edition_nonce: Some(255),
                token_standard: None,
                collection: None,
                uses: None,
            }
        );
    }

    #[test]
    fn decode_metadata_reads_a_piggy_sol_gang_account_as_non_fungible_padding_stripped() {
        let md = decoded(PSG_METADATA);
        assert_eq!(md.token_standard.as_deref(), Some("NonFungible"));
        assert_eq!((md.name.as_str(), md.symbol.as_str()), ("#6545", "PSG"));
        assert_eq!(
            md.uri,
            format!(
                "https://pub-b1a45763f0a64d8fa271f66f5514a561.r2.dev/old/metadata/{}.json",
                md.mint
            )
        );
        assert!(!md.uri.contains('\0') && !md.name.contains('\0'));
    }

    #[test]
    fn decode_metadata_returns_none_for_a_burn_v1_stub_a_closed_account_and_other_account_kinds() {
        assert_eq!(decode_metadata(&[0]).unwrap(), None);
        assert_eq!(decode_metadata(&[]).unwrap(), None);
        let mut edition = account(PGG_METADATA);
        edition[0] = 6; // a master edition's key
        assert_eq!(decode_metadata(&edition).unwrap(), None);
    }

    #[test]
    fn decode_metadata_refuses_an_account_that_ends_inside_a_field() {
        let error = decode_metadata(&account(PGG_METADATA)[..100]).unwrap_err();
        assert!(error.to_string().contains("ends early"));
    }

    #[test]
    fn decode_mint_reads_supply_and_decimals() {
        assert_eq!(
            decode_mint(&account(PGG_MINT_ACCOUNT)),
            Some(Mint {
                supply: 1,
                decimals: 0,
                initialized: true
            })
        );
        assert_eq!(decode_mint(&[0; 10]), None);
    }

    #[test]
    fn metadata_address_and_associated_token_address_derive_the_program_addresses() {
        assert_eq!(metadata_address(PGG_MINT).unwrap(), PGG_METADATA_ADDRESS);
        // checked against `spl-token address --token <mint> --owner <owner>`
        assert_eq!(
            associated_token_address(
                "Bcaaak4Lsui9PuGmS5tuhtF5ytDxRUPcKAmtH4365vFe",
                "94rPfXFW5yVyWw1yLSVNZvpnKqsgtqeTKijQ92DBUVTF"
            )
            .unwrap(),
            "7jdxc3sCKZikEcaqJ2Q6m2PaXWTpBSCeg2QZEJS8TcWL"
        );
        // From kit's getProgramDerivedAddress, before the port.
        for (mint, metadata, edition) in [
            (
                "xHiFdRaANj314ExfXY2YYprWcK9Mn8dYh1GExg5vgB7",
                "HZxAhDMmt4LdGKnmkmDkTpGPs36sgj3Yvqhw7KJiUgqg",
                "BnAZiHfCNMGVoGnb76u7LiyMzi659czKGo4MaA8pEzxU",
            ),
            (
                "CVqmUYDPX4FgVjoTCLASdt4Nz3TUgKEV8KCYoxrwcUuv",
                "AzDYEUbWsA3z5QvmQU3M22yYctnmap2KEWgQHLgsazoD",
                "DZnz3BtjaUVdWGjQrENyb8iqke1GeX583ijzUoUL9fLb",
            ),
            (
                "HM1MP6f13C5NjZHV6WBGgXXPnP9jbu6DyPpKVpCxGuiz",
                "jBYx2wbFaY6Ko7TdDGMTNFp2DNwsbNwejSwqrjUQr8m",
                "FDccJeREpT5MWwBqVVEFAHsqVLTQdgLrzYZxLCKcJFzP",
            ),
            (
                PGG_MINT,
                PGG_METADATA_ADDRESS,
                "68eK8qEqM3Y2MvYT8wz8RDPPBrGSvZiFhEswLX83jhcv",
            ),
        ] {
            assert_eq!(
                (
                    metadata_address(mint).unwrap(),
                    edition_address(mint).unwrap()
                ),
                (metadata.to_string(), edition.to_string())
            );
        }
    }

    #[test]
    fn cluster_named_goes_by_the_genesis_hash_and_calls_anything_else_on_this_machine_localnet() {
        assert_eq!(
            cluster_named(GENESIS[1].1, "https://example.invalid"),
            "devnet"
        );
        assert_eq!(
            cluster_named(GENESIS[0].1, "http://127.0.0.1:8899"),
            "mainnet-beta"
        );
        assert_eq!(cluster_named("abc", "http://127.0.0.1:8899"), "localnet");
        assert!(cluster_named("abc", "https://rpc.example.invalid").contains("unknown cluster"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn rpc_marks_a_refusal_that_answers_a_retry_since_an_earlier_attempt_may_have_got_through()
     {
        let answers = std::sync::Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new()));
        let queue = answers.clone();
        let server = serve(move |_| {
            let answer = queue
                .lock()
                .unwrap()
                .pop_front()
                .expect("an answer for each request");
            async move { answer }
        })
        .await
        .unwrap();
        let refusal = || {
            let body = r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32002,"message":"This transaction has already been processed"}}"#;
            respond(200, body, &[("content-type", "application/json")])
        };
        let rpc = Rpc::new(&server.url);
        answers.lock().unwrap().push_back(refusal());
        let first = rpc.call("sendTransaction", json!([])).await.unwrap_err();
        assert_eq!((first.code, first.retried), (Some(-32002), false));
        answers
            .lock()
            .unwrap()
            .extend([respond(503, "", &[("retry-after", "0.001")]), refusal()]);
        let retried = rpc.call("sendTransaction", json!([])).await.unwrap_err();
        assert_eq!((retried.code, retried.retried), (Some(-32002), true));
        assert_eq!(
            retried.message,
            "sendTransaction: This transaction has already been processed"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn call_with_waits_before_each_retry_and_not_before_the_first_attempt() {
        let answers =
            std::sync::Arc::new(std::sync::Mutex::new(std::collections::VecDeque::from([
                respond(503, "", &[("retry-after", "0.001")]),
                respond(429, "", &[("retry-after", "0.001")]),
                respond(
                    200,
                    r#"{"jsonrpc":"2.0","id":3,"result":"Sig"}"#,
                    &[("content-type", "application/json")],
                ),
            ])));
        let queue = answers.clone();
        let server = serve(move |_| {
            let answer = queue
                .lock()
                .unwrap()
                .pop_front()
                .expect("an answer for each request");
            async move { answer }
        })
        .await
        .unwrap();
        let rpc = Rpc::new(&server.url);
        let waits = Cell::new(0);
        let result = rpc
            .call_with("sendTransaction", json!([]), || {
                waits.set(waits.get() + 1);
                async {}
            })
            .await
            .unwrap();
        assert_eq!((result, waits.get()), (json!("Sig"), 2));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn rpc_errors_never_quote_the_url_and_a_short_batch_is_an_error_not_a_panic() {
        let server = serve(|request: hyper::Request<bytes::Bytes>| async move {
            let call: Value = serde_json::from_slice(request.body()).unwrap();
            let host = request.headers()["host"].to_str().unwrap().to_string();
            let body = if call["method"] == "getMultipleAccounts" {
                json!({ "jsonrpc": "2.0", "id": call["id"], "result": { "context": { "slot": 9 }, "value": [null] } })
            } else {
                let message = format!("no such key: http://{host}{}", request.uri());
                json!({ "jsonrpc": "2.0", "id": call["id"], "error": { "code": -32600, "message": message } })
            };
            respond(200, body.to_string(), &[("content-type", "application/json")])
        })
        .await
        .unwrap();
        let rpc = Rpc::new(&format!("{}/?api-key=0000-not-a-real-key", server.url));
        let refused = rpc.call("getSlot", json!([])).await.unwrap_err();
        assert_eq!(refused.message, "getSlot: no such key: <rpc>");
        let short = read_nfts(&rpc, &[PGG_MINT.to_string()], ReadOptions::default())
            .await
            .unwrap_err();
        assert_eq!(
            short.to_string(),
            "getMultipleAccounts: 1 accounts for 2 keys"
        );
    }

    #[test]
    fn retry_after_waits_as_asked_but_never_past_a_minute() {
        let wait = |value: &str| {
            let mut headers = reqwest::header::HeaderMap::new();
            headers.insert("retry-after", value.parse().unwrap());
            retry_after_ms(&headers)
        };
        assert_eq!(wait("2"), Some(2000.0));
        assert_eq!(wait("1e300"), Some(MAX_RETRY_AFTER_MS));
        assert_eq!(wait("0"), None);
        assert_eq!(wait("Wed, 21 Oct 2026 07:28:00 GMT"), None);
    }

    #[test]
    fn redact_takes_an_rpc_url_and_its_api_key_out_of_text() {
        let key = "0000-not-a-real-key-1111";
        let helius = format!("https://devnet.helius-rpc.com/?api-key={key}");
        assert_eq!(
            redact(
                &format!("error sending request for url ({helius})"),
                &helius
            ),
            "error sending request for url (<rpc>)"
        );
        let text = format!("GET https://devnet.helius-rpc.com/?api-key={key} failed");
        assert!(
            !redact(
                &text,
                &format!("https://devnet.helius-rpc.com?api-key={key}")
            )
            .contains(key)
        );
        let path = "https://x.solana-mainnet.quiknode.pro/abcdef0123456789/";
        assert!(!redact(&format!("{path} timed out"), path).contains("abcdef0123456789"));
        assert_eq!(
            redact(
                "api.devnet.solana.com said no",
                "https://api.devnet.solana.com"
            ),
            "api.devnet.solana.com said no"
        );
    }

    #[test]
    fn metadata_layout_says_where_each_field_of_a_2021_account_sits() {
        let layout = metadata_layout(&account(PGG_METADATA)).unwrap().unwrap();
        assert_eq!(layout.span("name"), (65, 101)); // u32 length 32, then the padded name
        assert_eq!(layout.span("uri"), (115, 319)); // u32 length 200, then the padded URI
        assert_eq!(layout.span("creators"), (321, 394));
        assert_eq!(layout.span("tokenStandard"), (398, 399)); // None: one byte
        let psg = metadata_layout(&account(PSG_METADATA)).unwrap().unwrap();
        assert_eq!(psg.span("tokenStandard"), (398, 400)); // Some(NonFungible)
    }

    #[test]
    fn update_uri_data_sends_the_new_uri_with_every_other_field_as_the_account_has_it() {
        for account in [account(PGG_METADATA), account(PSG_METADATA)] {
            let layout = metadata_layout(&account).unwrap().unwrap();
            let data = update_uri_data(&account, NEW_URI).unwrap();
            let uri = NEW_URI.as_bytes();
            let mut at = 0;
            let mut take = |n: usize| {
                at += n;
                &data[at - n..at]
            };
            assert_eq!(take(2), [UPDATE_METADATA_ACCOUNT_V2, 1]); // the instruction, Some(DataV2)
            assert_eq!(take(50), &account[65..115]); // name and symbol, NUL padding and all
            assert_eq!(
                u32::from_le_bytes(take(4).try_into().unwrap()) as usize,
                uri.len()
            );
            assert_eq!(take(uri.len()), uri);
            assert_eq!(take(75), &account[319..394]); // royalty and the creators, verified flags included
            assert_eq!(
                take(2),
                &account[layout.span("collection").0..layout.span("uses").1]
            ); // no collection, no uses
            assert_eq!(take(3), [0, 0, 0]); // update authority, primary sale and mutability: unchanged
            assert_eq!(at, data.len());
        }
        let long = format!("https://assets.piggygang.net/{}", "x".repeat(200));
        assert!(
            update_uri_data(&account(PGG_METADATA), &long)
                .unwrap_err()
                .to_string()
                .contains("over 200 bytes")
        );
        assert!(
            update_uri_data(&[0], NEW_URI)
                .unwrap_err()
                .to_string()
                .contains("not a metadata account")
        );
    }

    #[test]
    fn after_uri_update_is_the_account_with_its_uri_field_and_only_that_replaced() {
        let before = account(PGG_METADATA);
        let after = after_uri_update(&before, NEW_URI).unwrap();
        assert_eq!(after.len(), before.len());
        assert_eq!(after[..115], before[..115]);
        assert_eq!(after[319..], before[319..]);
        assert_eq!(u32::from_le_bytes(after[115..119].try_into().unwrap()), 200);
        let (mut was, mut is) = (
            decode_metadata(&before).unwrap().unwrap(),
            decode_metadata(&after).unwrap().unwrap(),
        );
        assert_eq!(is.uri, NEW_URI);
        (was.uri, is.uri) = (String::new(), String::new());
        assert_eq!(is, was);
    }

    #[test]
    fn uri_update_problems_names_whatever_an_update_changed_besides_the_uri() {
        let before = account(PGG_METADATA);
        let after = after_uri_update(&before, NEW_URI).unwrap();
        let problems = |after: Option<&[u8]>| uri_update_problems(&before, after, NEW_URI).unwrap();
        assert!(problems(Some(&after)).is_empty());
        let mut fungible = after.clone();
        fungible[398..400].copy_from_slice(&[1, 1]); // Some(FungibleAsset), as UpdateV1 without an edition leaves it
        assert!(
            problems(Some(&fungible))
                .contains(&r#"tokenStandard: is "FungibleAsset", expected null"#.to_string())
        );
        let other = after_uri_update(&before, &format!("{NEW_URI}?v=2")).unwrap();
        assert_eq!(
            problems(Some(&other)),
            [format!(r#"uri: is "{NEW_URI}?v=2", expected "{NEW_URI}""#)]
        );
        let longer = [after.as_slice(), &[0; 72]].concat();
        assert_eq!(
            problems(Some(&longer)),
            ["the account is 679 bytes, expected 607"]
        );
        assert_eq!(problems(None), ["the account is gone"]);
        let old_uri = decode_metadata(&before).unwrap().unwrap().uri;
        assert_eq!(
            problems(Some(&before)),
            [format!(r#"uri: is "{old_uri}", expected "{NEW_URI}""#)]
        );
    }
}
