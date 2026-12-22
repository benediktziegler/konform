use konform::{
    cache, cli, cli_docs, config, diff_scope, engine, git, lsp, markdown, module_probe, output,
    rules, theme, types,
};

use cache::Cache;
use cache::FileCacheKey;
use clap::{CommandFactory, Parser};
use cli::{CheckArgs, CleanArgs, Cli, Command, InitArgs, MigrateArgs, RuleArgs};
use config::{load_config, resolve_python};
use engine::CheckInput;
use git::{find_repo_root, get_changed_files};
use ignore::WalkBuilder;
use module_probe::ModuleProbe;
use output::{
    emit_zuul_return_or_report, exit_code_for, format_fix_hint, has_unsafe_fixable,
    print_statistics, print_violations, render_for_file, visible, OutputFormat,
};
use owo_colors::OwoColorize;
use rayon::prelude::*;
use rules::{all_rules, merge_noqa, FileContext};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use types::{ChangedFiles, Level, Violation};

// ---------------------------------------------------------------------------
// File walking
// ---------------------------------------------------------------------------

fn walk_python_files(path: &Path, config: &config::Config) -> Vec<PathBuf> {
    let exclude_set = config.exclude_set();

    // Don't descend into excluded directories (`build`, `gen/**`); the file
    // check below still applies to the files given or walked.
    let walker = WalkBuilder::new(path)
        .standard_filters(true)
        .threads(config.workers)
        .filter_entry({
            let exclude_set = exclude_set.clone();
            let config = config.clone();
            move |entry| {
                entry.depth() == 0
                    || !entry.file_type().is_some_and(|t| t.is_dir())
                    || !exclude_set
                        .as_ref()
                        .is_some_and(|gs| config.is_excluded(gs, entry.path()))
            }
        })
        .build_parallel();
    // Directories are read on several threads.
    let found = std::sync::Mutex::new(Vec::new());
    walker.run(|| {
        let exclude_set = &exclude_set;
        let found = &found;
        Box::new(move |entry| {
            if let Ok(entry) = entry {
                let p = strip_leading_curdir(entry.path().to_path_buf());
                let is_python = p.extension().is_some_and(|e| e == "py" || e == "pyi");
                if is_python
                    && !exclude_set
                        .as_ref()
                        .is_some_and(|gs| config.is_excluded(gs, &p))
                {
                    found.lock().unwrap_or_else(|e| e.into_inner()).push(p);
                }
            }
            ignore::WalkState::Continue
        })
    });
    let mut files = found.into_inner().unwrap_or_else(|e| e.into_inner());
    // Walk order is not deterministic across threads.
    files.sort();
    files
}

/// Where `--output-format zuul` writes when neither `--output-path` nor
/// `output.zuul.path` says otherwise.
const DEFAULT_ZUUL_OUTPUT_PATH: &str = "tmp/zuul/zuul_return.yaml";

/// The files git reports as changed, which only matter when there are
/// violations and either `--changed-files-level` differs from `--level` or
/// the Zuul report routes them; otherwise git is not run at all.
fn changed_files_for(
    reported: &HashMap<String, Vec<Violation>>,
    level: Level,
    changed_files_level: Level,
    output_format: OutputFormat,
    scoped: bool,
) -> ChangedFiles {
    if scoped {
        // A change scope replaces git change detection: everything reported
        // is on a changed line.
        ChangedFiles {
            files: reported.keys().cloned().collect(),
        }
    } else if reported.is_empty()
        || (changed_files_level == level && output_format != OutputFormat::Zuul)
    {
        ChangedFiles::default()
    } else {
        get_changed_files()
    }
}

/// Strip a leading `./` component, matching ruff's relative-path reporting
/// (e.g. `src/foo.py` instead of `./src/foo.py`).
fn strip_leading_curdir(path: PathBuf) -> PathBuf {
    path.strip_prefix(".")
        .map(Path::to_path_buf)
        .unwrap_or(path)
}

/// Print a unified diff between `original` and `modified` for `path` to stdout.
///
/// Matches the format produced by ruff's `--diff` flag:
/// ```text
/// --- path/to/file
/// +++ path/to/file
/// @@ -1,4 +1,4 @@
///  import os
/// -from os.path import join
/// +import os.path
/// ```
fn print_unified_diff(path: &Path, original: &str, modified: &str) {
    use similar::TextDiff;
    let path_str = path.display().to_string();
    let diff = TextDiff::from_lines(original, modified);
    // unified_diff() emits the full --- / +++ / @@ header and hunks.
    let text = diff.unified_diff().header(&path_str, &path_str).to_string();
    if !text.is_empty() {
        print!("{text}");
    }
}

/// What [`add_noqa`] did to one file.
#[derive(Debug, Default)]
struct AddedNoqa {
    /// The annotated source, or `None` if nothing changed.
    source: Option<String>,
    /// 1-based lines that could not take a `# noqa` comment.
    skipped: Vec<usize>,
}

/// Appends `# noqa: CODE` suppressions to source lines that have violations.
///
/// - Bare `# noqa` suppresses everything → left unchanged.
/// - `# noqa: CODES` → missing codes from the violation set are merged in (sorted).
/// - No `# noqa` → `  # noqa: CODES` is appended.
/// - With a `reason`, new comments get `  # REASON` appended, and existing
///   `# noqa` comments that KNQ001 flags for lacking one are given it.
/// - A line that can't take a comment (it ends inside a multi-line string,
///   or after a `\` continuation) is left alone and listed in `skipped`.
/// - Line endings (`\n` / `\r\n`) are preserved.
fn add_noqa(
    path: &Path,
    source: &str,
    violations: &[Violation],
    reason: Option<&str>,
) -> AddedNoqa {
    use std::collections::{BTreeMap, BTreeSet};

    if violations.is_empty() {
        return AddedNoqa::default();
    }

    // Collect rule codes per 1-based line number.
    let mut by_line: HashMap<usize, BTreeSet<String>> = HashMap::new();
    for v in violations {
        let line_no = v.line;
        let rule = v.rule.as_str();
        if line_no == 0 || rule.is_empty() {
            continue;
        }
        match rule {
            // KNQ001 flags the noqa comments themselves. Suppressing it would
            // only pile junk onto the comment it complains about, but with a
            // reason in hand the missing explanation can be filled in.
            "KNQ001" => {
                if reason.is_some() {
                    by_line.entry(line_no).or_default();
                }
            }
            // Style findings about an existing comment; nothing to suppress.
            "KNQ002" => {}
            _ => {
                by_line.entry(line_no).or_default().insert(rule.to_owned());
            }
        }
    }

    if by_line.is_empty() {
        return AddedNoqa::default();
    }

    // The new text of every changed line (0-based), with the codes it adds.
    let segments: Vec<&str> = source.split_inclusive('\n').collect();
    let mut changes: BTreeMap<usize, (String, &BTreeSet<String>)> = BTreeMap::new();
    for (line_no, codes) in &by_line {
        let Some(segment) = segments.get(line_no - 1) else {
            continue;
        };
        let line = segment.trim_end_matches(['\n', '\r']);
        let mut changed = false;
        let new_line = merge_noqa(line, codes, reason, &mut changed);
        if changed {
            let eol = &segment[line.len()..];
            changes.insert(line_no - 1, (format!("{new_line}{eol}"), codes));
        }
    }
    if changes.is_empty() {
        return AddedNoqa::default();
    }

    let render = |only: &dyn Fn(usize) -> bool| -> String {
        segments
            .iter()
            .enumerate()
            .map(|(idx, seg)| match changes.get(&idx) {
                Some((new, _)) if only(idx) => new.as_str(),
                _ => seg,
            })
            .collect()
    };
    let before = FileContext::from_source(path.to_path_buf(), source.to_owned());
    let applies = |text: String, idxs: &[usize]| {
        let after = FileContext::from_source(path.to_path_buf(), text);
        rules::noqa_comments_apply(&before, &after, idxs.iter().map(|&i| (i, changes[&i].1)))
    };

    // Usually every line takes its comment; otherwise vet them one by one.
    let all: Vec<usize> = changes.keys().copied().collect();
    let (kept, skipped): (Vec<usize>, Vec<usize>) = if applies(render(&|_| true), &all) {
        (all, vec![])
    } else {
        all.iter()
            .partition(|&&idx| applies(render(&|i| i == idx), &[idx]))
    };
    AddedNoqa {
        source: (!kept.is_empty()).then(|| render(&|i| kept.contains(&i))),
        skipped: skipped.into_iter().map(|idx| idx + 1).collect(),
    }
}

/// [`add_noqa`] for a Python snippet, returning only the new source.
#[cfg(test)]
fn add_noqa_to_source(
    source: &str,
    violations: &[Violation],
    reason: Option<&str>,
) -> Option<String> {
    add_noqa(Path::new("x.py"), source, violations, reason).source
}

// ---------------------------------------------------------------------------
// Default-subcommand injection
// ---------------------------------------------------------------------------

/// If the first non-flag argument is not a known subcommand, insert `"check"`
/// so that `konform src/` behaves like `konform check src/`.
///
/// Skips leading `--flag value` pairs so that global options such as
/// `--color always` don't confuse the detection.
fn inject_default_subcommand(args: &mut Vec<std::ffi::OsString>) {
    if args.len() < 2 {
        return;
    }

    // Top-level flags that consume the next token as their value.
    const VALUE_FLAGS: &[&str] = &["--color"];

    let mut i = 1usize;
    while i < args.len() {
        let arg = args[i].to_string_lossy();
        // --flag=value form: skip but don't consume an extra token.
        if arg.starts_with("--") && arg.contains('=') {
            i += 1;
            continue;
        }
        // --flag value form: skip the flag AND the next token.
        if VALUE_FLAGS.iter().any(|f| arg.as_ref() == *f) {
            i += 2;
            continue;
        }
        break;
    }

    if i >= args.len() {
        return;
    }

    let first = args[i].to_string_lossy();
    // Subcommand names come from the clap definition so new ones (including
    // hidden ones) can't be forgotten here and silently treated as paths.
    let is_subcommand = Cli::command().get_subcommands().any(|sc| {
        sc.get_name() == first.as_ref() || sc.get_all_aliases().any(|a| a == first.as_ref())
    }) || first.as_ref() == "help";
    let is_top_level_flag = matches!(first.as_ref(), "--help" | "-h" | "--version" | "-V");
    if !is_subcommand && !is_top_level_flag {
        args.insert(i, "check".into());
    }
}

// ---------------------------------------------------------------------------
// CLI → Config integration
// ---------------------------------------------------------------------------

/// Merge the rule- and file-selection CLI flags into `config`.
///
/// `--select` completely overrides the config-file list (explicit intent).
/// `--ignore` extends the config-file list (additive suppression).
fn apply_cli_overrides(config: &mut config::Config, args: &cli::CommonArgs) {
    let cli::CommonArgs {
        select,
        ignore,
        extend_select,
        extend_ignore,
        per_file_ignores,
        extend_per_file_ignores,
        exclude,
        extend_exclude,
        ..
    } = args;
    // --exclude replaces the configured list; --extend-exclude adds to it.
    if !exclude.is_empty() {
        config.exclude = exclude.to_vec();
    }
    config.extend_exclude.extend(extend_exclude.iter().cloned());
    // --select fully replaces the config list (explicit override intent).
    if !select.is_empty() {
        config.lint.select = select.to_vec();
    }
    // --extend-select adds to the default set (and to opt-in rules) without
    // narrowing it, so it never fills an empty `select`.
    config
        .lint
        .extend_select
        .extend(extend_select.iter().cloned());
    // Both --ignore and --extend-ignore are additive.
    config.lint.ignore.extend(ignore.iter().cloned());
    config.lint.ignore.extend(extend_ignore.iter().cloned());
    // --per-file-ignores replaces; --extend-per-file-ignores merges.
    if !per_file_ignores.is_empty() {
        config.lint.per_file_ignores = parse_per_file_ignores(per_file_ignores);
    }
    for (glob, codes) in parse_per_file_ignores(extend_per_file_ignores) {
        config
            .lint
            .per_file_ignores
            .entry(glob)
            .or_default()
            .extend(codes);
    }
}

/// Parse `GLOB:CODE[,CODE,...]` specs into a `HashMap<glob, codes>` map.
///
/// Specs with no `:` separator or an empty glob/code list are silently skipped.
fn parse_per_file_ignores(specs: &[String]) -> HashMap<String, Vec<String>> {
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    for spec in specs {
        if let Some(colon) = spec.find(':') {
            let glob = spec[..colon].trim().to_owned();
            let codes: Vec<String> = spec[colon + 1..]
                .split(',')
                .map(|c| c.trim().to_owned())
                .filter(|c| !c.is_empty())
                .collect();
            if !glob.is_empty() && !codes.is_empty() {
                map.entry(glob).or_default().extend(codes);
            }
        }
    }
    map
}

// ---------------------------------------------------------------------------
// Subcommand handlers
// ---------------------------------------------------------------------------

/// The change scope from `--changed-since` / `--diff-file`, exiting 2 on error.
fn changed_scope(args: &CheckArgs) -> Option<diff_scope::ChangedLines> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let fail = |msg: String| -> ! {
        eprintln!(
            "{} {msg}",
            output::paint_stderr("error:", |s| s.red().bold().to_string())
        );
        std::process::exit(2);
    };
    if let Some(rev) = &args.changed_since {
        return Some(git::changed_lines_since(rev, &cwd).unwrap_or_else(|e| fail(e)));
    }
    let patch = args.diff_file.as_ref()?;
    let text = if patch.as_os_str() == "-" {
        let mut buf = String::new();
        if let Err(e) = std::io::stdin().read_to_string(&mut buf) {
            fail(format!("could not read the diff from stdin: {e}"));
        }
        buf
    } else {
        std::fs::read_to_string(patch)
            .unwrap_or_else(|e| fail(format!("could not read {}: {e}", patch.display())))
    };
    let scope = git::changed_lines_from_diff(&text, &cwd);
    let missing = scope.missing_files();
    if let Some(first) = missing.first() {
        eprintln!(
            "{} {} file(s) in the diff do not exist (first: {}); are its paths relative to the repository root?",
            output::paint_stderr("warning:", |s| s.yellow().bold().to_string()),
            missing.len(),
            first.display()
        );
    }
    Some(scope)
}

fn run_check(args: CheckArgs, isolated: bool) {
    // Detect stdin mode: "-" in FILE_PATHS.
    let wants_stdin = args.common.file_paths.iter().any(|p| p.as_os_str() == "-");
    if wants_stdin
        && args
            .diff_file
            .as_deref()
            .is_some_and(|p| p.as_os_str() == "-")
    {
        eprintln!(
            "{} `--diff-file -` and `-` in FILE_PATHS both read stdin",
            output::paint_stderr("error:", |s| s.red().bold().to_string())
        );
        std::process::exit(2);
    }
    let stdin_display = args
        .stdin_filename
        .clone()
        .unwrap_or_else(|| PathBuf::from("<stdin>"));

    // Use the first real (non-stdin) path for config anchor; for stdin
    // alone, `--stdin-filename` or else the current directory.
    let cwd = PathBuf::from(".");
    let anchor = args
        .common
        .file_paths
        .iter()
        .find(|p| p.as_os_str() != "-")
        .or(args.stdin_filename.as_ref())
        .or(wants_stdin.then_some(&cwd))
        // `--changed-since`/`--diff-file` without FILE_PATHS lint `.`.
        .or(args.common.file_paths.is_empty().then_some(&cwd))
        .map(|p| p.as_path());
    let mut config = if isolated {
        config::Config::default()
    } else {
        load_config(anchor, args.common.config.as_deref())
    };
    // --ignore-noqa
    config.ignore_noqa = args.ignore_noqa;
    // --cache-dir override
    if let Some(ref cd) = args.cache_dir {
        config.cache_dir = cd.to_string_lossy().into_owned();
    }
    apply_cli_overrides(&mut config, &args.common);
    // --level overrides `lint.level`.
    if let Some(level) = args.level {
        config.lint.level = level;
    }
    let level = config.lint.level;
    let output_format = args
        .output_format
        .or(config.output.format)
        .unwrap_or_default();
    let output_filter = config.output.filter(output_format, args.show_level);

    // Walk only real (non-stdin) paths; "-" is not a filesystem path.
    let default_paths = [PathBuf::from(".")];
    let walk_roots: &[PathBuf] = if args.common.file_paths.is_empty() {
        &default_paths
    } else {
        &args.common.file_paths
    };
    let mut all_file_paths: Vec<PathBuf> = walk_roots
        .iter()
        .filter(|p| p.as_os_str() != "-")
        .flat_map(|p| walk_python_files(p, &config))
        .collect();

    // --changed-since / --diff-file: narrow the files to those the change
    // touches; violations are narrowed to its lines after the check pass.
    let mut scope = changed_scope(&args);
    if let Some(scope) = &scope {
        all_file_paths.retain(|p| scope.contains_file(p));
    }

    // Read stdin once here so every code path below (--show-files, --diff,
    // --fix, check) works from the same in-memory buffer.
    let mut stdin_source: Option<String> = if wants_stdin {
        let mut buf = String::new();
        let _ = std::io::stdin().read_to_string(&mut buf);
        Some(buf)
    } else {
        None
    };

    let repo_root = anchor
        .and_then(find_repo_root)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());

    let python = resolve_python(&config);
    // `sys.path`'s empty-string ("current working directory") entry must
    // resolve against the project actually being linted, not wherever the
    // konform process happens to have been launched from (e.g.
    // `konform check ../other-project` run from a sibling directory).
    // Prefer the directory holding the discovered config file; fall back to
    // the repo root anchored at the target path.
    let module_probe_root = config
        .config_dir
        .clone()
        .unwrap_or_else(|| repo_root.clone());
    let cache_root = repo_root.join(&config.cache_dir);
    // Reuse the interpreter's answer from an earlier run when the
    // environment is unchanged, so a warm run starts no Python process.
    let probe = if args.no_cache || args.show_settings || cache::init(&cache_root).is_err() {
        ModuleProbe::new(&python, &module_probe_root, &config.src)
    } else {
        ModuleProbe::new_cached(
            &python,
            &module_probe_root,
            &config.src,
            &cache::version_dir(&cache_root),
        )
    };
    let probe = Arc::new(probe);
    if probe.probe_unusable() && !theme::is_quiet() {
        eprintln!(
            "{} could not run Python interpreter {:?} to resolve imports for KIS001 -- \
every import will be reported as unresolvable and left un-fixed. \
Check `[tool.konform] python` (or your virtualenv) and try again.",
            output::paint_stderr("warning:", |s| s.yellow().bold().to_string()),
            python
        );
    }
    let active_rules = all_rules(Arc::clone(&probe), config.config_dir.clone());
    if !theme::is_quiet() {
        for warning in engine::selector_warnings(&active_rules, &config) {
            eprintln!(
                "{} {warning}",
                output::paint_stderr("warning:", |s| s.yellow().bold().to_string())
            );
        }
    }
    if theme::is_verbose() {
        for note in engine::unselected_rule_notes(&active_rules, &config) {
            eprintln!(
                "{} {note}",
                output::paint_stderr("note:", |s| s.cyan().bold().to_string())
            );
        }
    }
    if args.show_settings {
        warn_config_errors(&config);
        print!("{}", settings_toml(&config, &active_rules, &python));
        std::process::exit(0);
    }
    exit_on_config_errors(&config, &active_rules);

    let level_str = level.to_string();
    let _ = cache::init(&cache_root);
    // `extend-select` changes which rules run, so it is part of the cache key.
    let selection_key: Vec<String> = config
        .lint
        .select
        .iter()
        .cloned()
        .chain(config.lint.extend_select.iter().map(|s| format!("+{s}")))
        .collect();
    let mut cache = Cache::open(
        repo_root.clone(),
        &cache_root,
        args.no_cache || args.ignore_noqa,
        &level_str,
        &selection_key,
        &config.lint.ignore,
        probe.env_fingerprint(),
        cache::rules_fingerprint(&config, &active_rules),
    );

    // ── --show-files: print resolved file list and exit ──────────────────
    if args.show_files {
        if wants_stdin {
            println!("{}", stdin_display.display());
        }
        let mut targets: Vec<&PathBuf> = all_file_paths.iter().collect();
        targets.sort();
        for p in targets {
            println!("{}", p.display());
        }
        std::process::exit(0);
    }

    // ── --diff: show unified diff of what format would change, then exit ──
    if args.diff {
        let mut has_diff = false;
        // stdin diff: fix in memory and compare.
        if let Some(ref src) = stdin_source {
            let input = CheckInput::new(&stdin_display, src);
            if let Ok(Some(ref fixed)) =
                engine::run_fix(&input, &active_rules, &config, args.unsafe_fixes)
            {
                if *fixed != *src {
                    has_diff = true;
                    print_unified_diff(&stdin_display, src, fixed);
                }
            }
        }
        for file_path in &all_file_paths {
            let source = match std::fs::read_to_string(file_path) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("error reading {}: {e}", file_path.display());
                    continue;
                }
            };
            let input = CheckInput::new(file_path, &source);
            if let Ok(Some(fixed)) =
                engine::run_fix(&input, &active_rules, &config, args.unsafe_fixes)
            {
                if fixed != source {
                    has_diff = true;
                    print_unified_diff(file_path, &source, &fixed);
                }
            }
        }
        std::process::exit(if has_diff { 1 } else { 0 });
    }

    // --fix-only implies --fix but suppresses violation reporting.
    let effective_fix = args.fix || args.fix_only;

    // ── Optional auto-fix pass ──────────────────────────────────────────
    let mut fixed_any = false;
    if effective_fix {
        // stdin fix: write result to stdout; update buffer for the check pass.
        if let Some(src) = stdin_source.take() {
            let input = CheckInput::new(&stdin_display, &src);
            match engine::run_fix(&input, &active_rules, &config, args.unsafe_fixes) {
                Ok(Some(new_source)) => {
                    print!("{new_source}");
                    fixed_any = true;
                    stdin_source = Some(new_source); // check pass sees fixed version
                }
                Ok(None) => {
                    // Nothing to fix; echo the original to stdout so the pipe works.
                    print!("{src}");
                    stdin_source = Some(src);
                }
                Err(e) => {
                    eprintln!(
                        "{} {}: {e}",
                        output::paint_stderr("fix failed", |s| s.yellow().bold().to_string()),
                        stdin_display.display()
                    );
                    // Echo original on error to avoid breaking the pipe.
                    print!("{src}");
                    stdin_source = Some(src);
                }
            }
        }
        let fix_targets: Vec<&PathBuf> = all_file_paths.iter().collect();
        for file_path in fix_targets {
            let source = match std::fs::read_to_string(file_path) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!(
                        "{} {}: {e}",
                        output::paint_stderr("fix failed", |s| s.yellow().bold().to_string()),
                        file_path.display()
                    );
                    continue;
                }
            };
            let input = CheckInput::new(file_path, &source);
            match engine::run_fix(&input, &active_rules, &config, args.unsafe_fixes) {
                Ok(Some(new_source)) => {
                    if let Err(e) = std::fs::write(file_path, &new_source) {
                        eprintln!(
                            "{} {}: {e}",
                            output::paint_stderr("fix failed", |s| s.yellow().bold().to_string()),
                            file_path.display()
                        );
                    } else {
                        eprintln!(
                            "{} {}",
                            output::paint_stderr("fixed", |s| s.green().bold().to_string()),
                            file_path.display()
                        );
                        cache.invalidate(file_path);
                        // Fixes may shift lines: carry the changed lines along.
                        if let Some(scope) = &mut scope {
                            scope.remap(file_path, &source, &new_source);
                        }
                        fixed_any = true;
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    eprintln!(
                        "{} {}: {e}",
                        output::paint_stderr("fix failed", |s| s.yellow().bold().to_string()),
                        file_path.display()
                    );
                }
            }
        }
    }

    if fixed_any && args.exit_non_zero_on_fix {
        std::process::exit(1);
    }

    if args.fix_only {
        std::process::exit(0);
    }

    // ── Check pass ────────────────────────────────────────────────────────
    if config.workers > 0 {
        let _ = rayon::ThreadPoolBuilder::new()
            .num_threads(config.workers)
            .build_global();
    }

    // Cache lookups run on the workers too: each is a `stat` per file. The
    // key is read before the file, so an edit made while it is being linted
    // leaves a stale key and the file is linted again next run.
    let results: Vec<(&PathBuf, Option<FileCacheKey>, Vec<Violation>)> = all_file_paths
        .par_iter()
        .map(|fp| {
            let key = FileCacheKey::from_path(fp);
            if let Some(cached) = key.as_ref().and_then(|k| cache.get(fp, k)) {
                return (fp, None, cached);
            }
            let viols = match std::fs::read_to_string(fp) {
                Ok(source) => {
                    let mut input = CheckInput::new(fp, &source);
                    input.ignore_noqa = config.ignore_noqa;
                    engine::run_check(&input, &active_rules, &config)
                }
                Err(_) => vec![],
            };
            (fp, key, viols)
        })
        .collect();

    let mut violations: HashMap<String, Vec<Violation>> = HashMap::new();
    for (fp, key, results) in results {
        // `key` is only set for files linted in this run.
        if let Some(key) = key {
            cache.set_linted(fp, &key, &results);
        }
        if !results.is_empty() {
            violations.insert(fp.to_string_lossy().to_string(), results);
        }
    }

    // stdin: always run uncached: there is no mtime key for stdin.
    if let Some(ref src) = stdin_source {
        let mut input = CheckInput::new(&stdin_display, src);
        input.ignore_noqa = config.ignore_noqa;
        let viols = engine::run_check(&input, &active_rules, &config);
        if !viols.is_empty() {
            violations.insert(stdin_display.to_string_lossy().into_owned(), viols);
        }
    }

    let _ = cache.persist();

    // Keep only violations that overlap the changed lines. Stdin input is
    // filtered only when `--stdin-filename` says which file it is.
    if let Some(scope) = &scope {
        let unnamed_stdin = wants_stdin && args.stdin_filename.is_none();
        violations.retain(|key, viols| {
            if unnamed_stdin && *key == stdin_display.to_string_lossy() {
                return true;
            }
            viols.retain(|v| scope.overlaps(Path::new(key), v.line, v.end_line));
            !viols.is_empty()
        });
    }

    // ── --add-noqa: annotate violations in-place, then exit 0 ──────────────────
    if args.add_noqa {
        let stdin_key = stdin_display.to_string_lossy().into_owned();
        let report_skipped = |path: &Path, skipped: &[usize]| {
            for line in skipped {
                eprintln!(
                    "{} {}:{line}: cannot add `# noqa` here (the line ends inside a string or \
after a `\\` continuation); suppress it on another line or fix it",
                    output::paint_stderr("warning:", |s| s.yellow().bold().to_string()),
                    path.display()
                );
            }
        };
        // stdin: always echo the source, annotated where it has violations.
        if let Some(ref src) = stdin_source {
            let viols = violations.get(&stdin_key).map_or(&[][..], Vec::as_slice);
            // Without `--stdin-filename` the input is Python; give it a
            // `.py` path so the comment check parses it as such.
            let noqa_path = if stdin_display.extension().is_some() {
                stdin_display.clone()
            } else {
                stdin_display.with_extension("py")
            };
            let added = add_noqa(&noqa_path, src, viols, args.noqa_reason.as_deref());
            report_skipped(&stdin_display, &added.skipped);
            print!("{}", added.source.as_deref().unwrap_or(src));
        }
        for (file_path_str, viols) in &violations {
            if wants_stdin && *file_path_str == stdin_key {
                continue;
            } else {
                let path = PathBuf::from(file_path_str);
                let src = match std::fs::read_to_string(&path) {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("error reading {}: {e}", path.display());
                        continue;
                    }
                };
                let added = add_noqa(&path, &src, viols, args.noqa_reason.as_deref());
                report_skipped(&path, &added.skipped);
                if let Some(modified) = added.source {
                    if let Err(e) = std::fs::write(&path, &modified) {
                        eprintln!("error writing {}: {e}", path.display());
                    }
                }
            }
        }
        std::process::exit(0);
    }

    // ── Reporting ───────────────────────────────────────────────────────────────────
    let reported = violations;

    let changed_files_level = args.changed_files_level.unwrap_or(level);
    let changed_files = changed_files_for(
        &reported,
        level,
        changed_files_level,
        output_format,
        scope.is_some(),
    );
    let exit_code = exit_code_for(&reported, &changed_files, level, changed_files_level);
    let (shown, hidden) = visible(&reported, &output_filter);
    print_violations(&shown, hidden, output_format, &active_rules);

    // --output-file: write the formatted output to disk using the selected format.
    if let Some(ref out_path) = args.output_file {
        let content = render_for_file(&shown, output_format);
        if let Some(parent) = out_path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        let _ = std::fs::write(out_path, content);
    }

    // Show hint after violations (suppressed in quiet/silent mode).
    if !reported.is_empty() && !effective_fix && !theme::is_quiet() {
        let argv: Vec<String> = std::env::args().skip(1).collect();
        let include_unsafe = has_unsafe_fixable(&reported, &active_rules);
        eprintln!("{}", format_fix_hint(&argv, include_unsafe));
    }

    if output_format == OutputFormat::Zuul {
        let path = args
            .output_path
            .clone()
            .or_else(|| config.zuul_output_path())
            .unwrap_or_else(|| PathBuf::from(DEFAULT_ZUUL_OUTPUT_PATH));
        if !emit_zuul_return_or_report(&path, &shown, &changed_files, &config.output.zuul) {
            std::process::exit(2);
        }
    }

    if args.statistics {
        let rule_names: HashMap<String, String> = active_rules
            .iter()
            .map(|r| (r.code().to_owned(), r.name().to_owned()))
            .collect();
        print_statistics(&shown, &rule_names);
    }

    // ── --watch: enter the file-watching loop (never returns) ───────────────
    if args.watch {
        let ctx = RecheckContext {
            active_rules: &active_rules,
            config: &config,
            output_format,
            output_filter: &output_filter,
            no_cache: args.no_cache || args.ignore_noqa,
        };
        run_watch_loop(&args.common.file_paths, &ctx, cache);
    }

    if args.exit_zero {
        std::process::exit(0);
    }
    std::process::exit(exit_code);
}

// ---------------------------------------------------------------------------
// Watch mode
// ---------------------------------------------------------------------------

/// Shared context passed to both [`run_watch_loop`] and [`recheck_batch`].
struct RecheckContext<'a> {
    active_rules: &'a [Box<dyn rules::Rule>],
    config: &'a config::Config,
    output_format: OutputFormat,
    output_filter: &'a config::OutputFilter,
    no_cache: bool,
}

/// Enter the file-watching loop.  Called after the initial check pass when
/// `-w` / `--watch` is set.  This function never returns; the process exits
/// when Ctrl-C delivers SIGINT or the watcher backend disconnects.
fn run_watch_loop(watch_paths: &[PathBuf], ctx: &RecheckContext<'_>, mut cache: Cache) -> ! {
    use notify::{Config as WatchConfig, RecommendedWatcher, RecursiveMode, Watcher};
    use std::collections::HashSet;
    use std::sync::mpsc;
    use std::time::Duration;

    let exclude_set = ctx.config.exclude_set();

    // Channel that receives raw notify events.
    let (tx, rx) = mpsc::channel::<notify::Result<notify::Event>>();
    let mut watcher = match RecommendedWatcher::new(
        move |res| {
            let _ = tx.send(res);
        },
        WatchConfig::default(),
    ) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("error: could not create file watcher: {e}");
            std::process::exit(1);
        }
    };

    let mut watched = 0usize;
    for path in watch_paths {
        if path.as_os_str() == "-" {
            continue; // stdin has no path to watch
        }
        match watcher.watch(path, RecursiveMode::Recursive) {
            Ok(()) => watched += 1,
            Err(e) => eprintln!("warning: could not watch {}: {e}", path.display()),
        }
    }
    eprintln!("Watching {watched} path(s) for changes \u{2014} press Ctrl-C to stop");

    // Debounce window: accumulate events for 150 ms, then flush.
    let debounce = Duration::from_millis(150);
    let mut pending: HashSet<PathBuf> = HashSet::new();

    loop {
        match rx.recv_timeout(debounce) {
            Ok(Ok(event)) => {
                for path in event.paths {
                    if is_watched_file(&path, exclude_set.as_ref(), ctx.config) {
                        pending.insert(path);
                    }
                }
            }
            Ok(Err(e)) => eprintln!("watch error: {e}"),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if !pending.is_empty() {
                    let batch: Vec<PathBuf> = pending.drain().collect();
                    recheck_batch(&batch, ctx, &mut cache);
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                eprintln!("File watcher disconnected.");
                std::process::exit(0);
            }
        }
    }
}

/// Should a change to `path` trigger a re-check in watch mode: a Python file
/// that still exists and is not excluded.
fn is_watched_file(
    path: &Path,
    exclude: Option<&globset::GlobSet>,
    config: &config::Config,
) -> bool {
    path.extension().is_some_and(|e| e == "py" || e == "pyi")
        && path.is_file()
        && !exclude.is_some_and(|gs| config.is_excluded(gs, path))
}

/// Re-check a batch of changed files and print incremental output to stderr.
fn recheck_batch(files: &[PathBuf], ctx: &RecheckContext<'_>, cache: &mut Cache) {
    let n = files.len();
    let s = if n == 1 { "" } else { "s" };
    eprintln!("\n\u{2500}\u{2500}\u{2500} {n} file{s} changed, rechecking \u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}");

    let mut violations: HashMap<String, Vec<Violation>> = HashMap::new();

    for file_path in files {
        cache.invalidate(file_path);

        let source = match std::fs::read_to_string(file_path) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("error reading {}: {e}", file_path.display());
                continue;
            }
        };
        let mut input = CheckInput::new(file_path, &source);
        input.ignore_noqa = ctx.config.ignore_noqa;
        let viols = engine::run_check(&input, ctx.active_rules, ctx.config);

        if !ctx.no_cache {
            if let Some(key) = FileCacheKey::from_path(file_path) {
                cache.set_linted(file_path, &key, &viols);
            }
        }
        if !viols.is_empty() {
            violations.insert(file_path.to_string_lossy().to_string(), viols);
        }
    }

    if !ctx.no_cache {
        let _ = cache.persist();
    }

    let (shown, hidden) = visible(&violations, ctx.output_filter);
    print_violations(&shown, hidden, ctx.output_format, ctx.active_rules);
    if violations.is_empty() {
        eprintln!("All checked files are clean \u{2713}");
    }
}

/// Invalid user rule definitions are a hard error (exit 2): silently skipping
/// them would give false greens in CI.
/// The settings in effect for `check --show-settings`, as a TOML document:
/// where they came from, then the merged `[konform]` settings.
fn settings_toml(config: &config::Config, rules: &[Box<dyn rules::Rule>], python: &Path) -> String {
    use toml::Value;
    let path = |p: &Path| Value::String(p.display().to_string());
    let strings =
        |items: &[String]| Value::Array(items.iter().cloned().map(Value::String).collect());

    let mut origin = toml::Table::new();
    if let Some(file) = &config.config_file {
        origin.insert("config-file".into(), path(file));
    }
    origin.insert(
        "extends".into(),
        Value::Array(config.extends.iter().map(|p| path(p)).collect()),
    );
    origin.insert("python".into(), path(python));
    origin.insert("src".into(), strings(&config.src));
    origin.insert(
        "enabled-rules".into(),
        strings(&engine::enabled_codes(rules, config)),
    );

    // Two documents so `[resolved]` comes first (tables print sorted).
    let mut resolved = toml::Table::new();
    resolved.insert("resolved".into(), Value::Table(origin));
    let mut settings = toml::Table::new();
    if let Ok(value) = Value::try_from(config) {
        settings.insert("konform".into(), value);
    }
    [resolved, settings]
        .iter()
        .map(|doc| toml::to_string_pretty(doc).unwrap_or_default())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Print problems with the config file itself as warnings, for commands
/// that can still do their job on the defaults.
fn warn_config_errors(config: &config::Config) {
    for e in &config.errors {
        eprintln!(
            "{} {e}",
            output::paint_stderr("warning:", |s| s.yellow().bold().to_string())
        );
    }
}

fn exit_on_config_errors(config: &config::Config, rules: &[Box<dyn rules::Rule>]) {
    let errors: Vec<String> = config
        .errors
        .iter()
        .cloned()
        .chain(
            rules
                .iter()
                .flat_map(|r| r.config_errors(config.rule_config(r.config_name()))),
        )
        .collect();
    if errors.is_empty() {
        return;
    }
    for e in &errors {
        eprintln!(
            "{} {e}",
            output::paint_stderr("error:", |s| s.red().bold().to_string())
        );
    }
    std::process::exit(2);
}

fn run_ast(args: cli::AstArgs) {
    let source = match std::fs::read_to_string(&args.file) {
        Ok(s) => s,
        Err(e) => {
            eprintln!(
                "{} cannot read {}: {e}",
                output::paint_stderr("error:", |s| s.red().bold().to_string()),
                args.file.display()
            );
            std::process::exit(2);
        }
    };
    let ctx = rules::FileContext::from_source(args.file.clone(), source);
    match rules::kst::dump_ast(&ctx) {
        Ok(tree) => print!("{tree}"),
        Err(e) => {
            eprintln!(
                "{} {}: {e}",
                output::paint_stderr("error:", |s| s.red().bold().to_string()),
                args.file.display()
            );
            std::process::exit(1);
        }
    }
}

fn run_rule_tests(
    config: &config::Config,
    all: &[Box<dyn rules::Rule>],
    only: Option<&std::collections::HashSet<&str>>,
) -> ! {
    let reports: Vec<_> = all
        .iter()
        .flat_map(|r| r.self_tests(config.rule_config(r.config_name())))
        .filter(|r| only.is_none_or(|codes| codes.contains(r.code.as_str())))
        .collect();
    let mut failed = 0;
    for r in &reports {
        let total = r.passed + r.failures.len();
        if !r.failures.is_empty() {
            failed += r.failures.len();
            println!(
                "{:8}  {}  {}/{total} passed",
                r.code,
                output::paint_stdout("FAIL", |s| s.red().bold().to_string()),
                r.passed
            );
            for f in &r.failures {
                println!("          {f}");
            }
        } else if total == 0 {
            println!(
                "{:8}  {}  no test.valid / test.invalid / test.fixed snippets",
                r.code,
                output::paint_stdout("skip", |s| s.yellow().to_string())
            );
        } else {
            println!(
                "{:8}  {}    {total} passed",
                r.code,
                output::paint_stdout("ok", |s| s.green().to_string())
            );
        }
    }
    if reports.is_empty() {
        if only.is_some() {
            // A typo in --tags must not pass as "nothing to test".
            eprintln!(
                "{} no user-defined rule carries any of the given tags",
                output::paint_stderr("error:", |s| s.red().bold().to_string())
            );
            std::process::exit(2);
        }
        println!("No user-defined rules found.");
    }
    std::process::exit(i32::from(failed > 0));
}

fn run_rule(args: RuleArgs, isolated: bool) {
    if let Some(kind) = args.schema {
        let schema = match kind {
            cli::SchemaKind::Rules => rules::kst::rules_schema(),
            cli::SchemaKind::Catalog => rules::catalog::schema(),
        };
        println!(
            "{}",
            serde_json::to_string_pretty(&schema).unwrap_or_default()
        );
        std::process::exit(0);
    }
    // Same config discovery as `check`, so user-defined rules show up.
    let config = if isolated {
        config::Config::default()
    } else {
        let cwd = std::env::current_dir().unwrap_or_default();
        load_config(Some(&cwd), None)
    };
    if !args.test {
        warn_config_errors(&config);
    }
    let probe = Arc::new(ModuleProbe::default());
    let all = all_rules(probe, config.config_dir.clone());
    // Each doc paired with its rule's `opt_in`, in rule order.
    let all_paired: Vec<(rules::RuleDoc, bool)> = all
        .iter()
        .flat_map(|r| {
            r.catalog(config.rule_config(r.config_name()))
                .into_iter()
                .map(move |d| (d, r.opt_in()))
        })
        .collect();
    // `--tags` narrows --list and --test only; --explain looks up any code.
    let paired: Vec<(rules::RuleDoc, bool)> = all_paired
        .iter()
        .filter(|(d, _)| args.tags.is_empty() || d.tags.iter().any(|t| args.tags.contains(t)))
        .cloned()
        .collect();
    let docs: Vec<&rules::RuleDoc> = paired.iter().map(|(d, _)| d).collect();

    if args.list {
        match args.format {
            cli::RuleFormat::Text => {
                let unselected: std::collections::HashSet<String> =
                    engine::unselected_user_rules(&all, &config)
                        .into_iter()
                        .map(|u| u.code)
                        .collect();
                for doc in docs.iter().filter(|d| {
                    args.select.is_empty()
                        || args.select.iter().any(|p| d.code.starts_with(p.as_str()))
                }) {
                    let marker = if unselected.contains(&doc.code) {
                        "  (not selected)"
                    } else {
                        ""
                    };
                    println!(
                        "{:8}  {:<10}  {:<24}  {}: {}{marker}",
                        doc.code, doc.category, doc.config_name, doc.name, doc.description,
                    );
                }
            }
            fmt => {
                let cat = rules::catalog::build(&paired, &config, &args.select);
                print_catalog(&cat, fmt);
            }
        }
        std::process::exit(0);
    }

    if args.test {
        exit_on_config_errors(&config, &all);
        let codes: std::collections::HashSet<&str> = docs.iter().map(|d| d.code.as_str()).collect();
        run_rule_tests(&config, &all, (!args.tags.is_empty()).then_some(&codes));
    }

    if let Some(code) = &args.explain {
        match all_paired
            .iter()
            .map(|(d, _)| d)
            .find(|d| d.code == code.as_str())
        {
            Some(doc) => {
                match args.format {
                    cli::RuleFormat::Text => print!(
                        "{}",
                        explain_output(&doc.explain, output::stdout_colors_enabled())
                    ),
                    cli::RuleFormat::Markdown => println!("{}", doc.explain.trim_end()),
                    cli::RuleFormat::Json => {
                        let one: Vec<_> = all_paired
                            .iter()
                            .filter(|(d, _)| d.code == doc.code)
                            .cloned()
                            .collect();
                        let cat = rules::catalog::build(&one, &config, &[]);
                        print_catalog(&cat, cli::RuleFormat::Json);
                    }
                }
                std::process::exit(0);
            }
            None => {
                eprintln!("Unknown rule: {code}");
                eprintln!("Run `konform rule --list` to see all available rules.");
                std::process::exit(2);
            }
        }
    }

    eprintln!("Use --list, --explain <CODE>, --test or --schema.");
    std::process::exit(1);
}

fn print_catalog(cat: &rules::catalog::Catalog, format: cli::RuleFormat) {
    match format {
        cli::RuleFormat::Markdown => print!("{}", rules::catalog::render_markdown(cat)),
        _ => println!("{}", serde_json::to_string_pretty(cat).unwrap_or_default()),
    }
}

/// What `rule --explain` prints: the Markdown rendered for a colour terminal,
/// or the raw Markdown otherwise (piped, `--color never`) so it can be saved
/// as-is.
fn explain_output(explain: &str, color: bool) -> String {
    if color {
        markdown::render(explain, markdown::terminal_width(), true)
    } else {
        format!("{explain}\n")
    }
}

/// Write the generated reference docs (rules, CLI, environment variables)
/// into `dir`. Independent of any project config: only the built-in rules.
fn generate_docs(dir: &Path) -> std::io::Result<()> {
    let all = all_rules(Arc::new(ModuleProbe::default()), None);
    rules::docs::generate(&all, &dir.join("rules"))?;
    cli_docs::generate(dir)
}

fn run_generate_docs(dir: &Path) {
    if let Err(err) = generate_docs(dir) {
        eprintln!("Failed to write docs to {}: {err}", dir.display());
        std::process::exit(2);
    }
}

fn run_completions(args: cli::CompletionsArgs) {
    let mut cmd = Cli::command();
    clap_complete::generate(args.shell, &mut cmd, "konform", &mut std::io::stdout());
}

fn run_version() {
    println!("konform {}", env!("CARGO_PKG_VERSION"));
}

// ---------------------------------------------------------------------------
// init templates
// ---------------------------------------------------------------------------

/// Rule category prefixes registered with external linters (e.g. ruff `external`).
const RULE_CATEGORIES: &[&str] = &["KIS", "KPT", "KST"];

/// Default content written to a new `konform.toml`.
/// Only non-default settings are included; everything else is left as a comment.
const KONFORM_TOML: &str = r#"# konform.toml: project linting configuration
# Run `konform rule --list` to see available rules.
# Run `konform rule --explain KIS001` for detailed documentation.

[konform]

[konform.lint.module-only-imports]
# Extend the built-in exceptions (__future__, typing, typing_extensions,
# collections.abc) if your project has additional exempted modules:
# exceptions = ["mycompany.compat"]

[konform.lint.import-alias-policy]
# Defaults to level = "warning"; uncomment to make it a hard error:
# level = "error"

[konform.lint.user-defined-patterns]
# rules-file = "konform_rules.toml"  # the one file for patterns and structural rules
"#;

/// Section appended to an existing `pyproject.toml` that has no `[tool.konform]`.
const PYPROJECT_APPEND: &str = r#"
[tool.konform]

[tool.konform.lint.module-only-imports]
# Extend the built-in exceptions (__future__, typing, typing_extensions,
# collections.abc) if your project has additional exempted modules:
# exceptions = ["mycompany.compat"]

[tool.konform.lint.import-alias-policy]
# Defaults to level = "warning"; uncomment to make it a hard error:
# level = "error"

[tool.konform.lint.user-defined-patterns]
# rules-file = "konform_rules.toml"  # the one file for patterns and structural rules
"#;

/// Default `konform_rules.toml` with example patterns.
const PATTERNS_TOML: &str = r#"# konform_rules.toml: user-defined patterns (KPT) and structural rules (KST)
# Auto-discovered when placed alongside pyproject.toml / konform.toml.
# Patterns are [[patterns]] tables; structural rules are [[patterns]] tables.
# Run `konform rule --explain KPT001` for full documentation.

# ── Debugging artefacts ─────────────────────────────────────────────────────

[[patterns]]
id      = "KPT001"
message = "Remove bare print(): use the project logger instead."
pattern = '^\\s*print\\s*\\('
files   = ["src/**/*.py"]
level   = "warning"

[[patterns]]
id      = "KPT002"
message = "Remove breakpoint(): debugging artefact must not be committed."
pattern = '^\\s*breakpoint\\s*\\(\\s*\\)'
level   = "error"

# ── Code hygiene ────────────────────────────────────────────────────────────

[[patterns]]
id      = "KPT010"
message = "Resolve or ticket this TODO before merging."
pattern = '#\\s*TODO'
files   = ["src/**/*.py"]
level   = "warning"
"#;

// ---------------------------------------------------------------------------
// run_init
// ---------------------------------------------------------------------------

fn run_init(args: InitArgs) {
    let dir = args.path.canonicalize().unwrap_or(args.path.clone());
    init_config(&dir, args.force, args.diff);
    if !args.no_patterns {
        init_patterns(&dir, args.diff);
    }
    init_ruff_compat(&dir, args.diff);
}

/// Write or append the konform configuration (or show a diff when `dry_run`).
fn init_config(dir: &std::path::Path, force: bool, dry_run: bool) {
    let pyproject = dir.join("pyproject.toml");
    let konform_toml = dir.join("konform.toml");

    // konform.toml already exists
    if konform_toml.is_file() && !force {
        eprintln!("note: konform.toml already exists. Run with --force to overwrite.");
        return;
    }

    if pyproject.is_file() && !force {
        let content = std::fs::read_to_string(&pyproject).unwrap_or_default();
        if has_konform_table(&content) {
            eprintln!(
                "note: [tool.konform] already in pyproject.toml. Run with --force to create konform.toml."
            );
            return;
        }
        let updated = insert_section(&content, PYPROJECT_APPEND);
        if dry_run {
            print_file_diff(&pyproject, &content, &updated);
        } else {
            if let Err(e) = std::fs::write(&pyproject, &updated) {
                eprintln!("error: failed to update pyproject.toml: {e}");
                std::process::exit(1);
            }
            eprintln!("Updated pyproject.toml: added [tool.konform]");
        }
        return;
    }

    // Create (or overwrite) konform.toml.
    if dry_run {
        print_file_diff(&konform_toml, "", KONFORM_TOML);
    } else {
        if let Err(e) = std::fs::write(&konform_toml, KONFORM_TOML) {
            eprintln!("error: failed to create konform.toml: {e}");
            std::process::exit(1);
        }
        eprintln!("Created konform.toml");
    }
}

/// Whether `content` already has a `[tool.konform]` table or sub-table.
fn has_konform_table(content: &str) -> bool {
    content.lines().any(|line| {
        line.trim()
            .strip_prefix("[tool.konform")
            .is_some_and(|rest| rest.starts_with(']') || rest.starts_with('.'))
    })
}

/// The table name of a TOML header line (`[a.b]` / `[[a.b]]`), if `line` is one.
fn toml_header(line: &str) -> Option<&str> {
    let line = line.trim();
    let inner = line.strip_prefix('[')?;
    let inner = inner.strip_prefix('[').unwrap_or(inner);
    let end = inner.find(']')?;
    let (name, rest) = inner.split_at(end);
    let rest = rest.trim_start_matches(']').trim();
    let plain = name
        .chars()
        .all(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '-' | '"' | '\'' | ' '));
    (plain && (rest.is_empty() || rest.starts_with('#'))).then(|| name.trim())
}

fn is_ruff_table(name: &str) -> bool {
    name == "tool.ruff" || name.starts_with("tool.ruff.")
}

/// Add `section` to the TOML `content`.
///
/// When `content` has `[tool.ruff…]` tables, the section goes right after the
/// last of them (before whatever follows); otherwise it is appended. Either
/// way it is separated from its neighbours by exactly one blank line, and the
/// result ends in a single newline.
fn insert_section(content: &str, section: &str) -> String {
    let section = section.trim_matches('\n');
    let lines: Vec<&str> = content.lines().collect();
    let headers: Vec<(usize, &str)> = lines
        .iter()
        .enumerate()
        .filter_map(|(i, l)| toml_header(l).map(|name| (i, name)))
        .collect();
    let Some(last_ruff) = headers.iter().rposition(|(_, n)| is_ruff_table(n)) else {
        return match content.trim_end() {
            "" => format!("{section}\n"),
            existing => format!("{existing}\n\n{section}\n"),
        };
    };
    // The last ruff block runs until the next header (or the end of the file).
    let end = headers.get(last_ruff + 1).map_or(lines.len(), |(i, _)| *i);
    let before = lines[..end].join("\n");
    let after = lines[end..].join("\n");
    let mut out = format!("{}\n\n{section}\n", before.trim_end());
    if !after.trim().is_empty() {
        out.push('\n');
        out.push_str(after.trim_end());
        out.push('\n');
    }
    out
}

/// Create `konform_rules.toml` in `dir` (or show a diff when `dry_run`).
fn init_patterns(dir: &std::path::Path, dry_run: bool) {
    let file = dir.join("konform_rules.toml");
    if file.is_file() || dir.join("konform_patterns.toml").is_file() {
        return; // never overwrite existing rules or patterns
    }
    if dry_run {
        print_file_diff(&file, "", PATTERNS_TOML);
    } else if let Err(e) = std::fs::write(&file, PATTERNS_TOML) {
        eprintln!("error: failed to create konform_rules.toml: {e}");
    } else {
        eprintln!("Created konform_rules.toml");
    }
}

/// `konform migrate`: fold `konform_patterns.*` into the single rules file.
fn run_migrate(args: MigrateArgs) {
    let dir = args.path.canonicalize().unwrap_or(args.path.clone());
    let config = load_config(Some(&dir), None);
    let dir = config.config_dir.clone().unwrap_or(dir);
    let plan = match konform::migrate_rules::plan(&dir, config.rules_file.as_deref()) {
        Ok(Some(plan)) => plan,
        Ok(None) => {
            eprintln!("Nothing to migrate: no konform_patterns.toml or .yaml found.");
            return;
        }
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    };
    if args.diff {
        print_file_diff(&plan.target, &plan.old_target, &plan.new_target);
        eprintln!("Would remove {}", plan.source.display());
        return;
    }
    if let Err(e) = konform::migrate_rules::apply(&plan) {
        eprintln!("error: {e}");
        std::process::exit(2);
    }
    eprintln!(
        "Moved patterns from {} into {}",
        plan.source.display(),
        plan.target.display()
    );
}

/// Print a unified diff between `before` and `after` labelled with `path`.
fn print_file_diff(path: &std::path::Path, before: &str, after: &str) {
    use similar::TextDiff;
    let label = path.display().to_string();
    let before_label = if before.is_empty() {
        "/dev/null".to_owned()
    } else {
        label.clone()
    };
    let diff = TextDiff::from_lines(before, after);
    let text = diff
        .unified_diff()
        .header(&before_label, &label)
        .to_string();
    if !text.is_empty() {
        print!("{text}");
    }
}

/// Detect ruff configuration and add konform rule categories to its `external`
/// list so that `# noqa: KIS001` comments are not stripped by `ruff --fix`.
fn init_ruff_compat(dir: &std::path::Path, dry_run: bool) {
    let ext_value = {
        let quoted: Vec<String> = RULE_CATEGORIES.iter().map(|c| format!("\"{c}\"")).collect();
        format!("[{}]", quoted.join(", "))
    };
    let ext_line = format!("external = {ext_value}");

    // Check pyproject.toml for a ruff section.
    let pyproject = dir.join("pyproject.toml");
    if pyproject.is_file() {
        let content = std::fs::read_to_string(&pyproject).unwrap_or_default();
        if content.contains("[tool.ruff]") || content.contains("[tool.ruff.") {
            patch_ruff_config(&pyproject, &content, &ext_line, "[tool.ruff.lint]", dry_run);
            return;
        }
    }

    // Check standalone ruff.toml / .ruff.toml.
    for name in &["ruff.toml", ".ruff.toml"] {
        let path = dir.join(name);
        if path.is_file() {
            let content = std::fs::read_to_string(&path).unwrap_or_default();
            patch_ruff_config(&path, &content, &ext_line, "[lint]", dry_run);
            return;
        }
    }
    // No ruff config found: nothing to do.
}

/// Attempt to add `external = ["KIS", "KPT", "KST"]` to a ruff config file.
///
/// Strategy:
/// * If `external` is already present → skip (already configured).
/// * If `lint_section` header is present → the section exists with other settings;
///   inserting mid-section is unsafe without a TOML parser, so print a note.
/// * Otherwise → append the complete `lint_section` block with `external`.
fn patch_ruff_config(
    path: &std::path::Path,
    content: &str,
    ext_line: &str,
    lint_section: &str,
    dry_run: bool,
) {
    if content.contains("external") {
        // Already configured: nothing to add.
        return;
    }

    if content.contains(lint_section) {
        // Section exists but without `external`; unsafe to insert without a
        // TOML parser: tell the user what to add manually.
        eprintln!(
            "note: add to {lint_section} in {}: {ext_line}",
            path.display()
        );
        return;
    }

    // Safe to append a new section.
    let updated = insert_section(content, &format!("{lint_section}\n{ext_line}\n"));
    if dry_run {
        print_file_diff(path, content, &updated);
    } else {
        if let Err(e) = std::fs::write(path, &updated) {
            eprintln!("error: failed to update {}: {e}", path.display());
        } else {
            eprintln!(
                "Updated {}: added {lint_section} external for konform codes",
                path.display()
            );
        }
    }
}

/// Why `clean` must not delete `cache_path`, or `None` when it is safe.
///
/// Only canonical forms are compared; if any of them cannot be resolved the
/// removal cannot be proven safe, so it is refused.
fn clean_refusal(cache_path: &Path, repo_root: &Path, cwd: &Path) -> Option<&'static str> {
    let Ok(target) = cache_path.canonicalize() else {
        return Some("its location could not be resolved");
    };
    for protected in [repo_root, cwd] {
        match protected.canonicalize() {
            Ok(p) if p.starts_with(&target) => {
                return Some(
                    "it is the repository root, the current directory, or one of their ancestors",
                );
            }
            Ok(_) => {}
            Err(_) => {
                return Some("the repository root or current directory could not be resolved");
            }
        }
    }
    if !cache_path.join("CACHEDIR.TAG").is_file() {
        return Some(
            "it does not contain a CACHEDIR.TAG, so it does not look like a konform cache",
        );
    }
    None
}

fn run_clean(args: CleanArgs) {
    let cwd = std::env::current_dir().unwrap_or_default();
    let config = load_config(Some(&cwd), args.config.as_deref());
    warn_config_errors(&config);
    let repo_root = find_repo_root(&cwd).unwrap_or_else(|| cwd.clone());
    // `check` anchors the repo root on its target path, so older versions may
    // have left the cache below the cwd instead of the repo root.
    let mut cache_path = repo_root.join(&config.cache_dir);
    if !cache_path.exists() {
        let local = cwd.join(&config.cache_dir);
        if local.join("CACHEDIR.TAG").is_file() {
            cache_path = local;
        }
    }
    if !cache_path.exists() {
        eprintln!("Cache directory not found: {}", cache_path.display());
        return;
    }
    if let Some(why) = clean_refusal(&cache_path, &repo_root, &cwd) {
        eprintln!("error: refusing to remove {}: {why}", cache_path.display());
        std::process::exit(1);
    }
    match std::fs::remove_dir_all(&cache_path) {
        Ok(()) => eprintln!("Removed cache directory: {}", cache_path.display()),
        Err(e) => {
            eprintln!("error: failed to remove cache: {e}");
            std::process::exit(1);
        }
    }
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

/// Let a closed output pipe end the process quietly, as it does for `cat`.
///
/// Rust ignores SIGPIPE, so `konform check --output-format json | head`
/// used to panic with "failed printing to stdout: Broken pipe" once `head`
/// exited. Restoring the default action makes the kernel end the process
/// instead. The language server keeps Rust's default: there a closed pipe
/// is an I/O error that `lsp-server` reports and the server shuts down.
fn restore_default_sigpipe() {
    #[cfg(unix)]
    // SAFETY: called on the main thread before any other thread starts;
    // `signal` with SIG_DFL has no other preconditions.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
}

fn main() {
    let mut args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    inject_default_subcommand(&mut args);
    let cli = Cli::parse_from(args);

    // Initialise colour and log-level preferences before any output.
    theme::init_colors(cli.color);
    let log_level = if cli.silent {
        theme::LogLevel::Silent
    } else if cli.quiet {
        theme::LogLevel::Quiet
    } else if cli.verbose {
        theme::LogLevel::Verbose
    } else {
        theme::LogLevel::Default
    };
    theme::init_log_level(log_level);

    // Expose --isolated for config loading.
    let isolated = cli.isolated;

    if !matches!(cli.command, Some(Command::Server) | None) {
        restore_default_sigpipe();
    }

    match cli.command {
        Some(Command::Server) | None => lsp::run(),
        Some(Command::Check(a)) => run_check(*a, isolated),
        Some(Command::Rule(a)) => run_rule(a, isolated),
        Some(Command::GenerateDocs { dir }) => run_generate_docs(&dir),
        Some(Command::Ast(a)) => run_ast(a),
        Some(Command::Version) => run_version(),
        Some(Command::Clean(a)) => run_clean(a),
        Some(Command::Init(a)) => run_init(a),
        Some(Command::Migrate(a)) => run_migrate(a),
        Some(Command::Completions(a)) => run_completions(a),
    }
}

// ---------------------------------------------------------------------------
// Unit tests for add_noqa helpers
// ---------------------------------------------------------------------------

#[cfg(test)]
mod watch_tests {
    use super::*;

    #[test]
    fn watch_mode_rechecks_existing_python_files_that_are_not_excluded() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("gen")).unwrap();
        for name in ["a.py", "gen/b.py", "notes.txt"] {
            std::fs::write(dir.path().join(name), "x = 1\n").unwrap();
        }
        let config = config::Config {
            exclude: vec!["gen".into()],
            config_dir: Some(dir.path().to_path_buf()),
            ..config::Config::default()
        };
        let exclude = config.exclude_set();
        let watched =
            |name: &str| is_watched_file(&dir.path().join(name), exclude.as_ref(), &config);
        assert!(watched("a.py"));
        assert!(!watched("gen/b.py"), "excluded directory");
        assert!(!watched("notes.txt"), "not Python");
        assert!(!watched("gone.py"), "deleted files have nothing to check");
        // Without any exclude everything Python counts.
        assert!(is_watched_file(&dir.path().join("gen/b.py"), None, &config));
    }

    #[test]
    fn watch_mode_accepts_pyi_stubs() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("stub.pyi"), "x: int\n").unwrap();
        let config = config::Config::default();
        assert!(is_watched_file(&dir.path().join("stub.pyi"), None, &config));
    }
}

#[cfg(test)]
mod noqa_tests {
    use super::*;

    fn viol(rule: &str, line: usize) -> Violation {
        Violation::for_test(rule, line, "test")
    }

    // changed_files_for ------------------------------------------------------

    #[test]
    fn changed_files_are_not_needed_without_violations_or_a_separate_level() {
        let none = HashMap::new();
        let some = HashMap::from([("a.py".to_owned(), vec![viol("KIS001", 1)])]);
        for (reported, changed_level, format) in [
            (&none, Level::Warning, OutputFormat::Zuul),
            (&some, Level::Error, OutputFormat::Full),
            (&some, Level::Error, OutputFormat::Json),
        ] {
            let changed = changed_files_for(reported, Level::Error, changed_level, format, false);
            assert!(changed.files.is_empty());
        }
    }

    #[test]
    fn changed_files_are_asked_from_git_when_they_route_violations() {
        let some = HashMap::from([("a.py".to_owned(), vec![viol("KIS001", 1)])]);
        for (changed_level, format) in [
            (Level::Warning, OutputFormat::Full),
            (Level::Error, OutputFormat::Zuul),
        ] {
            // Whatever git reports here, it must match a direct query.
            let changed = changed_files_for(&some, Level::Error, changed_level, format, false);
            assert_eq!(changed.files, get_changed_files().files);
        }
    }

    #[test]
    fn recheck_batch_lints_the_changed_files() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("mod.py");
        std::fs::write(&file, "from os.path import join\n").unwrap();
        let config = config::Config::default();
        let active_rules = rules::all_rules(Arc::new(module_probe::ModuleProbe::default()), None);
        let ctx = RecheckContext {
            active_rules: &active_rules,
            config: &config,
            output_format: OutputFormat::Json,
            output_filter: &config::OutputFilter::default(),
            no_cache: false,
        };
        let mut cache = Cache::open(
            dir.path().to_path_buf(),
            &dir.path().join(".cache"),
            false,
            "error",
            &[],
            &[],
            0,
            0,
        );
        recheck_batch(std::slice::from_ref(&file), &ctx, &mut cache);
        assert!(cache
            .get(&file, &FileCacheKey::from_path(&file).unwrap())
            .is_some());
    }

    // add_noqa: lines that can't take a comment ------------------------------

    #[test]
    fn add_noqa_skips_lines_ending_inside_a_string() {
        let src = "x = f(\"\"\"a\nb\"\"\")\ny = 1\n";
        let added = add_noqa(
            Path::new("x.py"),
            src,
            &[viol("KPT001", 1), viol("KPT001", 3)],
            None,
        );
        assert_eq!(added.skipped, [1]);
        assert_eq!(
            added.source.as_deref(),
            Some("x = f(\"\"\"a\nb\"\"\")\ny = 1  # noqa: KPT001\n")
        );
    }

    #[test]
    fn add_noqa_ignores_violations_past_the_end_of_the_file() {
        let src = "x = 1\n";
        let added = add_noqa(Path::new("x.py"), src, &[viol("KPT001", 7)], None);
        assert!(added.skipped.is_empty());
        assert_eq!(added.source, None);
    }

    #[test]
    fn add_noqa_leaves_lines_a_bare_noqa_already_covers() {
        let src = "x = 1  # noqa\ny = 2\n";
        let viols = [viol("KPT001", 1), viol("KPT001", 2)];
        let added = add_noqa(Path::new("x.py"), src, &viols, None);
        assert_eq!(
            added.source.as_deref(),
            Some("x = 1  # noqa\ny = 2  # noqa: KPT001\n")
        );
        // Nothing to do at all when the only line is already covered.
        let added = add_noqa(Path::new("x.py"), "x = 1  # noqa\n", &viols[..1], None);
        assert_eq!(added.source, None);
        assert!(added.skipped.is_empty());
    }

    #[test]
    fn add_noqa_skips_continuation_lines() {
        let src = "x = 1 + \\\n    2\n";
        let added = add_noqa(Path::new("x.py"), src, &[viol("KPT001", 1)], None);
        assert_eq!(added.skipped, [1]);
        assert_eq!(added.source, None);
    }

    #[test]
    fn add_noqa_preserves_crlf_line_endings() {
        let src = "from os.path import join\r\nx = 1\r\n";
        let added = add_noqa(Path::new("x.py"), src, &[viol("KIS001", 1)], None);
        assert_eq!(
            added.source.as_deref(),
            Some("from os.path import join  # noqa: KIS001\r\nx = 1\r\n")
        );
    }

    #[test]
    fn add_noqa_does_not_parse_non_python_files_as_python() {
        // KPT can lint other file types; a plain text line always takes it.
        let added = add_noqa(
            Path::new("notes.txt"),
            "TODO: x\n",
            &[viol("KPT010", 1)],
            None,
        );
        assert!(added.skipped.is_empty());
        assert_eq!(added.source.as_deref(), Some("TODO: x  # noqa: KPT010\n"));
    }

    // merge_noqa ---------------------------------------------------------------

    #[test]
    fn merge_noqa_no_existing_appends_comment() {
        let mut changed = false;
        let codes = ["KIS001".to_owned()].into_iter().collect();
        let result = merge_noqa("from os.path import join", &codes, None, &mut changed);
        assert_eq!(result, "from os.path import join  # noqa: KIS001");
        assert!(changed);
    }

    #[test]
    fn insert_section_appends_with_one_blank_line() {
        for existing in [
            "[project]\nx = 1\n",
            "[project]\nx = 1",
            "[project]\nx = 1\n\n\n",
        ] {
            assert_eq!(
                insert_section(existing, "\n[tool.konform]\n"),
                "[project]\nx = 1\n\n[tool.konform]\n"
            );
        }
        assert_eq!(insert_section("", "[tool.konform]\n"), "[tool.konform]\n");
    }

    #[test]
    fn insert_section_goes_after_the_last_ruff_block() {
        let src = "[project]\nx = 1\n\n[tool.ruff]\nline-length = 100\n\n\
                   [tool.ruff.lint]\nselect = [\"E\"]\n\n[tool.pytest]\nq = 1\n";
        assert_eq!(
            insert_section(src, "[tool.konform]\n"),
            "[project]\nx = 1\n\n[tool.ruff]\nline-length = 100\n\n\
             [tool.ruff.lint]\nselect = [\"E\"]\n\n[tool.konform]\n\n[tool.pytest]\nq = 1\n"
        );
    }

    #[test]
    fn insert_section_after_non_contiguous_ruff_blocks() {
        let src = "[tool.ruff]\na = 1\n[tool.black]\nb = 2\n[tool.ruff.format]\nc = 3\n[tool.mypy]\nd = 4\n";
        let out = insert_section(src, "[tool.konform]");
        assert!(
            out.contains("c = 3\n\n[tool.konform]\n\n[tool.mypy]"),
            "{out}"
        );
    }

    #[test]
    fn insert_section_ignores_array_values_that_look_like_headers() {
        let src = "[tool.ruff]\nx = [\n  [\"a\", \"b\"],\n]\n[tool.other]\ny = 1\n";
        let out = insert_section(src, "[tool.konform]");
        assert!(out.contains("]\n\n[tool.konform]\n\n[tool.other]"), "{out}");
    }

    #[test]
    fn explain_output_renders_only_with_colour() {
        let md = "# Title\n\n`code`\n";
        assert_eq!(explain_output(md, false), format!("{md}\n"));
        let rendered = explain_output(md, true);
        assert!(
            rendered.contains('\u{1b}') && !rendered.contains("# "),
            "{rendered:?}"
        );
    }

    #[test]
    fn generate_docs_writes_rules_and_reference_pages() {
        let dir = tempfile::tempdir().unwrap();
        generate_docs(dir.path()).unwrap();
        for page in [
            "rules/index.md",
            "rules/default.md",
            "rules/kis001.md",
            "reference/cli.md",
            "reference/environment-variables.md",
        ] {
            assert!(dir.path().join(page).is_file(), "{page} missing");
        }
    }

    #[test]
    fn generate_docs_fails_when_the_target_is_not_a_directory() {
        let file = tempfile::NamedTempFile::new().unwrap();
        assert!(generate_docs(file.path()).is_err());
    }

    #[test]
    fn merge_noqa_foreign_code_merges_sorted() {
        let mut changed = false;
        let codes = ["KIS001".to_owned()].into_iter().collect();
        let result = merge_noqa("code()  # noqa: E501", &codes, None, &mut changed);
        assert_eq!(result, "code()  # noqa: E501, KIS001");
        assert!(changed);
    }

    #[test]
    fn merge_noqa_code_already_present_unchanged() {
        let mut changed = false;
        let codes = ["KIS001".to_owned()].into_iter().collect();
        let result = merge_noqa("code()  # noqa: KIS001", &codes, None, &mut changed);
        assert_eq!(result, "code()  # noqa: KIS001");
        assert!(!changed);
    }

    #[test]
    fn merge_noqa_bare_noqa_unchanged() {
        let mut changed = false;
        let codes = ["KIS001".to_owned()].into_iter().collect();
        let result = merge_noqa("code()  # noqa", &codes, None, &mut changed);
        assert_eq!(result, "code()  # noqa");
        assert!(!changed);
    }

    #[test]
    fn merge_noqa_multiple_codes_sorted() {
        let mut changed = false;
        let codes = ["KPT001".to_owned(), "KIS001".to_owned()]
            .into_iter()
            .collect();
        let result = merge_noqa("code()", &codes, None, &mut changed);
        assert_eq!(result, "code()  # noqa: KIS001, KPT001");
        assert!(changed);
    }

    #[test]
    fn merge_noqa_trailing_comment_after_codes_preserved_prefix() {
        // A reason after the code list survives the merge.
        let mut changed = false;
        let codes = ["KIS001".to_owned()].into_iter().collect();
        let result = merge_noqa(
            "code()  # noqa: E501  # intentional",
            &codes,
            None,
            &mut changed,
        );
        assert_eq!(result, "code()  # noqa: E501, KIS001  # intentional");
        assert!(changed);
    }

    #[test]
    fn add_noqa_source_skips_knq001() {
        let src = "x = 1  # noqa: E501\n";
        assert!(add_noqa_to_source(src, &[viol("KNQ001", 1)], None).is_none());
    }

    // add_noqa_to_source -------------------------------------------------------

    #[test]
    fn add_noqa_source_ignores_violations_without_a_line_or_rule() {
        let viols = vec![viol("", 1), viol("KIS001", 0)];
        assert!(add_noqa_to_source("import os\n", &viols, None).is_none());
    }

    #[test]
    fn add_noqa_source_no_violations_returns_none() {
        assert!(add_noqa_to_source("import os\n", &[], None).is_none());
    }

    #[test]
    fn add_noqa_source_appends_comment() {
        let viols = vec![viol("KIS001", 1)];
        let result = add_noqa_to_source("from os.path import join\n", &viols, None).unwrap();
        assert_eq!(result, "from os.path import join  # noqa: KIS001\n");
    }

    #[test]
    fn add_noqa_source_merges_foreign_noqa() {
        let viols = vec![viol("KIS001", 1)];
        let src = "from os.path import join  # noqa: E501\n";
        let result = add_noqa_to_source(src, &viols, None).unwrap();
        assert_eq!(result, "from os.path import join  # noqa: E501, KIS001\n");
    }

    #[test]
    fn add_noqa_source_preserves_trailing_newline() {
        let viols = vec![viol("KIS001", 1)];
        let result = add_noqa_to_source("from os.path import join\n", &viols, None).unwrap();
        assert!(result.ends_with('\n'));
    }

    #[test]
    fn add_noqa_source_no_trailing_newline() {
        let viols = vec![viol("KIS001", 1)];
        let result = add_noqa_to_source("from os.path import join", &viols, None).unwrap();
        assert!(!result.ends_with('\n'));
    }

    // --noqa-reason ----------------------------------------------------------------

    fn codes(c: &[&str]) -> std::collections::BTreeSet<String> {
        c.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn merge_noqa_new_comment_gets_reason() {
        let mut changed = false;
        let r = merge_noqa("code()", &codes(&["KIS001"]), Some("legacy"), &mut changed);
        assert_eq!(r, "code()  # noqa: KIS001  # legacy");
        assert!(changed);
    }

    #[test]
    fn merge_noqa_merge_adds_reason_when_missing() {
        let mut changed = false;
        let r = merge_noqa(
            "code()  # noqa: E501",
            &codes(&["KIS001"]),
            Some("legacy"),
            &mut changed,
        );
        assert_eq!(r, "code()  # noqa: E501, KIS001  # legacy");
        assert!(changed);
    }

    #[test]
    fn merge_noqa_merge_replaces_empty_tail() {
        let mut changed = false;
        let r = merge_noqa(
            "code()  # noqa: E501  #",
            &codes(&["KIS001"]),
            Some("legacy"),
            &mut changed,
        );
        assert_eq!(r, "code()  # noqa: E501, KIS001  # legacy");
    }

    #[test]
    fn merge_noqa_never_overwrites_an_existing_reason() {
        let mut changed = false;
        let r = merge_noqa(
            "code()  # noqa: E501  # intentional",
            &codes(&["KIS001"]),
            Some("legacy"),
            &mut changed,
        );
        assert_eq!(r, "code()  # noqa: E501, KIS001  # intentional");
        let mut changed = false;
        let r = merge_noqa(
            "code()  # noqa: KIS001  # intentional",
            &codes(&["KIS001"]),
            Some("legacy"),
            &mut changed,
        );
        assert_eq!(r, "code()  # noqa: KIS001  # intentional");
        assert!(!changed);
    }

    #[test]
    fn merge_noqa_fills_reason_without_touching_codes() {
        let mut changed = false;
        // No codes to add (a KNQ001-only line): the code list keeps its order.
        let r = merge_noqa(
            "code()  # noqa: KPT001, KIS001",
            &codes(&[]),
            Some("legacy"),
            &mut changed,
        );
        assert_eq!(r, "code()  # noqa: KPT001, KIS001  # legacy");
        assert!(changed);
    }

    #[test]
    fn merge_noqa_blanket_noqa_only_gets_a_reason() {
        let mut changed = false;
        let r = merge_noqa(
            "code()  # noqa",
            &codes(&["KIS001"]),
            Some("legacy"),
            &mut changed,
        );
        assert_eq!(r, "code()  # noqa  # legacy");
        assert!(changed);
    }

    #[test]
    fn merge_noqa_without_codes_leaves_plain_lines_alone() {
        let mut changed = false;
        let r = merge_noqa("code()", &codes(&[]), Some("legacy"), &mut changed);
        assert_eq!(r, "code()");
        assert!(!changed);
    }

    #[test]
    fn add_noqa_source_with_reason_on_new_comment() {
        let r = add_noqa_to_source("import os\n", &[viol("KIS001", 1)], Some("legacy")).unwrap();
        assert_eq!(r, "import os  # noqa: KIS001  # legacy\n");
    }

    #[test]
    fn add_noqa_source_fills_reason_for_knq001() {
        let src = "x = 1  # noqa: E501\ny = 2\n";
        let r = add_noqa_to_source(src, &[viol("KNQ001", 1)], Some("legacy")).unwrap();
        assert_eq!(r, "x = 1  # noqa: E501  # legacy\ny = 2\n");
    }

    #[test]
    fn add_noqa_source_knq001_and_other_rule_share_one_comment() {
        let src = "x = 1  # noqa\n";
        let viols = [viol("KNQ001", 1), viol("KIS001", 1)];
        let r = add_noqa_to_source(src, &viols, Some("legacy")).unwrap();
        assert_eq!(r, "x = 1  # noqa  # legacy\n");
    }

    #[test]
    fn add_noqa_source_skips_knq002() {
        let src = "x = 1  # noqa: E501 legacy\n";
        assert!(add_noqa_to_source(src, &[viol("KNQ002", 1)], Some("why")).is_none());
        assert!(add_noqa_to_source(src, &[viol("KNQ002", 1)], None).is_none());
    }
}

#[cfg(test)]
mod clean_refusal_tests {
    use super::*;

    fn tagged_cache(root: &Path) -> PathBuf {
        let cache = root.join(".konform_cache");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(cache.join("CACHEDIR.TAG"), "").unwrap();
        cache
    }

    #[test]
    fn allows_a_tagged_cache_below_the_repo_root() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tagged_cache(tmp.path());
        assert_eq!(clean_refusal(&cache, tmp.path(), tmp.path()), None);
    }

    #[test]
    fn refuses_an_unresolvable_cache_path() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("missing");
        let why = clean_refusal(&missing, tmp.path(), tmp.path()).unwrap();
        assert!(why.contains("location could not be resolved"), "{why}");
    }

    #[test]
    fn refuses_an_unresolvable_repo_root_or_cwd() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tagged_cache(tmp.path());
        let missing = tmp.path().join("missing");
        let missing = missing.as_path();
        for (root, cwd) in [(missing, tmp.path()), (tmp.path(), missing)] {
            let why = clean_refusal(&cache, root, cwd).unwrap();
            assert!(why.contains("could not be resolved"), "{why}");
        }
    }

    #[test]
    fn refuses_the_repo_root_and_its_ancestors() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("proj");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("CACHEDIR.TAG"), "").unwrap();
        std::fs::write(tmp.path().join("CACHEDIR.TAG"), "").unwrap();
        for target in [root.as_path(), tmp.path()] {
            let why = clean_refusal(target, &root, &root).unwrap();
            assert!(why.contains("repository root"), "{why}");
        }
    }

    #[test]
    fn refuses_a_directory_without_the_tag() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("build");
        std::fs::create_dir(&dir).unwrap();
        let why = clean_refusal(&dir, tmp.path(), tmp.path()).unwrap();
        assert!(why.contains("CACHEDIR.TAG"), "{why}");
    }
}
