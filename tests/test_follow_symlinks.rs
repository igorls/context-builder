//! `--follow` / `follow = true`: opt-in symlink following (off by default) with
//! loop safety. Everything runs in-process so it counts toward coverage.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

use context_builder::file_utils::collect_files_reporting;
use tempfile::tempdir;

/// Project with a real tree plus a link to a file and a link to a directory,
/// and an unrelated tree outside the project that both links point into.
fn project() -> (tempfile::TempDir, tempfile::TempDir) {
    let outside = tempdir().unwrap();
    fs::create_dir(outside.path().join("lib")).unwrap();
    fs::write(outside.path().join("lib/util.rs"), "pub fn util() {}\n").unwrap();
    fs::write(outside.path().join("note.txt"), "outside note\n").unwrap();

    let proj = tempdir().unwrap();
    fs::create_dir(proj.path().join("src")).unwrap();
    fs::write(proj.path().join("src/main.rs"), "fn main() {}\n").unwrap();
    symlink(
        outside.path().join("note.txt"),
        proj.path().join("note-link.txt"),
    )
    .unwrap();
    symlink(outside.path().join("lib"), proj.path().join("src/vendored")).unwrap();
    (proj, outside)
}

fn rels(base: &Path, follow: bool) -> Vec<String> {
    let collected =
        collect_files_reporting(base, &[], &[], &[], false, false, follow).expect("walk");
    let mut out: Vec<String> = collected
        .files
        .iter()
        .map(|e| {
            e.path()
                .strip_prefix(base)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/")
        })
        .collect();
    out.sort();
    out
}

/// `output_YYYYMMDDHHMMSS[-n].md` -> (stamp, suffix). Unknown names sort last.
fn snapshot_sort_key(name: &str) -> (u64, u32) {
    let Some(base) = name.strip_suffix(".md") else {
        return (u64::MAX, u32::MAX);
    };
    let (head, suffix) = match base.rsplit_once('-') {
        Some((h, n)) if !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()) => {
            (h, n.parse().unwrap_or(u32::MAX))
        }
        _ => (base, 0),
    };
    let Some((_, stamp)) = head.rsplit_once('_') else {
        return (u64::MAX, u32::MAX);
    };
    (stamp.parse().unwrap_or(u64::MAX), suffix)
}

#[test]
fn links_are_neither_followed_nor_listed_by_default() {
    let (proj, _outside) = project();
    assert_eq!(rels(proj.path(), false), vec!["src/main.rs"]);
}

#[test]
fn follow_includes_file_and_directory_links_under_the_link_name() {
    let (proj, _outside) = project();
    assert_eq!(
        rels(proj.path(), true),
        vec!["note-link.txt", "src/main.rs", "src/vendored/util.rs"]
    );
}

#[test]
fn ignore_rules_still_apply_to_the_link_path() {
    let (proj, _outside) = project();
    fs::write(proj.path().join(".ignore"), "vendored\n").unwrap();
    assert_eq!(
        rels(proj.path(), true),
        vec!["note-link.txt", "src/main.rs"]
    );
    let collected = collect_files_reporting(
        proj.path(),
        &[],
        &["note-link.txt".to_string()],
        &[],
        false,
        false,
        true,
    )
    .unwrap();
    assert!(
        collected
            .files
            .iter()
            .all(|e| !e.path().ends_with("note-link.txt"))
    );
}

/// Runs `f` on a thread and fails (instead of hanging CI) if it does not finish.
fn finishes_within<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(Duration::from_secs(20))
        .expect("walk with --follow must terminate on link loops")
}

#[test]
fn link_loops_terminate_and_keep_the_real_files() {
    let proj = tempdir().unwrap();
    fs::create_dir_all(proj.path().join("a/b")).unwrap();
    fs::write(proj.path().join("a/b/real.rs"), "fn real() {}\n").unwrap();
    // a/b/up -> a (ancestor loop), self -> self, a -> b/a2 <-> b/a2 -> a (mutual loop)
    symlink("../..", proj.path().join("a/b/up")).unwrap();
    symlink("self", proj.path().join("self")).unwrap();
    symlink("a/b/two", proj.path().join("one")).unwrap();
    symlink("../../one", proj.path().join("a/b/two")).unwrap();
    // Dangling link: skipped, not fatal.
    symlink("does-not-exist", proj.path().join("dangling")).unwrap();

    let base = proj.path().to_path_buf();
    let found = finishes_within(move || rels(&base, true));
    assert!(found.contains(&"a/b/real.rs".to_string()), "{found:?}");
    // The loop never yields the same real file more than once through `up`.
    assert_eq!(
        found.iter().filter(|p| p.ends_with("real.rs")).count(),
        1,
        "{found:?}"
    );
}

#[test]
fn flag_and_config_key_reach_the_walk_end_to_end() {
    let (proj, _outside) = project();
    let out = proj.path().join("out-flag.md");
    context_builder::run_from([
        "context-builder",
        "-d",
        proj.path().to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
        "-y",
        "--follow",
    ])
    .unwrap();
    let md = fs::read_to_string(&out).unwrap();
    assert!(md.contains("note-link.txt"), "{md}");
    assert!(md.contains("outside note"), "{md}");
    assert!(md.contains("src/vendored/util.rs"), "{md}");

    // Default run: same project, links stay out.
    let out = proj.path().join("out-default.md");
    context_builder::run_from([
        "context-builder",
        "-d",
        proj.path().to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
        "-y",
    ])
    .unwrap();
    let md = fs::read_to_string(&out).unwrap();
    assert!(!md.contains("note-link.txt"), "{md}");
    assert!(md.contains("src/main.rs"));

    // Config key opts in without the flag.
    fs::write(proj.path().join("context-builder.toml"), "follow = true\n").unwrap();
    let out = proj.path().join("out-config.md");
    context_builder::run_from([
        "context-builder",
        "-d",
        proj.path().to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
        "-y",
    ])
    .unwrap();
    let md = fs::read_to_string(&out).unwrap();
    assert!(md.contains("note-link.txt"), "{md}");
}

#[test]
fn auto_diff_follow_is_part_of_the_baseline() {
    let (proj, _outside) = project();
    fs::write(
        proj.path().join("context-builder.toml"),
        "timestamped_output = true\nauto_diff = true\noutput_folder = \"out\"\n",
    )
    .unwrap();
    // Baseline without --follow: only the real source file.
    context_builder::run_from(["context-builder", "-d", proj.path().to_str().unwrap(), "-y"])
        .unwrap();
    // Same tree with --follow: the link targets are new files, so the snapshot
    // must mention them (the fingerprint includes follow, so this is a fresh
    // baseline rather than a no-op or a false "unchanged").
    context_builder::run_from([
        "context-builder",
        "-d",
        proj.path().to_str().unwrap(),
        "-y",
        "--follow",
    ])
    .unwrap();
    let mut snaps: Vec<_> = fs::read_dir(proj.path().join("out"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    // Lexical path order puts `output_T-1.md` before `output_T.md` (same-second
    // suffix). Sort by (timestamp, suffix) so the first run is first.
    snaps.sort_by_key(|p| snapshot_sort_key(&p.file_name().unwrap().to_string_lossy()));
    assert_eq!(snaps.len(), 2, "{snaps:?}");
    let first = fs::read_to_string(&snaps[0]).unwrap();
    let second = fs::read_to_string(&snaps[1]).unwrap();
    assert!(!first.contains("note-link.txt"), "{first}");
    assert!(second.contains("note-link.txt"), "{second}");
    assert!(second.contains("outside note"), "{second}");
}
