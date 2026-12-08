//! The tools, one module each, and what several of them share.

pub mod fixtures;
pub mod localnet;
pub mod rehearse;
pub mod send_uris;
pub mod upload;
pub mod uris;
pub mod verify;

use std::ffi::OsStr;
use std::path::PathBuf;

use anyhow::Result;

use crate::chain::redact;
use crate::util::{RunOptions, RunResult, repo, run};

/// The update authority of all three collections on mainnet.
pub const MAINNET_AUTHORITY: &str = "7NsngNMtXJNdHgeK4znQDZ5xVzT2nkGoGRGhMWApejCV";
/// The one collection whose JSON is uploaded so far: fixtures and copies stand in for mints of
/// its manifest.
pub const MANIFEST: &str = "piggy-girl-gang";

/// The pinned Metaboss build (bash scripts/install-metaboss.sh), which mints, signs and burns
/// fixtures.
pub fn metaboss() -> PathBuf {
    repo().join(".tools").join("bin").join("metaboss")
}

/// Whether the pinned Metaboss is installed.
pub async fn metaboss_installed() -> bool {
    run(metaboss(), &["--version"], RunOptions::default())
        .await
        .is_ok_and(|result| result.out.trim() == "Metaboss 0.49.0")
}

/// Runs a command, with the RPC URL and any API key taken out of what it prints.
pub async fn run_redacted(
    command: impl AsRef<OsStr>,
    args: &[impl AsRef<OsStr>],
    url: &str,
    opts: RunOptions<'_>,
) -> Result<RunResult> {
    let mut result = run(command, args, opts).await?;
    result.out = redact(&result.out, url);
    Ok(result)
}

/// How a command ended: its exit code, or the signal that ended it.
pub fn exit_code(result: &RunResult) -> String {
    result
        .code
        .map_or_else(|| result.exit(), |code| code.to_string())
}

/// `text` trimmed, each line indented by four spaces.
pub fn indent(text: &str) -> String {
    text.trim()
        .split('\n')
        .map(|line| format!("    {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}
