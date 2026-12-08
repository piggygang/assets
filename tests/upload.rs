//! `assets upload` end to end, as a dry run without a token: it never touches the network and
//! plans from the manifests alone.

use std::path::PathBuf;
use std::process::{Command, Output};

fn dry_run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_assets"))
        .arg("upload")
        .args(args)
        .arg("--dry-run")
        // Set, even empty, it wins over a token in .env.local.
        .env("BLOB_READ_WRITE_TOKEN", "")
        .output()
        .expect("the binary runs")
}

/// A folder holding `files` (path, contents).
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
fn a_dry_run_without_a_token_plans_every_file_not_in_the_manifests() {
    let root = tree(&[
        ("pig-mud/images/mud.png", "test image"),
        ("pig-mud/json/test-1.json", r#"{"name":"test"}"#),
        ("collections/pig-mud.json", r#"{"name":"test collection"}"#),
    ]);
    let from = root.to_str().unwrap();
    let out = dry_run(&["pig-mud", "--from", from]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.contains("pig-mud: 3 files under"), "{stdout}");
    assert!(
        stdout.contains("0 recorded in the manifests, 3 to upload"),
        "{stdout}"
    );
    assert!(stdout.contains("3 to send, 0.0 MB"), "{stdout}");

    let images = dry_run(&["pig-mud", "--from", from, "--only", "images"]);
    assert!(String::from_utf8_lossy(&images.stdout).contains("pig-mud: 1 files under"));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn upload_refuses_a_slug_vercel_json_does_not_serve() {
    let root = tree(&[("piggy-dao/images/a.png", "x")]);
    let out = dry_run(&["piggy-dao", "--from", root.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("does not serve this folder"));
    std::fs::remove_dir_all(root).unwrap();
}
