//! In-process coverage for stably missed path and header branches in `run`
//! (output outside the tree, `.` components, filter/ignore token-count
//! headers, and the `output/`-folder project-root inference).

use std::fs;

use serial_test::serial;
use tempfile::tempdir;

#[test]
fn token_count_header_names_filters_and_ignores() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("a.rs"), "fn a() {}\n").unwrap();
    fs::write(dir.path().join("b.md"), "# b\n").unwrap();
    fs::create_dir(dir.path().join("docs")).unwrap();
    fs::write(dir.path().join("docs/c.md"), "# c\n").unwrap();
    let out = dir.path().join("count.txt");
    // --token-count writes the report to stdout; -o still used for auto-ignore.
    context_builder::run_from([
        "context-builder",
        "-d",
        dir.path().to_str().unwrap(),
        "-f",
        "rs",
        "-i",
        "docs",
        "--token-count",
        "-o",
        out.to_str().unwrap(),
    ])
    .unwrap();
}

#[test]
fn output_outside_the_tree_is_allowed() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("a.rs"), "fn a() {}\n").unwrap();
    let outside = tempdir().unwrap();
    let out = outside.path().join("away.md");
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

#[test]
fn dotted_input_and_output_paths_are_normalized() {
    let dir = tempdir().unwrap();
    let proj = dir.path().join("proj");
    fs::create_dir(&proj).unwrap();
    fs::write(proj.join("a.rs"), "fn a() {}\n").unwrap();
    // `proj/.//a.md` contains a `.` component, which normalize_lexically skips.
    let out = proj.join(".").join("out.md");
    context_builder::run_from([
        "context-builder",
        "-d",
        proj.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
        "-y",
    ])
    .unwrap();
    assert!(proj.join("out.md").is_file());
}

#[test]
#[serial]
fn output_folder_named_output_infers_the_project_root() {
    let dir = tempdir().unwrap();
    let project = dir.path().join("project");
    let elsewhere = dir.path().join("elsewhere");
    fs::create_dir(&project).unwrap();
    fs::create_dir(&elsewhere).unwrap();
    fs::write(
        project.join("context-builder.toml"),
        "output_folder = \"output\"\n",
    )
    .unwrap();
    fs::write(project.join("a.rs"), "fn a() {}\n").unwrap();
    fs::create_dir(project.join("output")).unwrap();
    let out = project.join("output").join("report.md");

    let prev = std::env::current_dir().unwrap();
    // cwd has no config; -d . would be wrong; the output path's parent is
    // named `output` and its parent has the toml, so the run should use the project.
    std::env::set_current_dir(&elsewhere).unwrap();
    let result = context_builder::run_from([
        "context-builder",
        "-d",
        ".",
        "-o",
        out.to_str().unwrap(),
        "-y",
    ]);
    let _ = std::env::set_current_dir(&prev);
    result.unwrap();
    assert!(out.is_file(), "expected inferred project output at {out:?}");
    let md = fs::read_to_string(&out).unwrap();
    assert!(md.contains("a.rs"), "{md}");
}

#[test]
fn unknown_encoding_strategy_in_config_is_a_warning_not_a_hard_error() {
    let dir = tempdir().unwrap();
    fs::write(
        dir.path().join("context-builder.toml"),
        "encoding_strategy = \"bogus\"\n",
    )
    .unwrap();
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
