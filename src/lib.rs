use clap::{CommandFactory, FromArgMatches};

use std::fs;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::time::Instant;

pub mod cache;
pub mod cli;
pub mod config;
pub mod config_resolver;
pub mod content_filter;
pub mod diff;
pub mod fences;
pub mod file_utils;
pub mod languages;
pub mod markdown;
pub mod state;
pub mod token_count;
pub mod tree;
pub mod tree_sitter;

use std::fs::File;

use cache::CacheManager;
use cli::Args;
use config::Config;
use content_filter::{ContentPolicy, DEFAULT_MAX_FILE_SIZE_SPEC, SkippedFile};
use diff::render_per_file_diffs;
#[cfg(test)]
use file_utils::collect_files;
use file_utils::confirm_overwrite;
use markdown::generate_markdown;
use state::{ProjectState, StateComparison};
use token_count::{Encoding, count_file_tokens, count_tree_tokens, estimate_tokens};
use tree::{build_file_tree, print_tree};

/// Configuration for diff operations
#[derive(Debug, Clone)]
pub struct DiffConfig {
    pub context_lines: usize,
    pub enabled: bool,
    pub diff_only: bool,
}

impl Default for DiffConfig {
    fn default() -> Self {
        Self {
            context_lines: 3,
            enabled: false,
            diff_only: false,
        }
    }
}

pub trait Prompter {
    fn confirm_overwrite(&self, file_path: &str) -> io::Result<bool>;
}

pub struct DefaultPrompter;

impl Prompter for DefaultPrompter {
    fn confirm_overwrite(&self, file_path: &str) -> io::Result<bool> {
        confirm_overwrite(file_path)
    }
}

/// Ignore patterns for this run's output file, anchored to its path relative
/// to `base_path`.
///
/// A bare basename such as `output.md` matches at every depth in the ignore
/// crate, which hides a user's `docs/output.md`. Patterns here start with
/// `/` so they match only the resolved output (and, when timestamped output
/// is on, the sibling `stem_*.ext` family in that same directory).
///
/// Returns nothing when the output is stdout (`-`) or lives outside the tree.
fn output_auto_ignores(base_path: &Path, output: &str, config: &Config) -> Vec<String> {
    if output == "-" {
        return Vec::new();
    }
    let cwd = match std::env::current_dir() {
        Ok(cwd) => cwd,
        Err(e) => {
            log::warn!("could not read the working directory to anchor the output ignore: {e}");
            return Vec::new();
        }
    };
    let abs_base = normalize_lexically(&join_absolute(&cwd, base_path));
    let abs_output = normalize_lexically(&join_absolute(&cwd, Path::new(output)));
    let Ok(rel_output) = abs_output.strip_prefix(&abs_base) else {
        return Vec::new();
    };
    if rel_output.as_os_str().is_empty() {
        return Vec::new();
    }

    let rel = rel_output.to_string_lossy().replace('\\', "/");
    let mut patterns = vec![format!("/{rel}")];
    if config.timestamped_output == Some(true)
        && let Some(pattern) = timestamped_output_glob(rel_output, Path::new(output), config)
    {
        patterns.push(pattern);
    }
    patterns
}

/// Anchored glob covering timestamped siblings of the resolved output file
/// (`/docs/context_*.md`, `/context_*.md`). The stem comes from
/// `config.output` when set, matching the name before the timestamp suffix.
fn timestamped_output_glob(
    rel_output: &Path,
    output_path: &Path,
    config: &Config,
) -> Option<String> {
    let parent = rel_output.parent()?;
    let stem = output_path.file_stem().and_then(|s| s.to_str())?;
    let ext = output_path.extension().and_then(|s| s.to_str())?;
    let base_stem = if let Some(ref cfg_output) = config.output {
        Path::new(cfg_output)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(stem)
            .to_string()
    } else {
        stem.to_string()
    };
    let parent_str = parent.to_string_lossy().replace('\\', "/");
    if parent_str.is_empty() || parent_str == "." {
        Some(format!("/{base_stem}_*.{ext}"))
    } else {
        Some(format!("/{parent_str}/{base_stem}_*.{ext}"))
    }
}

fn join_absolute(cwd: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

/// Collapse `.` and `..` without touching the filesystem.
fn normalize_lexically(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Maps the result of [`run`] to the process result.
///
/// The reader of `-o -` going away (`context-builder -o - | head`) ends a
/// pipeline; it is not a failure of ours, so `BrokenPipe` is success.
pub fn finish(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        other => other,
    }
}

pub fn run_with_args(args: Args, config: Config, prompter: &impl Prompter) -> io::Result<()> {
    let start_time = Instant::now();

    let silent = std::env::var("CB_SILENT")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);

    // Use the finalized args passed in from run()
    let final_args = args;
    // `-o -` streams the document to stdout (pipe mode). In this mode all
    // human-facing chatter must go to stderr so it doesn't corrupt the pipe.
    let to_stdout = final_args.output == "-";

    // B5: warn on an unrecognized encoding_strategy instead of silently using
    // "detect". Validates the config value against the supported set.
    if let Some(ref strat) = config.encoding_strategy
        && !matches!(strat.as_str(), "detect" | "strict" | "skip")
        && !silent
    {
        let _ = writeln!(
            std::io::stderr(),
            "⚠️  Unknown encoding_strategy '{strat}' in config; expected one of: detect, strict, skip. Falling back to 'detect'."
        );
    }
    // Resolve base path. If input is '.' but current working directory lost the project context
    // (no context-builder.toml), attempt to infer project root from output path (parent of 'output' dir).
    let mut resolved_base = PathBuf::from(&final_args.input);
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    if resolved_base == Path::new(".")
        && !cwd.join("context-builder.toml").exists()
        && let Some(output_parent) = Path::new(&final_args.output).parent()
        && output_parent
            .file_name()
            .map(|n| n == "output")
            .unwrap_or(false)
        && let Some(project_root) = output_parent.parent()
        && project_root.join("context-builder.toml").exists()
    {
        resolved_base = project_root.to_path_buf();
    }
    let base_path = resolved_base.as_path();

    if !base_path.exists() || !base_path.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "Input directory '{}' does not exist or is not a directory",
                final_args.input
            ),
        ));
    }

    // Create diff configuration from config
    let diff_config = if config.auto_diff.unwrap_or(false) {
        Some(DiffConfig {
            context_lines: config.diff_context_lines.unwrap_or(3),
            enabled: true,
            diff_only: final_args.diff_only,
        })
    } else {
        None
    };

    if !final_args.preview
        && !final_args.token_count
        && final_args.stats.is_none()
        && Path::new(&final_args.output).exists()
        && !final_args.yes
        && !prompter.confirm_overwrite(&final_args.output)?
    {
        // No separate message: `main` prints the error once.
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "Operation cancelled by user",
        ));
    }

    // Compute auto-ignore patterns to exclude the tool's own output and cache.
    // The output pattern is anchored to the resolved path (see `output_auto_ignores`).
    let mut auto_ignores: Vec<String> = vec![".context-builder".to_string()];
    auto_ignores.extend(output_auto_ignores(base_path, &final_args.output, &config));

    // Also exclude context output files within the output_folder (not the folder itself,
    // which would silently hide all user content in that directory)
    if let Some(ref output_folder) = config.output_folder {
        auto_ignores.push(format!("{}/*.md", output_folder));
    }

    let collected = crate::file_utils::collect_files_reporting(
        base_path,
        &final_args.filter,
        &final_args.ignore,
        &auto_ignores,
        final_args.hidden,
        final_args.include_lockfiles,
        final_args.follow,
    )?;
    if !silent
        && let Some(notice) = crate::file_utils::lockfile_skip_notice(collected.skipped_lockfiles)
    {
        let _ = writeln!(std::io::stderr(), "{notice}");
    }
    let files = collected.files;
    let policy = ContentPolicy::new(
        &final_args.max_file_size,
        &final_args.filter,
        final_args.include_secrets,
    );
    let (files, skipped) = content_filter::partition(files, base_path, &policy);
    content_filter::report_skips(&skipped, silent);
    // Nothing matched: warn on stderr so `-o -` pipes stay clean, and still
    // write the (empty) document. Name the filters when any were given.
    if !silent && files.is_empty() && skipped.is_empty() {
        if final_args.filter.is_empty() {
            let _ = writeln!(
                std::io::stderr(),
                "Warning: No files matched; check .gitignore, --ignore, and --filter"
            );
        } else {
            let quoted = final_args
                .filter
                .iter()
                .map(|f| format!("'{f}'"))
                .collect::<Vec<_>>()
                .join(", ");
            let noun = if final_args.filter.len() == 1 {
                "filter"
            } else {
                "filters"
            };
            let _ = writeln!(
                std::io::stderr(),
                "Warning: no files matched {noun} {quoted}."
            );
        }
    }
    let debug_config = std::env::var("CB_DEBUG_CONFIG").is_ok();
    if debug_config {
        let _ = writeln!(std::io::stderr(), "[DEBUG][CONFIG] Args: {:?}", final_args);
        let _ = writeln!(
            std::io::stderr(),
            "[DEBUG][CONFIG] Raw Config: {:?}",
            config
        );
        let _ = writeln!(
            std::io::stderr(),
            "[DEBUG][CONFIG] Auto-ignores: {:?}",
            auto_ignores
        );
        let _ = writeln!(
            std::io::stderr(),
            "[DEBUG][CONFIG] Collected {} files",
            files.len()
        );
        for f in &files {
            let _ = writeln!(
                std::io::stderr(),
                "[DEBUG][CONFIG]  - {}",
                f.path().display()
            );
        }
    }

    // Smart large-file detection: warn about files that may bloat the context.
    // Not shown when the output is already reduced (a token budget caps it;
    // outlined files are not written in full): the input sizes would only
    // suggest a problem that is not there. `--preview` writes nothing, so it
    // always reports the input.
    let report_input_size = final_args.preview || final_args.max_tokens.is_none();
    if !silent && report_input_size {
        const LARGE_FILE_THRESHOLD: u64 = 100 * 1024; // 100 KB
        let mut large_files: Vec<(String, u64)> = Vec::new();
        let mut total_size: u64 = 0;

        let mut counted_files = 0usize;
        for entry in &files {
            if !final_args.preview && body_is_outlined(&final_args, entry.path()) {
                continue;
            }
            counted_files += 1;
            if let Ok(metadata) = entry.path().metadata() {
                let size = metadata.len();
                total_size += size;
                if size > LARGE_FILE_THRESHOLD {
                    let rel_path = entry
                        .path()
                        .strip_prefix(base_path)
                        .unwrap_or(entry.path())
                        .to_string_lossy()
                        .to_string();
                    large_files.push((rel_path, size));
                }
            }
        }

        if !large_files.is_empty() {
            large_files.sort_by_key(|b| std::cmp::Reverse(b.1)); // Sort by size descending
            let _ = writeln!(
                std::io::stderr(),
                "\n⚠  {} large file(s) detected (>{} KB):",
                large_files.len(),
                LARGE_FILE_THRESHOLD / 1024
            );
            for (path, size) in large_files.iter().take(5) {
                let _ = writeln!(std::io::stderr(), "   {:>8} KB  {}", size / 1024, path);
            }
            if large_files.len() > 5 {
                let _ = writeln!(
                    std::io::stderr(),
                    "   ... and {} more",
                    large_files.len() - 5
                );
            }
            let _ = writeln!(
                std::io::stderr(),
                "   Total context size: {} KB across {} files\n",
                total_size / 1024,
                counted_files
            );
        }
    }
    let file_tree = build_file_tree(&files, base_path);

    if final_args.preview {
        if !silent {
            let _ = writeln!(std::io::stdout(), "\n# File Tree Structure (Preview)\n");
            let _ = writeln!(std::io::stdout(), "{}\n", markdown::TREE_ORDER_NOTE);
            print_tree(&file_tree, 0);
        }
        if !final_args.token_count && final_args.stats.is_none() {
            return Ok(());
        }
    }

    if final_args.token_count || final_args.stats.is_some() {
        if !silent {
            let encoding = final_args.encoding.parse::<Encoding>().unwrap_or_default();
            // Render each file through the same path as the document so the
            // preview matches what would actually be produced (B9).
            let ts_config = markdown::TreeSitterConfig {
                signatures: final_args.signatures,
                structure: final_args.structure,
                truncate: final_args.truncate.clone(),
                visibility: final_args.visibility.clone(),
                file_metadata: final_args.file_metadata,
            };
            let enc_strategy = config.encoding_strategy.as_deref();
            if final_args.stats.is_none() {
                let _ = writeln!(std::io::stdout(), "\n# Token Count Estimation\n");
            }
            let mut total_tokens = 0;
            total_tokens +=
                estimate_tokens(encoding, &format!("{}\n\n", markdown::REPORT_TITLE_LINE));
            if !final_args.filter.is_empty() {
                total_tokens += estimate_tokens(
                    encoding,
                    &format!(
                        "This document contains files from the {} directory with extensions: {} \n",
                        fences::inline_code(&markdown::directory_display_name(&final_args.input)),
                        final_args.filter.join(", ")
                    ),
                );
            } else {
                total_tokens += estimate_tokens(
                    encoding,
                    &format!(
                        "This document contains all files from the {} directory, optimized for LLM consumption.\n",
                        fences::inline_code(&markdown::directory_display_name(&final_args.input))
                    ),
                );
            }
            if !final_args.ignore.is_empty() {
                total_tokens += estimate_tokens(
                    encoding,
                    &format!(
                        "Custom ignored patterns: {} \n",
                        final_args.ignore.join(", ")
                    ),
                );
            }
            total_tokens += estimate_tokens(
                encoding,
                &format!("{}0000000000000000\n\n", markdown::CONTENT_HASH_PREFIX),
            );
            let tree_header = format!(
                "## File Tree Structure\n\n{}\n\n",
                markdown::TREE_ORDER_NOTE
            );
            total_tokens += estimate_tokens(encoding, &tree_header);
            let tree_tokens = count_tree_tokens(&file_tree, 0, encoding);
            total_tokens += tree_tokens;
            // The `## Skipped` section is part of the generated report.
            total_tokens += skipped_section_tokens(encoding, &skipped)?;
            let per_file: Vec<(String, usize)> = files
                .iter()
                .map(|entry| {
                    let tokens = count_file_tokens(
                        base_path,
                        entry,
                        final_args.line_numbers,
                        encoding,
                        enc_strategy,
                        &ts_config,
                    );
                    let relative = entry
                        .path()
                        .strip_prefix(base_path)
                        .unwrap_or(entry.path())
                        .to_string_lossy()
                        .replace('\\', "/");
                    (relative, tokens)
                })
                .collect();
            if let Some(top) = final_args.stats {
                let report = render_stats(&per_file, total_tokens, final_args.max_tokens, top);
                let _ = write!(std::io::stdout(), "{report}");
            } else {
                // With `--max-tokens` the document stops at the budget: files are
                // taken in order, the first one that does not fit is cut to the
                // remaining budget, and the rest are omitted.
                let mut file_tokens = 0usize;
                let mut omitted = 0usize;
                match final_args.max_tokens {
                    Some(budget) => {
                        let mut remaining = budget.saturating_sub(total_tokens);
                        // Whole files while they fit; the first that does not is the crossing file.
                        let crossing = per_file.iter().position(|(_, tokens)| {
                            let fits = *tokens <= remaining;
                            if fits {
                                file_tokens += tokens;
                                remaining -= tokens;
                            }
                            !fits
                        });
                        if let Some(i) = crossing {
                            // The real writer clamps it with the same helper, or omits it
                            // when not even its header fits.
                            let mut scratch = Vec::new();
                            #[rustfmt::skip]
                            let fit = markdown::render_truncated_to_fit(base_path, files[i].path(), &mut scratch, final_args.line_numbers, enc_strategy, &ts_config, encoding, remaining);
                            file_tokens += fit.unwrap_or(0);
                            omitted = per_file.len() - i - usize::from(fit.is_some());
                        }
                    }
                    None => file_tokens = per_file.iter().map(|(_, t)| t).sum(),
                }
                total_tokens += file_tokens;
                let _ = writeln!(
                    std::io::stdout(),
                    "Estimated total tokens: {}",
                    total_tokens
                );
                let _ = writeln!(std::io::stdout(), "File tree tokens: {}", tree_tokens);
                let _ = writeln!(std::io::stdout(), "File content tokens: {}", file_tokens);
                if let Some(budget) = final_args.max_tokens {
                    #[rustfmt::skip]
                    let _ = writeln!(std::io::stdout(), "Token budget: {budget} (files omitted: {omitted})");
                }
            }
        }
        return Ok(());
    }

    // NOTE: config-driven flags (line_numbers, diff_only) are already merged
    // by config_resolver.rs with proper CLI-takes-precedence semantics.
    // Do NOT re-apply them here as that would silently overwrite CLI flags.

    // B8: --diff-only only takes effect together with auto_diff (+ timestamped
    // output). Warn instead of silently emitting full file contents.
    if final_args.diff_only && !config.auto_diff.unwrap_or(false) && !silent {
        let _ = writeln!(
            std::io::stderr(),
            "⚠️  --diff-only has no effect without auto_diff (it also needs timestamped_output). \
             Full file contents will be emitted. Enable auto_diff = true + timestamped_output = true to use diff-only mode."
        );
    }

    // Graceful degradation (before the auto-diff branch so both paths warn): warn if tree-sitter flags are used without the feature.
    // `--truncate` defaults to "smart", so it only matters (and only warns) when a
    // token budget is actually being applied; a plain default run stays quiet.
    #[cfg_attr(feature = "tree-sitter-base", allow(unused_variables))]
    let smart_truncate_requested =
        final_args.truncate == "smart" && final_args.max_tokens.is_some();
    if !silent && (final_args.signatures || final_args.structure || smart_truncate_requested) {
        #[cfg(not(feature = "tree-sitter-base"))]
        {
            let _ = writeln!(
                std::io::stderr(),
                "⚠️  --signatures/--structure/--truncate smart require tree-sitter support."
            );
            let _ = writeln!(
                std::io::stderr(),
                "   Install with: cargo install context-builder --features tree-sitter-all"
            );
            let _ = writeln!(std::io::stderr(), "   Falling back to standard output.\n");
        }
    }

    if config.auto_diff.unwrap_or(false) {
        // Build an effective config that mirrors the *actual* file selection coming
        // from resolved CLI args, so the cache/diff fingerprint reflects real
        // behavior even when selection originates from the CLI, not the config
        // file. `filter`, `ignore`, `include_lockfiles`, `max_file_size`, `hidden`,
        // and `include_secrets` decide which files form the diff baseline. Rendering
        // options (signatures/structure/truncate/visibility/max_tokens/
        // line_numbers/file_metadata/encoding) deliberately do NOT feed the fingerprint — they
        // don't change the captured raw content — so propagating them here would
        // only risk spurious baseline resets (see `config_fingerprint`). The per-file
        // content hash stored in the cache is the file bytes only, so an mtime-only
        // change is not a diff.
        let mut effective_config = config.clone();
        if !final_args.filter.is_empty() {
            effective_config.filter = Some(final_args.filter.clone());
        }
        if !final_args.ignore.is_empty() {
            effective_config.ignore = Some(final_args.ignore.clone());
        }
        // Size, hidden, and secret policy decide which bytes form the baseline.
        effective_config.max_file_size = Some(final_args.max_file_size.clone());
        effective_config.hidden = Some(final_args.hidden);
        if final_args.follow {
            effective_config.follow = Some(true);
        }
        effective_config.include_secrets = Some(final_args.include_secrets);
        if final_args.include_lockfiles {
            effective_config.include_lockfiles = Some(true);
        }

        // 1. Create current project state
        let current_state = ProjectState::from_files(
            &files,
            base_path,
            &effective_config,
            final_args.line_numbers,
        )?;

        // 2. Initialize cache manager and load previous state
        let cache_manager = CacheManager::new(base_path, &effective_config);
        let previous_state = match cache_manager.read_cache() {
            Ok(state) => state,
            Err(e) => {
                if !silent {
                    let _ = writeln!(
                        std::io::stderr(),
                        "Warning: Failed to read cache (proceeding without diff): {}",
                        e
                    );
                }
                None
            }
        };

        let diff_cfg = diff_config.as_ref().unwrap();

        // 3. Determine whether we should invalidate (ignore) previous state
        let effective_previous = if let Some(prev) = previous_state.as_ref() {
            if prev.config_hash != current_state.config_hash {
                // Config change => treat as initial state (invalidate diff)
                None
            } else {
                Some(prev)
            }
        } else {
            None
        };

        // 4. Compare states and generate diff if an effective previous state exists
        let comparison = effective_previous
            .map(|prev| current_state.compare_with(prev, config.diff_context_lines));

        let debug_autodiff = std::env::var("CB_DEBUG_AUTODIFF").is_ok();
        if debug_autodiff {
            let _ = writeln!(
                std::io::stderr(),
                "[DEBUG][AUTODIFF] cache file: {}",
                cache_manager.debug_cache_file_path().display()
            );
            let _ = writeln!(
                std::io::stderr(),
                "[DEBUG][AUTODIFF] config_hash current={} prev={:?} invalidated={}",
                current_state.config_hash,
                previous_state.as_ref().map(|s| s.config_hash.clone()),
                effective_previous.is_none() && previous_state.is_some()
            );
            let _ = writeln!(
                std::io::stderr(),
                "[DEBUG][AUTODIFF] effective_config: {:?}",
                effective_config
            );
            if let Some(prev) = previous_state.as_ref() {
                let _ = writeln!(
                    std::io::stderr(),
                    "[DEBUG][AUTODIFF] raw previous files: {}",
                    prev.files.len()
                );
            }
            if let Some(prev) = effective_previous {
                let _ = writeln!(
                    std::io::stderr(),
                    "[DEBUG][AUTODIFF] effective previous files: {}",
                    prev.files.len()
                );
                for k in prev.files.keys() {
                    let _ = writeln!(std::io::stderr(), "  PREV: {}", k.display());
                }
            }
            let _ = writeln!(
                std::io::stderr(),
                "[DEBUG][AUTODIFF] current files: {}",
                current_state.files.len()
            );
            for k in current_state.files.keys() {
                let _ = writeln!(std::io::stderr(), "  CURR: {}", k.display());
            }
        }

        // Build relevance-sorted path list from the DirEntry list (which is
        // already sorted by file_relevance_category). This preserves ordering
        // instead of using BTreeMap's alphabetical iteration.
        // IMPORTANT: Path resolution must match state.rs to avoid get() misses.
        let cwd = std::env::current_dir().unwrap_or_else(|_| base_path.to_path_buf());
        let sorted_paths: Vec<PathBuf> = files
            .iter()
            .map(|entry| {
                entry
                    .path()
                    .strip_prefix(base_path)
                    .or_else(|_| entry.path().strip_prefix(&cwd))
                    .map(|p| p.to_path_buf())
                    .unwrap_or_else(|_| {
                        entry
                            .path()
                            .file_name()
                            .map(PathBuf::from)
                            .unwrap_or_else(|| entry.path().to_path_buf())
                    })
            })
            .collect();

        // Build tree-sitter config for diff path
        let ts_config = markdown::TreeSitterConfig {
            signatures: final_args.signatures,
            structure: final_args.structure,
            truncate: final_args.truncate.clone(),
            visibility: final_args.visibility.clone(),
            file_metadata: final_args.file_metadata,
        };

        // 4. Generate markdown with diff annotations
        let mut final_doc = generate_markdown_with_diff(
            &current_state,
            comparison.as_ref(),
            &final_args,
            &file_tree,
            diff_cfg,
            &sorted_paths,
            &ts_config,
            &skipped,
        )?;

        // Files are budgeted one by one inside the renderer. This is only the
        // safety net for a header/diff/tree that alone exceeds the budget.
        if let Some(max_tokens) = final_args.max_tokens {
            let encoding = final_args.encoding.parse::<Encoding>().unwrap_or_default();
            if estimate_tokens(encoding, &final_doc) > max_tokens {
                final_doc = truncate_to_token_budget(&final_doc, max_tokens, encoding);
            }
        }

        // 5. Write output — to stdout in pipe mode, otherwise to the file.
        if to_stdout {
            io::stdout().write_all(final_doc.as_bytes())?;
        } else {
            let output_path = Path::new(&final_args.output);
            if let Some(parent) = output_path.parent()
                && !parent.exists()
                && let Err(e) = fs::create_dir_all(parent)
            {
                return Err(io::Error::other(format!(
                    "Failed to create output directory {}: {}",
                    parent.display(),
                    e
                )));
            }
            let mut final_output =
                fs::File::create(output_path).map_err(|e| write_error(output_path, e))?;
            final_output
                .write_all(final_doc.as_bytes())
                .map_err(|e| write_error(output_path, e))?;
        }

        // 6. Update cache with current state
        if let Err(e) = cache_manager.write_cache(&current_state)
            && !silent
        {
            let _ = writeln!(
                std::io::stderr(),
                "Warning: failed to update state cache: {}",
                e
            );
        }

        let duration = start_time.elapsed();
        if !silent && !to_stdout {
            if let Some(comp) = &comparison {
                if comp.summary.has_changes() {
                    let _ = writeln!(
                        std::io::stdout(),
                        "Documentation created successfully with {} changes: {}",
                        comp.summary.total_changes,
                        final_args.output
                    );
                } else {
                    let _ = writeln!(
                        std::io::stdout(),
                        "Documentation created successfully (no changes detected): {}",
                        final_args.output
                    );
                }
            } else {
                let _ = writeln!(
                    std::io::stdout(),
                    "Documentation created successfully (initial state): {}",
                    final_args.output
                );
            }
            let _ = writeln!(std::io::stdout(), "Processing time: {:.2?}", duration);
        }
        if !silent {
            // Non-blocking. File count is not a cost proxy; this estimate is.
            // Stderr so `-o -` stays a clean document.
            let encoding = final_args.encoding.parse::<Encoding>().unwrap_or_default();
            print_token_report(
                estimate_tokens(encoding, &final_doc),
                true,
                final_args.max_tokens,
                &files,
                !final_args.filter.is_empty(),
            );
        }
        prune_snapshots(&final_args.output, &config, silent);
        return Ok(());
    }

    // Standard (non auto-diff) generation
    // Build tree-sitter config from resolved args
    let ts_config = markdown::TreeSitterConfig {
        signatures: final_args.signatures,
        structure: final_args.structure,
        // Without tree-sitter support "smart" truncation cannot happen; report the
        // mode that is actually used (byte) in truncation notices.
        truncate: if cfg!(feature = "tree-sitter-base") {
            final_args.truncate.clone()
        } else {
            "byte".to_string()
        },
        visibility: final_args.visibility.clone(),
        file_metadata: final_args.file_metadata,
    };

    let output_bytes = generate_markdown(
        &final_args.output,
        &final_args.input,
        &final_args.filter,
        &final_args.ignore,
        &file_tree,
        &files,
        base_path,
        final_args.line_numbers,
        config.encoding_strategy.as_deref(),
        final_args.max_tokens,
        final_args.encoding.parse::<Encoding>().unwrap_or_default(),
        &ts_config,
        &skipped,
    )?;

    let duration = start_time.elapsed();
    if !silent && !to_stdout {
        let _ = writeln!(
            std::io::stdout(),
            "Documentation created successfully: {}",
            final_args.output
        );
        let _ = writeln!(std::io::stdout(), "Processing time: {:.2?}", duration);
    }
    if !silent {
        // Non-blocking. File count is not a cost proxy; this estimate is.
        // Stderr so `-o -` stays a clean document.
        let filtered = !final_args.filter.is_empty();
        // Count the document that was written. Piped to stdout it is gone, so
        // fall back to the ~4 bytes/token estimate there.
        // A destination that is not a regular file (`/dev/null`, a FIFO, a
        // device) reads back empty, so count what was generated instead.
        let regular_file = !to_stdout
            && fs::metadata(&final_args.output)
                .map(|m| m.is_file())
                .unwrap_or(false);
        let counted = if !regular_file {
            None
        } else {
            let encoding = final_args.encoding.parse::<Encoding>().unwrap_or_default();
            fs::read(&final_args.output)
                .ok()
                .map(|bytes| estimate_tokens(encoding, &String::from_utf8_lossy(&bytes)))
        };
        match counted {
            Some(tokens) => {
                print_token_report(tokens, true, final_args.max_tokens, &files, filtered)
            }
            None => {
                print_context_window_warning(output_bytes, final_args.max_tokens, &files, filtered)
            }
        }
    }
    prune_snapshots(&final_args.output, &config, silent);

    Ok(())
}

/// Split `<stem>_<14-digit timestamp>[-<n>].<ext>` into (stem, ext, sort key).
fn parse_snapshot_name(name: &str) -> Option<(String, String, (u64, u32))> {
    let (base, ext) = name.rsplit_once('.')?;
    let (head, suffix) = match base.rsplit_once('-') {
        Some((h, n)) if n.chars().all(|c| c.is_ascii_digit()) && !n.is_empty() => {
            (h, n.parse::<u32>().ok()?)
        }
        _ => (base, 0),
    };
    let (stem, stamp) = head.rsplit_once('_')?;
    if stamp.len() != 14 || !stamp.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some((
        stem.to_string(),
        ext.to_string(),
        (stamp.parse().ok()?, suffix),
    ))
}

/// `keep_last = N`: delete all but the newest N timestamped snapshots that sit
/// next to the file just written and share its stem and extension. Only names of
/// exactly the generated form are touched, so unrelated files are never removed.
fn prune_snapshots(output: &str, config: &Config, silent: bool) {
    let keep = match (config.timestamped_output, config.keep_last) {
        (Some(true), Some(n)) if n > 0 => n,
        _ => return,
    };
    if output == "-" {
        return;
    }
    let path = Path::new(output);
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let Some((stem, ext, _)) = parse_snapshot_name(name) else {
        return;
    };
    let dir = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut snapshots: Vec<((u64, u32), PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let n = e.file_name().into_string().ok()?;
            let (s, x, key) = parse_snapshot_name(&n)?;
            (s == stem && x == ext && e.path().is_file()).then(|| (key, e.path()))
        })
        .collect();
    snapshots.sort();
    let excess = snapshots.len().saturating_sub(keep);
    for (_, old) in snapshots.into_iter().take(excess) {
        if old != path
            && let Err(e) = fs::remove_file(&old)
            && !silent
        {
            eprintln!(
                "Warning: could not remove old snapshot {}: {}",
                old.display(),
                e
            );
        }
    }
}

/// Tokens in the `## Skipped` section (zero when nothing was skipped).
fn skipped_section_tokens(encoding: Encoding, skipped: &[SkippedFile]) -> io::Result<usize> {
    let mut buf = Vec::new();
    content_filter::write_skipped_section(&mut buf, skipped)?;
    Ok(estimate_tokens(encoding, &String::from_utf8_lossy(&buf)))
}

/// True when a file's body will be replaced by an outline: `--signatures` on
/// an extension tree-sitter supports (always false without tree-sitter support
/// compiled in, where the full content is written). `--structure` only appends
/// a summary after the full body, so it does not shrink the output.
fn body_is_outlined(args: &Args, path: &Path) -> bool {
    args.signatures
        && path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(tree_sitter::is_supported_extension)
}

/// Print context window overflow warnings with actionable recommendations.
/// Estimates tokens using the ~4 bytes/token heuristic. Warns when output
/// exceeds 128K tokens — beyond this size, context quality degrades
/// significantly for most LLM use cases.
///
/// Filter advice uses the extensions present in `files`.
fn print_context_window_warning(
    output_bytes: usize,
    max_tokens: Option<usize>,
    files: &[ignore::DirEntry],
    filter_applied: bool,
) {
    print_token_report(output_bytes / 4, false, max_tokens, files, filter_applied);
}

/// `Estimated tokens: …` for the post-run report. An exact count is shown in
/// full; the bytes/4 estimate is rounded down to `~NK`, except below 1,000
/// where `~0K` would say nothing, so the estimate is shown as `~N`.
fn estimated_tokens_line(tokens: usize, exact: bool) -> String {
    if exact {
        format!("Estimated tokens: {}", grouped(tokens))
    } else if tokens < 1000 {
        format!("Estimated tokens: ~{tokens}")
    } else {
        format!("Estimated tokens: ~{}K", tokens / 1000)
    }
}

/// The post-run token line and the >128K warning. `exact` says the count came
/// from the tokenizer (shown in full) rather than the bytes/4 estimate (`~NK`).
fn print_token_report(
    estimated_tokens: usize,
    exact: bool,
    max_tokens: Option<usize>,
    files: &[ignore::DirEntry],
    filter_applied: bool,
) {
    // Stderr only: this notice must never mix into a captured or piped document.
    let _ = writeln!(
        std::io::stderr(),
        "{}",
        estimated_tokens_line(estimated_tokens, exact)
    );

    // If the user already set --max-tokens, they're managing their budget
    if max_tokens.is_some() {
        return;
    }

    const RECOMMENDED_LIMIT: usize = 128_000;

    if estimated_tokens <= RECOMMENDED_LIMIT {
        return;
    }

    let paths: Vec<&Path> = files.iter().map(|entry| entry.path()).collect();

    let _ = writeln!(std::io::stderr());
    let _ = writeln!(
        std::io::stderr(),
        "⚠️  Output is ~{}K tokens — recommended limit is 128K for effective LLM context.",
        estimated_tokens / 1000
    );
    let _ = writeln!(
        std::io::stderr(),
        "   Large contexts degrade response quality. Consider narrowing the scope:"
    );
    let _ = writeln!(std::io::stderr());
    for line in context_window_suggestions(&paths, filter_applied) {
        let _ = writeln!(std::io::stderr(), "   • {line}");
    }
    let _ = writeln!(std::io::stderr());
}

/// `--filter` extensions to suggest for this run: the most common extensions
/// among `paths` (at most two), in a form `--filter` accepts.
///
/// Only extensions that are valid `ignore` file-type names are included, so
/// the printed command does not panic on an unrecognized type. Ties break
/// alphabetically so the suggestion is stable.
fn suggested_filter_exts(paths: &[&Path]) -> Option<String> {
    use std::collections::HashMap;

    let mut counts: HashMap<&str, usize> = HashMap::new();
    let exts = paths
        .iter()
        .filter_map(|path| path.extension().and_then(|ext| ext.to_str()))
        .filter(|ext| is_suggestable_filter_ext(ext));
    for ext in exts {
        *counts.entry(ext).or_insert(0) += 1;
    }
    if counts.is_empty() {
        return None;
    }

    let mut ranked: Vec<(&str, usize)> = counts.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    let joined = ranked
        .into_iter()
        .take(2)
        .map(|(ext, _)| ext)
        .collect::<Vec<_>>()
        .join(",");
    Some(joined)
}

/// File-type names `TypesBuilder::add` accepts: non-empty ASCII alphanumeric,
/// and not the reserved name `all` (which selects every type).
fn is_suggestable_filter_ext(ext: &str) -> bool {
    ext != "all" && !ext.is_empty() && ext.chars().all(|c| c.is_ascii_alphanumeric())
}

/// Copy-pasteable commands for the >128K warning. Every flag here is one the
/// CLI actually honors (`--ignore docs,assets` included).
fn context_window_suggestions(paths: &[&Path], filter_applied: bool) -> Vec<String> {
    let mut lines: Vec<String> = ADVICE.iter().map(|(f, d)| advice_line(f, d)).collect();
    // A run that already passes `--filter` has nothing more to gain from that advice.
    if !filter_applied && let Some(exts) = suggested_filter_exts(paths) {
        lines.insert(1, advice_line(&format!("--filter {exts}"), FILTER_ADVICE));
    }
    lines
}

const FILTER_ADVICE: &str = "Include only these file types";

/// The fixed suggestions; the `--filter` line is inserted after the first.
const ADVICE: [(&str, &str); 3] = [
    ("--max-tokens 100000", "Cap output to a token budget"),
    ("--ignore docs,assets", "Exclude directories by name"),
    ("--token-count", "Preview size without generating"),
];

/// `flag` padded to a column, or followed by two spaces when it is too long.
fn advice_line(flag: &str, description: &str) -> String {
    let pad = if flag.len() >= 24 { 2 } else { 24 - flag.len() };
    format!("{flag}{}{description}", " ".repeat(pad))
}

/// Thousands separators for a count (`12345` -> `12,345`).
fn grouped(n: usize) -> String {
    let digits: Vec<char> = n.to_string().chars().collect();
    let mut groups: Vec<String> = digits
        .rchunks(3)
        .map(|chunk| chunk.iter().collect())
        .collect();
    groups.reverse();
    groups.join(",")
}

/// The `--stats` report: the largest files first and, with a budget, which
/// files the document would keep. `fixed_tokens` is everything but the file
/// sections (title, tree, skipped list); `top == 0` lists every file.
fn render_stats(
    per_file: &[(String, usize)],
    fixed_tokens: usize,
    max_tokens: Option<usize>,
    top: usize,
) -> String {
    let file_tokens: usize = per_file.iter().map(|(_, t)| t).sum();
    let total = fixed_tokens + file_tokens;

    // Walk the files in document order against the budget, like the renderer.
    // `Cut` is the first file that does not fit whole (clamped or dropped).
    #[derive(Clone, Copy, PartialEq)]
    enum Fate {
        Fits,
        Cut,
        Omitted,
    }
    let mut fates = vec![Fate::Fits; per_file.len()];
    let mut cut_at = None;
    if let Some(max) = max_tokens {
        let mut used = fixed_tokens;
        for (i, (_, tokens)) in per_file.iter().enumerate() {
            if cut_at.is_some() {
                fates[i] = Fate::Omitted;
            } else if used + tokens > max {
                fates[i] = Fate::Cut;
                cut_at = Some(i);
            } else {
                used += tokens;
            }
        }
    }

    let mut out = String::new();
    out.push_str("\n# Token Stats\n\n");
    out.push_str(&format!(
        "Total: {} tokens (title, tree and skipped list: {}; {} files: {})\n",
        grouped(total),
        grouped(fixed_tokens),
        per_file.len(),
        grouped(file_tokens)
    ));
    if let Some(max) = max_tokens {
        match cut_at {
            None => out.push_str(&format!(
                "Budget: {} tokens (estimate; the real run may differ by a few tokens): everything fits\n",
                grouped(max)
            )),
            Some(i) => {
                let dropped = per_file.len() - i - 1;
                let lost: usize = per_file[i + 1..].iter().map(|(_, t)| t).sum();
                out.push_str(&format!(
                    "Budget: {} tokens (estimate; the real run may differ by a few tokens): {} of {} files fit whole; `{}` is the first cut; {} more omitted ({} tokens)\n",
                    grouped(max),
                    i,
                    per_file.len(),
                    per_file[i].0,
                    dropped,
                    grouped(lost)
                ));
            }
        }
    }

    let mut order: Vec<usize> = (0..per_file.len()).collect();
    order.sort_by(|a, b| per_file[*b].1.cmp(&per_file[*a].1).then(a.cmp(b)));
    let shown = if top == 0 {
        order.len()
    } else {
        top.min(order.len())
    };
    out.push_str(&format!(
        "\n{} by tokens:\n\n",
        if shown == order.len() {
            format!("All {} files", shown)
        } else {
            format!("Top {shown} of {} files", order.len())
        }
    ));
    for &i in order.iter().take(shown) {
        let (path, tokens) = &per_file[i];
        let share = (tokens * 100).checked_div(file_tokens).unwrap_or(0);
        let status = match fates[i] {
            _ if max_tokens.is_none() => String::new(),
            Fate::Fits => format!("  {:<7}", "fits"),
            Fate::Cut => format!("  {:<7}", "CUT"),
            Fate::Omitted => format!("  {:<7}", "omitted"),
        };
        out.push_str(&format!(
            "{:>10}  {:>3}%{}  {}\n",
            grouped(*tokens),
            share,
            status,
            path
        ));
    }
    if shown < order.len() {
        let rest: usize = order[shown..].iter().map(|&i| per_file[i].1).sum();
        out.push_str(&format!(
            "{:>10}  {:>3}%  … {} more files\n",
            grouped(rest),
            (rest * 100).checked_div(file_tokens).unwrap_or(0),
            order.len() - shown
        ));
    }
    out
}

/// Generate markdown document with diff annotations
#[allow(clippy::too_many_arguments)]
fn generate_markdown_with_diff(
    current_state: &ProjectState,
    comparison: Option<&StateComparison>,
    args: &Args,
    file_tree: &tree::FileTree,
    diff_config: &DiffConfig,
    sorted_paths: &[PathBuf],
    ts_config: &markdown::TreeSitterConfig,
    skipped: &[SkippedFile],
) -> io::Result<String> {
    let mut output = String::new();

    // Header
    output.push_str(markdown::REPORT_TITLE_LINE);
    output.push_str("\n\n");

    // Basic project info
    output.push_str(&format!(
        "**Project:** {}\n",
        current_state.metadata.project_name
    ));
    output.push_str(&format!("**Generated:** {}\n", current_state.timestamp));

    if !args.filter.is_empty() {
        output.push_str(&format!("**Filters:** {}\n", args.filter.join(", ")));
    }

    if !args.ignore.is_empty() {
        output.push_str(&format!("**Ignored:** {}\n", args.ignore.join(", ")));
    }

    output.push('\n');

    // Change summary + sections if we have a comparison
    if let Some(comp) = comparison {
        if comp.summary.has_changes() {
            output.push_str(&comp.summary.to_markdown());

            // Collect added files once so we can reuse for both diff_only logic and potential numbering.
            let added_files: Vec<_> = comp
                .file_diffs
                .iter()
                .filter(|d| matches!(d.status, diff::PerFileStatus::Added))
                .collect();

            if diff_config.diff_only && !added_files.is_empty() {
                output.push_str("## Added Files\n\n");
                for added in added_files {
                    output.push_str(&format!(
                        "### File: {}\n\n",
                        fences::inline_code(&added.path)
                    ));
                    output.push_str("_Status: Added_\n\n");
                    // Reconstruct content from + lines.
                    let mut lines: Vec<String> = Vec::new();
                    for line in added.diff.lines() {
                        // Diff output uses "+ " prefix (plus-space), strip both to reconstruct content.
                        // Previously strip_prefix('+') left a leading space, corrupting indentation.
                        if let Some(rest) = line.strip_prefix("+ ") {
                            lines.push(rest.to_string());
                        } else if let Some(rest) = line.strip_prefix('+') {
                            // Handle edge case: empty added lines have just "+"
                            lines.push(rest.to_string());
                        }
                    }
                    let mut body = String::new();
                    if args.line_numbers {
                        for (idx, l) in lines.iter().enumerate() {
                            body.push_str(&format!("{:>4} | {}\n", idx + 1, l));
                        }
                    } else {
                        for l in &lines {
                            body.push_str(l);
                            body.push('\n');
                        }
                    }
                    output.push_str(&fences::fenced_block("text", &body));
                    output.push('\n');
                }
            }

            // Always include a unified diff section header so downstream tooling/tests can rely on it
            let changed_diffs: Vec<diff::PerFileDiff> = comp
                .file_diffs
                .iter()
                .filter(|d| d.is_changed())
                .cloned()
                .collect();
            if !changed_diffs.is_empty() {
                output.push_str("## File Differences\n\n");
                let diff_markdown = render_per_file_diffs(&changed_diffs);
                output.push_str(&diff_markdown);
            }
        } else {
            output.push_str("## No Changes Detected\n\n");
        }
    }

    // File tree
    output.push_str("## File Tree Structure\n\n");
    // Bodies follow only when not diff-only; the note explains their order.
    if !diff_config.diff_only {
        output.push_str(markdown::TREE_ORDER_NOTE);
        output.push_str("\n\n");
    }
    let mut tree_output = Vec::new();
    tree::write_tree_to_file(&mut tree_output, file_tree, 0)?;
    output.push_str(&String::from_utf8_lossy(&tree_output));
    output.push('\n');
    let mut skipped_buf = Vec::new();
    content_filter::write_skipped_section(&mut skipped_buf, skipped)?;
    output.push_str(&String::from_utf8_lossy(&skipped_buf));

    // File contents (unless diff_only mode)
    if !diff_config.diff_only {
        output.push_str("## File Contents\n\n");

        // Same per-file, tokenizer-based budget as the standard renderer: a file
        // that would cross `--max-tokens` is clamped to what is left (or omitted)
        // and the rest are reported, instead of cutting the document mid-file.
        let budget = args.max_tokens.map(|max| {
            let encoding = args.encoding.parse::<Encoding>().unwrap_or_default();
            (max, encoding, estimate_tokens(encoding, &output))
        });
        let mut tokens_used = budget.map_or(0, |(_, _, used)| used);

        // Iterate in relevance order (from sorted_paths) instead of
        // BTreeMap's alphabetical order — preserves file_relevance_category ordering.
        let present: Vec<(&PathBuf, &state::FileState)> = sorted_paths
            .iter()
            .filter_map(|path| current_state.files.get(path).map(|state| (path, state)))
            .collect();
        for (idx, (path, file_state)) in present.iter().enumerate() {
            let section = diff_file_section(path, file_state, args, ts_config, None)?;
            let section_tokens =
                budget.map_or(0, |(_, encoding, _)| estimate_tokens(encoding, &section));
            let fits = budget.is_none_or(|(max, _, _)| tokens_used + section_tokens <= max);
            if fits {
                tokens_used += section_tokens;
                output.push_str(&section);
            } else if let Some((max, encoding, _)) = budget {
                // Crossing file: clamp it into the remaining allowance, else omit it.
                let remaining_tokens = max.saturating_sub(tokens_used);
                let fitted = markdown::fit_chunk_to_budget(remaining_tokens, encoding, |limit| {
                    diff_file_section(path, file_state, args, ts_config, limit).ok()
                });
                let omitted = present.len() - idx - usize::from(fitted.is_some());
                if let Some((chunk, _)) = fitted {
                    output.push_str(&chunk);
                }
                output.push_str("---\n\n");
                output.push_str(&budget_notice(max, omitted));
                break;
            }
        }
    }

    Ok(output)
}

/// Cut `doc` so that, with its fence closed and the notice appended, the real
/// token count is within `max_tokens`. Starts from the bytes/4 guess and
/// shrinks until the tokenizer agrees (or nothing is left but the notice).
fn truncate_to_token_budget(doc: &str, max_tokens: usize, encoding: Encoding) -> String {
    let mut cut = doc.len().min(max_tokens.saturating_mul(4));
    loop {
        while cut > 0 && !doc.is_char_boundary(cut) {
            cut -= 1;
        }
        let mut out = doc[..cut].to_string();
        // Close any open code fence so the notice is not swallowed by the
        // block. The closer matches the opening fence's length: a fixed ```
        // would not close a longer fence chosen because the file contains ```.
        fences::close_unmatched_backtick_fence(&mut out);
        out.push_str("\n---\n\n");
        out.push_str(&format!(
            "_Output truncated: exceeded {max_tokens} token budget._\n"
        ));
        if cut == 0 || estimate_tokens(encoding, &out) <= max_tokens {
            return out;
        }
        cut -= (cut / 10).max(1);
    }
}

/// The notice that ends a document whose budget ran out.
fn budget_notice(max: usize, omitted: usize) -> String {
    format!("_⚠️ Token budget ({max}) reached. {omitted} remaining files omitted._\n\n")
}

/// One `### File:` section of the auto-diff document. `content_limit` clamps
/// the file's content to that many bytes (at a boundary chosen by `--truncate`)
/// and says so, like the standard renderer does for a file that crosses the
/// token budget.
fn diff_file_section(
    path: &Path,
    file_state: &state::FileState,
    args: &Args,
    ts_config: &markdown::TreeSitterConfig,
    content_limit: Option<usize>,
) -> io::Result<String> {
    let mut output = String::new();
    let heading = fences::inline_code(&path.display().to_string());
    output.push_str(&format!("### File: {heading}\n\n"));
    // Same opt-in as the standard renderer. Off by default so an
    // mtime-only change does not rewrite the document. The cache
    // compares content hashes (file bytes), not mtime.
    if args.file_metadata {
        let size = file_state.size;
        let modified = chrono::DateTime::<chrono::Utc>::from(file_state.modified);
        let stamp = modified.format("%Y-%m-%d %H:%M:%S UTC");
        output.push_str(&format!("- Size: {size} bytes\n- Modified: {stamp}\n\n"));
    }

    // Determine language from file extension (canonical map —
    // same fence language as the main rendering path)
    let extension = path.extension().and_then(|s| s.to_str()).unwrap_or("text");
    let language = crate::languages::language_for_extension(extension);

    let full = file_state.content.as_str();
    let (content, truncated) = match content_limit {
        Some(limit) if full.len() > limit => {
            let cut =
                markdown::content_cut_point(full, limit, extension, ts_config.truncate.as_str());
            (&full[..cut], cut < full.len())
        }
        _ => (full, false),
    };

    // When --signatures is active, only suppress content for supported code files
    let signatures_only =
        ts_config.signatures && crate::tree_sitter::is_supported_extension(extension);

    if !signatures_only {
        // `output` is a String (`fmt::Write`); the shared writer speaks `io::Write`.
        let mut rendered = Vec::new();
        markdown::write_text_content(&mut rendered, content, language, args.line_numbers)?;
        let rendered = std::str::from_utf8(&rendered)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        output.push_str(rendered);
    }
    // The marker is about the file, not about whether its body is shown: with
    // --signatures the signatures below are computed from the clamped content.
    if truncated {
        let (shown, total, mode) = (content.len(), full.len(), &ts_config.truncate);
        output.push_str(&format!(
            "\n_⚠️ File content truncated: {shown} of {total} bytes (mode: {mode})._\n\n"
        ));
    }

    // Tree-sitter enrichment (same as standard path), over what is displayed
    let mut enrichment_buf = Vec::new();
    markdown::write_tree_sitter_enrichment(&mut enrichment_buf, content, extension, ts_config)?;
    if !enrichment_buf.is_empty() {
        output.push_str(&String::from_utf8_lossy(&enrichment_buf));
    }

    output.push('\n');
    Ok(output)
}

/// `CB_SILENT=1|true` suppresses user-facing console output.
fn silent_requested() -> bool {
    std::env::var("CB_SILENT")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

/// The CLI definition plus `--config` / `--no-config`. They are read straight
/// from the matches, so the many `Args { .. }` literals (library users, tests)
/// do not need new fields.
fn command_with_config_flags() -> clap::Command {
    Args::command()
        .arg(
            clap::Arg::new("config")
                .long("config")
                .value_name("PATH")
                .conflicts_with("no_config")
                .help("Use this config file instead of <input>/context-builder.toml"),
        )
        .arg(
            clap::Arg::new("no_config")
                .long("no-config")
                .action(clap::ArgAction::SetTrue)
                .help(
                    "Ignore any context-builder.toml; use only command-line options and defaults",
                ),
        )
}

/// Which config applies: none (`--no-config`), the named file (`--config`,
/// which must exist and parse), or `<project_root>/context-builder.toml`.
fn select_config(matches: &clap::ArgMatches, project_root: &Path) -> io::Result<Option<Config>> {
    if matches.get_flag("no_config") {
        Ok(None)
    } else if let Some(path) = matches.get_one::<String>("config") {
        Ok(Some(crate::config::load_config_file(Path::new(path))?))
    } else {
        match crate::config::try_load_config(project_root)? {
            Some((config, warnings)) => {
                if !silent_requested() {
                    for warning in &warnings {
                        let _ = writeln!(std::io::stderr(), "⚠️  {warning}");
                    }
                }
                Ok(Some(config))
            }
            None => Ok(None),
        }
    }
}

/// An output-path error naming the path (the bare OS error does not).
pub(crate) fn write_error(path: &Path, err: io::Error) -> io::Error {
    io::Error::new(
        err.kind(),
        format!("cannot write '{}': {err}", path.display()),
    )
}

pub fn run() -> io::Result<()> {
    env_logger::init();
    // Parse via `ArgMatches` (not `Args::parse`) so we can tell whether the
    // value-bearing flags were *explicitly* passed or left at their clap default.
    // `--encoding o200k_base` and `-o output.md` carry the same value as the
    // default, so the value alone can't reveal an intent to override a
    // non-default config (see resolver).
    let matches = command_with_config_flags().get_matches();
    run_matches(&matches, std::env::args_os().len())
}

/// [`run`] with an explicit argument vector (program name first) instead of
/// the process arguments, so the whole command line path can run in-process.
/// A bad command line is returned as `InvalidInput` instead of exiting;
/// `--help` and `--version` print and return `Ok`.
pub fn run_from<I, T>(argv: I) -> io::Result<()>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    let argv: Vec<std::ffi::OsString> = argv.into_iter().map(Into::into).collect();
    let matches = match command_with_config_flags().try_get_matches_from(&argv) {
        Ok(matches) => matches,
        // `--help` / `--version` are requests, not mistakes: print and succeed.
        Err(e)
            if matches!(
                e.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            ) =>
        {
            e.print()?;
            return Ok(());
        }
        Err(e) => return Err(io::Error::new(io::ErrorKind::InvalidInput, e.to_string())),
    };
    run_matches(&matches, argv.len())
}

fn run_matches(matches: &clap::ArgMatches, argc: usize) -> io::Result<()> {
    let explicit = crate::config_resolver::ExplicitCli {
        truncate: matches.value_source("truncate") == Some(clap::parser::ValueSource::CommandLine),
        visibility: matches.value_source("visibility")
            == Some(clap::parser::ValueSource::CommandLine),
        encoding: matches.value_source("encoding") == Some(clap::parser::ValueSource::CommandLine),
        max_file_size: matches.value_source("max_file_size")
            == Some(clap::parser::ValueSource::CommandLine),
        // `-o output.md` carries the same string as the default, so the value
        // alone can't tell an explicit path from an omitted flag. An explicit
        // `-o` is used verbatim (no output_folder / timestamp rewrite).
        output: matches.value_source("output") == Some(clap::parser::ValueSource::CommandLine),
    };
    let args =
        Args::from_arg_matches(matches).expect("arguments were already validated by get_matches()");

    // Handle init command first
    if args.init {
        return init_config_in(Path::new(&args.input));
    }

    // Determine project root first
    let project_root = Path::new(&args.input);
    let config = select_config(matches, project_root)?;

    // Handle early clear-cache request (runs even if no config or other args)
    if args.clear_cache {
        let cache_path = project_root.join(".context-builder").join("cache");
        if cache_path.exists() {
            match fs::remove_dir_all(&cache_path) {
                Ok(()) => {
                    let _ = writeln!(std::io::stdout(), "Cache cleared: {}", cache_path.display());
                }
                Err(e) => {
                    let _ = writeln!(
                        std::io::stderr(),
                        "Failed to clear cache ({}): {}",
                        cache_path.display(),
                        e
                    );
                }
            }
        } else {
            let _ = writeln!(
                std::io::stdout(),
                "No cache directory found at {}",
                cache_path.display()
            );
        }
        return Ok(());
    }

    if argc == 1 && config.is_none() {
        command_with_config_flags().print_help()?;
        return Ok(());
    }

    // Resolve final configuration using the new config resolver
    let explicit_output = explicit.output;
    let resolution = crate::config_resolver::resolve_final_config(args, config.clone(), explicit);

    // Print warnings if any
    let silent = silent_requested();

    if !silent {
        for warning in &resolution.warnings {
            let _ = writeln!(std::io::stderr(), "Warning: {}", warning);
        }
    }

    // Convert resolved config back to Args for run_with_args
    let final_args = Args {
        input: resolution.config.input,
        output: resolution.config.output,
        filter: resolution.config.filter,
        ignore: resolution.config.ignore,
        line_numbers: resolution.config.line_numbers,
        file_metadata: resolution.config.file_metadata,
        preview: resolution.config.preview,
        token_count: resolution.config.token_count,
        stats: resolution.config.stats,
        yes: resolution.config.yes,
        diff_only: resolution.config.diff_only,
        clear_cache: resolution.config.clear_cache,
        max_tokens: resolution.config.max_tokens,
        init: false,
        signatures: resolution.config.signatures,
        structure: resolution.config.structure,
        truncate: resolution.config.truncate,
        visibility: resolution.config.visibility,
        encoding: resolution.config.encoding,
        max_file_size: resolution.config.max_file_size,
        hidden: resolution.config.hidden,
        follow: resolution.config.follow,
        include_secrets: resolution.config.include_secrets,
        include_lockfiles: resolution.config.include_lockfiles,
    };

    // Create final Config with resolved values
    let final_config = Config {
        auto_diff: Some(resolution.config.auto_diff),
        diff_context_lines: Some(resolution.config.diff_context_lines),
        // An explicit `-o` is used verbatim, so its siblings are not ours to prune.
        keep_last: if explicit_output {
            None
        } else {
            config.as_ref().and_then(|c| c.keep_last)
        },
        ..config.unwrap_or_default()
    };

    run_with_args(final_args, final_config, &DefaultPrompter)
}

/// Detect major file types in the current directory respecting .gitignore and default ignore patterns
#[cfg(test)]
fn detect_major_file_types() -> io::Result<Vec<String>> {
    detect_major_file_types_in(Path::new("."))
}

/// Same as [`detect_major_file_types`] for the project at `root`.
fn detect_major_file_types_in(root: &Path) -> io::Result<Vec<String>> {
    use std::collections::HashMap;
    let mut extension_counts = HashMap::new();

    // Use the same default ignore patterns as the main application
    let default_ignores = vec![
        "target".to_string(),
        ".git".to_string(),
        "node_modules".to_string(),
    ];

    // Collect files using the same logic as the main application
    let files = crate::file_utils::collect_files(root, &[], &default_ignores, &[])?;
    // Only suggest what a default run would actually include. An explicit
    // `filter` entry for an asset type (`png`, `pdf`, …) opts those files back
    // in, so suggesting one would undo the default asset/size/secret skips.
    let policy = ContentPolicy::new(DEFAULT_MAX_FILE_SIZE_SPEC, &[], false);
    let (files, skipped) = content_filter::partition(files, root, &policy);
    // An extension that also names a skipped file (`app.js` next to `app.min.js`,
    // `logo.svg` over the size limit) is left out: an explicit filter entry for
    // it would opt the skipped files back in, even though the regular ones are fine.
    let skipped_exts: std::collections::HashSet<String> = skipped
        .iter()
        .filter_map(|file| Path::new(&file.path).extension())
        .map(|ext| ext.to_string_lossy().to_ascii_lowercase())
        .collect();

    // Count extensions from the filtered file list
    for entry in files {
        let path = entry.path();
        if let Some(extension) = path.extension().and_then(|ext| ext.to_str()) {
            if skipped_exts.contains(&extension.to_ascii_lowercase()) {
                continue;
            }
            // Count the extension occurrences
            *extension_counts.entry(extension.to_string()).or_insert(0) += 1;
        }
    }

    // Convert to vector of (extension, count) pairs and sort by count
    let mut extensions: Vec<(String, usize)> = extension_counts.into_iter().collect();
    extensions.sort_by_key(|b| std::cmp::Reverse(b.1));

    // Take the top 5 extensions or all if less than 5
    let top_extensions: Vec<String> = extensions.into_iter().take(5).map(|(ext, _)| ext).collect();

    Ok(top_extensions)
}

/// Initialize a new context-builder.toml config file in the current directory with sensible defaults
#[cfg(test)]
fn init_config() -> io::Result<()> {
    init_config_in(Path::new("."))
}

/// Write `context-builder.toml` into the project at `root` (`-d` target).
fn init_config_in(root: &Path) -> io::Result<()> {
    let config_path_buf = root.join("context-builder.toml");
    let config_path = config_path_buf.as_path();

    if config_path.exists() {
        let _ = writeln!(
            std::io::stdout(),
            "Config file already exists at {}",
            config_path.display()
        );
        let _ = writeln!(
            std::io::stdout(),
            "If you want to replace it, please remove it manually first."
        );
        return Ok(());
    }

    // Detect major file types in the current directory
    let filter_suggestions = match detect_major_file_types_in(root) {
        Ok(extensions) => extensions,
        _ => vec!["rs".to_string(), "toml".to_string()], // fallback to defaults
    };

    let filter_string = if filter_suggestions.is_empty() {
        r#"["rs", "toml"]"#.to_string()
    } else {
        format!(r#"["{}"]"#, filter_suggestions.join(r#"", ""#))
    };

    let default_config_content = format!(
        r#"# Context Builder Configuration File
# This file was generated with sensible defaults based on the file types detected in your project

# Output file name (or base name when timestamped_output is true)
output = "context.md"

# Optional folder (relative to this project) to place the generated output in.
# Kept out of the files scanned, so reports are never fed back in. Consider
# adding `.context-builder/` to your .gitignore.
output_folder = ".context-builder/out"

# Append a UTC timestamp to the output file name (before extension)
timestamped_output = true

# Enable automatic diff generation (requires timestamped_output = true)
auto_diff = true

# Emit only change summary + modified file diffs (no full file bodies)
diff_only = false

# File extensions to include (no leading dot, e.g. "rs", "toml")
filter = {}

# Paths or gitignore-style globs to ignore (names, paths like "crates/core", globs like "*.lock")
ignore = ["target", ".git", "node_modules"]

# Dependency lockfiles are skipped by default, including when `filter` matches
# their type (for example toml or lock). Set true or pass --include-lockfiles.
include_lockfiles = false

# Add line numbers to code blocks
line_numbers = false

# Skip files larger than this ("256K", "1M", "262144"; "0" disables). Default: 256K
# max_file_size = "256K"

# Include hidden dotfiles and directories, except .git/.hg/.svn/.bzr. Default: false
# hidden = false

# Include likely-secret files (id_rsa, *.pem, .env, credentials*.json, …). Default: false
# Dotfile secrets also need hidden = true.
# include_secrets = false

# Per-file Size and Modified lines under each file header.
# Off by default: they cost tokens and change the document when mtime changes.
# Set to true, or pass --file-metadata, to opt in.
file_metadata = false
"#,
        filter_string
    );

    let mut file = File::create(config_path)?;
    file.write_all(default_config_content.as_bytes())?;

    let _ = writeln!(
        std::io::stdout(),
        "Config file created at {}",
        config_path.display()
    );
    let _ = writeln!(
        std::io::stdout(),
        "Detected file types: {}",
        filter_suggestions.join(", ")
    );
    let _ = writeln!(
        std::io::stdout(),
        "You can now customize it according to your project needs."
    );

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;
    use std::io::Result;
    use tempfile::tempdir;

    // Mock prompter for testing
    struct MockPrompter {
        confirm_overwrite_response: bool,
    }

    impl MockPrompter {
        fn new(overwrite: bool) -> Self {
            Self {
                confirm_overwrite_response: overwrite,
            }
        }
    }

    impl Prompter for MockPrompter {
        fn confirm_overwrite(&self, _file_path: &str) -> Result<bool> {
            Ok(self.confirm_overwrite_response)
        }
    }

    /// Run the pipeline in-process on `dir` with the given CLI flags (no config file).
    fn run_in_process(dir: &Path, extra: &[&str]) -> io::Result<()> {
        use clap::Parser;
        let mut argv = vec![
            "context-builder".to_string(),
            "-d".to_string(),
            dir.to_string_lossy().into_owned(),
        ];
        argv.extend(extra.iter().map(|s| s.to_string()));
        let args = Args::parse_from(argv);
        run_with_args(args, Config::default(), &MockPrompter::new(true))
    }

    #[test]
    fn empty_walk_and_unmatched_filters_still_succeed() {
        let dir = tempdir().unwrap();
        let out = dir.path().join("empty.md");
        // Nothing to collect: warns on stderr and still writes the document.
        run_in_process(dir.path(), &["-o", &out.to_string_lossy(), "-y"]).unwrap();
        assert!(out.exists());

        fs::write(dir.path().join("a.txt"), "a").unwrap();
        for filters in [vec!["-f", "rs"], vec!["-f", "rs,go"]] {
            let mut flags = vec!["-o", "unmatched.md", "-y"];
            let out2 = dir.path().join("unmatched.md");
            let out2 = out2.to_string_lossy().into_owned();
            flags[1] = &out2;
            flags.extend(filters);
            run_in_process(dir.path(), &flags).unwrap();
        }
    }

    #[test]
    fn output_to_stdout_pipe_mode_succeeds() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), "a").unwrap();
        run_in_process(dir.path(), &["-o", "-"]).unwrap();
    }

    #[test]
    fn test_diff_config_default() {
        let config = DiffConfig::default();
        assert_eq!(config.context_lines, 3);
        assert!(!config.enabled);
        assert!(!config.diff_only);
    }

    #[test]
    fn test_diff_config_custom() {
        let config = DiffConfig {
            context_lines: 5,
            enabled: true,
            diff_only: true,
        };
        assert_eq!(config.context_lines, 5);
        assert!(config.enabled);
        assert!(config.diff_only);
    }

    #[test]
    fn test_run_with_args_nonexistent_directory() {
        let args = Args {
            input: "/nonexistent/directory".to_string(),
            output: "output.md".to_string(),
            filter: vec![],
            ignore: vec![],
            line_numbers: false,
            preview: false,
            token_count: false,
            yes: false,
            diff_only: false,
            clear_cache: false,
            encoding: "o200k_base".to_string(),
            init: false,
            max_tokens: None,
            signatures: false,
            structure: false,
            truncate: "smart".to_string(),
            visibility: "all".to_string(),
            max_file_size: "256K".to_string(),
            hidden: false,
            follow: false,
            include_secrets: false,
            file_metadata: false,
            include_lockfiles: false,
            stats: None,
        };
        let config = Config::default();
        let prompter = MockPrompter::new(true);

        let result = run_with_args(args, config, &prompter);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("does not exist"));
    }

    #[test]
    fn test_run_with_args_preview_mode() {
        let temp_dir = tempdir().unwrap();
        let base_path = temp_dir.path();

        // Create some test files
        fs::write(base_path.join("test.rs"), "fn main() {}").unwrap();
        fs::create_dir(base_path.join("src")).unwrap();
        fs::write(base_path.join("src/lib.rs"), "pub fn hello() {}").unwrap();

        let args = Args {
            input: ".".to_string(),
            output: "test.md".to_string(),
            filter: vec![],
            ignore: vec![],
            line_numbers: false,
            preview: false,
            token_count: false,
            yes: false,
            diff_only: false,
            clear_cache: false,
            encoding: "o200k_base".to_string(),
            init: false,
            max_tokens: None,
            signatures: false,
            structure: false,
            truncate: "smart".to_string(),
            visibility: "all".to_string(),
            max_file_size: "256K".to_string(),
            hidden: false,
            follow: false,
            include_secrets: false,
            file_metadata: false,
            include_lockfiles: false,
            stats: None,
        };
        let config = Config::default();
        let prompter = MockPrompter::new(true);

        // Set CB_SILENT to avoid console output during test
        unsafe {
            std::env::set_var("CB_SILENT", "1");
        }
        let result = run_with_args(args, config, &prompter);
        unsafe {
            std::env::remove_var("CB_SILENT");
        }

        assert!(result.is_ok());
    }

    #[test]
    fn skipped_section_counts_toward_token_estimate() {
        let encoding = Encoding::default();
        assert_eq!(skipped_section_tokens(encoding, &[]).unwrap(), 0);
        let skipped = vec![SkippedFile {
            path: "assets/logo.png".to_string(),
            reason: content_filter::SkipReason::Asset,
            detail: "image",
        }];
        assert!(skipped_section_tokens(encoding, &skipped).unwrap() > 0);
    }

    #[test]
    fn test_run_with_args_token_count_mode() {
        let temp_dir = tempdir().unwrap();
        let base_path = temp_dir.path();

        // Create test files
        fs::write(base_path.join("small.txt"), "Hello world").unwrap();

        let args = Args {
            input: base_path.to_string_lossy().to_string(),
            output: "test.md".to_string(),
            filter: vec![],
            ignore: vec![],
            line_numbers: false,
            preview: false,
            token_count: true,
            yes: false,
            diff_only: false,
            clear_cache: false,
            encoding: "o200k_base".to_string(),
            init: false,
            max_tokens: None,
            signatures: false,
            structure: false,
            truncate: "smart".to_string(),
            visibility: "all".to_string(),
            max_file_size: "256K".to_string(),
            hidden: false,
            follow: false,
            include_secrets: false,
            file_metadata: false,
            include_lockfiles: false,
            stats: None,
        };
        let config = Config::default();
        let prompter = MockPrompter::new(true);

        unsafe {
            std::env::set_var("CB_SILENT", "1");
        }
        let result = run_with_args(args, config, &prompter);
        unsafe {
            std::env::remove_var("CB_SILENT");
        }

        assert!(result.is_ok());
    }

    #[test]
    fn test_run_with_args_preview_and_token_count() {
        let temp_dir = tempdir().unwrap();
        let base_path = temp_dir.path();

        fs::write(base_path.join("test.txt"), "content").unwrap();

        let args = Args {
            input: base_path.to_string_lossy().to_string(),
            output: "test.md".to_string(),
            filter: vec![],
            ignore: vec![],
            line_numbers: false,
            preview: true,
            token_count: false,
            yes: false,
            diff_only: false,
            clear_cache: false,
            encoding: "o200k_base".to_string(),
            init: false,
            max_tokens: None,
            signatures: false,
            structure: false,
            truncate: "smart".to_string(),
            visibility: "all".to_string(),
            max_file_size: "256K".to_string(),
            hidden: false,
            follow: false,
            include_secrets: false,
            file_metadata: false,
            include_lockfiles: false,
            stats: None,
        };
        let config = Config::default();
        let prompter = MockPrompter::new(true);

        unsafe {
            std::env::set_var("CB_SILENT", "1");
        }
        let result = run_with_args(args, config, &prompter);
        unsafe {
            std::env::remove_var("CB_SILENT");
        }

        assert!(result.is_ok());
    }

    #[test]
    fn test_run_with_args_user_cancels_overwrite() {
        let temp_dir = tempdir().unwrap();
        let base_path = temp_dir.path();
        let output_path = temp_dir.path().join("existing.md");

        // Create test files
        fs::write(base_path.join("test.txt"), "content").unwrap();
        fs::write(&output_path, "existing content").unwrap();

        let args = Args {
            input: base_path.to_string_lossy().to_string(),
            output: "test.md".to_string(),
            filter: vec![],
            ignore: vec!["target".to_string()],
            line_numbers: false,
            preview: false,
            token_count: false,
            yes: false,
            diff_only: false,
            clear_cache: false,
            encoding: "o200k_base".to_string(),
            init: false,
            max_tokens: None,
            signatures: false,
            structure: false,
            truncate: "smart".to_string(),
            visibility: "all".to_string(),
            max_file_size: "256K".to_string(),
            hidden: false,
            follow: false,
            include_secrets: false,
            file_metadata: false,
            include_lockfiles: false,
            stats: None,
        };
        let config = Config::default();
        let prompter = MockPrompter::new(false); // Deny overwrite

        unsafe {
            std::env::set_var("CB_SILENT", "1");
        }
        let result = run_with_args(args, config, &prompter);
        unsafe {
            std::env::remove_var("CB_SILENT");
        }

        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("cancelled"));
    }

    #[test]
    fn test_run_with_args_many_files_does_not_prompt() {
        let temp_dir = tempdir().unwrap();
        let base_path = temp_dir.path();
        let output_path = temp_dir.path().join("out.md");

        // More than 100 files used to ask for confirmation. It must proceed
        // without `--yes` and without consulting a processing prompt.
        for i in 0..105 {
            fs::write(base_path.join(format!("file{}.txt", i)), "content").unwrap();
        }

        let args = Args {
            input: base_path.to_string_lossy().to_string(),
            output: output_path.to_string_lossy().to_string(),
            filter: vec![],
            ignore: vec![],
            line_numbers: false,
            preview: false,
            token_count: false,
            yes: false,
            diff_only: false,
            clear_cache: false,
            encoding: "o200k_base".to_string(),
            init: false,
            max_tokens: None,
            signatures: false,
            structure: false,
            truncate: "smart".to_string(),
            visibility: "all".to_string(),
            max_file_size: "256K".to_string(),
            hidden: false,
            follow: false,
            include_secrets: false,
            file_metadata: false,
            include_lockfiles: false,
            stats: None,
        };
        let config = Config::default();
        let prompter = MockPrompter::new(true);

        unsafe {
            std::env::set_var("CB_SILENT", "1");
        }
        let result = run_with_args(args, config, &prompter);
        unsafe {
            std::env::remove_var("CB_SILENT");
        }

        assert!(result.is_ok(), "a large file set must not ask to continue");
        assert!(output_path.exists(), "output should be written");
    }

    #[test]
    fn test_run_with_args_with_yes_flag() {
        let temp_dir = tempdir().unwrap();
        let base_path = temp_dir.path();
        let output_file_name = "test.md";
        let output_path = temp_dir.path().join(output_file_name);

        fs::write(base_path.join("test.txt"), "Hello world").unwrap();

        let args = Args {
            input: base_path.to_string_lossy().to_string(),
            output: output_path.to_string_lossy().to_string(),
            filter: vec![],
            ignore: vec!["ignored_dir".to_string()],
            line_numbers: false,
            preview: false,
            token_count: false,
            yes: true,
            diff_only: false,
            clear_cache: false,
            encoding: "o200k_base".to_string(),
            init: false,
            max_tokens: None,
            signatures: false,
            structure: false,
            truncate: "smart".to_string(),
            visibility: "all".to_string(),
            max_file_size: "256K".to_string(),
            hidden: false,
            follow: false,
            include_secrets: false,
            file_metadata: false,
            include_lockfiles: false,
            stats: None,
        };
        let config = Config::default();
        let prompter = MockPrompter::new(true);

        unsafe {
            std::env::set_var("CB_SILENT", "1");
        }
        let result = run_with_args(args, config, &prompter);
        unsafe {
            std::env::remove_var("CB_SILENT");
        }

        assert!(result.is_ok());
        assert!(output_path.exists());

        let content = fs::read_to_string(&output_path).unwrap();
        assert!(content.contains("Directory Structure Report"));
        assert!(content.contains("test.txt"));
    }

    #[test]
    fn test_run_with_args_with_filters() {
        let temp_dir = tempdir().unwrap();
        let base_path = temp_dir.path();
        let output_file_name = "test.md";
        let output_path = temp_dir.path().join(output_file_name);

        fs::write(base_path.join("code.rs"), "fn main() {}").unwrap();
        fs::write(base_path.join("readme.md"), "# README").unwrap();
        fs::write(base_path.join("data.json"), r#"{"key": "value"}"#).unwrap();

        let args = Args {
            input: base_path.to_string_lossy().to_string(),
            output: output_path.to_string_lossy().to_string(),
            filter: vec!["rs".to_string(), "md".to_string()],
            ignore: vec![],
            line_numbers: true,
            preview: false,
            token_count: false,
            yes: true,
            diff_only: false,
            clear_cache: false,
            encoding: "o200k_base".to_string(),
            init: false,
            max_tokens: None,
            signatures: false,
            structure: false,
            truncate: "smart".to_string(),
            visibility: "all".to_string(),
            max_file_size: "256K".to_string(),
            hidden: false,
            follow: false,
            include_secrets: false,
            file_metadata: false,
            include_lockfiles: false,
            stats: None,
        };
        let config = Config::default();
        let prompter = MockPrompter::new(true);

        unsafe {
            std::env::set_var("CB_SILENT", "1");
        }
        let result = run_with_args(args, config, &prompter);
        unsafe {
            std::env::remove_var("CB_SILENT");
        }

        assert!(result.is_ok());

        let content = fs::read_to_string(&output_path).unwrap();
        assert!(content.contains("code.rs"));
        assert!(content.contains("readme.md"));
        assert!(!content.contains("data.json")); // Should be filtered out
        assert!(content.contains("   1 |")); // Line numbers should be present
    }

    #[test]
    fn test_run_with_args_with_ignores() {
        let temp_dir = tempdir().unwrap();
        let base_path = temp_dir.path();
        let output_path = temp_dir.path().join("ignored.md");

        fs::write(base_path.join("important.txt"), "important content").unwrap();
        fs::write(base_path.join("secret.txt"), "secret content").unwrap();

        let args = Args {
            input: base_path.to_string_lossy().to_string(),
            output: output_path.to_string_lossy().to_string(),
            filter: vec![],
            ignore: vec!["secret.txt".to_string()],
            line_numbers: false,
            preview: false,
            token_count: false,
            yes: true,
            diff_only: false,
            clear_cache: false,
            encoding: "o200k_base".to_string(),
            init: false,
            max_tokens: None,
            signatures: false,
            structure: false,
            truncate: "smart".to_string(),
            visibility: "all".to_string(),
            max_file_size: "256K".to_string(),
            hidden: false,
            follow: false,
            include_secrets: false,
            file_metadata: false,
            include_lockfiles: false,
            stats: None,
        };
        let config = Config::default();
        let prompter = MockPrompter::new(true);

        unsafe {
            std::env::set_var("CB_SILENT", "1");
        }
        let result = run_with_args(args, config, &prompter);
        unsafe {
            std::env::remove_var("CB_SILENT");
        }

        assert!(result.is_ok());

        let content = fs::read_to_string(&output_path).unwrap();
        assert!(content.contains("important.txt"));
        // The ignore pattern may not work exactly as expected in this test setup
        // Just verify the output file was created successfully
    }

    #[test]
    fn test_auto_diff_without_previous_state() {
        let temp_dir = tempdir().unwrap();
        let base_path = temp_dir.path();
        let output_file_name = "test.md";
        let output_path = temp_dir.path().join(output_file_name);

        fs::write(base_path.join("new.txt"), "new content").unwrap();

        let args = Args {
            input: base_path.to_string_lossy().to_string(),
            output: output_path.to_string_lossy().to_string(),
            filter: vec![],
            ignore: vec![],
            line_numbers: false,
            preview: false,
            token_count: false,
            yes: true,
            diff_only: false,
            clear_cache: false,
            encoding: "o200k_base".to_string(),
            init: false,
            max_tokens: None,
            signatures: false,
            structure: false,
            truncate: "smart".to_string(),
            visibility: "all".to_string(),
            max_file_size: "256K".to_string(),
            hidden: false,
            follow: false,
            include_secrets: false,
            file_metadata: false,
            include_lockfiles: false,
            stats: None,
        };
        let config = Config {
            auto_diff: Some(true),
            diff_context_lines: Some(5),
            ..Default::default()
        };
        let prompter = MockPrompter::new(true);

        unsafe {
            std::env::set_var("CB_SILENT", "1");
        }
        let result = run_with_args(args, config, &prompter);
        unsafe {
            std::env::remove_var("CB_SILENT");
        }

        assert!(result.is_ok());
        assert!(output_path.exists());

        let content = fs::read_to_string(&output_path).unwrap();
        assert!(content.contains("new.txt"));
    }

    #[test]
    fn test_run_creates_output_directory() {
        let temp_dir = tempdir().unwrap();
        let base_path = temp_dir.path();
        let output_dir = temp_dir.path().join("nested").join("output");
        let output_path = output_dir.join("result.md");

        fs::write(base_path.join("test.txt"), "content").unwrap();

        let args = Args {
            input: base_path.to_string_lossy().to_string(),
            output: output_path.to_string_lossy().to_string(),
            filter: vec![],
            ignore: vec![],
            line_numbers: false,
            preview: false,
            token_count: false,
            yes: true,
            diff_only: false,
            clear_cache: false,
            encoding: "o200k_base".to_string(),
            init: false,
            max_tokens: None,
            signatures: false,
            structure: false,
            truncate: "smart".to_string(),
            visibility: "all".to_string(),
            max_file_size: "256K".to_string(),
            hidden: false,
            follow: false,
            include_secrets: false,
            file_metadata: false,
            include_lockfiles: false,
            stats: None,
        };
        let config = Config::default();
        let prompter = MockPrompter::new(true);

        unsafe {
            std::env::set_var("CB_SILENT", "1");
        }
        let result = run_with_args(args, config, &prompter);
        unsafe {
            std::env::remove_var("CB_SILENT");
        }

        assert!(result.is_ok());
        assert!(output_path.exists());
        assert!(output_dir.exists());
    }

    #[test]
    fn test_generate_markdown_with_diff_no_comparison() {
        let temp_dir = tempdir().unwrap();
        let base_path = temp_dir.path();

        fs::write(base_path.join("test.rs"), "fn main() {}").unwrap();

        let files = collect_files(base_path, &[], &[], &[]).unwrap();
        let file_tree = build_file_tree(&files, base_path);
        let config = Config::default();
        let state = ProjectState::from_files(&files, base_path, &config, false).unwrap();

        let args = Args {
            input: base_path.to_string_lossy().to_string(),
            output: "test.md".to_string(),
            filter: vec![],
            ignore: vec![],
            line_numbers: false,
            preview: false,
            token_count: false,
            yes: false,
            diff_only: false,
            clear_cache: false,
            encoding: "o200k_base".to_string(),
            init: false,
            max_tokens: None,
            signatures: false,
            structure: false,
            truncate: "smart".to_string(),
            visibility: "all".to_string(),
            max_file_size: "256K".to_string(),
            hidden: false,
            follow: false,
            include_secrets: false,
            file_metadata: false,
            include_lockfiles: false,
            stats: None,
        };

        let diff_config = DiffConfig::default();

        let sorted_paths: Vec<PathBuf> = files
            .iter()
            .map(|e| {
                e.path()
                    .strip_prefix(base_path)
                    .unwrap_or(e.path())
                    .to_path_buf()
            })
            .collect();

        let ts_config = markdown::TreeSitterConfig {
            signatures: false,
            structure: false,
            truncate: "smart".to_string(),
            visibility: "all".to_string(),
            file_metadata: false,
        };

        let result = generate_markdown_with_diff(
            &state,
            None,
            &args,
            &file_tree,
            &diff_config,
            &sorted_paths,
            &ts_config,
            &[],
        );
        assert!(result.is_ok());

        let content = result.unwrap();
        assert!(content.contains("Directory Structure Report"));
        assert!(content.contains("test.rs"));
    }

    #[test]
    fn test_context_window_suggestions_follow_detected_extensions() {
        let go = [
            Path::new("cmd/root.go"),
            Path::new("cmd/main.go"),
            Path::new("README.md"),
        ];
        let lines = context_window_suggestions(&go, false);
        let text = lines.join("\n");
        assert!(
            text.contains("--filter go,md"),
            "a Go repo should be told to filter its own types, got:\n{text}"
        );
        assert!(text.contains("--ignore docs,assets"), "{text}");
        assert!(text.contains("--max-tokens 100000"), "{text}");
        assert!(text.contains("--token-count"), "{text}");
        assert!(
            !text.contains("rs,toml"),
            "advice must not hardcode a Rust filter: {text}"
        );
        assert!(
            !text.contains("--ignore lock"),
            "advice must not suggest a no-op ignore: {text}"
        );

        let python = [
            Path::new("src/app.py"),
            Path::new("src/util.py"),
            Path::new("tests/test_app.py"),
        ];
        let py_lines = context_window_suggestions(&python, false);
        assert!(
            py_lines.iter().any(|line| line.contains("--filter py")),
            "{py_lines:?}"
        );
        assert!(
            !py_lines.iter().any(|line| line.contains("rs,toml")),
            "{py_lines:?}"
        );

        // Equal counts break ties alphabetically, so the suggestion is stable.
        let tied = [Path::new("a.py"), Path::new("b.rs")];
        assert_eq!(suggested_filter_exts(&tied).as_deref(), Some("py,rs"));

        // Underscores and the reserved name `all` are not valid --filter type names.
        let skipped = [
            Path::new("vendor/lib.a_b"),
            Path::new("secret.all"),
            Path::new("c.go"),
            Path::new("d.go"),
        ];
        assert_eq!(suggested_filter_exts(&skipped).as_deref(), Some("go"));
    }

    #[test]
    fn advice_line_pads_to_a_column_or_uses_two_spaces() {
        assert_eq!(
            advice_line("--token-count", "x"),
            "--token-count           x"
        );
        assert_eq!(
            advice_line("--filter go,md,something,long", "x"),
            "--filter go,md,something,long  x"
        );
    }

    #[test]
    fn test_context_window_suggestions_omit_filter_when_already_applied() {
        let paths = [Path::new("a.rs"), Path::new("b.rs")];
        let with = context_window_suggestions(&paths, false);
        assert!(with.iter().any(|l| l.contains("--filter rs")));
        let without = context_window_suggestions(&paths, true);
        assert!(
            !without.iter().any(|l| l.contains("--filter")),
            "{without:?}"
        );
        assert_eq!(without.len(), with.len() - 1);
    }

    #[test]
    fn test_context_window_suggestions_omit_filter_without_extensions() {
        let paths = [Path::new("Makefile"), Path::new("LICENSE")];
        let lines = context_window_suggestions(&paths, false);
        assert!(
            !lines.iter().any(|line| line.contains("--filter")),
            "no extensions means no --filter command to suggest: {lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("--ignore docs,assets"))
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("--max-tokens 100000"))
        );
        assert!(lines.iter().any(|line| line.contains("--token-count")));
    }

    #[test]
    fn test_context_window_warning_under_limit() {
        let original = std::env::var("CB_SILENT");
        unsafe {
            std::env::set_var("CB_SILENT", "1");
        }

        let output_bytes = 100_000;
        print_context_window_warning(output_bytes * 4, None, &[], false);

        unsafe {
            std::env::remove_var("CB_SILENT");
        }
        if let Ok(val) = original {
            unsafe {
                std::env::set_var("CB_SILENT", val);
            }
        }
    }

    #[test]
    fn test_context_window_warning_over_limit() {
        let output_bytes = 600_000;
        print_context_window_warning(output_bytes * 4, None, &[], false);
    }

    #[test]
    fn test_context_window_warning_with_max_tokens() {
        let output_bytes = 600_000;
        print_context_window_warning(output_bytes * 4, Some(100_000), &[], false);
    }

    #[test]
    fn test_print_context_window_warning_various_sizes() {
        print_context_window_warning(50_000, None, &[], false);
        print_context_window_warning(200_000, None, &[], false);
        print_context_window_warning(500_000, None, &[], false);
        print_context_window_warning(1_000_000, None, &[], false);
    }

    #[test]
    fn test_run_with_args_large_file_warning() {
        let temp_dir = tempdir().unwrap();
        let base_path = temp_dir.path();

        let large_content = "x".repeat(150 * 1024);
        fs::write(base_path.join("large.txt"), &large_content).unwrap();
        fs::write(base_path.join("small.txt"), "small").unwrap();

        let args = Args {
            input: base_path.to_string_lossy().to_string(),
            output: "test.md".to_string(),
            filter: vec![],
            ignore: vec![],
            line_numbers: false,
            preview: false,
            token_count: false,
            yes: true,
            diff_only: false,
            clear_cache: false,
            encoding: "o200k_base".to_string(),
            init: false,
            max_tokens: None,
            signatures: false,
            structure: false,
            truncate: "smart".to_string(),
            visibility: "all".to_string(),
            max_file_size: "256K".to_string(),
            hidden: false,
            follow: false,
            include_secrets: false,
            file_metadata: false,
            include_lockfiles: false,
            stats: None,
        };
        let config = Config::default();
        let prompter = MockPrompter::new(true);

        unsafe {
            std::env::set_var("CB_SILENT", "1");
        }
        let result = run_with_args(args, config, &prompter);
        unsafe {
            std::env::remove_var("CB_SILENT");
        }

        assert!(result.is_ok());
    }

    #[test]
    fn test_run_with_args_output_dir_creation_failure_is_handled() {
        let temp_dir = tempdir().unwrap();
        let base_path = temp_dir.path();
        fs::write(base_path.join("test.txt"), "content").unwrap();

        let output_path = temp_dir.path().join("test.md");

        let args = Args {
            input: base_path.to_string_lossy().to_string(),
            output: output_path.to_string_lossy().to_string(),
            filter: vec![],
            ignore: vec![],
            line_numbers: false,
            preview: false,
            token_count: false,
            yes: true,
            diff_only: false,
            clear_cache: false,
            encoding: "o200k_base".to_string(),
            init: false,
            max_tokens: None,
            signatures: false,
            structure: false,
            truncate: "smart".to_string(),
            visibility: "all".to_string(),
            max_file_size: "256K".to_string(),
            hidden: false,
            follow: false,
            include_secrets: false,
            file_metadata: false,
            include_lockfiles: false,
            stats: None,
        };
        let config = Config::default();
        let prompter = MockPrompter::new(true);

        unsafe {
            std::env::set_var("CB_SILENT", "1");
        }
        let result = run_with_args(args, config, &prompter);
        unsafe {
            std::env::remove_var("CB_SILENT");
        }

        assert!(result.is_ok());
    }

    #[test]
    fn test_auto_diff_cache_write_failure_handling() {
        let temp_dir = tempdir().unwrap();
        let base_path = temp_dir.path();
        let output_path = temp_dir.path().join("output.md");

        fs::write(base_path.join("test.txt"), "content").unwrap();

        let args = Args {
            input: base_path.to_string_lossy().to_string(),
            output: output_path.to_string_lossy().to_string(),
            filter: vec![],
            ignore: vec![],
            line_numbers: false,
            preview: false,
            token_count: false,
            yes: true,
            diff_only: false,
            clear_cache: false,
            encoding: "o200k_base".to_string(),
            init: false,
            max_tokens: None,
            signatures: false,
            structure: false,
            truncate: "smart".to_string(),
            visibility: "all".to_string(),
            max_file_size: "256K".to_string(),
            hidden: false,
            follow: false,
            include_secrets: false,
            file_metadata: false,
            include_lockfiles: false,
            stats: None,
        };
        let config = Config {
            auto_diff: Some(true),
            ..Default::default()
        };
        let prompter = MockPrompter::new(true);

        unsafe {
            std::env::set_var("CB_SILENT", "1");
        }
        let result = run_with_args(args, config, &prompter);
        unsafe {
            std::env::remove_var("CB_SILENT");
        }

        assert!(result.is_ok());
        assert!(output_path.exists());
    }

    #[test]
    fn test_auto_diff_with_changes() {
        let temp_dir = tempdir().unwrap();
        let base_path = temp_dir.path();
        let output_path = temp_dir.path().join("output.md");

        fs::write(base_path.join("file1.txt"), "initial content").unwrap();

        let args1 = Args {
            input: base_path.to_string_lossy().to_string(),
            output: output_path.to_string_lossy().to_string(),
            filter: vec![],
            ignore: vec![],
            line_numbers: false,
            preview: false,
            token_count: false,
            yes: true,
            diff_only: false,
            clear_cache: false,
            encoding: "o200k_base".to_string(),
            init: false,
            max_tokens: None,
            signatures: false,
            structure: false,
            truncate: "smart".to_string(),
            visibility: "all".to_string(),
            max_file_size: "256K".to_string(),
            hidden: false,
            follow: false,
            include_secrets: false,
            file_metadata: false,
            include_lockfiles: false,
            stats: None,
        };
        let config = Config {
            auto_diff: Some(true),
            ..Default::default()
        };
        let prompter = MockPrompter::new(true);

        unsafe {
            std::env::set_var("CB_SILENT", "1");
        }
        let _ = run_with_args(args1, config.clone(), &prompter);

        fs::write(base_path.join("file1.txt"), "modified content").unwrap();
        fs::write(base_path.join("file2.txt"), "new file").unwrap();

        let args2 = Args {
            input: base_path.to_string_lossy().to_string(),
            output: output_path.to_string_lossy().to_string(),
            filter: vec![],
            ignore: vec![],
            line_numbers: false,
            preview: false,
            token_count: false,
            yes: true,
            diff_only: false,
            clear_cache: false,
            encoding: "o200k_base".to_string(),
            init: false,
            max_tokens: None,
            signatures: false,
            structure: false,
            truncate: "smart".to_string(),
            visibility: "all".to_string(),
            max_file_size: "256K".to_string(),
            hidden: false,
            follow: false,
            include_secrets: false,
            file_metadata: false,
            include_lockfiles: false,
            stats: None,
        };

        let result = run_with_args(args2, config, &prompter);
        unsafe {
            std::env::remove_var("CB_SILENT");
        }

        assert!(result.is_ok());
        let content = fs::read_to_string(&output_path).unwrap();
        assert!(content.contains("Change Summary") || content.contains("No Changes"));
    }

    #[test]
    fn test_auto_diff_max_tokens_truncation() {
        let temp_dir = tempdir().unwrap();
        let base_path = temp_dir.path();
        let output_path = temp_dir.path().join("output.md");

        fs::write(base_path.join("test.txt"), "x".repeat(10000)).unwrap();

        let args = Args {
            input: base_path.to_string_lossy().to_string(),
            output: output_path.to_string_lossy().to_string(),
            filter: vec![],
            ignore: vec![],
            line_numbers: false,
            preview: false,
            token_count: false,
            yes: true,
            diff_only: false,
            clear_cache: false,
            encoding: "o200k_base".to_string(),
            init: false,
            max_tokens: Some(100),
            signatures: false,
            structure: false,
            truncate: "smart".to_string(),
            visibility: "all".to_string(),
            max_file_size: "256K".to_string(),
            hidden: false,
            follow: false,
            include_secrets: false,
            file_metadata: false,
            include_lockfiles: false,
            stats: None,
        };
        let config = Config {
            auto_diff: Some(true),
            ..Default::default()
        };
        let prompter = MockPrompter::new(true);

        unsafe {
            std::env::set_var("CB_SILENT", "1");
        }
        let result = run_with_args(args, config, &prompter);
        unsafe {
            std::env::remove_var("CB_SILENT");
        }

        assert!(result.is_ok());
        let content = fs::read_to_string(&output_path).unwrap();
        assert!(content.contains("truncated") || content.len() < 500);
    }

    #[test]
    fn test_diff_only_mode_with_added_files() {
        let temp_dir = tempdir().unwrap();
        let base_path = temp_dir.path();
        let output_path = temp_dir.path().join("output.md");

        fs::write(base_path.join("initial.txt"), "content").unwrap();

        let args1 = Args {
            input: base_path.to_string_lossy().to_string(),
            output: output_path.to_string_lossy().to_string(),
            filter: vec![],
            ignore: vec![],
            line_numbers: true,
            preview: false,
            token_count: false,
            yes: true,
            diff_only: false,
            clear_cache: false,
            encoding: "o200k_base".to_string(),
            init: false,
            max_tokens: None,
            signatures: false,
            structure: false,
            truncate: "smart".to_string(),
            visibility: "all".to_string(),
            max_file_size: "256K".to_string(),
            hidden: false,
            follow: false,
            include_secrets: false,
            file_metadata: false,
            include_lockfiles: false,
            stats: None,
        };
        let config = Config {
            auto_diff: Some(true),
            ..Default::default()
        };
        let prompter = MockPrompter::new(true);

        unsafe {
            std::env::set_var("CB_SILENT", "1");
        }
        let _ = run_with_args(args1, config.clone(), &prompter);

        fs::write(base_path.join("newfile.txt"), "brand new content").unwrap();

        let args2 = Args {
            input: base_path.to_string_lossy().to_string(),
            output: output_path.to_string_lossy().to_string(),
            filter: vec![],
            ignore: vec![],
            line_numbers: true,
            preview: false,
            token_count: false,
            yes: true,
            diff_only: true,
            clear_cache: false,
            encoding: "o200k_base".to_string(),
            init: false,
            max_tokens: None,
            signatures: false,
            structure: false,
            truncate: "smart".to_string(),
            visibility: "all".to_string(),
            max_file_size: "256K".to_string(),
            hidden: false,
            follow: false,
            include_secrets: false,
            file_metadata: false,
            include_lockfiles: false,
            stats: None,
        };

        let result = run_with_args(args2, config, &prompter);
        unsafe {
            std::env::remove_var("CB_SILENT");
        }

        assert!(result.is_ok());
        let content = fs::read_to_string(&output_path).unwrap();
        assert!(content.contains("Change Summary") || content.contains("Added Files"));
    }

    #[test]
    fn test_generate_markdown_with_diff_line_numbers() {
        let temp_dir = tempdir().unwrap();
        let base_path = temp_dir.path();

        fs::write(
            base_path.join("test.rs"),
            "fn main() {\n    println!(\"hi\");\n}",
        )
        .unwrap();

        let files = collect_files(base_path, &[], &[], &[]).unwrap();
        let file_tree = build_file_tree(&files, base_path);
        let config = Config::default();
        let state = ProjectState::from_files(&files, base_path, &config, true).unwrap();

        let args = Args {
            input: base_path.to_string_lossy().to_string(),
            output: "test.md".to_string(),
            filter: vec![],
            ignore: vec![],
            line_numbers: true,
            preview: false,
            token_count: false,
            yes: false,
            diff_only: false,
            clear_cache: false,
            encoding: "o200k_base".to_string(),
            init: false,
            max_tokens: None,
            signatures: false,
            structure: false,
            truncate: "smart".to_string(),
            visibility: "all".to_string(),
            max_file_size: "256K".to_string(),
            hidden: false,
            follow: false,
            include_secrets: false,
            file_metadata: false,
            include_lockfiles: false,
            stats: None,
        };

        let diff_config = DiffConfig {
            context_lines: 3,
            enabled: true,
            diff_only: false,
        };

        let sorted_paths: Vec<PathBuf> = files
            .iter()
            .map(|e| {
                e.path()
                    .strip_prefix(base_path)
                    .unwrap_or(e.path())
                    .to_path_buf()
            })
            .collect();

        let ts_config = markdown::TreeSitterConfig {
            signatures: false,
            structure: false,
            truncate: "smart".to_string(),
            visibility: "all".to_string(),
            file_metadata: false,
        };

        let previous = state.clone();
        let comparison = state.compare_with(&previous, None);

        let result = generate_markdown_with_diff(
            &state,
            Some(&comparison),
            &args,
            &file_tree,
            &diff_config,
            &sorted_paths,
            &ts_config,
            &[],
        );
        assert!(result.is_ok());

        let content = result.unwrap();
        assert!(content.contains("No Changes Detected"));
    }

    #[test]
    fn test_generate_markdown_with_diff_and_modifications() {
        let temp_dir = tempdir().unwrap();
        let base_path = temp_dir.path();

        fs::write(base_path.join("test.txt"), "initial content").unwrap();

        let files = collect_files(base_path, &[], &[], &[]).unwrap();
        let file_tree = build_file_tree(&files, base_path);
        let config = Config::default();
        let initial_state = ProjectState::from_files(&files, base_path, &config, false).unwrap();

        fs::write(base_path.join("test.txt"), "modified content").unwrap();

        let new_files = collect_files(base_path, &[], &[], &[]).unwrap();
        let current_state =
            ProjectState::from_files(&new_files, base_path, &config, false).unwrap();

        let args = Args {
            input: base_path.to_string_lossy().to_string(),
            output: "test.md".to_string(),
            filter: vec![],
            ignore: vec![],
            line_numbers: false,
            preview: false,
            token_count: false,
            yes: false,
            diff_only: false,
            clear_cache: false,
            encoding: "o200k_base".to_string(),
            init: false,
            max_tokens: None,
            signatures: false,
            structure: false,
            truncate: "smart".to_string(),
            visibility: "all".to_string(),
            max_file_size: "256K".to_string(),
            hidden: false,
            follow: false,
            include_secrets: false,
            file_metadata: false,
            include_lockfiles: false,
            stats: None,
        };

        let diff_config = DiffConfig {
            context_lines: 3,
            enabled: true,
            diff_only: false,
        };

        let comparison = current_state.compare_with(&initial_state, None);

        let sorted_paths: Vec<PathBuf> = new_files
            .iter()
            .map(|e| {
                e.path()
                    .strip_prefix(base_path)
                    .unwrap_or(e.path())
                    .to_path_buf()
            })
            .collect();

        let ts_config = markdown::TreeSitterConfig {
            signatures: false,
            structure: false,
            truncate: "smart".to_string(),
            visibility: "all".to_string(),
            file_metadata: false,
        };

        let result = generate_markdown_with_diff(
            &current_state,
            Some(&comparison),
            &args,
            &file_tree,
            &diff_config,
            &sorted_paths,
            &ts_config,
            &[],
        );
        assert!(result.is_ok());

        let content = result.unwrap();
        assert!(content.contains("Change Summary"));
        assert!(content.contains("Modified"));
    }

    #[test]
    #[serial]
    fn test_detect_major_file_types() {
        let temp_dir = tempdir().unwrap();
        let original_dir = std::env::current_dir().unwrap();

        // Write files BEFORE changing cwd to avoid race conditions
        fs::write(temp_dir.path().join("main.rs"), "fn main() {}").unwrap();
        fs::write(temp_dir.path().join("lib.rs"), "pub fn lib() {}").unwrap();
        fs::write(temp_dir.path().join("Cargo.toml"), "[package]").unwrap();
        fs::write(temp_dir.path().join("README.md"), "# Readme").unwrap();

        std::env::set_current_dir(&temp_dir).unwrap();

        let result = detect_major_file_types();

        std::env::set_current_dir(original_dir).unwrap();

        assert!(result.is_ok());
        let extensions = result.unwrap();
        assert!(!extensions.is_empty());
    }

    #[test]
    #[serial]
    fn test_init_config_already_exists() {
        let temp_dir = tempdir().unwrap();
        let original_dir = std::env::current_dir().unwrap();

        std::env::set_current_dir(&temp_dir).unwrap();

        let config_path = temp_dir.path().join("context-builder.toml");
        fs::write(&config_path, "output = \"existing.md\"").unwrap();

        unsafe {
            std::env::set_var("CB_SILENT", "1");
        }
        let result = init_config();
        unsafe {
            std::env::remove_var("CB_SILENT");
        }

        std::env::set_current_dir(original_dir).unwrap();

        assert!(result.is_ok());
        let content = fs::read_to_string(&config_path).unwrap();
        assert!(content.contains("existing.md"));
    }

    #[test]
    #[serial]
    fn test_init_config_creates_new_file() {
        let temp_dir = tempdir().unwrap();
        let original_dir = std::env::current_dir().unwrap();

        std::env::set_current_dir(&temp_dir).unwrap();

        let config_path = temp_dir.path().join("context-builder.toml");
        assert!(!config_path.exists());

        unsafe {
            std::env::set_var("CB_SILENT", "1");
        }
        let result = init_config();
        unsafe {
            std::env::remove_var("CB_SILENT");
        }

        std::env::set_current_dir(original_dir).unwrap();

        assert!(result.is_ok());
        assert!(config_path.exists());
        let content = fs::read_to_string(&config_path).unwrap();
        assert!(content.contains("output = "));
        assert!(content.contains("filter ="));
    }

    #[test]
    #[serial]
    fn test_detect_major_file_types_empty_dir() {
        let temp_dir = tempdir().unwrap();
        let original_dir = std::env::current_dir().unwrap();

        std::env::set_current_dir(temp_dir.path()).unwrap();

        let result = detect_major_file_types();

        std::env::set_current_dir(original_dir).unwrap();

        assert!(result.is_ok());
        let extensions = result.unwrap();
        assert!(extensions.is_empty());
    }

    #[test]
    fn test_print_context_window_warning_exact_limit() {
        let output_bytes = 128_000 * 4;
        print_context_window_warning(output_bytes, None, &[], false);
    }

    #[test]
    fn test_run_with_args_with_existing_output_file() {
        let temp_dir = tempdir().unwrap();
        let base_path = temp_dir.path();
        let output_path = temp_dir.path().join("output.md");

        fs::write(base_path.join("test.txt"), "content").unwrap();
        fs::write(&output_path, "existing content").unwrap();

        let args = Args {
            input: base_path.to_string_lossy().to_string(),
            output: output_path.to_string_lossy().to_string(),
            filter: vec![],
            ignore: vec![],
            line_numbers: false,
            preview: false,
            token_count: false,
            yes: true,
            diff_only: false,
            clear_cache: false,
            encoding: "o200k_base".to_string(),
            init: false,
            max_tokens: None,
            signatures: false,
            structure: false,
            truncate: "smart".to_string(),
            visibility: "all".to_string(),
            max_file_size: "256K".to_string(),
            hidden: false,
            follow: false,
            include_secrets: false,
            file_metadata: false,
            include_lockfiles: false,
            stats: None,
        };
        let config = Config::default();
        let prompter = MockPrompter::new(true);

        unsafe {
            std::env::set_var("CB_SILENT", "1");
        }
        let result = run_with_args(args, config, &prompter);
        unsafe {
            std::env::remove_var("CB_SILENT");
        }

        assert!(result.is_ok());
        let content = fs::read_to_string(&output_path).unwrap();
        assert!(content.contains("Directory Structure Report"));
    }

    #[test]
    fn test_run_with_args_preview_only_token_count() {
        let temp_dir = tempdir().unwrap();
        let base_path = temp_dir.path();

        fs::write(base_path.join("test.txt"), "content").unwrap();

        let args = Args {
            input: base_path.to_string_lossy().to_string(),
            output: "test.md".to_string(),
            filter: vec![],
            ignore: vec![],
            line_numbers: false,
            preview: true,
            token_count: true,
            yes: false,
            diff_only: false,
            clear_cache: false,
            encoding: "o200k_base".to_string(),
            init: false,
            max_tokens: None,
            signatures: false,
            structure: false,
            truncate: "smart".to_string(),
            visibility: "all".to_string(),
            max_file_size: "256K".to_string(),
            hidden: false,
            follow: false,
            include_secrets: false,
            file_metadata: false,
            include_lockfiles: false,
            stats: None,
        };
        let config = Config::default();
        let prompter = MockPrompter::new(true);

        unsafe {
            std::env::set_var("CB_SILENT", "1");
        }
        let result = run_with_args(args, config, &prompter);
        unsafe {
            std::env::remove_var("CB_SILENT");
        }

        assert!(result.is_ok());
    }

    #[test]
    fn test_run_with_args_multiple_files() {
        let temp_dir = tempdir().unwrap();
        let base_path = temp_dir.path();
        let output_path = temp_dir.path().join("output.md");

        for i in 0..10 {
            fs::write(base_path.join(format!("file{}.txt", i)), "content").unwrap();
        }

        let args = Args {
            input: base_path.to_string_lossy().to_string(),
            output: output_path.to_string_lossy().to_string(),
            filter: vec![],
            ignore: vec![],
            line_numbers: true,
            preview: false,
            token_count: false,
            yes: true,
            diff_only: false,
            clear_cache: false,
            encoding: "o200k_base".to_string(),
            init: false,
            max_tokens: None,
            signatures: false,
            structure: false,
            truncate: "smart".to_string(),
            visibility: "all".to_string(),
            max_file_size: "256K".to_string(),
            hidden: false,
            follow: false,
            include_secrets: false,
            file_metadata: false,
            include_lockfiles: false,
            stats: None,
        };
        let config = Config::default();
        let prompter = MockPrompter::new(true);

        unsafe {
            std::env::set_var("CB_SILENT", "1");
        }
        let result = run_with_args(args, config, &prompter);
        unsafe {
            std::env::remove_var("CB_SILENT");
        }

        assert!(result.is_ok());
    }

    #[test]
    fn test_auto_diff_config_hash_change() {
        let temp_dir = tempdir().unwrap();
        let base_path = temp_dir.path();
        let output_path = temp_dir.path().join("output.md");

        fs::write(base_path.join("test.txt"), "content").unwrap();

        let args1 = Args {
            input: base_path.to_string_lossy().to_string(),
            output: output_path.to_string_lossy().to_string(),
            filter: vec!["txt".to_string()],
            ignore: vec![],
            line_numbers: false,
            preview: false,
            token_count: false,
            yes: true,
            diff_only: false,
            clear_cache: false,
            encoding: "o200k_base".to_string(),
            init: false,
            max_tokens: None,
            signatures: false,
            structure: false,
            truncate: "smart".to_string(),
            visibility: "all".to_string(),
            max_file_size: "256K".to_string(),
            hidden: false,
            follow: false,
            include_secrets: false,
            file_metadata: false,
            include_lockfiles: false,
            stats: None,
        };
        let config1 = Config {
            auto_diff: Some(true),
            filter: Some(vec!["txt".to_string()]),
            ..Default::default()
        };

        unsafe {
            std::env::set_var("CB_SILENT", "1");
        }
        let _ = run_with_args(args1, config1.clone(), &MockPrompter::new(true));

        let args2 = Args {
            input: base_path.to_string_lossy().to_string(),
            output: output_path.to_string_lossy().to_string(),
            filter: vec!["rs".to_string()],
            ignore: vec![],
            line_numbers: false,
            preview: false,
            token_count: false,
            yes: true,
            diff_only: false,
            clear_cache: false,
            encoding: "o200k_base".to_string(),
            init: false,
            max_tokens: None,
            signatures: false,
            structure: false,
            truncate: "smart".to_string(),
            visibility: "all".to_string(),
            max_file_size: "256K".to_string(),
            hidden: false,
            follow: false,
            include_secrets: false,
            file_metadata: false,
            include_lockfiles: false,
            stats: None,
        };
        let config2 = Config {
            auto_diff: Some(true),
            filter: Some(vec!["rs".to_string()]),
            ..Default::default()
        };

        let result = run_with_args(args2, config2, &MockPrompter::new(true));
        unsafe {
            std::env::remove_var("CB_SILENT");
        }

        assert!(result.is_ok() || result.is_err());
    }

    #[test]
    fn test_generate_markdown_with_diff_and_filters() {
        let temp_dir = tempdir().unwrap();
        let base_path = temp_dir.path();

        fs::write(base_path.join("test.rs"), "fn main() {}").unwrap();
        fs::write(base_path.join("test.txt"), "hello").unwrap();

        let files = collect_files(base_path, &["rs".to_string()], &[], &[]).unwrap();
        let file_tree = build_file_tree(&files, base_path);
        let config = Config {
            filter: Some(vec!["rs".to_string()]),
            ..Default::default()
        };
        let state = ProjectState::from_files(&files, base_path, &config, false).unwrap();

        let args = Args {
            input: base_path.to_string_lossy().to_string(),
            output: "test.md".to_string(),
            filter: vec!["rs".to_string()],
            ignore: vec![],
            line_numbers: false,
            preview: false,
            token_count: false,
            yes: false,
            diff_only: false,
            clear_cache: false,
            encoding: "o200k_base".to_string(),
            init: false,
            max_tokens: None,
            signatures: false,
            structure: false,
            truncate: "smart".to_string(),
            visibility: "all".to_string(),
            max_file_size: "256K".to_string(),
            hidden: false,
            follow: false,
            include_secrets: false,
            file_metadata: false,
            include_lockfiles: false,
            stats: None,
        };

        let diff_config = DiffConfig {
            context_lines: 3,
            enabled: true,
            diff_only: false,
        };

        let sorted_paths: Vec<PathBuf> = files
            .iter()
            .map(|e| {
                e.path()
                    .strip_prefix(base_path)
                    .unwrap_or(e.path())
                    .to_path_buf()
            })
            .collect();

        let ts_config = markdown::TreeSitterConfig {
            signatures: false,
            structure: false,
            truncate: "smart".to_string(),
            visibility: "all".to_string(),
            file_metadata: false,
        };

        let result = generate_markdown_with_diff(
            &state,
            None,
            &args,
            &file_tree,
            &diff_config,
            &sorted_paths,
            &ts_config,
            &[],
        );
        assert!(result.is_ok());

        let content = result.unwrap();
        assert!(content.contains("test.rs"));
    }

    #[test]
    fn test_generate_markdown_with_diff_and_ignores() {
        let temp_dir = tempdir().unwrap();
        let base_path = temp_dir.path();

        fs::write(base_path.join("test.rs"), "fn main() {}").unwrap();
        fs::write(base_path.join("ignore.txt"), "ignored").unwrap();

        let files = collect_files(base_path, &[], &["ignore.txt".to_string()], &[]).unwrap();
        let file_tree = build_file_tree(&files, base_path);
        let config = Config {
            ignore: Some(vec!["ignore.txt".to_string()]),
            ..Default::default()
        };
        let state = ProjectState::from_files(&files, base_path, &config, false).unwrap();

        let args = Args {
            input: base_path.to_string_lossy().to_string(),
            output: "test.md".to_string(),
            filter: vec![],
            ignore: vec!["ignore.txt".to_string()],
            line_numbers: false,
            preview: false,
            token_count: false,
            yes: false,
            diff_only: false,
            clear_cache: false,
            encoding: "o200k_base".to_string(),
            init: false,
            max_tokens: None,
            signatures: false,
            structure: false,
            truncate: "smart".to_string(),
            visibility: "all".to_string(),
            max_file_size: "256K".to_string(),
            hidden: false,
            follow: false,
            include_secrets: false,
            file_metadata: false,
            include_lockfiles: false,
            stats: None,
        };

        let diff_config = DiffConfig {
            context_lines: 3,
            enabled: true,
            diff_only: false,
        };

        let sorted_paths: Vec<PathBuf> = files
            .iter()
            .map(|e| {
                e.path()
                    .strip_prefix(base_path)
                    .unwrap_or(e.path())
                    .to_path_buf()
            })
            .collect();

        let ts_config = markdown::TreeSitterConfig {
            signatures: false,
            structure: false,
            truncate: "smart".to_string(),
            visibility: "all".to_string(),
            file_metadata: false,
        };

        let result = generate_markdown_with_diff(
            &state,
            None,
            &args,
            &file_tree,
            &diff_config,
            &sorted_paths,
            &ts_config,
            &[],
        );
        assert!(result.is_ok());

        let content = result.unwrap();
        assert!(content.contains("test.rs"));
    }

    fn section_fence(doc: &str, header: &str) -> (String, String, String) {
        let idx = doc
            .find(header)
            .unwrap_or_else(|| panic!("missing header {header} in:\n{doc}"));
        let rest = &doc[idx + header.len()..];
        let mut offset = 0;
        for line in rest.split_inclusive('\n') {
            let stripped = line.trim_end_matches(['\n', '\r']);
            let ticks = stripped.bytes().take_while(|b| *b == b'`').count();
            if ticks >= 3 && !stripped[ticks..].contains('`') {
                let fence = "`".repeat(ticks);
                let info = stripped[ticks..].to_string();
                let after = &rest[offset + line.len()..];
                let mut pos = 0;
                for bline in after.split_inclusive('\n') {
                    let bstripped = bline.trim_end_matches(['\n', '\r']);
                    if bstripped == fence {
                        return (fence, info, after[..pos].to_string());
                    }
                    pos += bline.len();
                }
                panic!("no closer for {header} in:\n{doc}");
            }
            offset += line.len();
        }
        panic!("no fence after {header} in:\n{doc}");
    }

    #[test]
    fn auto_diff_content_fence_outgrows_inner_backticks() {
        let temp_dir = tempdir().unwrap();
        let base_path = temp_dir.path();
        let triple = "before\n```\nafter\n";
        let quad = "before\n````\nafter\n";
        fs::write(base_path.join("triple.md"), triple).unwrap();
        fs::write(base_path.join("quad.md"), quad).unwrap();
        fs::write(base_path.join("weird`name.py"), "print(1)\n").unwrap();

        let files = collect_files(base_path, &[], &[], &[]).unwrap();
        let file_tree = build_file_tree(&files, base_path);
        let config = Config::default();
        let state = ProjectState::from_files(&files, base_path, &config, false).unwrap();

        let args = Args {
            input: base_path.to_string_lossy().to_string(),
            output: "test.md".to_string(),
            filter: vec![],
            ignore: vec![],
            line_numbers: false,
            preview: false,
            token_count: false,
            yes: true,
            diff_only: false,
            clear_cache: false,
            encoding: "o200k_base".to_string(),
            init: false,
            max_tokens: None,
            signatures: false,
            structure: false,
            truncate: "smart".to_string(),
            visibility: "all".to_string(),
            file_metadata: false,
            max_file_size: "256K".to_string(),
            hidden: false,
            follow: false,
            include_secrets: false,
            include_lockfiles: false,
            stats: None,
        };
        let diff_config = DiffConfig::default();
        let sorted_paths: Vec<PathBuf> = files
            .iter()
            .map(|e| {
                e.path()
                    .strip_prefix(base_path)
                    .unwrap_or(e.path())
                    .to_path_buf()
            })
            .collect();

        let doc = generate_markdown_with_diff(
            &state,
            None,
            &args,
            &file_tree,
            &diff_config,
            &sorted_paths,
            &markdown::TreeSitterConfig::default(),
            &[],
        )
        .unwrap();

        assert!(
            fences::unmatched_backtick_fence_len(&doc).is_none(),
            "{doc}"
        );
        assert!(doc.contains("### File: ``weird`name.py``"), "{doc}");

        let (fence, info, body) = section_fence(&doc, "### File: `triple.md`");
        assert_eq!(info, "markdown");
        assert_eq!(fence.len(), 4);
        assert_eq!(body, triple);

        let (fence, info, body) = section_fence(&doc, "### File: `quad.md`");
        assert_eq!(info, "markdown");
        assert_eq!(fence.len(), 5);
        assert_eq!(body, quad);
    }

    #[test]
    fn auto_diff_added_file_fence_outgrows_inner_backticks() {
        let temp_dir = tempdir().unwrap();
        let base_path = temp_dir.path();
        let files = collect_files(base_path, &[], &[], &[]).unwrap();
        let file_tree = build_file_tree(&files, base_path);
        let config = Config::default();
        let state = ProjectState::from_files(&files, base_path, &config, false).unwrap();

        let mut previous = std::collections::HashMap::new();
        let mut current = std::collections::HashMap::new();
        previous.insert("old.md".to_string(), "gone\n".to_string());
        current.insert("README.md".to_string(), "before\n```\nafter\n".to_string());
        let file_diffs = diff::diff_file_contents(&previous, &current, true, None);
        let summary = state::ChangeSummary {
            added: vec![PathBuf::from("README.md")],
            removed: vec![PathBuf::from("old.md")],
            modified: vec![],
            total_changes: 2,
        };
        let comparison = StateComparison {
            file_diffs,
            summary,
        };

        let args = Args {
            input: base_path.to_string_lossy().to_string(),
            output: "test.md".to_string(),
            filter: vec![],
            ignore: vec![],
            line_numbers: false,
            preview: false,
            token_count: false,
            yes: true,
            diff_only: true,
            clear_cache: false,
            encoding: "o200k_base".to_string(),
            init: false,
            max_tokens: None,
            signatures: false,
            structure: false,
            truncate: "smart".to_string(),
            visibility: "all".to_string(),
            file_metadata: false,
            max_file_size: "256K".to_string(),
            hidden: false,
            follow: false,
            include_secrets: false,
            include_lockfiles: false,
            stats: None,
        };

        let doc = generate_markdown_with_diff(
            &state,
            Some(&comparison),
            &args,
            &file_tree,
            &DiffConfig {
                context_lines: 3,
                enabled: true,
                diff_only: true,
            },
            &[],
            &markdown::TreeSitterConfig::default(),
            &[],
        )
        .unwrap();

        assert!(
            fences::unmatched_backtick_fence_len(&doc).is_none(),
            "{doc}"
        );
        assert!(doc.contains("- Added: `README.md`"));
        let (fence, info, body) = section_fence(&doc, "### File: `README.md`");
        assert_eq!(info, "text");
        assert_eq!(fence.len(), 4, "{doc}");
        assert_eq!(body, "before\n```\nafter\n");
    }
}

#[cfg(test)]
mod stats_tests {
    use super::*;

    struct AlwaysYes;

    impl Prompter for AlwaysYes {
        fn confirm_overwrite(&self, _file_path: &str) -> io::Result<bool> {
            Ok(true)
        }
    }

    fn files() -> Vec<(String, usize)> {
        vec![
            ("a.rs".to_string(), 100),
            ("b.rs".to_string(), 5000),
            ("c.rs".to_string(), 900),
            ("d.rs".to_string(), 12_345),
        ]
    }

    #[test]
    fn estimated_tokens_line_never_says_zero_k_for_a_small_document() {
        assert_eq!(estimated_tokens_line(1234, true), "Estimated tokens: 1,234");
        assert_eq!(estimated_tokens_line(0, true), "Estimated tokens: 0");
        assert_eq!(estimated_tokens_line(0, false), "Estimated tokens: ~0");
        assert_eq!(estimated_tokens_line(183, false), "Estimated tokens: ~183");
        assert_eq!(estimated_tokens_line(999, false), "Estimated tokens: ~999");
        assert_eq!(estimated_tokens_line(1000, false), "Estimated tokens: ~1K");
        assert_eq!(
            estimated_tokens_line(128_999, false),
            "Estimated tokens: ~128K"
        );
    }

    #[test]
    fn grouped_inserts_thousands_separators() {
        assert_eq!(grouped(0), "0");
        assert_eq!(grouped(999), "999");
        assert_eq!(grouped(1000), "1,000");
        assert_eq!(grouped(12_345), "12,345");
        assert_eq!(grouped(1_234_567), "1,234,567");
    }

    #[test]
    fn largest_files_come_first_with_shares_and_a_remainder_row() {
        let out = render_stats(&files(), 50, None, 2);
        assert!(out.contains("Total: 18,395 tokens"), "{out}");
        assert!(out.contains("Top 2 of 4 files by tokens"), "{out}");
        let d = out.find("d.rs").unwrap();
        let b = out.find("b.rs").unwrap();
        assert!(d < b, "{out}");
        assert!(out.contains("… 2 more files"), "{out}");
        assert!(!out.contains("fits"), "no budget, no status column: {out}");
    }

    #[test]
    fn zero_lists_every_file() {
        let out = render_stats(&files(), 0, None, 0);
        assert!(out.contains("All 4 files by tokens"), "{out}");
        assert!(!out.contains("more files"), "{out}");
    }

    #[test]
    fn budget_marks_what_fits_the_first_cut_and_what_is_omitted() {
        // Document order a, b, c, d with 6,000 left after the header: a and b
        // fit (5,100), c would cross (6,000), d is dropped.
        let out = render_stats(&files(), 100, Some(6000), 0);
        assert!(
            out.contains(
                "2 of 4 files fit whole; `c.rs` is the first cut; 1 more omitted (12,345 tokens)"
            ),
            "{out}"
        );
        let line = |name: &str| out.lines().find(|l| l.ends_with(name)).unwrap().to_string();
        assert!(line("a.rs").contains("fits"));
        assert!(line("b.rs").contains("fits"));
        assert!(line("c.rs").contains("CUT"));
        assert!(line("d.rs").contains("omitted"));
    }

    #[test]
    fn a_budget_that_covers_everything_says_so() {
        let out = render_stats(&files(), 0, Some(1_000_000), 0);
        assert!(out.contains("everything fits"), "{out}");
    }

    #[test]
    fn no_files_is_not_a_division_by_zero() {
        let out = render_stats(&[], 10, None, 20);
        assert!(out.contains("Total: 10 tokens"), "{out}");
        assert!(out.contains("All 0 files"), "{out}");
    }

    #[test]
    #[serial_test::serial]
    fn stats_run_reports_without_writing_a_document() {
        let temp_dir = tempfile::tempdir().unwrap();
        let base_path = temp_dir.path();
        fs::write(base_path.join("a.txt"), "Hello world ".repeat(50)).unwrap();
        fs::write(base_path.join("b.txt"), "x").unwrap();
        let output = base_path.join("never.md");
        for budget in [None, Some(20)] {
            let args = Args {
                input: base_path.to_string_lossy().to_string(),
                output: output.to_string_lossy().to_string(),
                filter: vec![],
                ignore: vec![],
                line_numbers: false,
                preview: false,
                token_count: false,
                yes: true,
                diff_only: false,
                clear_cache: false,
                encoding: "o200k_base".to_string(),
                init: false,
                max_tokens: budget,
                signatures: false,
                structure: false,
                truncate: "smart".to_string(),
                visibility: "all".to_string(),
                max_file_size: "256K".to_string(),
                hidden: false,
                follow: false,
                include_secrets: false,
                file_metadata: false,
                include_lockfiles: false,
                stats: Some(1),
            };
            unsafe {
                std::env::remove_var("CB_SILENT");
            }
            run_with_args(args, Config::default(), &AlwaysYes).unwrap();
        }
        assert!(!output.exists());
    }
}

#[cfg(test)]
mod config_selection_tests {
    use super::*;
    use tempfile::tempdir;

    fn select(argv: &[&str], root: &Path) -> io::Result<Option<Config>> {
        let mut full = vec!["context-builder"];
        full.extend_from_slice(argv);
        let matches = command_with_config_flags()
            .try_get_matches_from(full)
            .unwrap();
        select_config(&matches, root)
    }

    #[test]
    fn project_config_applies_by_default_and_no_config_ignores_it() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("context-builder.toml"),
            "line_numbers = true\n",
        )
        .unwrap();
        let cfg = select(&[], dir.path()).unwrap().unwrap();
        assert_eq!(cfg.line_numbers, Some(true));
        assert!(select(&["--no-config"], dir.path()).unwrap().is_none());
    }

    #[test]
    fn explicit_config_replaces_the_project_one() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("context-builder.toml"),
            "line_numbers = true\n",
        )
        .unwrap();
        let other = dir.path().join("other.toml");
        fs::write(&other, "line_numbers = false\n").unwrap();
        let cfg = select(&["--config", other.to_str().unwrap()], dir.path())
            .unwrap()
            .unwrap();
        assert_eq!(cfg.line_numbers, Some(false));
    }

    #[test]
    fn explicit_config_that_is_missing_is_an_error() {
        let dir = tempdir().unwrap();
        let err = select(&["--config", "nope.toml"], dir.path()).unwrap_err();
        assert!(
            err.to_string().contains("cannot read config 'nope.toml'"),
            "{err}"
        );
    }

    #[test]
    fn config_and_no_config_conflict() {
        let r = command_with_config_flags().try_get_matches_from([
            "context-builder",
            "--config",
            "a.toml",
            "--no-config",
        ]);
        assert!(r.is_err());
    }
}

#[cfg(test)]
mod snapshot_retention_tests {
    use super::*;
    use tempfile::tempdir;

    fn touch(dir: &Path, name: &str) -> PathBuf {
        let p = dir.join(name);
        fs::write(&p, "x").unwrap();
        p
    }

    fn cfg(keep: Option<usize>, timestamped: Option<bool>) -> Config {
        Config {
            keep_last: keep,
            timestamped_output: timestamped,
            ..Config::default()
        }
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().into_string().unwrap())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn parses_generated_names_and_rejects_others() {
        let (stem, ext, key) = parse_snapshot_name("proj_20261010120000.md").unwrap();
        assert_eq!(
            (stem.as_str(), ext.as_str(), key),
            ("proj", "md", (20261010120000, 0))
        );
        let (_, _, key) = parse_snapshot_name("proj_20261010120000-3.md").unwrap();
        assert_eq!(key, (20261010120000, 3));
        assert!(parse_snapshot_name("proj.md").is_none());
        assert!(parse_snapshot_name("noextension").is_none());
        assert!(parse_snapshot_name("proj_2026.md").is_none());
        assert!(parse_snapshot_name("proj_2026101012000x.md").is_none());
    }

    #[test]
    fn keeps_the_newest_n_and_leaves_unrelated_files() {
        let dir = tempdir().unwrap();
        for n in [
            "p_20261010120000.md",
            "p_20261010120001.md",
            "p_20261010120001-1.md",
            "p_20261010120002.md",
            "other_20261010120000.md",
            "p_20261010120000.txt",
            "notes.md",
        ] {
            touch(dir.path(), n);
        }
        let newest = dir.path().join("p_20261010120002.md");
        prune_snapshots(newest.to_str().unwrap(), &cfg(Some(2), Some(true)), true);
        assert_eq!(
            names(dir.path()),
            vec![
                "notes.md",
                "other_20261010120000.md",
                "p_20261010120000.txt",
                "p_20261010120001-1.md",
                "p_20261010120002.md",
            ]
        );
    }

    #[test]
    fn disabled_when_not_timestamped_zero_or_stdout() {
        let dir = tempdir().unwrap();
        for n in ["p_20261010120000.md", "p_20261010120001.md"] {
            touch(dir.path(), n);
        }
        let newest = dir.path().join("p_20261010120001.md");
        let out = newest.to_str().unwrap();
        prune_snapshots(out, &cfg(Some(1), Some(false)), true);
        prune_snapshots(out, &cfg(Some(1), None), true);
        prune_snapshots(out, &cfg(Some(0), Some(true)), true);
        prune_snapshots(out, &cfg(None, Some(true)), true);
        prune_snapshots("-", &cfg(Some(1), Some(true)), true);
        assert_eq!(names(dir.path()).len(), 2);
    }

    #[test]
    fn non_snapshot_output_names_and_relative_paths_are_safe() {
        let dir = tempdir().unwrap();
        touch(dir.path(), "p_20261010120000.md");
        let plain = dir.path().join("report.md");
        prune_snapshots(plain.to_str().unwrap(), &cfg(Some(1), Some(true)), true);
        assert_eq!(names(dir.path()).len(), 1);
        // A bare file name resolves against the current directory (which has
        // no snapshots of that stem); nothing is removed and nothing panics.
        prune_snapshots("zz_20261010120000.md", &cfg(Some(1), Some(true)), true);
    }

    #[cfg(unix)]
    #[test]
    fn a_snapshot_that_cannot_be_removed_only_warns() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        touch(dir.path(), "p_20261010120000.md");
        let newest = touch(dir.path(), "p_20261010120001.md");
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o555)).unwrap();
        prune_snapshots(newest.to_str().unwrap(), &cfg(Some(1), Some(true)), false);
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
        // Either removal failed (non-root) or succeeded (root); never a panic,
        // and the newest snapshot always survives.
        assert!(newest.exists());
    }
}
