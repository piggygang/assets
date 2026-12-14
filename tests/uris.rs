//! `assets uris` refusals that come before it reads anything, from the chain or from disk.

use std::process::Command;

#[test]
fn a_rollback_refuses_owner_so_its_plan_and_check_keep_to_the_same_mints() {
    let out = Command::new(env!("CARGO_BIN_EXE_assets"))
        .args(["uris", "pig-mud", "--cluster", "localnet"])
        .args(["--authority", "11111111111111111111111111111111"])
        .args(["--rollback", "--owner", "11111111111111111111111111111111"])
        .output()
        .expect("the binary runs");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("--rollback takes --mints, not --owner"),
        "{stderr}"
    );
}
