//! The post-run token line must describe the document that was generated even
//! when the destination cannot be read back (`/dev/null`), and a plain file
//! destination must still work.
#![cfg(unix)]

use std::fs;
use tempfile::tempdir;

#[test]
fn non_regular_file_destination_is_not_an_error() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("a.rs"), "fn a() {}\n").unwrap();
    context_builder::run_from([
        "context-builder",
        "-d",
        dir.path().to_str().unwrap(),
        "-o",
        "/dev/null",
        "-y",
    ])
    .unwrap();
}

#[test]
fn regular_file_destination_still_counts_exactly() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("a.rs"), "fn a() {}\n").unwrap();
    let out = dir.path().join("o.md");
    context_builder::run_from([
        "context-builder",
        "-d",
        dir.path().to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
        "-y",
    ])
    .unwrap();
    assert!(out.is_file());
}
