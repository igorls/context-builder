//! In-process twins of the `--filter` regressions in `test_filter_b1.rs`
//! (B1: `.rs`, `*.rs`, `RS` used to panic). The spawn-based tests check the real
//! binary but do not count toward coverage; these exercise the same path
//! through `run_from`.

use std::fs;

use tempfile::tempdir;

#[test]
fn dotted_glob_and_upper_case_filters_select_rust_files_in_process() {
    let dir = tempdir().unwrap();
    let proj = dir.path().join("proj");
    fs::create_dir_all(proj.join("src")).unwrap();
    fs::write(proj.join("src/a.rs"), "fn main() {}\n").unwrap();
    fs::write(proj.join("README.md"), "# readme\n").unwrap();

    for (i, filter) in [".rs", "*.rs", "RS", "rs"].into_iter().enumerate() {
        let out = dir.path().join(format!("out-{i}.md"));
        context_builder::run_from([
            "context-builder",
            "-d",
            proj.to_str().unwrap(),
            "-f",
            filter,
            "-o",
            out.to_str().unwrap(),
            "-y",
        ])
        .unwrap_or_else(|e| panic!("filter {filter:?} should succeed: {e}"));
        let doc = fs::read_to_string(&out).unwrap();
        assert!(doc.contains("a.rs"), "filter {filter:?}: {doc}");
        assert!(!doc.contains("README.md"), "filter {filter:?}: {doc}");
    }
}

#[test]
fn unrecognized_filter_is_an_error_not_a_panic_in_process() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("a.rs"), "fn main() {}\n").unwrap();
    for filter in ["d.ts", "c++", "tar.gz"] {
        let out = dir.path().join("o.md");
        let err = context_builder::run_from([
            "context-builder",
            "-d",
            dir.path().to_str().unwrap(),
            "-f",
            filter,
            "-o",
            out.to_str().unwrap(),
            "-y",
        ])
        .expect_err("an unknown file type must be an error");
        let msg = err.to_string();
        assert!(msg.contains("Unrecognized file type filter"), "{msg}");
        assert!(msg.contains(filter), "{msg}");
    }
}

#[test]
fn zero_match_filter_still_writes_a_document_in_process() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("a.rs"), "fn main() {}\n").unwrap();
    let out = dir.path().join("o.md");
    context_builder::run_from([
        "context-builder",
        "-d",
        dir.path().to_str().unwrap(),
        "-f",
        "py",
        "-o",
        out.to_str().unwrap(),
        "-y",
    ])
    .unwrap();
    let doc = fs::read_to_string(&out).unwrap();
    assert!(!doc.contains("a.rs"), "{doc}");
}
