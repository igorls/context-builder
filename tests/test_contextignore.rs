//! `.contextignore`: a context-builder-only ignore file in gitignore syntax,
//! honored at any depth with or without a git checkout (#17 P13 follow-up).

use std::fs;
use std::path::Path;

use context_builder::file_utils::collect_files_ext;
use tempfile::tempdir;

fn write(base: &Path, rel: &str, body: &str) {
    let path = base.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

fn rels(base: &Path, hidden: bool) -> Vec<String> {
    let files = collect_files_ext(base, &[], &[], &[], hidden).expect("walk");
    let mut out: Vec<String> = files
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

#[test]
fn root_contextignore_hides_files_without_git_or_hidden() {
    let dir = tempdir().unwrap();
    let base = dir.path();
    write(base, "src/main.rs", "fn main() {}\n");
    write(base, "docs/big.md", "# big\n");
    write(base, "notes.txt", "n\n");
    write(base, ".contextignore", "docs/\n*.txt\n");
    assert_eq!(rels(base, false), vec!["src/main.rs"]);
}

#[test]
fn nested_contextignore_only_applies_below_its_directory() {
    let dir = tempdir().unwrap();
    let base = dir.path();
    write(base, "keep.log", "root log\n");
    write(base, "pkg/keep.rs", "fn k() {}\n");
    write(base, "pkg/gen.rs", "// generated\n");
    write(base, "pkg/.contextignore", "gen.rs\n*.log\n");
    write(base, "pkg/inner/x.log", "hidden by pkg rule\n");
    write(base, "gen.rs", "root gen.rs is not covered\n");
    assert_eq!(rels(base, false), vec!["gen.rs", "keep.log", "pkg/keep.rs"]);
}

#[test]
fn negation_can_reinclude_a_gitignored_file() {
    let dir = tempdir().unwrap();
    let base = dir.path();
    fs::create_dir(base.join(".git")).unwrap();
    write(base, ".gitignore", "*.cfg\n");
    write(base, "a.cfg", "a\n");
    write(base, "b.cfg", "b\n");
    write(base, "main.rs", "fn main() {}\n");
    write(base, ".contextignore", "!a.cfg\n");
    assert_eq!(rels(base, false), vec!["a.cfg", "main.rs"]);
}

#[test]
fn contextignore_itself_is_a_hidden_file_listed_only_with_hidden() {
    let dir = tempdir().unwrap();
    let base = dir.path();
    write(base, "main.rs", "fn main() {}\n");
    write(base, ".contextignore", "nothing-matches\n");
    assert_eq!(rels(base, false), vec!["main.rs"]);
    assert_eq!(rels(base, true), vec![".contextignore", "main.rs"]);
}

#[test]
fn contextignore_applies_end_to_end_through_the_cli_path() {
    let dir = tempdir().unwrap();
    let base = dir.path();
    write(base, "src/main.rs", "fn main() {}\n");
    write(base, "secret_plan.md", "SECRET-PLAN-TEXT\n");
    write(base, ".contextignore", "secret_plan.md\n");
    let out = base.join("o.md");
    context_builder::run_from([
        "context-builder",
        "-d",
        base.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
        "-y",
    ])
    .unwrap();
    let md = fs::read_to_string(&out).unwrap();
    assert!(md.contains("main.rs"));
    assert!(!md.contains("SECRET-PLAN-TEXT"), "{md}");
    assert!(!md.contains("secret_plan.md"), "{md}");
}
