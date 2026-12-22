//! Shared linting and fixing engine.
//!
//! This is the **only** place that calls into rules.  Both the CLI and the
//! LSP construct a [`CheckInput`] and call [`run_check`] or [`run_fix`];
//! neither path duplicates rule-dispatch logic.
//!
//! ```text
//!                    ┌──────────────────────┐
//!                    │  engine::run_check() │
//!                    │  engine::run_fix()   │
//!                    └──────────┬───────────┘
//!                               │ same rules, same Config
//!              ┌────────────────┴─────────────────┐
//!              │                                  │
//!       CLI check path                    LSP handler path
//!       CheckInput { path, &fs::read() }  CheckInput { path, &session.get() }
//! ```

use crate::config::Config;
use crate::rules::{FileContext, FixTarget, NoqaAudit, Rule};
use crate::types::Violation;
use anyhow::Result;
use globset::GlobMatcher;
use ruff_python_parser::parse_module;
use std::path::Path;
use std::sync::Arc;

// ---------------------------------------------------------------------------
// CheckInput
// ---------------------------------------------------------------------------

/// Lightweight view of a file passed to the engine.
///
/// Borrowing the source avoids a copy: the CLI passes a reference to the
/// string it read from disk; the LSP passes a reference to the in-memory
/// document text.
pub struct CheckInput<'a> {
    /// Path to the file (used for error messages and cache keys).
    pub path: &'a Path,
    /// Full UTF-8 source text.
    pub source: &'a str,
    /// When `true`, `# noqa` suppression comments are ignored.
    pub ignore_noqa: bool,
    /// Restrict [`run_fix`] to a single violation (LSP quick-fix).
    pub fix_target: Option<FixTarget>,
}

impl<'a> CheckInput<'a> {
    pub fn new(path: &'a Path, source: &'a str) -> Self {
        Self {
            path,
            source,
            ignore_noqa: false,
            fix_target: None,
        }
    }
}

/// UTF-8 byte order mark. Some Windows editors write it at the start of a file.
const BOM: &str = "\u{feff}";

/// `source` without a leading byte order mark, and whether it had one.
///
/// Rules see the source without the BOM, so line 1 columns start at 0 and
/// fixes never have to step around it (as in Ruff). [`run_fix`] puts it back.
fn strip_bom(source: &str) -> (&str, bool) {
    match source.strip_prefix(BOM) {
        Some(rest) => (rest, true),
        None => (source, false),
    }
}

impl From<&CheckInput<'_>> for FileContext {
    fn from(input: &CheckInput<'_>) -> Self {
        let source = strip_bom(input.source).0;
        let mut ctx = FileContext::from_source(input.path.to_path_buf(), source.to_owned());
        ctx.ignore_noqa = input.ignore_noqa;
        ctx
    }
}

// ---------------------------------------------------------------------------
// run_check
// ---------------------------------------------------------------------------

/// Lint `input` through every active rule and return all violations.
///
/// Rules are filtered by [`Config::is_enabled`] so `--select` / `--ignore`
/// can narrow the active set without changing callers.
/// Per-file ignores from `config.lint.per_file_ignores` are applied after the
/// rule pass and suppress matching violations.
pub fn run_check(
    input: &CheckInput<'_>,
    rules: &[Box<dyn Rule>],
    config: &Config,
) -> Vec<Violation> {
    let mut ctx = FileContext::from(input);
    // Config flag takes precedence over CheckInput flag.
    if config.ignore_noqa {
        ctx.ignore_noqa = true;
    }
    ctx.noqa_aliases = config.noqa_aliases();
    ctx.selection = config.selection();
    let active: Vec<&dyn Rule> = active_rules(rules, config).collect();
    if active.iter().any(|r| r.audits_noqa()) {
        ctx.noqa_audit = Some(Arc::new(noqa_audit(&ctx, rules, config)));
    }
    let mut violations: Vec<Violation> = active
        .iter()
        .flat_map(|r| r.check(&ctx, config.rule_config(r.config_name())))
        .collect();
    apply_per_file_ignores(input.path, &mut violations, config);
    let fix_selection = config.fix_selection();
    for v in &mut violations {
        v.fixable &= fix_selection.is_enabled(&v.rule);
    }
    violations
}

/// The rules of `rules` that `config` turns on (rules emitting several codes
/// always run and gate each code themselves).
fn active_rules<'a>(
    rules: &'a [Box<dyn Rule>],
    config: &'a Config,
) -> impl Iterator<Item = &'a dyn Rule> {
    rules
        .iter()
        .map(|r| &**r)
        .filter(|r| r.gates_per_violation() || config.runs_rule(r.code(), r.opt_in()))
}

/// What the enabled non-KNQ rules report for `ctx` with `# noqa` ignored,
/// for rules that judge the suppression comments (see [`Rule::audits_noqa`]).
fn noqa_audit(ctx: &FileContext, rules: &[Box<dyn Rule>], config: &Config) -> NoqaAudit {
    let mut raw = ctx.clone();
    raw.ignore_noqa = true;
    raw.noqa_audit = None;
    let audited: Vec<&dyn Rule> = active_rules(rules, config)
        .filter(|r| r.category() != "KNQ")
        .collect();
    let mut violations: Vec<Violation> = audited
        .iter()
        .flat_map(|r| r.check(&raw, config.rule_config(r.config_name())))
        .collect();
    apply_per_file_ignores(&ctx.path, &mut violations, config);
    let codes = enabled_codes(rules, config)
        .into_iter()
        .filter(|code| !code.starts_with("KNQ"))
        .collect();
    NoqaAudit { violations, codes }
}

/// Every code that `config` enables, KPT / KST ids included.
pub fn enabled_codes(rules: &[Box<dyn Rule>], config: &Config) -> Vec<String> {
    let selection = config.selection();
    active_rules(rules, config)
        .flat_map(|r| {
            let codes = r.codes(config.rule_config(r.config_name()));
            if r.gates_per_violation() {
                codes
                    .into_iter()
                    .filter(|code| selection.is_enabled(code))
                    .collect()
            } else {
                codes
            }
        })
        .collect()
}

/// Warnings about the rule selectors in `config`: renamed codes (which keep
/// working through [`crate::config::RULE_REDIRECTS`]) and selectors that
/// match no code at all, which usually are typos. Selectors match codes by
/// prefix, so `KIS` and `KIS00` are fine; user-defined KPT / KST ids count.
pub fn selector_warnings(rules: &[Box<dyn Rule>], config: &Config) -> Vec<String> {
    let known: Vec<String> = rules
        .iter()
        .flat_map(|r| {
            let mut codes = r.codes(config.rule_config(r.config_name()));
            codes.push(r.code().to_owned());
            codes.push(r.category().to_owned());
            codes
        })
        .collect();
    let mut warnings = Vec::new();
    for (setting, selector) in config.rule_selectors() {
        if let Some(new) = crate::config::redirected(selector) {
            warnings.push(format!(
                "`{selector}` in `lint.{setting}` has been renamed to `{new}`; \
                 update your configuration"
            ));
        } else if !known.iter().any(|code| code.starts_with(selector)) {
            warnings.push(format!(
                "unknown rule selector `{selector}` in `lint.{setting}`: \
                 no konform rule code starts with it"
            ));
        }
    }
    warnings
}

/// A user-defined rule (a KPT pattern or a KST rule) that no `select` /
/// `extend-select` entry covers, so it never runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnselectedRule {
    pub code: String,
    /// Where the rule is defined: its rules file, or the config file's name
    /// for an inline rule.
    pub source: String,
}

/// The user-defined rules that `config` defines but does not select.
///
/// Selectors match codes by prefix, so a rule whose id starts with neither
/// `KPT` nor `KST` (say `CTFW001`) is left out by `select = ["KPT"]`. Rules
/// that an `ignore` entry covers are left out on purpose and not listed;
/// neither are built-in rules, since opt-in ones are off by design.
pub fn unselected_user_rules(rules: &[Box<dyn Rule>], config: &Config) -> Vec<UnselectedRule> {
    let selection = config.selection();
    let mut out: Vec<UnselectedRule> = rules
        .iter()
        .filter(|r| r.gates_per_violation())
        .flat_map(|r| r.catalog(config.rule_config(r.config_name())))
        .filter(|d| !d.meta.placeholder)
        .filter(|d| !selection.selects(&d.code) && !selection.ignores(&d.code))
        .filter_map(|d| {
            let source = crate::rules::catalog::user_rule_source(&d.meta.origin, config)?;
            Some(UnselectedRule {
                code: d.code,
                source,
            })
        })
        .collect();
    out.sort_by(|a, b| a.code.cmp(&b.code));
    out
}

/// The verbose note for each rule in [`unselected_user_rules`], e.g.
///
/// ```text
/// CTFW001 (konform_rules.toml) is defined but not selected, so it never runs.
///       select = ["KIS001", "KPT"] has no entry that is a prefix of CTFW001.
/// ```
pub fn unselected_rule_notes(rules: &[Box<dyn Rule>], config: &Config) -> Vec<String> {
    let unselected = unselected_user_rules(rules, config);
    if unselected.is_empty() {
        return Vec::new();
    }
    let list = |l: &[String]| {
        let items: Vec<String> = l.iter().map(|s| format!("{s:?}")).collect();
        format!("[{}]", items.join(", "))
    };
    let lint = &config.lint;
    let selectors = if lint.extend_select.is_empty() {
        format!("select = {} has", list(&lint.select))
    } else {
        format!(
            "select = {} and extend-select = {} have",
            list(&lint.select),
            list(&lint.extend_select)
        )
    };
    unselected
        .iter()
        .map(|u| {
            format!(
                "{code} ({source}) is defined but not selected, so it never runs.\n      \
                 {selectors} no entry that is a prefix of {code}.",
                code = u.code,
                source = u.source,
            )
        })
        .collect()
}

/// Drop the violations that `config.lint.per_file_ignores` suppresses for `path`.
fn apply_per_file_ignores(path: &Path, violations: &mut Vec<Violation>, config: &Config) {
    if config.lint.per_file_ignores.is_empty() || violations.is_empty() {
        return;
    }
    let compiled = config.per_file_ignores();
    if compiled.matchers.is_empty() {
        return;
    }
    let config_dir = config.config_dir.as_deref();
    let cwd = compiled.cwd.as_deref();
    violations.retain(|v| !per_file_ignored(path, &v.rule, &compiled.matchers, config_dir, cwd));
}

// ---------------------------------------------------------------------------
// run_fix
// ---------------------------------------------------------------------------

/// Maximum number of full passes over all fixable rules for a single file.
///
/// One pass may leave behind violations that only became visible *because*
/// of that pass's edits (e.g. fixing rule A's violation can incidentally
/// introduce or expose a violation of rule B, or of A itself) -- mirroring
/// why Ruff's `check --fix` re-parses and re-lints iteratively rather than
/// applying each rule exactly once. Looping here lets those cascades
/// resolve fully within a single `--fix` invocation instead of requiring
/// the user to re-run it repeatedly. The cap is a pure safety guard against
/// a pathological/buggy fix that oscillates forever; well-behaved fixes
/// converge (a pass makes no changes) in 1-2 iterations.
const MAX_FIX_PASSES: u32 = 100;

/// Apply all enabled, fixable rules to `input`, repeating full passes over
/// the rule set until a pass makes no further changes (or [`MAX_FIX_PASSES`]
/// is reached).
///
/// Within a pass, rules are applied one after another so each fix sees the
/// output of the previous one. Returns the final source text if any rule
/// made a change, or `None` if the source is already clean.
///
/// With `input.fix_target` set, only that one violation is fixed and only a
/// single pass runs: a later pass could otherwise match a *different*
/// violation that happens to have moved to the target's position.
///
/// `unsafe_fixes` gates rules whose [`Rule::is_unsafe_fix`] returns `true`
/// (see that method's docs): their `fix` is skipped entirely unless this is
/// `true`, mirroring Ruff's `--fix` / `--unsafe-fixes` separation.
///
/// # Safety net
/// After each rule's fix, the resulting source is re-parsed with
/// `ruff_python_parser::parse_module`. A fix is a contract: it must turn
/// valid Python into different, still-valid Python. If a rule ever produces
/// text that no longer parses (a bug in that rule, not something we can fix
/// here), that specific fix is rejected -- the previous, still-valid `src`
/// is kept and the rest of the pipeline continues -- rather than silently
/// writing corrupted code to disk. This check only runs when `src` itself
/// parsed cleanly *before* the rule ran, since we can't meaningfully judge
/// "still valid" against an input that was already unparsable (e.g. a file
/// with a pre-existing syntax error unrelated to any rule).
pub fn run_fix(
    input: &CheckInput<'_>,
    rules: &[Box<dyn Rule>],
    config: &Config,
    unsafe_fixes: bool,
) -> Result<Option<String>> {
    let (source, had_bom) = strip_bom(input.source);
    let mut src = source.to_owned();
    let mut changed = false;
    let fix_selection = config.fix_selection();

    let max_passes = if input.fix_target.is_some() {
        1
    } else {
        MAX_FIX_PASSES
    };

    // The parsed context for the current `src`, reused by every rule until
    // one of them changes the source: clones share the parse, the scope
    // index and the other per-file data, so a rule that has nothing to fix
    // costs no re-parse.
    let mut base_ctx: Option<FileContext> = None;

    for _pass in 0..max_passes {
        let mut pass_changed = false;

        // No `fixable()` pre-filter: the default `fix` is a no-op, and KPT's
        // `fixable()` can't see inline `pyproject.toml` patterns. Rules whose
        // fix is unsafe (`Rule::is_unsafe_fix`) are skipped unless the caller
        // opted in via `unsafe_fixes` -- Ruff's `--unsafe-fixes` separation.
        // Rules emitting several codes check `fixable` per code themselves.
        for rule in active_rules(rules, config).filter(|r| {
            (unsafe_fixes || !r.is_unsafe_fix())
                && (r.gates_per_violation() || fix_selection.is_enabled(r.code()))
        }) {
            let mut ctx = base_ctx
                .get_or_insert_with(|| {
                    FileContext::from_source(input.path.to_path_buf(), src.clone())
                })
                .clone();
            ctx.ignore_noqa = input.ignore_noqa || config.ignore_noqa;
            ctx.noqa_aliases = config.noqa_aliases();
            ctx.selection = config.selection();
            ctx.fix_selection = fix_selection.clone();
            ctx.unsafe_fixes = unsafe_fixes;
            ctx.fix_target = input.fix_target.clone();
            if rule.audits_noqa() {
                ctx.noqa_audit = Some(Arc::new(noqa_audit(&ctx, rules, config)));
            }
            if let Some(fixed) = rule.fix(&ctx, config.rule_config(rule.config_name()))? {
                if fixed == src {
                    continue; // no-op fix; nothing to apply or loop on
                }
                let src_was_valid = ctx.has_valid_syntax();
                if src_was_valid && parse_module(&fixed).is_err() {
                    eprintln!(
                        "warning: {}'s fix for {} would produce invalid Python; skipping this \
                         fix (this is a bug in the rule -- please report it)",
                        rule.code(),
                        input.path.display()
                    );
                    continue;
                }
                src = fixed;
                base_ctx = None;
                changed = true;
                pass_changed = true;
            }
        }

        if !pass_changed {
            break;
        }
    }

    if had_bom {
        src.insert_str(0, BOM);
    }
    Ok(changed.then_some(src))
}

// ---------------------------------------------------------------------------
// Per-file-ignores helpers
// ---------------------------------------------------------------------------

/// Returns `true` when `rule` should be suppressed for `path` based on the
/// compiled per-file-ignore matchers.
///
/// Each matcher is tried against:
/// 1. `path` as-is (works when the path is already project-root-relative).
/// 2. `path` stripped of `config_dir` (covers absolute paths in LSP usage).
/// 3. `path` stripped of the process cwd (covers absolute CLI paths).
fn per_file_ignored(
    path: &Path,
    rule: &str,
    matchers: &[(GlobMatcher, Vec<String>)],
    config_dir: Option<&Path>,
    cwd: Option<&Path>,
) -> bool {
    for (matcher, codes) in matchers {
        let hit = matcher.is_match(path)
            || config_dir
                .and_then(|d| path.strip_prefix(d).ok())
                .is_some_and(|r| matcher.is_match(r))
            || cwd
                .and_then(|d| path.strip_prefix(d).ok())
                .is_some_and(|r| matcher.is_match(r));
        if hit && codes.iter().any(|c| rule.starts_with(c.as_str())) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::module_probe::ModuleProbe;
    use crate::rules::all_rules;
    use std::path::PathBuf;
    use std::sync::Arc;

    fn probe() -> Arc<ModuleProbe> {
        Arc::new(ModuleProbe::default())
    }

    fn path() -> PathBuf {
        PathBuf::from("test.py")
    }

    #[test]
    fn empty_rules_yields_no_violations() {
        let p = path();
        let input = CheckInput::new(&p, "from os.path import join\n");
        let violations = run_check(&input, &[], &Config::default());
        assert!(violations.is_empty());
    }

    #[test]
    fn empty_rules_fix_returns_none() {
        let p = path();
        let input = CheckInput::new(&p, "from os.path import join\n");
        let result = run_fix(&input, &[], &Config::default(), false).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn run_check_finds_kis001_violation() {
        let rules = all_rules(probe(), None);
        let p = path();
        let input = CheckInput::new(&p, "from os.path import join\n");
        let violations = run_check(&input, &rules, &Config::default());
        assert!(!violations.is_empty());
        assert_eq!(violations[0].rule, "KIS001");
    }

    #[test]
    fn bom_does_not_shift_line_one_columns() {
        let rules = all_rules(probe(), None);
        let p = path();
        let input = CheckInput::new(&p, "\u{feff}from os.path import join\n");
        let violations = run_check(&input, &rules, &Config::default());
        assert_eq!(violations[0].rule, "KIS001");
        assert_eq!((violations[0].line, violations[0].col), (1, 0));
    }

    #[test]
    fn fix_keeps_the_bom_and_converges() {
        let rules = all_rules(probe(), None);
        let p = path();
        let src = "\u{feff}from os.path import join\nprint(join(\"a\", \"b\"))\n";
        let fixed = run_fix(&CheckInput::new(&p, src), &rules, &Config::default(), false)
            .unwrap()
            .expect("KIS001 is fixable");
        assert!(fixed.starts_with('\u{feff}'), "BOM must be kept: {fixed:?}");
        assert_eq!(fixed.matches("import os.path").count(), 1, "{fixed:?}");
        assert!(!fixed.contains("from os.path"), "{fixed:?}");
        let rest = run_check(&CheckInput::new(&p, &fixed), &rules, &Config::default());
        assert!(rest.iter().all(|v| v.rule != "KIS001"), "{rest:?}");
    }

    #[test]
    fn run_check_clean_source_no_violations() {
        let rules = all_rules(probe(), None);
        let p = path();
        // Source is clean for all active rules: valid module import + docstring.
        let input = CheckInput::new(&p, "\"\"\"Clean module.\"\"\"\nimport os.path\n");
        let violations = run_check(&input, &rules, &Config::default());
        assert!(violations.is_empty());
    }

    #[test]
    fn run_fix_rewrites_violation() {
        let rules = all_rules(probe(), None);
        let p = path();
        let source = "from os.path import join\n";
        let input = CheckInput::new(&p, source);
        let fixed = run_fix(&input, &rules, &Config::default(), false).unwrap();
        assert!(fixed.is_some());
        assert!(!fixed.unwrap().contains("from os.path import join"));
    }

    #[test]
    fn run_fix_clean_source_returns_none() {
        let rules = all_rules(probe(), None);
        let p = path();
        let source = "import os.path\n";
        let input = CheckInput::new(&p, source);
        let result = run_fix(&input, &rules, &Config::default(), false).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn check_input_from_converts_to_file_context() {
        let p = path();
        let input = CheckInput::new(&p, "x = 1\n");
        let ctx = FileContext::from(&input);
        assert_eq!(ctx.path, p);
        assert_eq!(ctx.source, "x = 1\n");
    }

    #[test]
    fn per_file_ignores_suppresses_matching_path() {
        let rules = all_rules(probe(), None);
        // Use a relative path that matches the glob directly.
        // Source with a docstring produces only a KIS001 violation.
        let p = PathBuf::from("tests/test_foo.py");
        let input = CheckInput::new(&p, "\"\"\"Test module.\"\"\"\nfrom os.path import join\n");
        let mut config = Config::default();
        config
            .lint
            .per_file_ignores
            .insert("tests/**".into(), vec!["KIS001".into()]);
        let violations = run_check(&input, &rules, &config);
        assert!(
            violations.is_empty(),
            "per_file_ignores should suppress KIS001 for tests/**"
        );
    }

    #[test]
    fn per_file_ignores_non_matching_path_still_reports() {
        let rules = all_rules(probe(), None);
        let p = PathBuf::from("src/foo.py");
        let input = CheckInput::new(&p, "from os.path import join\n");
        let mut config = Config::default();
        config
            .lint
            .per_file_ignores
            .insert("tests/**".into(), vec!["KIS001".into()]);
        let violations = run_check(&input, &rules, &config);
        assert!(!violations.is_empty(), "src/foo.py should not be ignored");
    }

    #[test]
    fn invalid_per_file_ignore_globs_suppress_nothing() {
        let p = PathBuf::from("mod.py");
        let input = CheckInput::new(&p, "from os.path import join\n");
        let mut config = Config::default();
        config
            .lint
            .per_file_ignores
            .insert("[".into(), vec!["KIS001".into()]);
        let violations = run_check(&input, &all_rules(probe(), None), &config);
        assert_eq!(violations.len(), 1, "a bad glob must not hide violations");
    }

    #[test]
    fn per_file_ignores_category_prefix_suppresses() {
        let rules = all_rules(probe(), None);
        let p = PathBuf::from("tests/test_foo.py");
        // Source with a docstring produces only a KIS001 violation.
        let input = CheckInput::new(&p, "\"\"\"Test module.\"\"\"\nfrom os.path import join\n");
        let mut config = Config::default();
        // Category prefix "KIS" should suppress KIS001.
        config
            .lint
            .per_file_ignores
            .insert("tests/**".into(), vec!["KIS".into()]);
        let violations = run_check(&input, &rules, &config);
        assert!(
            violations.is_empty(),
            "category prefix KIS should suppress KIS001"
        );
    }

    #[test]
    fn noqa_alias_suppresses_violation() {
        let rules = all_rules(probe(), None);
        let p = path();
        let input = CheckInput::new(&p, "from os.path import join  # noqa: IS001  # old code\n");
        let mut config = Config::default();
        config
            .lint
            .noqa_aliases
            .insert("IS001".into(), "KIS001".into());
        let violations = run_check(&input, &rules, &config);
        assert!(
            violations.is_empty(),
            "noqa_aliases should let IS001 suppress KIS001"
        );
    }

    // ── renamed and unknown rule selectors ───────────────────────────────
    // Test builds redirect the made-up code KXX001 to KIS001.

    #[test]
    fn renamed_code_still_selects_ignores_and_suppresses() {
        let rules = all_rules(probe(), None);
        let p = path();
        let src = "from os.path import join\n";

        let mut config = Config::default();
        config.lint.select = vec!["KXX001".into()];
        let found = run_check(&CheckInput::new(&p, src), &rules, &config);
        assert!(found.iter().any(|v| v.rule == "KIS001"), "{found:?}");

        let mut config = Config::default();
        config.lint.ignore = vec!["KXX001".into()];
        let found = run_check(&CheckInput::new(&p, src), &rules, &config);
        assert!(found.iter().all(|v| v.rule != "KIS001"), "{found:?}");

        let mut config = Config::default();
        config
            .lint
            .per_file_ignores
            .insert("*.py".into(), vec!["KXX001".into()]);
        let found = run_check(&CheckInput::new(&p, src), &rules, &config);
        assert!(found.iter().all(|v| v.rule != "KIS001"), "{found:?}");

        let noqa = "from os.path import join  # noqa: KXX001\n";
        let found = run_check(&CheckInput::new(&p, noqa), &rules, &Config::default());
        assert!(found.iter().all(|v| v.rule != "KIS001"), "{found:?}");
    }

    #[test]
    fn selector_warnings_name_renamed_and_unknown_selectors() {
        let rules = all_rules(probe(), None);
        let mut config = Config::default();
        config.lint.select = vec!["KIS".into(), "KXX001".into(), "FOO123".into()];
        config.lint.unfixable = vec!["KIS00".into()];
        config
            .lint
            .per_file_ignores
            .insert("tests/**".into(), vec!["E501".into(), "KNQ".into()]);
        let warnings = selector_warnings(&rules, &config);
        assert_eq!(warnings.len(), 3, "{warnings:?}");
        assert!(warnings[0].contains("`KXX001` in `lint.select` has been renamed to `KIS001`"));
        assert!(warnings[1].contains("unknown rule selector `FOO123` in `lint.select`"));
        assert!(warnings[2].contains("`E501` in `lint.per-file-ignores.\"tests/**\"`"));
    }

    #[test]
    fn selector_warnings_accept_user_defined_codes() {
        let rules = all_rules(probe(), None);
        let mut config = Config::default();
        config.lint.rules.insert(
            "user-defined-patterns".into(),
            toml::from_str("[[rules]]\nid = \"ACME001\"\nmessage = \"m\"\npattern = 'x'\n")
                .unwrap(),
        );
        config.lint.select = vec!["ACME001".into(), "ACME".into()];
        assert!(selector_warnings(&rules, &config).is_empty());
    }

    // ── user-defined rules that no selector covers ──────────────────────

    fn with_patterns(ids: &[&str]) -> Config {
        let mut config = Config::default();
        let rules: String = ids
            .iter()
            .map(|id| format!("[[rules]]\nid = \"{id}\"\nmessage = \"m\"\npattern = 'x'\n"))
            .collect();
        config.lint.rules.insert(
            "user-defined-patterns".into(),
            toml::from_str(&rules).unwrap(),
        );
        config.config_file = Some(std::path::PathBuf::from("/p/pyproject.toml"));
        config
    }

    #[test]
    fn unselected_user_rules_are_the_ones_no_selector_covers() {
        let rules = all_rules(probe(), None);
        let mut config = with_patterns(&["CTFW001", "KPT002", "ACME001", "ACME002"]);
        config.lint.select = vec!["KIS001".into(), "KPT".into()];
        config.lint.extend_select = vec!["ACME001".into()];
        let codes: Vec<String> = unselected_user_rules(&rules, &config)
            .into_iter()
            .map(|u| u.code)
            .collect();
        assert_eq!(codes, ["ACME002", "CTFW001"]);
    }

    #[test]
    fn unselected_user_rules_skip_ignored_rules_and_an_empty_select() {
        let rules = all_rules(probe(), None);
        let mut config = with_patterns(&["CTFW001", "CTFW002"]);
        assert!(unselected_user_rules(&rules, &config).is_empty());
        config.lint.select = vec!["KIS".into()];
        config.lint.ignore = vec!["CTFW002".into()];
        let unselected = unselected_user_rules(&rules, &config);
        assert_eq!(
            unselected,
            [UnselectedRule {
                code: "CTFW001".into(),
                source: "pyproject.toml".into(),
            }]
        );
    }

    #[test]
    fn unselected_user_rules_leave_out_opt_in_builtin_rules() {
        let rules = all_rules(probe(), None);
        let mut config = Config::default();
        config.lint.select = vec!["KIS".into()];
        assert!(unselected_user_rules(&rules, &config).is_empty());
    }

    #[test]
    fn unselected_rule_notes_name_the_rule_and_the_selectors() {
        let rules = all_rules(probe(), None);
        let mut config = with_patterns(&["CTFW001"]);
        config.lint.select = vec!["KIS001".into(), "KPT".into()];
        let notes = unselected_rule_notes(&rules, &config);
        assert_eq!(
            notes,
            [
                "CTFW001 (pyproject.toml) is defined but not selected, so it never runs.\n      \
              select = [\"KIS001\", \"KPT\"] has no entry that is a prefix of CTFW001."
            ]
        );
        config.lint.extend_select = vec!["KNQ".into()];
        let notes = unselected_rule_notes(&rules, &config);
        assert!(
            notes[0].contains(
                "select = [\"KIS001\", \"KPT\"] and extend-select = [\"KNQ\"] have no entry"
            ),
            "{notes:?}"
        );
    }

    #[test]
    fn noqa_alias_category_suppresses_violation() {
        let rules = all_rules(probe(), None);
        let p = path();
        let input = CheckInput::new(&p, "from os.path import join  # noqa: IS  # old category\n");
        let mut config = Config::default();
        config.lint.noqa_aliases.insert("IS".into(), "KIS".into());
        let violations = run_check(&input, &rules, &config);
        assert!(
            violations.is_empty(),
            "category noqa_aliases should let IS suppress KIS001"
        );
    }

    #[test]
    fn noqa_alias_unrelated_code_does_not_suppress() {
        let rules = all_rules(probe(), None);
        let p = path();
        let input = CheckInput::new(&p, "from os.path import join  # noqa: IS002\n");
        let mut config = Config::default();
        config
            .lint
            .noqa_aliases
            .insert("IS001".into(), "KIS001".into());
        let violations = run_check(&input, &rules, &config);
        assert!(
            !violations.is_empty(),
            "unrelated alias should not suppress KIS001"
        );
    }

    // ── KNQ001: noqa justification ──────────────────────────────────────

    fn rule_ids(source: &str, config: &Config) -> Vec<String> {
        let rules = all_rules(probe(), None);
        let p = path();
        run_check(&CheckInput::new(&p, source), &rules, config)
            .into_iter()
            .map(|v| v.rule)
            .collect()
    }

    /// Default config plus `extend-select = ["KNQ001"]` (the rule is opt-in).
    fn knq_config() -> Config {
        let mut config = Config::default();
        config.lint.extend_select = vec!["KNQ001".into()];
        config
    }

    #[test]
    fn knq001_is_off_by_default() {
        let src = "from os.path import join  # noqa: KIS001\nx = 1  # noqa\n";
        assert!(rule_ids(src, &Config::default()).is_empty());

        // A `select` that doesn't name it must not turn it on either.
        let mut config = Config::default();
        config.lint.select = vec!["KIS".into()];
        assert!(rule_ids(src, &config).is_empty());
    }

    #[test]
    fn knq001_runs_when_selected() {
        let src = "x = 1  # noqa\n";
        assert_eq!(rule_ids(src, &knq_config()), ["KNQ001"]);

        for select in ["KNQ001", "KNQ"] {
            let mut config = Config::default();
            config.lint.select = vec![select.into()];
            assert_eq!(rule_ids(src, &config), ["KNQ001"], "select = {select}");
        }
    }

    #[test]
    fn knq001_flags_reasonless_noqa_even_when_it_suppresses_another_rule() {
        let src = "from os.path import join  # noqa: KIS001\n";
        assert_eq!(rule_ids(src, &knq_config()), ["KNQ001"]);
    }

    #[test]
    fn knq001_cannot_be_suppressed_by_noqa() {
        for src in [
            "x = 1  # noqa\n",
            "x = 1  # noqa: KNQ001\n",
            "x = 1  # noqa: KNQ\n",
        ] {
            assert_eq!(rule_ids(src, &knq_config()), ["KNQ001"], "{src:?}");
        }
    }

    #[test]
    fn knq001_accepts_noqa_with_reason_and_still_suppresses() {
        let src = "from os.path import join  # noqa: KIS001  # re-exported\n";
        assert!(rule_ids(src, &knq_config()).is_empty());
    }

    #[test]
    fn knq001_can_be_ignored_via_config() {
        let mut config = knq_config();
        config.lint.ignore = vec!["KNQ001".into()];
        assert!(rule_ids("x = 1  # noqa\n", &config).is_empty());
    }

    // ── KNQ003: unused noqa ─────────────────────────────────────────────

    fn knq003_config() -> Config {
        let mut config = Config::default();
        config.lint.extend_select = vec!["KNQ003".into()];
        config
    }

    #[test]
    fn knq003_flags_codes_that_suppress_nothing() {
        let config = knq003_config();
        assert_eq!(rule_ids("import os  # noqa: KIS001\n", &config), ["KNQ003"]);
        // KIS001 fires here with noqa ignored, so the code is used.
        assert!(rule_ids("from os.path import join  # noqa: KIS001\n", &config).is_empty());
        // Other tools' codes and disabled rules are not konform's to judge.
        assert!(rule_ids("import os  # noqa: E501\n", &config).is_empty());
        let mut ignored = knq003_config();
        ignored.lint.ignore = vec!["KIS001".into()];
        assert!(rule_ids("import os  # noqa: KIS001\n", &ignored).is_empty());
        // Off by default.
        assert!(rule_ids("import os  # noqa: KIS001\n", &Config::default()).is_empty());
    }

    #[test]
    fn knq003_cannot_be_suppressed_by_noqa() {
        let config = knq003_config();
        assert_eq!(
            rule_ids("import os  # noqa: KIS001, KNQ003\n", &config),
            ["KNQ003"]
        );
    }

    #[test]
    fn knq003_counts_per_file_ignored_violations_as_unused() {
        let mut config = knq003_config();
        config
            .lint
            .per_file_ignores
            .insert("**/*.py".into(), vec!["KIS001".into()]);
        assert_eq!(
            rule_ids("from os.path import join  # noqa: KIS001\n", &config),
            ["KNQ003"]
        );
    }

    #[test]
    fn run_fix_removes_unused_noqa_codes() {
        let rules = all_rules(probe(), None);
        let p = path();
        let src = "import os  # noqa: KIS001, E501\nfrom os.path import join  # noqa: KIS001\n";
        let fixed = run_fix(&CheckInput::new(&p, src), &rules, &knq003_config(), false).unwrap();
        assert_eq!(
            fixed.as_deref(),
            Some("import os  # noqa: E501\nfrom os.path import join  # noqa: KIS001\n")
        );
    }

    // ── KNQ002: noqa style ──────────────────────────────────────────────

    #[test]
    fn knq002_is_opt_in_and_enabled_with_knq_category() {
        let src = "x = 1  # noqa: E501 legacy\n";
        assert!(rule_ids(src, &Config::default()).is_empty());

        let mut config = Config::default();
        config.lint.extend_select = vec!["KNQ002".into()];
        assert_eq!(rule_ids(src, &config), ["KNQ002"]);

        let mut config = Config::default();
        config.lint.select = vec!["KNQ".into()];
        assert_eq!(rule_ids(src, &config), ["KNQ002"]);
    }

    #[test]
    fn knq002_cannot_be_suppressed_by_a_blanket_noqa() {
        let mut config = Config::default();
        config.lint.extend_select = vec!["KNQ002".into()];
        assert_eq!(
            rule_ids("x = 1  # noqa generated code\n", &config),
            ["KNQ002"]
        );
    }

    #[test]
    fn run_fix_moves_the_reason_into_its_own_comment() {
        let rules = all_rules(probe(), None);
        let p = path();
        let src = "from os.path import join  # noqa: KIS001 re-exported\n";
        let mut config = Config::default();
        config.lint.extend_select = vec!["KNQ002".into()];
        let fixed = run_fix(&CheckInput::new(&p, src), &rules, &config, false).unwrap();
        assert_eq!(
            fixed.as_deref(),
            Some("from os.path import join  # noqa: KIS001  # re-exported\n")
        );
        // Off by default: nothing to fix.
        let none = run_fix(&CheckInput::new(&p, src), &rules, &Config::default(), false).unwrap();
        assert!(none.is_none());
    }

    // ── AST-validity safety net: a rule's fix must not corrupt syntax ───────

    /// A fake rule whose `fix` always "succeeds" but emits syntactically
    /// invalid Python. Stands in for a buggy rule to exercise the engine's
    /// safety net without depending on any real rule having a bug.
    struct BrokenFixRule;

    impl Rule for BrokenFixRule {
        fn code(&self) -> &str {
            "ZZ999"
        }
        fn category(&self) -> &str {
            "ZZ"
        }
        fn config_name(&self) -> &str {
            "broken-fix"
        }
        fn name(&self) -> &str {
            "broken-fix"
        }
        fn description(&self) -> &str {
            "test-only rule that always corrupts the source"
        }
        fn check(&self, _ctx: &FileContext, _cfg: &toml::Value) -> Vec<Violation> {
            Vec::new()
        }
        fn fix(&self, _ctx: &FileContext, _cfg: &toml::Value) -> Result<Option<String>> {
            Ok(Some("def (((( not valid python".to_owned()))
        }
        fn explain(&self) -> String {
            String::new()
        }
    }

    /// A fake rule that always applies a trivial, syntactically valid fix.
    /// Used alongside [`BrokenFixRule`] to prove the engine keeps applying
    /// later rules after rejecting an earlier broken one.
    struct GoodFixRule;

    impl Rule for GoodFixRule {
        fn code(&self) -> &str {
            "ZZ998"
        }
        fn category(&self) -> &str {
            "ZZ"
        }
        fn config_name(&self) -> &str {
            "good-fix"
        }
        fn name(&self) -> &str {
            "good-fix"
        }
        fn description(&self) -> &str {
            "test-only rule that always applies a trivial valid fix"
        }
        fn check(&self, _ctx: &FileContext, _cfg: &toml::Value) -> Vec<Violation> {
            Vec::new()
        }
        fn fix(&self, ctx: &FileContext, _cfg: &toml::Value) -> Result<Option<String>> {
            // Idempotent, like a real rule: nothing left to fix once applied.
            if ctx.source.contains("# fixed by GoodFixRule") {
                return Ok(None);
            }
            Ok(Some(format!(
                "{}\n# fixed by GoodFixRule\n",
                ctx.source.trim_end()
            )))
        }
        fn explain(&self) -> String {
            String::new()
        }
    }

    #[test]
    fn run_fix_rejects_a_fix_that_produces_invalid_python() {
        let rules: Vec<Box<dyn Rule>> = vec![Box::new(BrokenFixRule)];
        let p = path();
        let input = CheckInput::new(&p, "x = 1\n");
        let result = run_fix(&input, &rules, &Config::default(), false).unwrap();
        assert!(
            result.is_none(),
            "a fix that produces invalid Python must be rejected, not written out"
        );
    }

    #[test]
    fn run_fix_continues_past_a_rejected_fix() {
        // BrokenFixRule's corrupting fix must not prevent GoodFixRule's
        // legitimate, valid fix from still being applied.
        let rules: Vec<Box<dyn Rule>> = vec![Box::new(BrokenFixRule), Box::new(GoodFixRule)];
        let p = path();
        let input = CheckInput::new(&p, "x = 1\n");
        let result = run_fix(&input, &rules, &Config::default(), false).unwrap();
        let fixed = result.expect("GoodFixRule's valid fix should still be applied");
        assert!(fixed.contains("# fixed by GoodFixRule"), "got: {fixed:?}");
        assert!(
            ruff_python_parser::parse_module(&fixed).is_ok(),
            "final result must remain valid Python"
        );
    }

    /// Fake rule that only fires once its precondition (`NEEDS_A` in the
    /// source) is met, and turns it into `NEEDS_B` -- deliberately modeling
    /// a fix that *creates* a new violation for another rule to pick up.
    struct RuleNeedsA;

    impl Rule for RuleNeedsA {
        fn code(&self) -> &str {
            "ZZ997"
        }
        fn category(&self) -> &str {
            "ZZ"
        }
        fn config_name(&self) -> &str {
            "needs-a"
        }
        fn name(&self) -> &str {
            "needs-a"
        }
        fn description(&self) -> &str {
            "test-only rule: NEEDS_A -> NEEDS_B"
        }
        fn check(&self, _ctx: &FileContext, _cfg: &toml::Value) -> Vec<Violation> {
            Vec::new()
        }
        fn fix(&self, ctx: &FileContext, _cfg: &toml::Value) -> Result<Option<String>> {
            if !ctx.source.contains("NEEDS_A") {
                return Ok(None);
            }
            Ok(Some(ctx.source.replace("NEEDS_A", "FIXED_A NEEDS_B")))
        }
        fn explain(&self) -> String {
            String::new()
        }
    }

    /// Fake rule that fires once `NEEDS_B` appears and resolves it. Listed
    /// *before* [`RuleNeedsA`] in the rule set on purpose, so within a
    /// single pass it runs too early to see the `NEEDS_B` that
    /// `RuleNeedsA` is about to introduce -- only a second pass converges.
    struct RuleNeedsB;

    impl Rule for RuleNeedsB {
        fn code(&self) -> &str {
            "ZZ996"
        }
        fn category(&self) -> &str {
            "ZZ"
        }
        fn config_name(&self) -> &str {
            "needs-b"
        }
        fn name(&self) -> &str {
            "needs-b"
        }
        fn description(&self) -> &str {
            "test-only rule: NEEDS_B -> FIXED_B"
        }
        fn check(&self, _ctx: &FileContext, _cfg: &toml::Value) -> Vec<Violation> {
            Vec::new()
        }
        fn fix(&self, ctx: &FileContext, _cfg: &toml::Value) -> Result<Option<String>> {
            if !ctx.source.contains("NEEDS_B") {
                return Ok(None);
            }
            Ok(Some(ctx.source.replace("NEEDS_B", "FIXED_B")))
        }
        fn explain(&self) -> String {
            String::new()
        }
    }

    #[test]
    fn run_fix_iterates_across_passes_until_stable() {
        // Single-pass semantics would leave this unresolved: within pass 1,
        // RuleNeedsB runs first and finds nothing (NEEDS_B doesn't exist
        // yet), then RuleNeedsA runs and introduces NEEDS_B. Only a second
        // pass -- driven by the engine's fixed-point loop -- lets
        // RuleNeedsB see and resolve it, mirroring Ruff's iterate-to-a-
        // fixed-point `check --fix` behavior.
        let rules: Vec<Box<dyn Rule>> = vec![Box::new(RuleNeedsB), Box::new(RuleNeedsA)];
        let p = path();
        let input = CheckInput::new(&p, "# NEEDS_A\nx = 1\n");
        let result = run_fix(&input, &rules, &Config::default(), false).unwrap();
        let fixed = result.expect("cascading fix should be applied");
        assert!(
            fixed.contains("FIXED_A") && fixed.contains("FIXED_B"),
            "both the original and the cascaded violation should be resolved \
             within a single run_fix call, got: {fixed:?}"
        );
        assert!(
            !fixed.contains("NEEDS_A") && !fixed.contains("NEEDS_B"),
            "no unresolved placeholder should remain, got: {fixed:?}"
        );
    }

    /// Fake rule whose fix always flips the source between two states,
    /// never converging. Models a hypothetical buggy rule to prove the
    /// engine's iteration cap prevents an infinite loop.
    struct OscillatingRule;

    impl Rule for OscillatingRule {
        fn code(&self) -> &str {
            "ZZ995"
        }
        fn category(&self) -> &str {
            "ZZ"
        }
        fn config_name(&self) -> &str {
            "oscillating"
        }
        fn name(&self) -> &str {
            "oscillating"
        }
        fn description(&self) -> &str {
            "test-only rule that never converges"
        }
        fn check(&self, _ctx: &FileContext, _cfg: &toml::Value) -> Vec<Violation> {
            Vec::new()
        }
        fn fix(&self, ctx: &FileContext, _cfg: &toml::Value) -> Result<Option<String>> {
            if ctx.source.contains("STATE_A") {
                Ok(Some(ctx.source.replace("STATE_A", "STATE_B")))
            } else {
                Ok(Some(ctx.source.replace("STATE_B", "STATE_A")))
            }
        }
        fn explain(&self) -> String {
            String::new()
        }
    }

    #[test]
    fn run_fix_terminates_when_a_rule_never_converges() {
        let rules: Vec<Box<dyn Rule>> = vec![Box::new(OscillatingRule)];
        let p = path();
        let input = CheckInput::new(&p, "# STATE_A\nx = 1\n");
        // Must return rather than loop forever; the iteration cap in
        // run_fix bounds the pathological case.
        let result = run_fix(&input, &rules, &Config::default(), false).unwrap();
        assert!(
            result.is_some(),
            "an oscillating rule still reports a change"
        );
    }

    // ── --unsafe-fixes gating ────────────────────────────────────────────

    /// A fake rule whose fix is marked unsafe, standing in for KIS002.
    struct UnsafeFixRule;

    impl Rule for UnsafeFixRule {
        fn code(&self) -> &str {
            "ZZ994"
        }
        fn category(&self) -> &str {
            "ZZ"
        }
        fn config_name(&self) -> &str {
            "unsafe-fix"
        }
        fn name(&self) -> &str {
            "unsafe-fix"
        }
        fn description(&self) -> &str {
            "test-only rule whose fix is marked unsafe"
        }
        fn is_unsafe_fix(&self) -> bool {
            true
        }
        fn check(&self, _ctx: &FileContext, _cfg: &toml::Value) -> Vec<Violation> {
            Vec::new()
        }
        fn fix(&self, ctx: &FileContext, _cfg: &toml::Value) -> Result<Option<String>> {
            if ctx.source.contains("# fixed by UnsafeFixRule") {
                return Ok(None);
            }
            Ok(Some(format!(
                "{}\n# fixed by UnsafeFixRule\n",
                ctx.source.trim_end()
            )))
        }
        fn explain(&self) -> String {
            String::new()
        }
    }

    #[test]
    fn run_fix_skips_unsafe_fix_rule_by_default() {
        let rules: Vec<Box<dyn Rule>> = vec![Box::new(UnsafeFixRule)];
        let p = path();
        let input = CheckInput::new(&p, "x = 1\n");
        let result = run_fix(&input, &rules, &Config::default(), false).unwrap();
        assert!(
            result.is_none(),
            "an unsafe fix must not be applied without --unsafe-fixes"
        );
    }

    #[test]
    fn run_fix_applies_unsafe_fix_rule_when_enabled() {
        let rules: Vec<Box<dyn Rule>> = vec![Box::new(UnsafeFixRule)];
        let p = path();
        let input = CheckInput::new(&p, "x = 1\n");
        let result = run_fix(&input, &rules, &Config::default(), true).unwrap();
        let fixed = result.expect("unsafe fix should be applied when opted in");
        assert!(fixed.contains("# fixed by UnsafeFixRule"), "got: {fixed:?}");
    }

    // ── fixable / unfixable ────────────────────────────────────────────

    #[test]
    fn unfixable_codes_are_reported_unfixable_and_left_alone() {
        let rules = all_rules(probe(), None);
        let p = path();
        let src = "from os.path import join\n";
        let mut config = Config::default();
        config.lint.unfixable = vec!["KIS".into()];
        let input = CheckInput::new(&p, src);
        let violations = run_check(&input, &rules, &config);
        assert_eq!(violations.len(), 1);
        assert!(!violations[0].fixable);
        assert!(run_fix(&input, &rules, &config, true).unwrap().is_none());
    }

    #[test]
    fn fixable_limits_fixes_to_the_listed_codes() {
        let rules = all_rules(probe(), None);
        let p = path();
        let input = CheckInput::new(&p, "from os.path import join\n");
        let mut config = Config::default();
        config.lint.fixable = vec!["KNQ".into()];
        assert!(!run_check(&input, &rules, &config)[0].fixable);
        assert!(run_fix(&input, &rules, &config, true).unwrap().is_none());
        config.lint.fixable = vec!["KIS001".into()];
        assert!(run_check(&input, &rules, &config)[0].fixable);
        assert!(run_fix(&input, &rules, &config, true).unwrap().is_some());
    }

    #[test]
    fn unfixable_applies_per_pattern_id() {
        let rules = all_rules(probe(), None);
        let p = PathBuf::from("a.py");
        let src = "print(1)\nbreakpoint()\n";
        let mut config = kpt_config(&["KPT"], &[]);
        config.lint.unfixable = vec!["KPT002".into()];
        let input = CheckInput::new(&p, src);
        let fixable: Vec<(String, bool)> = run_check(&input, &rules, &config)
            .into_iter()
            .map(|v| (v.rule, v.fixable))
            .collect();
        assert_eq!(
            fixable,
            [("KPT001".to_owned(), true), ("KPT002".to_owned(), false)]
        );
        assert_eq!(
            run_fix(&input, &rules, &config, false).unwrap().as_deref(),
            Some("log(1)\nbreakpoint()\n")
        );
    }

    // ── per-pattern select / ignore (KPT) ─────────────────────────────────

    /// Two inline patterns: KPT001 (`print(`, fixable) and KPT002
    /// (`breakpoint(`, fixable), both matching `a.py` below.
    fn kpt_config(select: &[&str], ignore: &[&str]) -> Config {
        let mut config = Config::default();
        config.lint.select = select.iter().map(|s| (*s).to_owned()).collect();
        config.lint.ignore = ignore.iter().map(|s| (*s).to_owned()).collect();
        config.lint.rules.insert(
            "user-defined-patterns".into(),
            toml::from_str(
                r#"
[[rules]]
id          = "KPT001"
message     = "no print"
pattern     = '^print\('
replacement = "log("

[[rules]]
id          = "KPT002"
message     = "no breakpoint"
pattern     = '^breakpoint\('
replacement = "pass  #("
"#,
            )
            .unwrap(),
        );
        config
    }

    const KPT_SRC: &str = "print(1)\nbreakpoint()\n";

    fn kpt_ids(config: &Config) -> Vec<String> {
        let rules = all_rules(probe(), None);
        let p = path();
        let input = CheckInput::new(&p, KPT_SRC);
        let mut ids: Vec<String> = run_check(&input, &rules, config)
            .into_iter()
            .map(|v| v.rule)
            .collect();
        ids.sort();
        ids
    }

    #[test]
    fn ignore_single_pattern_id_keeps_other_patterns() {
        assert_eq!(kpt_ids(&kpt_config(&[], &["KPT001"])), ["KPT002"]);
    }

    #[test]
    fn select_single_pattern_id_reports_only_that_pattern() {
        assert_eq!(kpt_ids(&kpt_config(&["KPT002"], &[])), ["KPT002"]);
    }

    #[test]
    fn ignore_category_silences_all_patterns() {
        assert!(kpt_ids(&kpt_config(&[], &["KPT"])).is_empty());
    }

    #[test]
    fn select_other_category_silences_all_patterns() {
        assert!(kpt_ids(&kpt_config(&["KIS"], &[])).is_empty());
    }

    #[test]
    fn no_selection_reports_all_patterns() {
        assert_eq!(kpt_ids(&kpt_config(&[], &[])), ["KPT001", "KPT002"]);
    }

    #[test]
    fn run_fix_honours_per_pattern_ignore() {
        let rules = all_rules(probe(), None);
        let p = path();
        let input = CheckInput::new(&p, KPT_SRC);
        let fixed = run_fix(&input, &rules, &kpt_config(&[], &["KPT001"]), false)
            .unwrap()
            .expect("KPT002 should still be fixed");
        assert!(fixed.contains("print(1)"), "KPT001 is ignored: {fixed:?}");
        assert!(!fixed.contains("breakpoint()"), "got: {fixed:?}");
    }

    #[test]
    fn run_fix_honours_per_pattern_select() {
        let rules = all_rules(probe(), None);
        let p = path();
        let input = CheckInput::new(&p, KPT_SRC);
        let fixed = run_fix(&input, &rules, &kpt_config(&["KPT001"], &[]), false)
            .unwrap()
            .expect("KPT001 should be fixed");
        assert!(fixed.contains("log(1)"), "got: {fixed:?}");
        assert!(
            fixed.contains("breakpoint()"),
            "KPT002 not selected: {fixed:?}"
        );
    }
}
