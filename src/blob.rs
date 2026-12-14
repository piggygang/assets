//! The two Vercel Blob API calls upload makes, list and put, sent as @vercel/blob 2.9 sends them:
//! the same endpoint, headers and errors, and the same retries (the SDK's, then upload's own).

use std::future::Future;
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use reqwest::Method;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::util::{fail, network_error, secret_client, sleep_ms};

const API_URL: &str = "https://vercel.com/api/blob";
const API_VERSION: &str = "13";

/// The Blob API's endpoint: API_URL, or the one a variable (name, URL) sets instead, which must be
/// https, since every request carries the read-write token.
fn api_url(set: Option<(&str, String)>) -> Result<String, String> {
    match set {
        None => Ok(API_URL.to_string()),
        Some((_, url)) if reqwest::Url::parse(&url).is_ok_and(|url| url.scheme() == "https") => {
            Ok(url)
        }
        Some((name, _)) => Err(format!("{name} must be an https:// URL")),
    }
}

/// Why a Blob call failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlobError {
    /// rate_limited, with the seconds retry-after asked for.
    RateLimited(Option<i64>),
    /// service_unavailable.
    NotAvailable,
    /// unknown_error, internal_server_error, a code this client does not know, or a body that
    /// was not JSON.
    Unknown,
    /// No response, or a response that broke off.
    Network(String),
    /// A request that could not be made, such as one to a malformed URL or with a token that is
    /// no header value: trying again cannot help.
    Request(String),
    /// Any other error from the API, as its message.
    Api(String),
    /// A response that is not what the call returns.
    Unexpected(String),
}

impl std::fmt::Display for BlobError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BlobError::RateLimited(seconds) => {
                let wait = seconds
                    .filter(|s| *s != 0)
                    .map(|s| format!(" - try again in {s} seconds"))
                    .unwrap_or_default();
                write!(
                    f,
                    "Vercel Blob: Too many requests please lower the number of concurrent requests {wait}."
                )
            }
            BlobError::NotAvailable => f.write_str(
                "Vercel Blob: The blob service is currently not available. Please try again.",
            ),
            BlobError::Unknown => {
                f.write_str("Vercel Blob: Unknown error, please visit https://vercel.com/help.")
            }
            BlobError::Api(message) => write!(f, "Vercel Blob: {message}"),
            BlobError::Network(message)
            | BlobError::Request(message)
            | BlobError::Unexpected(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for BlobError {}

impl BlobError {
    /// Whether trying again may help: upload's withRetry tries these up to five times.
    pub fn is_transient(&self) -> bool {
        matches!(
            self,
            BlobError::RateLimited(_)
                | BlobError::NotAvailable
                | BlobError::Unknown
                | BlobError::Network(_)
        )
    }
}

/// Calls `f` up to five times while it fails with a transient error, waiting as a rate limit asks
/// or 1, 2, 4 and 8 s.
pub async fn with_retry<T, F, Fut>(mut f: F) -> Result<T, BlobError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, BlobError>>,
{
    let mut attempt = 1;
    loop {
        match f().await {
            Ok(value) => return Ok(value),
            Err(err) if !err.is_transient() || attempt == 5 => return Err(err),
            Err(err) => {
                let wait = match err {
                    BlobError::RateLimited(Some(seconds)) if seconds > 0 => seconds as f64 * 1000.0,
                    _ => 500.0 * 2f64.powi(attempt),
                };
                sleep_ms(wait).await;
            }
        }
        attempt += 1;
    }
}

/// A file the store holds, as list gives it.
#[derive(Clone, Debug, Deserialize)]
pub struct Listed {
    pub pathname: String,
    pub size: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Page {
    pub blobs: Vec<Listed>,
    pub cursor: Option<String>,
    pub has_more: bool,
}

#[derive(Debug, Deserialize)]
pub struct Put {
    pub url: String,
    pub pathname: String,
}

/// A client for one store, given its read-write token.
pub struct Blob {
    client: reqwest::Client,
    api: String,
    token: String,
    store_id: String,
    /// The SDK's own retries of a request, for a network error or a 5xx-like code, and the wait
    /// before the first (doubling after, and each times a random 1 to 2).
    retries: u32,
    min_timeout_ms: f64,
}

impl Blob {
    /// A client for the Blob API, or for the endpoint VERCEL_BLOB_API_URL (or the SDK's other name
    /// for it, NEXT_PUBLIC_VERCEL_BLOB_API_URL) names instead, which must be https, since every
    /// request carries the token. Only tests point a client at plain http, through Blob::at.
    pub fn new(token: &str) -> Blob {
        let set = ["VERCEL_BLOB_API_URL", "NEXT_PUBLIC_VERCEL_BLOB_API_URL"]
            .into_iter()
            .find_map(|name| {
                let url = std::env::var(name).ok().filter(|url| !url.is_empty())?;
                Some((name, url))
            });
        Blob::at(&api_url(set).unwrap_or_else(|err| fail(err)), token)
    }

    fn at(api: &str, token: &str) -> Blob {
        Blob {
            client: secret_client(),
            api: api.to_string(),
            token: token.to_string(),
            // The SDK's reading of a read-write token, vercel_blob_rw_<store>_<secret>.
            store_id: token.split('_').nth(3).unwrap_or_default().to_string(),
            retries: 10,
            min_timeout_ms: 1000.0,
        }
    }

    /// One page of the files whose path starts with `prefix`, at most 1000.
    pub async fn list(&self, prefix: &str, cursor: Option<&str>) -> Result<Page, BlobError> {
        let mut query = vec![("limit", "1000"), ("prefix", prefix)];
        query.extend(cursor.map(|cursor| ("cursor", cursor)));
        self.request(Method::GET, &format!("?{}", form_encode(&query)), &[], None)
            .await
    }

    /// Stores `bytes` at `pathname` for anyone to read, replacing what is there, served with
    /// `content_type` and kept by caches for `max_age` seconds.
    pub async fn put(
        &self,
        pathname: &str,
        bytes: Bytes,
        content_type: &str,
        max_age: u64,
    ) -> Result<Put, BlobError> {
        let headers = [
            ("x-vercel-blob-access", "public".to_string()),
            ("x-add-random-suffix", "0".to_string()),
            ("x-allow-overwrite", "1".to_string()),
            ("x-content-type", content_type.to_string()),
            ("x-cache-control-max-age", max_age.to_string()),
        ];
        let path = format!("/?{}", form_encode(&[("pathname", pathname)]));
        self.request(Method::PUT, &path, &headers, Some(bytes))
            .await
    }

    async fn request<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        headers: &[(&str, String)],
        body: Option<Bytes>,
    ) -> Result<T, BlobError> {
        let url = format!("{}{path}", self.api);
        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let request_id = format!("{}:{ms}:{:x}", self.store_id, fastrand::u64(..));
        let mut attempt = 0;
        let response = loop {
            let mut request = self
                .client
                .request(method.clone(), &url)
                .header("x-api-blob-request-id", &request_id)
                .header("x-vercel-blob-store-id", &self.store_id)
                .header("x-api-blob-request-attempt", attempt.to_string())
                .header("x-api-version", API_VERSION)
                .header("authorization", format!("Bearer {}", self.token));
            for (name, value) in headers {
                request = request.header(*name, value);
            }
            if let Some(body) = &body {
                request = request.body(body.clone());
            }
            let error = match request.send().await {
                Ok(response) if response.status().is_success() => break response,
                Ok(response) => {
                    let (code, error) = api_error(response).await;
                    if !matches!(
                        code.as_str(),
                        "unknown_error" | "service_unavailable" | "internal_server_error"
                    ) {
                        return Err(error);
                    }
                    error
                }
                Err(err) if err.is_builder() => {
                    return Err(BlobError::Request(format!(
                        "the Blob API request could not be made: {}",
                        network_error(err)
                    )));
                }
                Err(err) => BlobError::Network(network_error(err)),
            };
            if attempt >= self.retries {
                return Err(error);
            }
            sleep_ms(
                ((1.0 + fastrand::f64()) * self.min_timeout_ms * 2f64.powi(attempt as i32)).round(),
            )
            .await;
            attempt += 1;
        };
        let text = response
            .text()
            .await
            .map_err(|err| BlobError::Network(network_error(err)))?;
        serde_json::from_str(&text).map_err(|err| {
            BlobError::Unexpected(format!("unexpected response from the Blob API: {err}"))
        })
    }
}

/// The error code of a failed response, and the error the SDK makes of it.
async fn api_error(response: reqwest::Response) -> (String, BlobError) {
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(parse_int);
    let body: Value = response
        .bytes()
        .await
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or(Value::Null);
    let error = body.get("error");
    let message = error
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let mut code = error
        .and_then(|e| e.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("unknown_error")
        .to_string();
    if let Some(m) = &message {
        if m.contains("contentType") && m.contains("is not allowed") {
            code = "content_type_not_allowed".into();
        }
        if m.contains("\"pathname\"") && m.contains("does not match the token payload") {
            code = "client_token_pathname_mismatch".into();
        }
        if m == "Token expired" {
            code = "client_token_expired".into();
        }
        if m.contains("the file length cannot be greater than") {
            code = "file_too_large".into();
        }
        if m.starts_with("OIDC is enabled for this project, but not for the")
            && m.contains("environment.")
        {
            code = "oidc_environment_not_allowed".into();
        }
    }
    let shown = message.clone().unwrap_or_else(|| "undefined".to_string());
    let api = |text: &str| BlobError::Api(text.to_string());
    let error = match code.as_str() {
        "store_suspended" => api("This store has been suspended."),
        "forbidden" => api("Access denied, please provide a valid token for this resource."),
        "oidc_environment_not_allowed" => api(&shown),
        "content_type_not_allowed" => api(&format!("Content type mismatch, {shown}.")),
        "client_token_pathname_mismatch" => api(&format!(
            "Pathname mismatch, {shown}. Check the pathname used in upload() or put() matches the one from the client token."
        )),
        "client_token_expired" => api("Client token has expired."),
        "file_too_large" => api(&format!("File is too large, {shown}.")),
        "not_found" => api("The requested blob does not exist"),
        "client_token_not_allowed" => api(message.as_deref().unwrap_or(
            "This operation is not available when using a client token. Use a read\u{2013}write or OIDC token on the server.",
        )),
        "store_not_found" => api("This store does not exist."),
        "bad_request" => api(message.as_deref().unwrap_or("Bad request")),
        "service_unavailable" => BlobError::NotAvailable,
        "rate_limited" => BlobError::RateLimited(retry_after),
        "precondition_failed" => api("Precondition failed: ETag mismatch."),
        _ => BlobError::Unknown,
    };
    (code, error)
}

/// parseInt's reading of a header: the leading whole number, if any.
fn parse_int(text: &str) -> Option<i64> {
    let text = text.trim_start();
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    let end = digits
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(digits.len());
    let number: i64 = digits[..end].parse().ok()?;
    Some(if text.starts_with('-') {
        -number
    } else {
        number
    })
}

/// A query string as URLSearchParams writes one.
fn form_encode(pairs: &[(&str, &str)]) -> String {
    let encode = |text: &str| {
        text.bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'*' | b'-' | b'.' | b'_' => {
                    (b as char).to_string()
                }
                b' ' => "+".to_string(),
                _ => format!("%{b:02X}"),
            })
            .collect::<String>()
    };
    pairs
        .iter()
        .map(|(key, value)| format!("{}={}", encode(key), encode(value)))
        .collect::<Vec<_>>()
        .join("&")
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::util::{respond, serve};

    const TOKEN: &str = "vercel_blob_rw_StoreId123_secret";

    /// What the mock store saw: method, path and query, headers and body.
    type Seen = Arc<Mutex<Vec<(String, String, reqwest::header::HeaderMap, Bytes)>>>;

    fn quick(api: &str) -> Blob {
        Blob {
            retries: 2,
            min_timeout_ms: 1.0,
            ..Blob::at(api, TOKEN)
        }
    }

    #[test]
    fn a_blob_endpoint_set_in_the_environment_must_be_https_even_on_this_machine() {
        assert_eq!(api_url(None).unwrap(), API_URL);
        let set = |url: &str| api_url(Some(("VERCEL_BLOB_API_URL", url.to_string())));
        assert_eq!(
            set("https://blob.example.invalid/api").unwrap(),
            "https://blob.example.invalid/api"
        );
        for url in [
            "http://127.0.0.1:3000/api/blob",
            "http://localhost/api",
            "http://blob.example.invalid/api",
            "not a url",
        ] {
            assert_eq!(
                set(url).unwrap_err(),
                "VERCEL_BLOB_API_URL must be an https:// URL"
            );
        }
    }

    #[test]
    fn form_encode_writes_a_query_as_url_search_params_does() {
        assert_eq!(
            form_encode(&[("pathname", "piggy-girl-gang/images/a b+c.png")]),
            "pathname=piggy-girl-gang%2Fimages%2Fa+b%2Bc.png"
        );
        assert_eq!(
            form_encode(&[
                ("limit", "1000"),
                ("prefix", "pig-mud/json/"),
                ("cursor", "x~y")
            ]),
            "limit=1000&prefix=pig-mud%2Fjson%2F&cursor=x%7Ey"
        );
        assert_eq!(parse_int(" 7s"), Some(7));
        assert_eq!(parse_int("-3"), Some(-3));
        assert_eq!(parse_int("soon"), None);
    }

    #[tokio::test]
    async fn put_sends_what_the_sdk_sends_and_returns_where_the_file_went() {
        let seen: Seen = Arc::default();
        let log = seen.clone();
        let server = serve(move |request| {
            let log = log.clone();
            async move {
                let pathname = request.uri().query().unwrap_or_default().trim_start_matches("pathname=").replace("%2F", "/");
                let path_and_query = request.uri().path_and_query().map(|p| p.to_string()).unwrap_or_default();
                log.lock().unwrap().push((request.method().to_string(), path_and_query, request.headers().clone(), request.body().clone()));
                let body = serde_json::json!({ "url": format!("https://storeid123.public.blob.vercel-storage.com/{pathname}"), "pathname": pathname });
                respond(200, body.to_string(), &[("content-type", "application/json")])
            }
        })
        .await
        .unwrap();
        let blob = quick(&server.url);
        let put = blob
            .put(
                "pig-mud/json/1.json",
                Bytes::from_static(b"{}"),
                "application/json",
                86_400,
            )
            .await
            .unwrap();
        assert_eq!(
            put.url,
            "https://storeid123.public.blob.vercel-storage.com/pig-mud/json/1.json"
        );
        assert_eq!(put.pathname, "pig-mud/json/1.json");
        let seen = seen.lock().unwrap();
        let (method, path, headers, body) = &seen[0];
        assert_eq!(
            (method.as_str(), path.as_str(), body.as_ref()),
            ("PUT", "/?pathname=pig-mud%2Fjson%2F1.json", &b"{}"[..])
        );
        let header = |name: &str| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_string()
        };
        assert_eq!(header("authorization"), format!("Bearer {TOKEN}"));
        assert_eq!(header("x-vercel-blob-store-id"), "StoreId123");
        assert_eq!(header("x-api-version"), "13");
        assert_eq!(header("x-api-blob-request-attempt"), "0");
        assert!(header("x-api-blob-request-id").starts_with("StoreId123:"));
        assert_eq!(header("x-vercel-blob-access"), "public");
        assert_eq!(header("x-add-random-suffix"), "0");
        assert_eq!(header("x-allow-overwrite"), "1");
        assert_eq!(header("x-content-type"), "application/json");
        assert_eq!(header("x-cache-control-max-age"), "86400");
    }

    #[tokio::test]
    async fn the_sdk_retries_unavailable_but_not_rate_limited_and_names_errors_as_it_does() {
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let log = attempts.clone();
        let server = serve(move |request| {
            let log = log.clone();
            async move {
                let attempt = request.headers()["x-api-blob-request-attempt"].to_str().unwrap().to_string();
                let query = request.uri().query().unwrap_or_default().to_string();
                log.lock().unwrap().push(attempt.clone());
                let error = |code: &str, message: &str| serde_json::json!({ "error": { "code": code, "message": message } }).to_string();
                match query.as_str() {
                    q if q.contains("prefix=busy") && attempt == "0" => respond(503, error("service_unavailable", "busy"), &[]),
                    q if q.contains("prefix=busy") => respond(200, r#"{"blobs":[{"pathname":"busy/a.png","size":3,"url":"u"}],"hasMore":false}"#, &[]),
                    q if q.contains("prefix=limited") => respond(429, error("rate_limited", "slow down"), &[("retry-after", "7")]),
                    q if q.contains("prefix=forbidden") => respond(403, error("forbidden", "no"), &[]),
                    _ => respond(502, "<html>bad gateway</html>", &[]),
                }
            }
        })
        .await
        .unwrap();
        let blob = quick(&server.url);
        let page = blob.list("busy/", None).await.unwrap();
        assert_eq!(
            (
                page.blobs[0].pathname.as_str(),
                page.blobs[0].size,
                page.has_more
            ),
            ("busy/a.png", 3, false)
        );
        assert_eq!(*attempts.lock().unwrap(), ["0", "1"]);

        attempts.lock().unwrap().clear();
        let limited = blob.list("limited/", None).await.unwrap_err();
        assert_eq!(limited, BlobError::RateLimited(Some(7)));
        assert_eq!(
            limited.to_string(),
            "Vercel Blob: Too many requests please lower the number of concurrent requests  - try again in 7 seconds."
        );
        assert_eq!(*attempts.lock().unwrap(), ["0"]);

        let forbidden = blob.list("forbidden/", None).await.unwrap_err();
        assert_eq!(
            forbidden.to_string(),
            "Vercel Blob: Access denied, please provide a valid token for this resource."
        );
        assert!(!forbidden.is_transient());

        attempts.lock().unwrap().clear();
        let unknown = blob.list("gateway/", Some("c1")).await.unwrap_err();
        assert_eq!(
            unknown.to_string(),
            "Vercel Blob: Unknown error, please visit https://vercel.com/help."
        );
        assert!(unknown.is_transient());
        assert_eq!(*attempts.lock().unwrap(), ["0", "1", "2"]);
    }

    #[tokio::test]
    async fn a_request_that_cannot_be_made_fails_as_such_and_is_not_tried_again() {
        let bad_url = quick("not a url").list("pig-mud/", None).await.unwrap_err();
        assert!(
            matches!(&bad_url, BlobError::Request(message) if message.starts_with("the Blob API request could not be made: "))
        );
        assert!(!bad_url.is_transient());
        let bad_token = Blob {
            retries: 2,
            min_timeout_ms: 1.0,
            ..Blob::at("http://127.0.0.1:9", "vercel_blob_rw_a_b\n")
        };
        let refused = bad_token.list("pig-mud/", None).await.unwrap_err();
        assert!(matches!(refused, BlobError::Request(_)));
    }

    #[tokio::test]
    async fn with_retry_tries_a_transient_error_again_and_gives_up_on_another() {
        let calls = std::cell::Cell::new(0);
        let result = with_retry(|| {
            calls.set(calls.get() + 1);
            let n = calls.get();
            async move {
                if n < 2 {
                    Err(BlobError::RateLimited(Some(0)))
                } else {
                    Ok(n)
                }
            }
        });
        tokio::time::pause();
        assert_eq!(result.await, Ok(2));
        calls.set(0);
        let refused = with_retry(|| {
            calls.set(calls.get() + 1);
            async { Err::<(), _>(BlobError::Api("This store does not exist.".into())) }
        });
        assert_eq!(
            refused.await,
            Err(BlobError::Api("This store does not exist.".into()))
        );
        assert_eq!(calls.get(), 1);
    }
}
