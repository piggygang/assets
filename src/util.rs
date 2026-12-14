//! What the tools share besides the store layout and the chain: the repo's paths, .env.local, JSON
//! files, keypair files, child processes, Ctrl-C, and a few small helpers.

use std::cell::{Cell, RefCell};
use std::convert::Infallible;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::future::Future;
use std::io::{ErrorKind, Read};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use serde::Serialize;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};

/// The repo this binary was built from, where vercel.json, manifests/, runs/ and .tools/ live.
pub fn repo() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

/// Prints `message` and exits 2: the arguments are wrong, or nothing was done.
pub fn fail(message: impl std::fmt::Display) -> ! {
    eprintln!("{message}");
    std::process::exit(2)
}

/// Loads `file`'s variables into the environment, as `node --env-file-if-exists` does: a missing
/// file is no error, and a variable already in the environment keeps its value, even an empty one.
/// Never prints a value: the file holds the store token and RPC URLs with API keys. Call it only
/// while no other thread runs.
pub fn load_env_file(file: &Path) {
    let Ok(text) = std::fs::read_to_string(file) else {
        return;
    };
    for (key, value) in parse_env(&text) {
        if std::env::var_os(&key).is_none() {
            // SAFETY: main calls this before it starts the runtime, while it is the only thread.
            unsafe { std::env::set_var(key, value) };
        }
    }
}

/// The variables of a .env file in Node's dialect: `#` starts a comment line, `export ` may lead,
/// a quoted value is what is inside its quotes (`\n` is a newline inside double quotes), and an
/// unquoted one ends at its first `#`.
pub fn parse_env(text: &str) -> Vec<(String, String)> {
    let mut vars = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() {
            continue;
        }
        let value = value.trim();
        let quote = value
            .chars()
            .next()
            .filter(|c| matches!(c, '"' | '\'' | '`'));
        let value = match quote.and_then(|q| value[1..].find(q).map(|end| (q, &value[1..1 + end])))
        {
            Some(('"', inside)) => inside.replace("\\n", "\n"),
            Some((_, inside)) => inside.to_string(),
            None => value
                .split('#')
                .next()
                .unwrap_or_default()
                .trim()
                .to_string(),
        };
        vars.push((key.to_string(), value));
    }
    vars
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hex = String::with_capacity(64);
    for byte in Sha256::digest(bytes) {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// Runs `f` on indexes 0..len, at most `size` at once, all on the calling task (as a JS promise
/// pool runs on one thread); stops taking new indexes once `stop()` is true.
pub async fn pool<F, Fut>(len: usize, size: usize, stop: impl Fn() -> bool, f: F)
where
    F: Fn(usize) -> Fut,
    Fut: Future<Output = ()>,
{
    let next = &Cell::new(0);
    let (stop, f) = (&stop, &f);
    let workers = (0..size.min(len)).map(|_| async move {
        while next.get() < len && !stop() {
            let i = next.get();
            next.set(i + 1);
            f(i).await;
        }
    });
    futures_util::future::join_all(workers).await;
}

/// pool() for work that can fail: after the first error no index is started, and that error is
/// returned once the ones in flight have finished.
pub async fn try_pool<F, Fut>(len: usize, size: usize, f: F) -> Result<()>
where
    F: Fn(usize) -> Fut,
    Fut: Future<Output = Result<()>>,
{
    try_pool_until(len, size, || false, f).await
}

/// try_pool() that also stops taking indexes once `stop()` is true.
pub async fn try_pool_until<F, Fut>(
    len: usize,
    size: usize,
    stop: impl Fn() -> bool,
    f: F,
) -> Result<()>
where
    F: Fn(usize) -> Fut,
    Fut: Future<Output = Result<()>>,
{
    let error: RefCell<Option<anyhow::Error>> = RefCell::new(None);
    let failed = &error;
    let f = &f;
    pool(
        len,
        size,
        || stop() || failed.borrow().is_some(),
        |i| async move {
            if let Err(err) = f(i).await {
                failed.borrow_mut().get_or_insert(err);
            }
        },
    )
    .await;
    error.into_inner().map_or(Ok(()), Err)
}

pub async fn sleep_ms(ms: f64) {
    if ms > 0.0 {
        tokio::time::sleep(Duration::from_secs_f64(ms / 1000.0)).await;
    }
}

/// Picks n items at random (all of them, in order, when n is None or not smaller).
pub fn sample<T>(mut items: Vec<T>, n: Option<usize>) -> Vec<T> {
    let Some(n) = n.filter(|&n| n < items.len()) else {
        return items;
    };
    for i in 0..n {
        let j = i + fastrand::usize(..items.len() - i);
        items.swap(i, j);
    }
    items.truncate(n);
    items
}

/// A whole number as JavaScript's Number() reads one ("8", " 8 ", "8.0", "1e3"), or None.
pub fn whole_number(text: &str) -> Option<i64> {
    let value: f64 = text.trim().parse().ok()?;
    (value.is_finite() && value.fract() == 0.0 && value.abs() < 9.0e15).then_some(value as i64)
}

/// JavaScript's Number.prototype.toFixed: `x` rounded to `digits` decimals, half up, from its
/// exact binary value (so 1.005 is 1.00, and 0.0078125 is 0.007813).
pub fn to_fixed(x: f64, digits: usize) -> String {
    let exact = format!("{:.1100}", x.abs());
    let (whole, fraction) = exact.split_once('.').unwrap_or((&exact, ""));
    let mut kept: Vec<u8> = format!("{whole}{}", &fraction[..digits]).into_bytes();
    if fraction.as_bytes()[digits] >= b'5' {
        let mut i = kept.len();
        loop {
            if i == 0 {
                kept.insert(0, b'1');
                break;
            }
            i -= 1;
            if kept[i] == b'9' {
                kept[i] = b'0';
            } else {
                kept[i] += 1;
                break;
            }
        }
    }
    let point = kept.len() - digits;
    let text = String::from_utf8(kept).expect("digits");
    let sign = if x < 0.0 { "-" } else { "" };
    if digits == 0 {
        format!("{sign}{text}")
    } else {
        format!("{sign}{}.{}", &text[..point], &text[point..])
    }
}

/// Lamports as SOL with six decimals.
pub fn sol(lamports: f64) -> String {
    to_fixed(lamports / 1e9, 6)
}

pub fn now_iso() -> String {
    humantime::format_rfc3339_millis(std::time::SystemTime::now()).to_string()
}

/// `path` made absolute against the working directory, with `.` and `..` resolved, as Node's
/// path.resolve does.
pub fn resolve(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let mut out = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// A path as the tools print it: relative to the working directory, unless it lies outside it.
pub fn display_path(path: &Path) -> String {
    let path = resolve(path);
    let cwd = resolve(Path::new("."));
    match path.strip_prefix(&cwd) {
        Ok(inside) if inside.as_os_str().is_empty() => ".".to_string(),
        Ok(inside) => inside.display().to_string(),
        Err(_) => path.display().to_string(),
    }
}

/// The last part of a path without `ext`, as Node's path.basename(path, ext) gives it.
pub fn basename(pathname: &str, ext: &str) -> String {
    let name = file_name(pathname);
    name.strip_suffix(ext)
        .filter(|stem| !stem.is_empty())
        .unwrap_or(&name)
        .to_string()
}

/// The last part of a path, as Node's path.basename gives it.
pub fn file_name(path: &str) -> String {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_string()
}

/// Reads a JSON file, or None when there is none.
pub fn read_json<T: DeserializeOwned>(file: &Path) -> Result<Option<T>> {
    match std::fs::read_to_string(file) {
        Ok(text) => serde_json::from_str(&text)
            .map(Some)
            .with_context(|| format!("{}: not the JSON expected", file.display())),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("reading {}", file.display())),
    }
}

/// Writes a JSON file whole or not at all, laid out as JSON.stringify(value, null, 2) lays it out:
/// a stopped run, or a crash of the machine, never leaves half a file.
pub fn write_json(file: &Path, value: &impl Serialize) -> Result<()> {
    let mut text = serde_json::to_string_pretty(value)?;
    text.push('\n');
    write_atomically(file, text.as_bytes())
}

/// Writes `file` through a .tmp file renamed into place: the .tmp file is on disk before the
/// rename, and the rename before this returns, so after a crash of the machine, not only of this
/// process, `file` is the old one or the new one, whole.
pub fn write_atomically(file: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let mut tmp = file.as_os_str().to_owned();
    tmp.push(".tmp");
    std::fs::File::create(&tmp)
        .and_then(|mut out| {
            std::io::Write::write_all(&mut out, bytes)?;
            out.sync_all()
        })
        .with_context(|| format!("writing {}", file.display()))?;
    std::fs::rename(&tmp, file).with_context(|| format!("writing {}", file.display()))?;
    sync_folder_of(file).with_context(|| format!("writing {}", file.display()))
}

/// Syncs the folder `file` is in, so its entry there, for a file just created or renamed into
/// place, is on disk: syncing the file itself does not do that.
pub fn sync_folder_of(file: &Path) -> std::io::Result<()> {
    let folder = file
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::File::open(folder)?.sync_all()
}

/// The 64 bytes of a Solana CLI keypair file, a JSON array: the secret key, then the public key.
pub fn read_keypair_bytes(file: &Path) -> Result<Vec<u8>> {
    let text =
        std::fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?;
    let bytes: Vec<u8> = serde_json::from_str(&text)
        .map_err(|_| anyhow!("{}: not a keypair file", file.display()))?;
    if bytes.len() != 64 {
        bail!("{}: not a keypair file", file.display());
    }
    Ok(bytes)
}

/// The address of a Solana CLI keypair file: the last 32 of its 64 bytes are the public key.
pub fn address_of_keypair(file: &Path) -> Result<String> {
    Ok(bs58::encode(&read_keypair_bytes(file)?[32..]).into_string())
}

/// Makes a keypair file, readable by its owner only, unless there is one; returns its address.
pub async fn new_keypair(file: &Path) -> Result<String> {
    match std::fs::metadata(file) {
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => {
            if let Some(dir) = file.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let outfile = file.as_os_str();
            let args: [&OsStr; 5] = [
                "new".as_ref(),
                "--no-bip39-passphrase".as_ref(),
                "--silent".as_ref(),
                "--outfile".as_ref(),
                outfile,
            ];
            let result = run("solana-keygen", &args, RunOptions::default()).await?;
            if result.code != Some(0) {
                bail!(
                    "solana-keygen new exited {}:\n{}",
                    result
                        .code
                        .map_or_else(|| result.exit(), |code| code.to_string()),
                    result.out
                );
            }
            std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o600))?;
        }
        Err(err) => return Err(err).with_context(|| format!("reading {}", file.display())),
    }
    address_of_keypair(file)
}

pub struct RunOptions<'a> {
    /// Added to the environment the command inherits.
    pub env: &'a [(&'a str, &'a str)],
    /// Sends the command `signal` once this returns true; it is asked every 100 ms.
    pub interrupt_when: Option<&'a dyn Fn() -> bool>,
    pub signal: i32,
}

impl Default for RunOptions<'_> {
    fn default() -> Self {
        RunOptions {
            env: &[],
            interrupt_when: None,
            signal: libc::SIGINT,
        }
    }
}

pub struct RunResult {
    /// The exit code, or None when a signal ended the command.
    pub code: Option<i32>,
    /// The signal that ended it, such as "SIGKILL".
    pub signal: Option<String>,
    /// What it printed, stdout and stderr together, carriage returns as newlines.
    pub out: String,
}

impl RunResult {
    /// How it ended, as `exit 3` or `SIGINT`.
    pub fn exit(&self) -> String {
        match (&self.signal, self.code) {
            (Some(signal), _) => signal.clone(),
            (None, Some(code)) => format!("exit {code}"),
            (None, None) => "no exit code".to_string(),
        }
    }
}

/// Runs a command and collects what it prints, stdout and stderr together in the order it printed
/// them. `interrupt_when` sends it `signal` (SIGINT, what Ctrl-C sends, unless told otherwise).
pub async fn run(
    command: impl AsRef<OsStr>,
    args: &[impl AsRef<OsStr>],
    opts: RunOptions<'_>,
) -> Result<RunResult> {
    let name = command.as_ref().to_string_lossy().into_owned();
    let (mut reader, writer) = std::io::pipe()?;
    let mut cmd = tokio::process::Command::new(command);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(writer.try_clone()?)
        .stderr(writer);
    for (key, value) in opts.env {
        cmd.env(key, value);
    }
    let mut child = cmd
        .spawn()
        .with_context(|| format!("{name}: could not start it"))?;
    // The command holds this process's copies of the pipe's write end: drop them, so reading ends
    // when the child and whatever it started have closed theirs.
    drop(cmd);
    let reading = tokio::task::spawn_blocking(move || {
        let mut out = Vec::new();
        reader.read_to_end(&mut out).map(|_| out)
    });
    let status = match opts.interrupt_when {
        Some(ready) => loop {
            tokio::select! {
                status = child.wait() => break status?,
                () = tokio::time::sleep(Duration::from_millis(100)) => {
                    if ready() {
                        if let Some(pid) = child.id() {
                            signal_process(pid, opts.signal);
                        }
                        break child.wait().await?;
                    }
                }
            }
        },
        None => child.wait().await?,
    };
    let out = reading.await??;
    Ok(RunResult {
        code: status.code(),
        signal: status.signal().map(signal_name),
        out: String::from_utf8_lossy(&out).replace('\r', "\n"),
    })
}

pub fn signal_process(pid: u32, signal: i32) {
    // SAFETY: kill(2) takes any pid and signal number, and reports a bad one as an error.
    unsafe { libc::kill(pid as libc::pid_t, signal) };
}

pub fn signal_name(signal: i32) -> String {
    match signal {
        libc::SIGINT => "SIGINT".to_string(),
        libc::SIGKILL => "SIGKILL".to_string(),
        libc::SIGTERM => "SIGTERM".to_string(),
        other => format!("signal {other}"),
    }
}

/// Ctrl-C as the tools take it: the first sets the flag this returns and prints `message`; one
/// more, or one after something else set the flag, quits at once with 130.
pub fn stop_on_ctrl_c(message: &'static str) -> Arc<AtomicBool> {
    let stopping = Arc::new(AtomicBool::new(false));
    let flag = stopping.clone();
    let mut interrupts = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
        .expect("a Ctrl-C handler");
    tokio::spawn(async move {
        loop {
            interrupts.recv().await;
            if flag.swap(true, Ordering::SeqCst) {
                std::process::exit(130);
            }
            println!("{message}");
        }
    });
    stopping
}

/// The HTTP client every tool uses. Like Node's fetch, it waits 10 s for a connection and 300 s
/// for a response that has stalled. It sends no Referer: a redirect would carry the URL it came
/// from, API key and all, to the next host.
pub fn http_client() -> reqwest::Client {
    client_builder().build().expect("an HTTP client")
}

/// http_client() for requests that carry a secret, the Blob token or an RPC API key in the URL.
/// It follows a redirect only where is_https_or_local() would send the secret itself: one to
/// plain http off this machine could carry it in the clear.
pub fn secret_client() -> reqwest::Client {
    client_builder()
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 10 {
                attempt.error("too many redirects")
            } else if is_https_or_local(attempt.url().as_str()) {
                attempt.follow()
            } else {
                attempt.error("refused a redirect to plain http off this machine")
            }
        }))
        .build()
        .expect("an HTTP client")
}

fn client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(300))
        .referer(false)
}

/// Whether `url` is on this machine (127.0.0.1, localhost or [::1]).
pub fn on_this_machine(url: &reqwest::Url) -> bool {
    matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
}

/// Whether a secret sent to `url`, a token or an API key in the URL itself, stays off the network
/// in the clear: an https URL, or plain http to this machine (a local validator, a test server).
pub fn is_https_or_local(url: &str) -> bool {
    reqwest::Url::parse(url).is_ok_and(|url| {
        url.scheme() == "https" || (url.scheme() == "http" && on_this_machine(&url))
    })
}

/// What went wrong with a request, without its URL, which may carry an API key: the innermost
/// cause, such as "Connection refused (os error 61)".
pub fn network_error(err: reqwest::Error) -> String {
    let err = err.without_url();
    let mut cause: &(dyn std::error::Error + 'static) = &err;
    while let Some(source) = cause.source() {
        cause = source;
    }
    cause.to_string()
}

/// A local HTTP server, for the rehearsal's dropping RPC and for tests. It stops taking
/// connections when dropped.
pub struct Server {
    pub url: String,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Serves `handler` on 127.0.0.1 at a free port, each request with its body read whole.
pub async fn serve<F, Fut>(handler: F) -> Result<Server>
where
    F: Fn(Request<Bytes>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Response<Full<Bytes>>> + Send + 'static,
{
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    let handler = Arc::new(handler);
    let task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let handler = handler.clone();
            tokio::spawn(async move {
                let service = hyper::service::service_fn(move |request: Request<Incoming>| {
                    let handler = handler.clone();
                    async move {
                        let (parts, body) = request.into_parts();
                        let body = body
                            .collect()
                            .await
                            .map(|b| b.to_bytes())
                            .unwrap_or_default();
                        Ok::<_, Infallible>(handler(Request::from_parts(parts, body)).await)
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    Ok(Server { url, task })
}

/// A response for serve(): `status`, a JSON or empty body, and `headers`.
pub fn respond(
    status: u16,
    body: impl Into<Bytes>,
    headers: &[(&str, &str)],
) -> Response<Full<Bytes>> {
    let mut response = Response::builder().status(status);
    for (key, value) in headers {
        response = response.header(*key, *value);
    }
    response
        .body(Full::new(body.into()))
        .expect("a valid response")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basename_takes_the_last_part_of_a_path_as_node_does() {
        assert_eq!(basename("piggy-girl-gang/json/Dk1c.json", ".json"), "Dk1c");
        assert_eq!(basename("pig-mud/json/.json", ".json"), ".json");
        assert_eq!(basename("pig-mud/json/readme", ".json"), "readme");
        assert_eq!(file_name("runs/devnet/fixtures/map.json"), "map.json");
        assert_eq!(file_name("maps/"), "maps");
    }

    #[test]
    fn to_fixed_rounds_as_javascript_does() {
        assert_eq!(to_fixed(0.0078125, 6), "0.007813"); // a tie: JavaScript takes the larger
        assert_eq!(to_fixed(2.5, 0), "3");
        assert_eq!(to_fixed(1.005, 2), "1.00"); // 1.005 is a little under in binary
        assert_eq!(to_fixed(0.000140, 6), "0.000140");
        assert_eq!(to_fixed(9.99, 1), "10.0");
        assert_eq!(to_fixed(0.0, 1), "0.0");
        assert_eq!(to_fixed(1209409.0 / 1e9, 6), "0.001209");
        assert_eq!(sol(14_000.0), "0.000014");
    }

    #[test]
    fn whole_number_reads_what_number_reads() {
        assert_eq!(whole_number("8"), Some(8));
        assert_eq!(whole_number(" 10 "), Some(10));
        assert_eq!(whole_number("1e3"), Some(1000));
        assert_eq!(whole_number("2.5"), None);
        assert_eq!(whole_number("ten"), None);
    }

    #[test]
    fn parse_env_reads_node_style_env_files() {
        let text = "# the store\nBLOB_READ_WRITE_TOKEN=vercel_blob_rw_abc_def\n\nexport A = \"x # y\" # z\nB='q'\nC=plain # note\nEMPTY=\nnot a line\n";
        assert_eq!(
            parse_env(text),
            [
                ("BLOB_READ_WRITE_TOKEN", "vercel_blob_rw_abc_def"),
                ("A", "x # y"),
                ("B", "q"),
                ("C", "plain"),
                ("EMPTY", "")
            ]
            .map(|(k, v)| (k.to_string(), v.to_string()))
        );
    }

    #[test]
    fn sample_picks_n_distinct_items() {
        let picked = sample((0..100).collect::<Vec<_>>(), Some(10));
        let mut unique = picked.clone();
        unique.sort();
        unique.dedup();
        assert_eq!((picked.len(), unique.len()), (10, 10));
        assert_eq!(sample(vec![1, 2, 3], None), [1, 2, 3]);
        assert_eq!(sample(vec![1, 2, 3], Some(5)), [1, 2, 3]);
    }

    #[test]
    fn resolve_and_display_path_work_as_node_paths_do() {
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(resolve(Path::new("a/./b/../c")), cwd.join("a/c"));
        assert_eq!(
            display_path(Path::new("runs/x/send.json")),
            "runs/x/send.json"
        );
        assert_eq!(display_path(Path::new(".")), ".");
        assert_eq!(
            display_path(Path::new("/elsewhere/send.json")),
            "/elsewhere/send.json"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_collects_both_streams_and_reports_a_signal() {
        let result = run(
            "sh",
            &["-c", "echo out; echo err >&2; printf 'a\\rb'"],
            RunOptions::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            (result.code, result.out.as_str()),
            (Some(0), "out\nerr\na\nb")
        );
        let started = std::time::Instant::now();
        let soon = || started.elapsed() >= Duration::from_millis(200);
        let opts = RunOptions {
            interrupt_when: Some(&soon),
            signal: libc::SIGKILL,
            ..RunOptions::default()
        };
        let killed = run("sleep", &["5"], opts).await.unwrap();
        assert_eq!(
            (killed.code, killed.signal.as_deref()),
            (None, Some("SIGKILL"))
        );
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn secret_client_follows_a_redirect_only_where_the_secret_would_not_go_in_the_clear() {
        let landing = serve(|_| async { respond(200, "here", &[]) })
            .await
            .unwrap();
        let to_local = format!("{}/ok", landing.url);
        let redirects = serve(move |request: Request<Bytes>| {
            let to = match request.uri().path() {
                "/local" => to_local.clone(),
                _ => "http://example.invalid/?api-key=0000".to_string(),
            };
            async move { respond(302, "", &[("location", to.as_str())]) }
        })
        .await
        .unwrap();
        let client = secret_client();
        let followed = client
            .get(format!("{}/local", redirects.url))
            .send()
            .await
            .unwrap();
        assert_eq!(followed.text().await.unwrap(), "here");
        let refused = client
            .get(format!("{}/away", redirects.url))
            .send()
            .await
            .unwrap_err();
        assert_eq!(
            network_error(refused),
            "refused a redirect to plain http off this machine"
        );
    }

    #[test]
    fn is_https_or_local_lets_a_secret_go_only_where_it_is_not_sent_in_the_clear() {
        assert!(is_https_or_local(
            "https://mainnet.helius-rpc.com/?api-key=0000"
        ));
        assert!(is_https_or_local("http://127.0.0.1:8899"));
        assert!(is_https_or_local("http://localhost:3000/api/blob"));
        assert!(is_https_or_local("http://[::1]:8899"));
        assert!(!is_https_or_local(
            "http://mainnet.helius-rpc.com/?api-key=0000"
        ));
        assert!(!is_https_or_local("http://10.0.0.5:8899"));
        assert!(!is_https_or_local("not a url"));
    }

    #[test]
    fn write_atomically_replaces_a_file_whole_and_syncs_the_folder_it_is_in() {
        let dir = std::env::temp_dir().join(format!("assets-util-{}", fastrand::u64(..)));
        let file = dir.join("record.json");
        write_atomically(&file, b"first").unwrap();
        write_atomically(&file, b"second").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"second");
        assert!(!dir.join("record.json.tmp").exists());
        // Folders can be synced here (F_FULLFSYNC on macOS), the working folder for a bare name.
        sync_folder_of(&file).unwrap();
        sync_folder_of(Path::new("bare-name.json")).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }
}
