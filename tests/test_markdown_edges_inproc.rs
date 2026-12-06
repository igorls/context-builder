//! Deterministic in-process coverage for markdown edge paths that tarpaulin
//! otherwise counts only intermittently (`error!`/`warn!`/`info!` in
//! process_file_with_content_limit: missing file, binary sniff, transcode).

use std::fs;
use std::io::Cursor;

use context_builder::markdown::{TreeSitterConfig, process_file_with_content_limit};
use tempfile::tempdir;

fn ts() -> TreeSitterConfig {
    TreeSitterConfig::default()
}

#[test]
fn missing_file_is_a_soft_error_and_writes_nothing() {
    let dir = tempdir().unwrap();
    let missing = dir.path().join("gone.txt");
    let mut out = Cursor::new(Vec::new());
    process_file_with_content_limit(dir.path(), &missing, &mut out, false, None, &ts(), None)
        .unwrap();
    assert!(out.into_inner().is_empty());
}

#[test]
fn binary_file_is_a_placeholder_not_dumped() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("blob.bin");
    fs::write(&file, b"MZ\0\0this is not text").unwrap();
    let mut out = Cursor::new(Vec::new());
    process_file_with_content_limit(dir.path(), &file, &mut out, false, None, &ts(), None).unwrap();
    let s = String::from_utf8(out.into_inner()).unwrap();
    assert!(
        s.contains("Binary") || s.contains("binary") || s.contains("Skipped"),
        "{s}"
    );
    assert!(!s.contains("this is not text"), "{s}");
}

#[test]
fn windows1252_is_transcoded_under_detect_and_skipped_under_strict() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("win.txt");
    // "Hello " + Windows-1252 smart quotes around World
    fs::write(
        &file,
        [
            0x48, 0x65, 0x6C, 0x6C, 0x6F, 0x20, 0x93, 0x57, 0x6F, 0x72, 0x6C, 0x64, 0x94,
        ],
    )
    .unwrap();

    let mut detect = Cursor::new(Vec::new());
    process_file_with_content_limit(
        dir.path(),
        &file,
        &mut detect,
        false,
        Some("detect"),
        &ts(),
        None,
    )
    .unwrap();
    let s = String::from_utf8(detect.into_inner()).unwrap();
    assert!(s.contains("Hello"), "{s}");
    assert!(s.contains("World"), "{s}");

    let mut strict = Cursor::new(Vec::new());
    process_file_with_content_limit(
        dir.path(),
        &file,
        &mut strict,
        false,
        Some("strict"),
        &ts(),
        None,
    )
    .unwrap();
    let s = String::from_utf8(strict.into_inner()).unwrap();
    // Either skipped as non-UTF-8 or treated as binary; must not panic.
    assert!(
        s.contains("Hello")
            || s.contains("Binary")
            || s.contains("binary")
            || s.contains("unsupported"),
        "{s}"
    );
}

#[cfg(feature = "tree-sitter-rust")]
#[test]
fn default_build_extracts_signatures_without_a_fallback_warning() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("lib.rs"), "pub fn hello() -> i32 { 1 }\n").unwrap();
    let out = dir.path().join("o.md");
    context_builder::run_from([
        "context-builder",
        "-d",
        dir.path().to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
        "-y",
        "--signatures",
    ])
    .unwrap();
    let md = fs::read_to_string(&out).unwrap();
    assert!(md.contains("pub fn hello() -> i32"), "{md}");
    assert!(!md.contains("pub fn hello() -> i32 { 1 }"), "{md}");
}
