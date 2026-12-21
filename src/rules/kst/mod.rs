//! KST: Konform Structural rules: user-defined checks on the Python syntax tree.
//!
//! Where KPT matches regexes against text, KST matches *code structure*, so a
//! rule can say "no `assert` inside a `@pytest.fixture` function" regardless
//! of formatting, aliases or comments.
//!
//! Rules come from the first available source, like KPT:
//!
//! 1. inline `[[tool.konform.lint.structural-rules.rules]]`
//! 2. `rules_file = "path"` in `[tool.konform.lint.structural-rules]`
//! 3. an auto-discovered `konform_rules.toml` next to the config file
//!
//! See [`KstRule::explain`] for the rule format and matcher vocabulary.

mod dump;
mod fix;
mod matcher;
mod node;
mod resolve;
mod schema;

use super::docs::{DocSection, Example, RuleDocs, RuleOption};
pub use dump::dump as dump_ast;
pub use schema::rules_schema;

use super::kpt::{glob_matches, resolve_path};
use super::scope::offset_to_line_col;
use super::user_rule::{run_detection_cases, UserRuleDocs};
use super::{has_noqa, FileContext, Rule, RuleDoc, SelfTestReport};
use crate::types::{Level, Violation};
use anyhow::Result;
use fix::{Edit, Fix, RawFix};
use globset::{Glob, GlobSet, GlobSetBuilder};
use matcher::{MatchCx, Matcher, RawMatcher};
use node::{walk, Flow, Node, Visitor};
use resolve::Imports;
use serde::Deserialize;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

// ---------------------------------------------------------------------------
// Raw and compiled rules
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRule {
    id: String,
    message: String,
    #[serde(rename = "match")]
    matcher: RawMatcher,
    #[serde(default)]
    files: Vec<String>,
    level: Option<String>,
    help: Option<String>,
    fix: Option<RawFix>,
    #[serde(default)]
    test: RawTests,
    /// Free-form labels for `rule --tags`; never affect matching.
    #[serde(default)]
    tags: Vec<String>,
    /// Rationale and references; never affect matching.
    #[serde(default)]
    docs: UserRuleDocs,
}

/// Embedded self-tests, run by `konform rule --test`. They never affect what
/// a rule reports, so they are not part of the cache fingerprint.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTests {
    /// Snippets the rule must not flag.
    #[serde(default)]
    valid: Vec<String>,
    /// Snippets the rule must flag at least once.
    #[serde(default)]
    invalid: Vec<String>,
    /// Snippets and what the rule's fix must turn them into.
    #[serde(default)]
    fixed: Vec<RawFixCase>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFixCase {
    input: String,
    output: String,
}

#[derive(Debug, Deserialize)]
struct RuleFile {
    #[serde(default)]
    rules: Vec<RawRule>,
}

#[derive(Debug)]
struct CompiledRule {
    id: String,
    source: String,
    message: String,
    help: Option<String>,
    level: Level,
    files: Option<GlobSet>,
    raw_files: Vec<String>,
    raw: RawMatcher,
    matcher: Matcher,
    raw_fix: Option<RawFix>,
    fix: Option<Fix>,
    tests: RawTests,
    tags: Vec<String>,
    docs: UserRuleDocs,
}

impl CompiledRule {
    /// The matcher as compact JSON, for `--explain` and cache fingerprints.
    fn matcher_json(&self) -> String {
        serde_json::to_string(&self.raw).unwrap_or_default()
    }

    /// Markdown summary printed by `konform rule --explain <ID>`.
    fn explain(&self) -> String {
        let mut out = format!("# {}: {}\n\n", self.id, self.message);
        out.push_str(&format!("- **Source:** `{}`\n", self.source));
        if !self.raw_files.is_empty() {
            out.push_str(&format!("- **Files:** `{}`\n", self.raw_files.join("`, `")));
        }
        out.push_str(&format!("- **Level:** {}\n", self.level));
        if let Some(help) = &self.help {
            out.push_str(&format!("- **Help:** {help}\n"));
        }
        out.push_str(&format!("- **Match:** `{}`\n", self.matcher_json()));
        if let Some(raw) = &self.raw_fix {
            let action = match &raw.replace {
                Some(template) => format!("replace with `{template}`"),
                None => "delete the statement".to_owned(),
            };
            let safety = if raw.safe {
                "safe"
            } else {
                "unsafe, needs `--unsafe-fixes`"
            };
            out.push_str(&format!("- **Fix:** {action} ({safety})\n"));
        }
        out.push_str(&self.docs.explain_lines(&self.tags));
        out
    }

    /// The fix as compact JSON, for cache fingerprints.
    fn fix_json(&self) -> String {
        serde_json::to_string(&self.raw_fix).unwrap_or_default()
    }
}

// ---------------------------------------------------------------------------
// Loading
// ---------------------------------------------------------------------------

/// Rules that compiled, plus a message for every one that did not.
struct Loaded {
    rules: Arc<Vec<CompiledRule>>,
    errors: Vec<String>,
}

impl Loaded {
    fn new(rules: Vec<CompiledRule>, errors: Vec<String>) -> Self {
        Self {
            rules: Arc::new(rules),
            errors,
        }
    }
}

const INLINE_SOURCE: &str = "inline config";

fn parse_default_level(cfg: &toml::Value) -> Level {
    cfg.get("level")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse().ok())
        .unwrap_or(Level::Warning)
}

fn load_rules(cfg: &toml::Value, config_dir: Option<&Path>) -> Loaded {
    let default_level = parse_default_level(cfg);
    let mut errors = Vec::new();

    if let Some(arr) = cfg
        .get("rules")
        .and_then(|v| v.as_array())
        .filter(|a| !a.is_empty())
    {
        let raws = arr
            .iter()
            .enumerate()
            .filter_map(|(i, v)| match RawRule::deserialize(v.clone()) {
                Ok(raw) => Some(raw),
                Err(e) => {
                    errors.push(format!("{INLINE_SOURCE}: rules[{i}]: {e}"));
                    None
                }
            })
            .collect();
        let rules = compile_rules(raws, default_level, INLINE_SOURCE, &mut errors);
        return Loaded::new(rules, errors);
    }

    if let Some(file) = cfg.get("rules_file").and_then(|v| v.as_str()) {
        let rules = load_file(&resolve_path(file, config_dir), default_level, &mut errors);
        return Loaded::new(rules, errors);
    }

    if let Some(candidate) = config_dir.map(|d| d.join("konform_rules.toml")) {
        if candidate.is_file() {
            let rules = load_file(&candidate, default_level, &mut errors);
            return Loaded::new(rules, errors);
        }
    }
    Loaded::new(vec![], errors)
}

fn load_file(path: &Path, default_level: Level, errors: &mut Vec<String>) -> Vec<CompiledRule> {
    let parsed = std::fs::read_to_string(path)
        .map_err(|e| e.to_string())
        .and_then(|content| {
            if path.extension().is_some_and(|e| e == "yaml" || e == "yml") {
                serde_yaml::from_str::<RuleFile>(&content).map_err(|e| e.to_string())
            } else {
                toml::from_str::<RuleFile>(&content).map_err(|e| e.to_string())
            }
        });
    match parsed {
        Ok(file) => compile_rules(
            file.rules,
            default_level,
            &path.display().to_string(),
            errors,
        ),
        Err(e) => {
            errors.push(format!(
                "cannot load structural rules from {}: {e}",
                path.display()
            ));
            vec![]
        }
    }
}

fn compile_rules(
    raws: Vec<RawRule>,
    default_level: Level,
    source: &str,
    errors: &mut Vec<String>,
) -> Vec<CompiledRule> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in raws {
        let RawRule {
            id,
            message,
            matcher: raw_matcher,
            files: raw_files,
            level,
            help,
            fix: raw_fix,
            test,
            tags,
            docs,
        } = raw;
        let mut skip = |why: &str| errors.push(format!("{source}: rule '{id}': {why}"));

        if !id.starts_with("KST") {
            skip("id must start with 'KST' so select/ignore/noqa can address it");
            continue;
        }
        if !seen.insert(id.clone()) {
            skip("duplicate id");
            continue;
        }
        let matcher = match Matcher::compile(&raw_matcher) {
            Ok(m) => m,
            Err(e) => {
                skip(&e);
                continue;
            }
        };
        let fix = match raw_fix.as_ref().map(Fix::compile).transpose() {
            Ok(f) => f,
            Err(e) => {
                skip(&e);
                continue;
            }
        };
        let files = if raw_files.is_empty() {
            None
        } else {
            let mut builder = GlobSetBuilder::new();
            let mut ok = true;
            for glob in &raw_files {
                match Glob::new(glob) {
                    Ok(g) => {
                        builder.add(g);
                    }
                    Err(e) => {
                        skip(&format!("invalid glob '{glob}': {e}"));
                        ok = false;
                    }
                }
            }
            match builder.build() {
                // A rule whose scope cannot be honoured must not run everywhere.
                Ok(gs) if ok => Some(gs),
                _ => continue,
            }
        };
        out.push(CompiledRule {
            id,
            source: source.to_owned(),
            message,
            help,
            level: level
                .as_deref()
                .and_then(|s| s.parse().ok())
                .unwrap_or(default_level),
            files,
            raw_files,
            raw: raw_matcher,
            matcher,
            raw_fix,
            fix,
            tests: test,
            tags,
            docs,
        });
    }
    out
}

// ---------------------------------------------------------------------------
// Rule
// ---------------------------------------------------------------------------

/// KST: user-defined structural (AST) rules.
pub struct KstRule {
    /// Directory of the config file; resolves `rules_file` and locates
    /// `konform_rules.toml`.
    config_dir: Option<PathBuf>,
    /// Compiled rules for the config last seen; see `KptRule::compiled`.
    compiled: Mutex<Option<(toml::Value, Arc<Loaded>)>>,
}

impl KstRule {
    pub fn new(config_dir: Option<PathBuf>) -> Self {
        Self {
            config_dir,
            compiled: Mutex::new(None),
        }
    }

    fn loaded(&self, cfg: &toml::Value) -> Arc<Loaded> {
        let mut slot = self.compiled.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((key, loaded)) = slot.as_ref() {
            if key == cfg {
                return Arc::clone(loaded);
            }
        }
        let loaded = Arc::new(load_rules(cfg, self.config_dir.as_deref()));
        *slot = Some((cfg.clone(), Arc::clone(&loaded)));
        loaded
    }

    fn rules(&self, cfg: &toml::Value) -> Arc<Vec<CompiledRule>> {
        Arc::clone(&self.loaded(cfg).rules)
    }

    /// Matches of the enabled `rules` whose `files` cover `ctx`'s file.
    fn hits<'a>(&self, ctx: &'a FileContext, rules: &'a [CompiledRule]) -> Vec<Hit<'a>> {
        if rules.is_empty() || !ctx.is_python() {
            return vec![];
        }
        let cwd = std::env::current_dir().ok();
        let active: Vec<&CompiledRule> = rules
            .iter()
            .filter(|r| {
                ctx.is_enabled(&r.id)
                    && r.files.as_ref().is_none_or(|gs| {
                        glob_matches(gs, &ctx.path, self.config_dir.as_deref(), cwd.as_deref())
                    })
            })
            .collect();
        if active.is_empty() || !ctx.has_valid_syntax() {
            return vec![];
        }
        run_rules(ctx, active)
    }
}

/// Apply `rule`'s fix to the snippet `src` until nothing changes (unsafe
/// fixes included), for `fixed` self-tests.
fn fix_snippet(rule: &CompiledRule, src: &str) -> Result<String, String> {
    if rule.fix.is_none() {
        return Err("the rule has no `fix`".to_owned());
    }
    let mut current = src.to_owned();
    for _ in 0..10 {
        let ctx = FileContext::from_source(PathBuf::from("snippet.py"), current.clone());
        if !ctx.has_valid_syntax() {
            return Err(if current == src {
                "snippet does not parse".to_owned()
            } else {
                format!("fix produced invalid Python: {current:?}")
            });
        }
        let mut edits: Vec<Edit> = run_rules(&ctx, vec![rule])
            .into_iter()
            .filter_map(|hit| hit.edit)
            .collect();
        match apply_edits(&current, &mut edits) {
            Some(next) if next != current => current = next,
            _ => return Ok(current),
        }
    }
    Err("fix did not settle after 10 passes".to_owned())
}

/// Apply `edits` to `source`, outermost first; an edit overlapping one
/// already taken is left for the engine's next fix pass. `None` when there is
/// nothing to apply.
fn apply_edits(source: &str, edits: &mut [Edit]) -> Option<String> {
    if edits.is_empty() {
        return None;
    }
    edits.sort_by_key(|e| (e.range.start, std::cmp::Reverse(e.range.end)));
    let mut taken: Vec<&Edit> = Vec::new();
    for edit in edits.iter() {
        if taken.last().is_none_or(|t| edit.range.start >= t.range.end) {
            taken.push(edit);
        }
    }
    let mut out = source.to_owned();
    for edit in taken.into_iter().rev() {
        out.replace_range(edit.range.clone(), &edit.text);
    }
    Some(out)
}

/// One pass over the tree, testing every active rule at every node.
struct Walker<'a> {
    ctx: &'a FileContext,
    active: Vec<&'a CompiledRule>,
    imports: Imports,
    noqa: Vec<&'a str>,
    line_starts: &'a [u32],
    /// Ancestors of the node being visited, outermost first.
    path: Vec<Node<'a>>,
    out: Vec<Hit<'a>>,
}

/// One match: the violation, plus the edit that fixes it (when the rule has a
/// fix that applies to this node).
struct Hit<'a> {
    rule: &'a CompiledRule,
    violation: Violation,
    edit: Option<Edit>,
}

impl<'a> Visitor<'a> for Walker<'a> {
    fn enter(&mut self, node: Node<'a>) -> Flow {
        for rule in &self.active {
            let cx = MatchCx {
                imports: &self.imports,
                source: &self.ctx.source,
            };
            if !rule.matcher.matches(node, &self.path, &cx) {
                continue;
            }
            let span = node.report_span(&self.ctx.source);
            let (line, col) = offset_to_line_col(self.line_starts, span.start);
            let (end_line, end_col) = offset_to_line_col(self.line_starts, span.end);
            let noqa = self.noqa.get(line - 1).copied().unwrap_or("");
            if !self.ctx.ignore_noqa && has_noqa(noqa, &rule.id, &self.ctx.noqa_aliases) {
                continue;
            }
            let edit = rule.fix.as_ref().and_then(|fix| {
                let mut ancestors = self.path.iter().rev().copied();
                let parent = ancestors.next();
                fix.edit(node, parent, ancestors.next(), &self.ctx.source)
            });
            self.out.push(Hit {
                rule,
                violation: Violation {
                    rule: rule.id.clone(),
                    line,
                    col,
                    end_line,
                    end_col,
                    message: format!("{}: {}", rule.id, rule.message),
                    help: rule.help.clone(),
                    level: rule.level,
                    fixable: edit.is_some(),
                },
                edit,
            });
        }
        self.path.push(node);
        Flow::Descend
    }

    fn leave(&mut self, _node: Node<'a>) {
        self.path.pop();
    }
}

/// Run `active` over the (valid-syntax) tree of `ctx` in a single traversal.
fn run_rules<'a>(ctx: &'a FileContext, active: Vec<&'a CompiledRule>) -> Vec<Hit<'a>> {
    let root = Node::root(ctx.parsed().syntax());
    let mut walker = Walker {
        ctx,
        active,
        imports: Imports::collect(root),
        noqa: ctx.noqa_lines(),
        line_starts: ctx.line_starts(),
        path: Vec::new(),
        out: Vec::new(),
    };
    walk(root, &mut walker);
    walker.out
}

impl Rule for KstRule {
    fn code(&self) -> &str {
        "KST000"
    }

    fn category(&self) -> &str {
        "KST"
    }

    fn gates_per_violation(&self) -> bool {
        true
    }

    fn category_title(&self) -> &str {
        "User-defined structural rules"
    }

    fn config_name(&self) -> &str {
        "structural-rules"
    }

    fn name(&self) -> &str {
        "Structural rules"
    }

    fn description(&self) -> &str {
        "Checks Python code structure against user-defined AST rules from konform_rules.toml."
    }

    fn check(&self, ctx: &FileContext, cfg: &toml::Value) -> Vec<Violation> {
        let rules = self.rules(cfg);
        self.hits(ctx, &rules)
            .into_iter()
            .map(|hit| hit.violation)
            .collect()
    }

    fn fix(&self, ctx: &FileContext, cfg: &toml::Value) -> Result<Option<String>> {
        let rules = self.rules(cfg);
        let mut edits: Vec<Edit> = self
            .hits(ctx, &rules)
            .into_iter()
            .filter(|hit| {
                let v = &hit.violation;
                let safe = hit.rule.fix.as_ref().is_some_and(|f| f.safe);
                (safe || ctx.unsafe_fixes)
                    && ctx.can_fix(&v.rule)
                    && ctx.wants_fix(&v.rule, v.line, v.col)
            })
            .filter_map(|hit| hit.edit)
            .collect();
        Ok(apply_edits(&ctx.source, &mut edits))
    }

    fn is_unsafe_fix_code(&self, code: &str) -> bool {
        // The rules compiled for the config last seen, which is the one the
        // violations being reported came from.
        let slot = self.compiled.lock().unwrap_or_else(|e| e.into_inner());
        slot.as_ref().is_some_and(|(_, loaded)| {
            loaded
                .rules
                .iter()
                .any(|r| r.id == code && r.fix.as_ref().is_some_and(|f| !f.safe))
        })
    }

    fn self_tests(&self, cfg: &toml::Value) -> Vec<SelfTestReport> {
        self.rules(cfg)
            .iter()
            .map(|rule| {
                let mut report = SelfTestReport {
                    code: rule.id.clone(),
                    passed: 0,
                    failures: vec![],
                };
                run_detection_cases(&mut report, &rule.tests.valid, &rule.tests.invalid, |src| {
                    // `files` is deliberately ignored: a snippet has no path.
                    let ctx = FileContext::from_source(PathBuf::from("snippet.py"), src.to_owned());
                    if !ctx.has_valid_syntax() {
                        return Err("snippet does not parse".to_owned());
                    }
                    Ok(run_rules(&ctx, vec![rule]).len())
                });
                for (i, case) in rule.tests.fixed.iter().enumerate() {
                    match fix_snippet(rule, &case.input) {
                        Ok(out) if out == case.output => report.passed += 1,
                        Ok(out) => report.failures.push(format!(
                            "fixed[{i}]: expected {:?}, got {:?}",
                            case.output, out
                        )),
                        Err(why) => report.failures.push(format!("fixed[{i}]: {why}")),
                    }
                }
                report
            })
            .collect()
    }

    fn config_errors(&self, cfg: &toml::Value) -> Vec<String> {
        self.loaded(cfg).errors.clone()
    }

    fn fingerprint(&self, cfg: &toml::Value) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = seahash::SeaHasher::new();
        for r in self.rules(cfg).iter() {
            (&r.id, &r.message, &r.help, r.level.to_string()).hash(&mut h);
            (&r.raw_files, r.matcher_json(), r.fix_json()).hash(&mut h);
        }
        h.finish()
    }

    fn catalog(&self, cfg: &toml::Value) -> Vec<RuleDoc> {
        let rules = self.rules(cfg);
        if rules.is_empty() {
            let mut doc = RuleDoc::of(self);
            doc.meta.placeholder = true;
            return vec![doc];
        }
        rules
            .iter()
            .map(|r| RuleDoc {
                code: r.id.clone(),
                category: self.category().to_owned(),
                config_name: self.config_name().to_owned(),
                name: "User structural rule".to_owned(),
                description: r.message.clone(),
                explain: format!("{}\n{}", r.explain(), self.explain()),
                tags: r.tags.clone(),
                user_docs: r.docs.clone(),
                meta: crate::rules::catalog::RuleMeta {
                    level: Some(r.level),
                    files: r.raw_files.clone(),
                    help: r.help.clone(),
                    origin: crate::rules::catalog::Origin::User {
                        file: (r.source != INLINE_SOURCE).then(|| r.source.clone()),
                    },
                    fix: r.raw_fix.as_ref().map(|f| {
                        if f.safe {
                            crate::rules::catalog::FixSafety::Safe
                        } else {
                            crate::rules::catalog::FixSafety::Unsafe
                        }
                    }),
                    examples: crate::rules::catalog::Examples {
                        invalid: r.tests.invalid.clone(),
                        valid: r.tests.valid.clone(),
                        fixed: r
                            .tests
                            .fixed
                            .iter()
                            .map(|c| (c.input.clone(), c.output.clone()))
                            .collect(),
                    },
                    placeholder: false,
                },
            })
            .collect()
    }

    fn codes(&self, cfg: &toml::Value) -> Vec<String> {
        self.rules(cfg).iter().map(|r| r.id.clone()).collect()
    }

    fn docs(&self) -> RuleDocs {
        RuleDocs {
            what_it_does: "Matches **code structure** (the syntax tree) against rules you define, \
                so a rule keeps working whatever the formatting, comments or import aliases. \
                KPT matches text; KST matches nodes. Each rule has its own id (starting with \
                `KST`) and is addressable in `select`, `ignore`, `per-file-ignores` and \
                `# noqa`. A rule can carry a `fix` that rewrites or deletes each match.",
            why_bad: "Some conventions are about structure, which a regex cannot express reliably: \
                no `assert` inside pytest fixtures, no call to X from within Y, no function with \
                a given decorator. A structural rule states that directly.",
            example: Some(Example {
                bad: "import pytest\n\n\n@pytest.fixture\ndef my_fixture():\n    a = 1\n    assert a == 3  # error[KST001]",
                good: "import pytest\n\n\n@pytest.fixture\ndef my_fixture():\n    a = 1\n    if a != 3:\n        raise AssertionError(a)",
            }),
            sections: vec![
                DocSection {
                    title: "Defining rules",
                    body: "```toml\n\
                        [[tool.konform.lint.structural-rules.rules]]\n\
                        id      = \"KST001\"\n\
                        message = \"Do not use assert inside a pytest fixture.\"\n\
                        help    = \"Raise an explicit exception instead.\"\n\
                        level   = \"error\"\n\
                        files   = [\"tests/**\"]\n\
                        match   = { kind = \"assert\", inside = { decorated_with = \"pytest.fixture\" } }\n\
                        ```\n\n\
                        Rules are loaded from the first available source:\n\n\
                        1. Inline `[[tool.konform.lint.structural-rules.rules]]` in the config file.\n\
                        2. `rules_file = \"path\"` in `[tool.konform.lint.structural-rules]` (`.toml` or `.yaml`).\n\
                        3. `konform_rules.toml` next to the config file (use `[[rules]]` tables; it also holds KPT `[[patterns]]`; the file name can be changed with the top-level `rules-file`, see [user-defined-patterns](kpt.md)).\n\n\
                        An invalid rule is a hard error: `konform check` prints every problem \
                        (`error: <source>: rule 'KST002': <why>`) and exits 2 without linting, so \
                        a typo cannot produce a false green in CI. The language server instead \
                        shows one warning and keeps running the valid rules. Violations are reported at the matched node: the name for functions and \
                        classes, the first line for other blocks.",
                },
                DocSection {
                    title: "Matchers",
                    body: "A `match` is a table whose conditions must **all** hold:\n\n\
                        | Key | Meaning |\n\
                        | --- | --- |\n\
                        | `kind` | node kind, or a list (any of): `function` `class` `lambda` `assert` `assign` `import` `return` `raise` `yield` `try` `with` `for` `while` `if` `break` `continue` `call` `await` `name` `attribute` |\n\
                        | `name` | regex searched in the node's identifier (anchor it with `^…$`) |\n\
                        | `qualname` | import-resolved dotted name of a `name` / `attribute` node |\n\
                        | `callee` | import-resolved dotted name of a call's function |\n\
                        | `decorated_with` | import-resolved decorator name(s) on a function or class |\n\
                        | `arg` | some argument of a `call` satisfies all given fields: `name` (regex on a keyword argument's name), `position` (0-based index among the positional arguments), `value` (regex on the argument's source text, quotes included). `name` and `position` can't be combined |\n\
                        | `param` | `{ name = \"regex\" }`: some parameter of a function or lambda has a matching name (any kind, without stars) |\n\
                        | `condition` | regex on the source text of a `while` / `if` test |\n\
                        | `children` | `{ match = {…}, count = n }` or `min` / `max`: number of direct children (as `konform ast` shows them) that match; at least one by default |\n\
                        | `inside` | some ancestor matches |\n\
                        | `has` | some descendant matches |\n\
                        | `not` | the node does not match |\n\
                        | `all` / `any` | lists of matchers; all / at least one must match |",
                },
                DocSection {
                    title: "Writing rules",
                    body: "`konform ast FILE` prints the tree exactly as KST sees it. Each line is a \
                        node you can match with `kind`, with its position and the values the \
                        conditions compare against (`name`, import-resolved `qualname` / `callee`, \
                        `decorators`, and each call's `args`, each function's `params` and each \
                        `while` / `if` `condition`):\n\n\
                        ```text\n\
                        $ konform ast tests/conftest.py\n\
                        import 1:1\n\
                        function 5:5  name=my_fixture  params=[request]  decorators=[pytest.fixture]\n\
                        \x20 call 6:9  name=getfixturevalue  args=['db']\n\
                        \x20 assert 8:5\n\
                        ```",
                },
                DocSection {
                    title: "Testing rules",
                    body: "Add `valid` / `invalid` snippets to a rule and run `konform rule --test`. \
                        Each `valid` snippet must produce no violation of that rule, each `invalid` \
                        one at least one (the rule's `files` glob is ignored for snippets). Exit code \
                        1 if a snippet fails, 2 if a rule is invalid; handy in CI next to \
                        `konform check`.\n\n\
                        ```toml\n\
                        [[rules]]\n\
                        id      = \"KST001\"\n\
                        message = \"No `assert` in pytest fixtures\"\n\
                        match   = { kind = \"assert\", inside = { kind = \"function\", decorated_with = \"pytest.fixture\" } }\n\
                        \n\
                        [rules.test]\n\
                        valid   = [\"import pytest\\n@pytest.fixture\\ndef f():\\n    return 1\\n\"]\n\
                        invalid = [\"import pytest\\n@pytest.fixture\\ndef f():\\n    assert 1\\n\"]\n\
                        ```",
                },
                DocSection {
                    title: "Documenting rules",
                    body: "Rules can carry `tags` (free-form labels, filterable with \
                        `konform rule --list --tags a,b`) and a `docs` table with a `rationale` \
                        and `see` references, both shown by `konform rule --explain`. They are \
                        documentation only: they do not affect matching and are not part of the \
                        cache fingerprint. Older konform versions reject these keys in \
                        `[[rules]]`.\n\n\
                        ```toml\n\
                        [[rules]]\n\
                        id      = \"KST001\"\n\
                        message = \"No `assert` in pytest fixtures\"\n\
                        tags    = [\"tests\", \"pytest\"]\n\
                        match   = { kind = \"assert\", inside = { decorated_with = \"pytest.fixture\" } }\n\
                        \n\
                        [rules.docs]\n\
                        rationale = \"Asserts are stripped under `python -O`.\"\n\
                        see       = [\"https://example.com/testing-guide\"]\n\
                        ```",
                },
                DocSection {
                    title: "Fixes",
                    body: "Add a `fix` table to make a rule fixable. `replace` is a template for the \
                        matched node; `delete = true` removes the matched statement (an expression \
                        on its own line, like `breakpoint()`, counts), leaving `pass` when the \
                        block would be empty. Fixes are **unsafe** (applied only with \
                        `--unsafe-fixes`) unless the rule sets `safe = true`, since konform can't \
                        know what a hand-written rewrite does.\n\n\
                        ```toml\n\
                        [[rules]]\n\
                        id      = \"KST002\"\n\
                        message = \"Use the project logger instead of print()\"\n\
                        match   = { callee = \"print\" }\n\
                        fix     = { replace = \"logger.info({args})\", safe = true }\n\
                        \n\
                        [rules.test]\n\
                        fixed = [{ input = \"print(x)\\n\", output = \"logger.info(x)\\n\" }]\n\
                        ```\n\n\
                        Placeholders: `{text}` (the node's source), `{name}` (its identifier, as \
                        matched by `name`), `{args}` (a call's arguments without parentheses), \
                        `{callee}` (a call's function), `{receiver}` (the object in `obj.attr` or \
                        `obj.method()`). Write `{{` / `}}` for literal braces. A match lacking a \
                        placeholder (`{args}` on a name) is reported but not fixed, and so is a \
                        statement sharing its line with another (`a = 1; b = 2`). When matches \
                        overlap, the outermost is fixed first and the rest on the next pass. \
                        `fixed` self-tests run the fix until it settles.",
                },
                DocSection {
                    title: "Editor support",
                    body: "`konform rule --schema > konform-rules.schema.json` writes a JSON Schema of \
                        the rules file (the `kind` list is generated from the vocabulary). \
                        Reference it for completion and validation, e.g. with taplo put \
                        `#:schema ./konform-rules.schema.json` at the top of `konform_rules.toml`.",
                },
                DocSection {
                    title: "Stopping the search",
                    body: "`inside` and `has` accept `stop_by`, a matcher that ends the search: the \
                        node matching it is still tried first, nothing beyond it is. To ignore \
                        helper functions nested in a fixture:\n\n\
                        ```toml\n\
                        match = { kind = \"assert\", inside = { decorated_with = \"pytest.fixture\", stop_by = { kind = \"function\" } } }\n\
                        ```",
                },
                DocSection {
                    title: "Arguments, parameters, conditions, children",
                    body: "These match syntax only; nothing is evaluated. String values are regex \
                        searches, so anchor them with `^…$`. `arg` only applies to calls; to test \
                        a decorator's arguments, match the decorator call itself with `callee`. A \
                        bare `@retry` has no call, so no arguments.\n\n\
                        Autouse fixtures:\n\n\
                        ```toml\n\
                        match = { callee = \"pytest.fixture\", arg = { name = \"^autouse$\", value = \"^True$\" } }\n\
                        ```\n\n\
                        Retries without a `stop`:\n\n\
                        ```toml\n\
                        match = { callee = \"tenacity.retry\", not = { arg = { name = \"^stop$\" } } }\n\
                        ```\n\n\
                        Endless loops (`while True` that never leaves):\n\n\
                        ```toml\n\
                        match = { kind = \"while\", condition = \"^True$\", not = { has = { kind = [\"break\", \"return\", \"raise\"], stop_by = { kind = [\"for\", \"while\", \"function\", \"lambda\", \"class\"] } } } }\n\
                        ```\n\n\
                        A function with a given parameter:\n\n\
                        ```toml\n\
                        match = { kind = \"function\", param = { name = \"^logger_fixture$\" } }\n\
                        ```\n\n\
                        A class with exactly one test method (methods nested inside other \
                        functions are not direct children):\n\n\
                        ```toml\n\
                        match = { kind = \"class\", children = { match = { kind = \"function\", name = \"^test_\" }, count = 1 } }\n\
                        ```",
                },
                DocSection {
                    title: "Name resolution",
                    body: "Names resolve through the file's imports: `@fixture` after \
                        `from pytest import fixture`, `@pt.fixture` after `import pytest as pt` and \
                        `@pytest.fixture(scope=\"session\")` all count as `pytest.fixture`. Simple \
                        alias assignments (`fx = pytest.fixture`) resolve the same way; they are \
                        ignored for any name that is also assigned something else in the file, \
                        and a call result (`fx = pytest.fixture(scope=\"session\")`) is a value, \
                        not an alias. Resolution is file-wide and ignores local rebinding.",
                },
            ],
            options: vec![
                RuleOption {
                    name: "level",
                    ty: "\"warning\" | \"error\"",
                    default: "`\"warning\"`".to_owned(),
                    description: "Default severity for rules that don't set their own.",
                },
                RuleOption {
                    name: "rules_file",
                    ty: "str",
                    default: "unset".to_owned(),
                    description: "Load rules from this file instead of auto-discovery.",
                },
                RuleOption {
                    name: "rules",
                    ty: "array of tables",
                    default: "`[]`".to_owned(),
                    description: "Inline rules.",
                },
            ],
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RuleSelection;

    /// Architecture guard: KST's public vocabulary is konform-defined, so
    /// parser crates may only be named in the adapter layer.
    #[test]
    fn no_parser_types_outside_adapter() {
        const ADAPTER: [&str; 2] = ["node.rs", "resolve.rs"];
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/rules/kst");
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let file = path.file_name().unwrap().to_string_lossy().into_owned();
            if ADAPTER.contains(&file.as_str()) || !file.ends_with(".rs") {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            // Only inspect code above the test module.
            let code = text.split("#[cfg(test)]").next().unwrap();
            assert!(
                !code.contains("ruff_"),
                "{file} names a parser crate; route it through kst/node.rs"
            );
        }
    }

    const NO_ASSERT_IN_FIXTURE: &str = r#"
[[rules]]
id = "KST001"
message = "no assert in fixtures"
level = "error"
match = { kind = "assert", inside = { kind = "function", decorated_with = "pytest.fixture" } }
"#;

    fn ctx_path(path: &str, source: &str) -> FileContext {
        FileContext::from_source(PathBuf::from(path), source.to_owned())
    }

    fn ctx(source: &str) -> FileContext {
        ctx_path("tests/test_x.py", source)
    }

    fn cfg(toml_src: &str) -> toml::Value {
        toml::from_str(toml_src).unwrap()
    }

    fn rule() -> KstRule {
        KstRule::new(None)
    }

    /// `(rule id, line)` of every violation, for compact assertions.
    fn hits(rules_toml: &str, source: &str) -> Vec<(String, usize)> {
        rule()
            .check(&ctx(source), &cfg(rules_toml))
            .into_iter()
            .map(|v| (v.rule, v.line))
            .collect()
    }

    fn ids(rules_toml: &str, source: &str) -> Vec<String> {
        hits(rules_toml, source)
            .into_iter()
            .map(|(id, _)| id)
            .collect()
    }

    // ── fixes ─────────────────────────────────────────────────────────────

    /// One rule matching `print(...)` calls with the given `fix` table.
    fn print_rule(fix: &str) -> String {
        format!(
            "[[rules]]\nid = \"KST001\"\nmessage = \"no print\"\nmatch = {{ callee = \"print\" }}\nfix = {fix}\n"
        )
    }

    /// Apply the rules' fix once, with unsafe fixes allowed.
    fn fixed(rules_toml: &str, source: &str) -> Option<String> {
        let mut ctx = ctx(source);
        ctx.unsafe_fixes = true;
        rule().fix(&ctx, &cfg(rules_toml)).unwrap()
    }

    #[test]
    fn replace_fills_in_placeholders() {
        let rules = print_rule(r#"{ replace = "log.info({args})" }"#);
        assert_eq!(
            fixed(&rules, "print('a', b)\nx = 1\n").as_deref(),
            Some("log.info('a', b)\nx = 1\n")
        );
        let rules = print_rule(r#"{ replace = "{{{callee}}}: {name} / {text}" }"#);
        assert_eq!(
            fixed(&rules, "print(1)\n").as_deref(),
            Some("{print}: print / print(1)\n")
        );
    }

    #[test]
    fn receiver_is_the_object_of_a_method_call() {
        let rules = "[[rules]]\nid = \"KST001\"\nmessage = \"m\"\nmatch = { kind = \"call\", name = \"^warn$\" }\nfix = { replace = \"{receiver}.warning({args})\" }\n";
        assert_eq!(
            fixed(rules, "self.log.warn('x')\n").as_deref(),
            Some("self.log.warning('x')\n")
        );
    }

    #[test]
    fn a_missing_placeholder_makes_only_that_match_unfixable() {
        let rules = "[[rules]]\nid = \"KST001\"\nmessage = \"m\"\nmatch = { name = \"^foo$\" }\nfix = { replace = \"bar({args})\" }\n";
        let violations = rule().check(&ctx("foo(1)\nfoo\n"), &cfg(rules));
        let fixable: Vec<bool> = violations.iter().map(|v| v.fixable).collect();
        // The call, its callee name, and the bare name.
        assert_eq!(fixable, [true, false, false]);
    }

    #[test]
    fn delete_removes_statements_and_keeps_blocks_valid() {
        let rules = print_rule("{ delete = true }");
        assert_eq!(
            fixed(&rules, "a = 1\nprint(a)\nb = 2\n").as_deref(),
            Some("a = 1\nb = 2\n")
        );
        assert_eq!(
            fixed(&rules, "def f():\n    print(1)\n").as_deref(),
            Some("def f():\n    pass\n")
        );
        assert_eq!(
            fixed(&rules, "def f():\n    print(1)\n    return 2\n").as_deref(),
            Some("def f():\n    return 2\n")
        );
        assert_eq!(
            fixed(&rules, "if x:\n    pass\nelse:\n    print(1)\n").as_deref(),
            Some("if x:\n    pass\nelse:\n    pass\n")
        );
    }

    #[test]
    fn delete_skips_expressions_that_are_not_statements() {
        let rules = print_rule("{ delete = true }");
        let violations = rule().check(&ctx("x = print(1)\n"), &cfg(&rules));
        assert!(!violations[0].fixable);
        assert_eq!(fixed(&rules, "x = print(1)\n"), None);
    }

    #[test]
    fn overlapping_matches_fix_the_outermost_first() {
        let rules = print_rule(r#"{ replace = "log({args})" }"#);
        let once = fixed(&rules, "print(print(1))\n").unwrap();
        assert_eq!(once, "log(print(1))\n");
        assert_eq!(fixed(&rules, &once).as_deref(), Some("log(log(1))\n"));
    }

    #[test]
    fn unsafe_fixes_need_the_flag_and_safe_ones_do_not() {
        let unsafe_rules = print_rule(r#"{ replace = "log({args})" }"#);
        let safe_rules = print_rule(r#"{ replace = "log({args})", safe = true }"#);
        let plain = ctx("print(1)\n");
        assert_eq!(rule().fix(&plain, &cfg(&unsafe_rules)).unwrap(), None);
        assert!(rule().fix(&plain, &cfg(&safe_rules)).unwrap().is_some());

        let r = rule();
        r.check(&plain, &cfg(&unsafe_rules));
        assert!(r.is_unsafe_fix_code("KST001"));
        r.check(&plain, &cfg(&safe_rules));
        assert!(!r.is_unsafe_fix_code("KST001"));
    }

    #[test]
    fn fixes_honour_unfixable_targets_and_noqa() {
        let rules = print_rule(r#"{ replace = "log({args})", safe = true }"#);
        let mut c = ctx("print(1)\n");
        c.fix_selection.ignore = vec!["KST001".into()];
        assert_eq!(rule().fix(&c, &cfg(&rules)).unwrap(), None);

        let mut c = ctx("print(1)\nprint(2)\n");
        c.fix_target = Some(crate::rules::FixTarget {
            rule: "KST001".into(),
            line: 2,
            col: 0,
        });
        assert_eq!(
            rule().fix(&c, &cfg(&rules)).unwrap().as_deref(),
            Some("print(1)\nlog(2)\n")
        );

        assert_eq!(fixed(&rules, "print(1)  # noqa: KST001\n"), None);
    }

    #[test]
    fn invalid_fix_tables_are_config_errors() {
        for (fix, why) in [
            (r#"{ replace = "{nope}" }"#, "unknown placeholder '{nope}'"),
            (r#"{ replace = "x", delete = true }"#, "not both"),
            ("{ safe = true }", "needs `replace` or `delete = true`"),
        ] {
            let errors = rule().config_errors(&cfg(&print_rule(fix)));
            assert!(errors.iter().any(|e| e.contains(why)), "{fix}: {errors:?}");
        }
    }

    #[test]
    fn explain_and_fingerprint_include_the_fix() {
        let a = cfg(&print_rule(r#"{ replace = "log({args})" }"#));
        let b = cfg(&print_rule(r#"{ replace = "log({args})", safe = true }"#));
        assert_ne!(rule().fingerprint(&a), rule().fingerprint(&b));
        let explain = &rule().catalog(&a)[0].explain;
        assert!(
            explain.contains("- **Fix:** replace with `log({args})` (unsafe"),
            "{explain}"
        );
    }

    #[test]
    fn fixed_self_tests_check_the_output() {
        let toml = r#"
[[rules]]
id = "KST001"
message = "m"
match = { callee = "print" }
fix = { replace = "log({args})" }

[rules.test]
fixed = [
    { input = "print(print(1))\n", output = "log(log(1))\n" },
    { input = "print(1)\n", output = "print(1)\n" },
]
"#;
        let r = &rule().self_tests(&cfg(toml))[0];
        assert_eq!(r.passed, 1, "{r:?}");
        assert_eq!(
            r.failures,
            ["fixed[1]: expected \"print(1)\\n\", got \"log(1)\\n\""]
        );
    }

    /// One rule matching `kind` nodes with the given `fix` table.
    fn kind_fix_rule(kind: &str, fix: &str) -> String {
        format!(
            "[[rules]]\nid = \"KST002\"\nmessage = \"m\"\nmatch = {{ kind = \"{kind}\" }}\nfix = {fix}\n"
        )
    }

    #[test]
    fn deleting_the_only_statement_of_any_block_leaves_pass() {
        let rules = kind_fix_rule("assert", "{ delete = true }");
        for (src, want) in [
            ("assert x\nprint(1)\n", "print(1)\n"),
            ("class A:\n    assert x\n", "class A:\n    pass\n"),
            ("if a:\n    assert x\n", "if a:\n    pass\n"),
            (
                "if a:\n    pass\nelif b:\n    assert x\nelse:\n    assert y\n",
                "if a:\n    pass\nelif b:\n    pass\nelse:\n    pass\n",
            ),
            (
                "for i in r:\n    assert x\nelse:\n    assert y\n",
                "for i in r:\n    pass\nelse:\n    pass\n",
            ),
            (
                "while a:\n    assert x\nelse:\n    assert y\n",
                "while a:\n    pass\nelse:\n    pass\n",
            ),
            ("with a:\n    assert x\n", "with a:\n    pass\n"),
            (
                "try:\n    assert x\nexcept E:\n    assert y\nelse:\n    assert z\nfinally:\n    assert w\n",
                "try:\n    pass\nexcept E:\n    pass\nelse:\n    pass\nfinally:\n    pass\n",
            ),
            (
                "match v:\n    case 1:\n        assert x\n",
                "match v:\n    case 1:\n        pass\n",
            ),
            // Not alone in the block: the line just goes away.
            ("class A:\n    assert x\n    y = 1\n", "class A:\n    y = 1\n"),
        ] {
            assert_eq!(fixed(&rules, src).as_deref(), Some(want), "{src}");
        }
    }

    #[test]
    fn receiver_replaces_an_attribute_with_its_object() {
        let rules = "[[rules]]\nid = \"KST002\"\nmessage = \"m\"\nmatch = { kind = \"attribute\", name = \"^b$\" }\nfix = { replace = \"{receiver}.c\" }\n";
        assert_eq!(fixed(rules, "x = a.b\n").as_deref(), Some("x = a.c\n"));
    }

    #[test]
    fn placeholders_a_node_does_not_have_leave_it_unfixable() {
        let unfixable = |match_: &str, template: &str, src: &str| {
            let rules = format!(
                "[[rules]]\nid = \"KST002\"\nmessage = \"m\"\nmatch = {match_}\nfix = {{ replace = \"{template}\" }}\n"
            );
            let violations = rule().check(&ctx(src), &cfg(&rules));
            assert_eq!(violations.len(), 1, "{match_} on {src}");
            !violations[0].fixable
        };
        // A plain function call has no receiver; a bare name has no callee.
        assert!(unfixable(
            r#"{ kind = "call", name = "^foo$" }"#,
            "{receiver}",
            "foo(1)\n"
        ));
        assert!(unfixable(
            r#"{ kind = "name", name = "^foo$" }"#,
            "{callee}",
            "x = foo\n"
        ));
        assert!(unfixable(
            r#"{ kind = "name", name = "^foo$" }"#,
            "{receiver}",
            "x = foo\n"
        ));
        assert!(!unfixable(
            r#"{ kind = "call", name = "^foo$" }"#,
            "{callee}",
            "foo(1)\n"
        ));
    }

    #[test]
    fn explain_says_what_the_fix_does_and_how_safe_it_is() {
        let explain = |fix: &str| rule().catalog(&cfg(&print_rule(fix)))[0].explain.clone();
        assert!(explain("{ delete = true }")
            .contains("- **Fix:** delete the statement (unsafe, needs `--unsafe-fixes`)"));
        assert!(explain("{ delete = true, safe = true }")
            .contains("- **Fix:** delete the statement (safe)"));
    }

    #[test]
    fn fixed_self_tests_report_why_a_case_could_not_run() {
        let run = |rule_extra: &str, input: &str| {
            let toml = format!(
                "[[rules]]\nid = \"KST001\"\nmessage = \"m\"\nmatch = {{ callee = \"print\" }}\n{rule_extra}\n[rules.test]\nfixed = [{{ input = {input:?}, output = \"\" }}]\n"
            );
            rule().self_tests(&cfg(&toml))[0].failures.clone()
        };
        assert_eq!(run("", "print(1)\n"), ["fixed[0]: the rule has no `fix`"]);
        assert_eq!(
            run("fix = { delete = true }", "def (:\n"),
            ["fixed[0]: snippet does not parse"]
        );
        // A template that leaves broken Python behind.
        let failures = run("fix = { replace = \"(\" }", "print(1)\n");
        assert_eq!(failures.len(), 1);
        assert!(
            failures[0].starts_with("fixed[0]: fix produced invalid Python"),
            "{failures:?}"
        );
        // A template whose output matches again, forever.
        assert_eq!(
            run("fix = { replace = \"print(print({args}))\" }", "print(1)\n"),
            ["fixed[0]: fix did not settle after 10 passes"]
        );
    }

    // ── the motivating example ────────────────────────────────────────────

    #[test]
    fn assert_in_pytest_fixture_is_reported() {
        let src =
            "import pytest\n\n\n@pytest.fixture\ndef my_fixture():\n    a = 1\n    assert a == 3\n";
        let vs = rule().check(&ctx(src), &cfg(NO_ASSERT_IN_FIXTURE));
        assert_eq!(vs.len(), 1);
        let v = &vs[0];
        assert_eq!((v.rule.as_str(), v.line, v.col), ("KST001", 7, 4));
        assert_eq!(v.message, "KST001: no assert in fixtures");
        assert_eq!(v.level, Level::Error);
        assert!(!v.fixable);
    }

    #[test]
    fn assert_in_plain_function_or_test_is_fine() {
        let src = "import pytest\n\ndef helper():\n    assert 1\n\ndef test_it():\n    assert 2\n";
        assert!(hits(NO_ASSERT_IN_FIXTURE, src).is_empty());
    }

    #[test]
    fn fixture_spellings_are_resolved_through_imports() {
        for (imports, deco) in [
            ("import pytest", "@pytest.fixture"),
            ("import pytest", "@pytest.fixture(scope='session')"),
            ("import pytest as pt", "@pt.fixture"),
            ("from pytest import fixture", "@fixture"),
            ("from pytest import fixture as fx", "@fx()"),
        ] {
            let src = format!("{imports}\n\n{deco}\ndef f():\n    assert 1\n");
            assert_eq!(
                hits(NO_ASSERT_IN_FIXTURE, &src).len(),
                1,
                "{imports} / {deco}"
            );
        }
    }

    #[test]
    fn assigned_fixture_aliases_are_resolved() {
        for (setup, deco) in [
            ("import pytest\nfx = pytest.fixture", "@fx"),
            ("import pytest\nfx = pytest.fixture", "@fx(scope='session')"),
            ("import pytest as pt\nfx = pt.fixture", "@fx"),
            ("from pytest import fixture\nfx = fixture", "@fx"),
            ("import pytest\nfx: object = pytest.fixture", "@fx"),
            ("import pytest\nfx = pytest.fixture\nfy = fx", "@fy"),
        ] {
            let src = format!("{setup}\n\n{deco}\ndef f():\n    assert 1\n");
            assert_eq!(
                hits(NO_ASSERT_IN_FIXTURE, &src).len(),
                1,
                "{setup} / {deco}"
            );
        }
    }

    #[test]
    fn rebound_alias_is_not_trusted() {
        let src = "import pytest\nfx = pytest.fixture\nfx = something_else()\n\n@fx\ndef f():\n    assert 1\n";
        assert!(hits(NO_ASSERT_IN_FIXTURE, src).is_empty());
    }

    #[test]
    fn unrelated_decorator_with_same_name_is_not_a_fixture() {
        let src = "from mylib import fixture\n\n@fixture\ndef f():\n    assert 1\n";
        assert!(hits(NO_ASSERT_IN_FIXTURE, src).is_empty());
    }

    #[test]
    fn async_fixture_and_multiple_asserts() {
        let src = "import pytest\n\n@pytest.fixture\nasync def f():\n    assert 1\n    if x:\n        assert 2\n";
        assert_eq!(
            hits(NO_ASSERT_IN_FIXTURE, src),
            [("KST001".into(), 5), ("KST001".into(), 7)]
        );
    }

    // ── relations ─────────────────────────────────────────────────────────

    const STOP_AT_NESTED_DEF: &str = r#"
[[rules]]
id = "KST001"
message = "m"
match = { kind = "assert", inside = { kind = "function", decorated_with = "pytest.fixture", stop_by = { kind = "function" } } }
"#;

    const NESTED: &str = "import pytest\n\n@pytest.fixture\ndef f():\n    def check():\n        assert 1\n    assert 2\n";

    #[test]
    fn inside_searches_all_ancestors_by_default() {
        assert_eq!(hits(NO_ASSERT_IN_FIXTURE, NESTED).len(), 2);
    }

    #[test]
    fn stop_by_ends_the_ancestor_search() {
        assert_eq!(hits(STOP_AT_NESTED_DEF, NESTED), [("KST001".into(), 7)]);
    }

    #[test]
    fn stop_by_node_is_still_tested_against_the_relation() {
        // The nearest function IS the fixture: it matches before it stops.
        let src = "import pytest\n\n@pytest.fixture\ndef f():\n    assert 1\n";
        assert_eq!(hits(STOP_AT_NESTED_DEF, src).len(), 1);
    }

    const FIXTURE_WITHOUT_YIELD: &str = r#"
[[rules]]
id = "KST002"
message = "fixture never yields"
match = { kind = "function", decorated_with = "pytest.fixture", not = { has = { kind = ["yield"] } } }
"#;

    #[test]
    fn has_and_not_find_fixtures_without_yield() {
        let src = "import pytest\n\n@pytest.fixture\ndef plain():\n    return 1\n\n@pytest.fixture\ndef gen():\n    yield 1\n";
        // Reported on the function name's line, not the decorator.
        assert_eq!(hits(FIXTURE_WITHOUT_YIELD, src), [("KST002".into(), 4)]);
    }

    #[test]
    fn has_stop_by_ignores_nested_scopes() {
        let toml = r#"
[[rules]]
id = "KST003"
message = "m"
match = { kind = "function", has = { kind = "yield", stop_by = { kind = ["function", "lambda"] } } }
"#;
        // Only `outer` yields in its own scope; `wrapper`'s yield is nested.
        let src = "def outer():\n    yield 1\n\ndef wrapper():\n    def inner():\n        yield 2\n    return inner\n";
        assert_eq!(
            hits(toml, src),
            [("KST003".into(), 1), ("KST003".into(), 5)]
        );
    }

    // ── leaf conditions and combinators ───────────────────────────────────

    #[test]
    fn callee_resolves_aliases_and_from_imports() {
        let toml = "[[rules]]\nid = \"KST010\"\nmessage = \"m\"\nmatch = { kind = \"call\", callee = [\"os.system\"] }\n";
        for src in [
            "import os\nos.system('x')\n",
            "import os as o\no.system('x')\n",
            "from os import system\nsystem('x')\n",
            "from os import system as sh\nsh('x')\n",
        ] {
            assert_eq!(ids(toml, src), ["KST010"], "{src}");
        }
        assert!(ids(toml, "import subprocess\nsubprocess.run('x')\n").is_empty());
    }

    #[test]
    fn name_is_a_regex_search_on_the_identifier() {
        let toml = "[[rules]]\nid = \"KST011\"\nmessage = \"m\"\nmatch = { kind = \"function\", name = \"^test_\" }\n";
        let src = "def test_a(): pass\ndef helper(): pass\nclass T:\n    def test_b(self): pass\n";
        assert_eq!(
            hits(toml, src),
            [("KST011".into(), 1), ("KST011".into(), 4)]
        );
    }

    #[test]
    fn qualname_matches_name_and_attribute_nodes() {
        let toml =
            "[[rules]]\nid = \"KST012\"\nmessage = \"m\"\nmatch = { qualname = \"os.environ\" }\n";
        let src = "import os\nx = os.environ\nfrom os import environ\ny = environ\n";
        assert_eq!(
            hits(toml, src),
            [("KST012".into(), 2), ("KST012".into(), 4)]
        );
    }

    #[test]
    fn any_all_and_not_combine() {
        let toml = r#"
[[rules]]
id = "KST013"
message = "m"
match = { any = [{ kind = "raise" }, { kind = "assert" }], not = { inside = { kind = "class" } } }
"#;
        let src = "assert 1\nraise E\nclass C:\n    def f(self):\n        assert 2\n";
        assert_eq!(
            hits(toml, src),
            [("KST013".into(), 1), ("KST013".into(), 2)]
        );

        let toml_all = r#"
[[rules]]
id = "KST014"
message = "m"
match = { all = [{ kind = "function" }, { name = "^_" }] }
"#;
        assert_eq!(
            hits(toml_all, "def _a(): pass\ndef b(): pass\n"),
            [("KST014".into(), 1)]
        );
    }

    #[test]
    fn decorated_with_works_on_classes() {
        let toml = "[[rules]]\nid = \"KST015\"\nmessage = \"m\"\nmatch = { kind = \"class\", decorated_with = \"dataclasses.dataclass\" }\n";
        let src = "from dataclasses import dataclass\n\n@dataclass\nclass A: pass\nclass B: pass\n";
        assert_eq!(hits(toml, src), [("KST015".into(), 4)]);
    }

    // ── arg, param, condition, children ───────────────────────────────────

    fn m(matcher: &str) -> String {
        format!("[[rules]]\nid = \"KST900\"\nmessage = \"m\"\nmatch = {matcher}\n")
    }

    #[test]
    fn arg_finds_decorator_keyword_arguments() {
        let rules = m(
            "{ callee = \"pytest.fixture\", arg = { name = \"^autouse$\", value = \"^True$\" } }",
        );
        let src = "import pytest\n\n@pytest.fixture(autouse=True)\ndef a(): ...\n\n@pytest.fixture(autouse=False)\ndef b(): ...\n\n@pytest.fixture\ndef c(): ...\n\n@pytest.fixture(scope='x')\ndef d(): ...\n";
        assert_eq!(hits(&rules, src), [("KST900".into(), 3)]);
    }

    #[test]
    fn arg_position_and_value_use_verbatim_source() {
        let rules = m("{ callee = \"open\", arg = { position = 1, value = \"w\" } }");
        let src = "open(p, 'w')\nopen(p, 'r')\nopen('w')\nopen(p, mode='w')\nopen(p, *xs)\n";
        assert_eq!(hits(&rules, src), [("KST900".into(), 1)]);
        let quoted = m("{ callee = \"open\", arg = { value = \"^'w'$\" } }");
        assert_eq!(hits(&quoted, "open(p, 'w')\nopen(p, 'ww')\n").len(), 1);
        let star = m("{ kind = \"call\", arg = { value = \"^\\\\*xs$\" } }");
        assert_eq!(hits(&star, "f(*xs)\nf(xs)\n"), [("KST900".into(), 1)]);
    }

    #[test]
    fn not_arg_finds_calls_missing_an_argument() {
        let rules = m("{ callee = \"tenacity.retry\", not = { arg = { name = \"^stop$\" } } }");
        let src = "import tenacity\n\n@tenacity.retry(wait=1)\ndef a(): ...\n\n@tenacity.retry(stop=3)\ndef b(): ...\n\n@tenacity.retry(**kw)\ndef c(): ...\n";
        assert_eq!(
            hits(&rules, src),
            [("KST900".into(), 3), ("KST900".into(), 9)]
        );
    }

    #[test]
    fn param_matches_every_parameter_form() {
        let rules = m("{ param = { name = \"^p$\" } }");
        for src in [
            "def f(p, /): ...\n",
            "def f(a, p): ...\n",
            "def f(*, p): ...\n",
            "def f(*p): ...\n",
            "def f(**p): ...\n",
            "g = lambda p: 1\n",
        ] {
            assert_eq!(hits(&rules, src).len(), 1, "{src}");
        }
        for src in ["def f(a, q=p): ...\n", "def f(): ...\n", "g = lambda: 1\n"] {
            assert!(hits(&rules, src).is_empty(), "{src}");
        }
    }

    #[test]
    fn condition_matches_while_and_if_tests() {
        let rules = m("{ kind = \"while\", condition = \"^True$\", not = { has = { kind = [\"break\", \"return\", \"raise\"], stop_by = { kind = [\"for\", \"while\", \"function\", \"lambda\", \"class\"] } } } }");
        let src = "while True:\n    pass\n\nwhile True:\n    break\n\nwhile x:\n    pass\n\nwhile True:\n    for i in y:\n        break\n";
        assert_eq!(
            hits(&rules, src),
            [("KST900".into(), 1), ("KST900".into(), 10)]
        );
        let ifs = m("{ kind = \"if\", condition = \"x\\\\s*>\" }");
        assert_eq!(
            hits(&ifs, "if x > 1:\n    pass\nif y:\n    pass\n").len(),
            1
        );
    }

    #[test]
    fn children_counts_direct_children_only() {
        let rules = m("{ kind = \"class\", children = { match = { kind = \"function\", name = \"^test_\" }, count = 1 } }");
        let one = "class A:\n    def test_a(self):\n        def test_inner(): ...\n";
        let two = "class B:\n    def test_a(self): ...\n    def test_b(self): ...\n";
        assert_eq!(hits(&rules, one), [("KST900".into(), 1)]);
        assert!(hits(&rules, two).is_empty());
        let none =
            m("{ kind = \"class\", children = { match = { kind = \"function\" }, count = 0 } }");
        assert_eq!(
            hits(
                &none,
                "class A:\n    x = 1\nclass B:\n    def f(self): ...\n"
            )
            .len(),
            1
        );
        let range = m("{ kind = \"class\", children = { match = { kind = \"function\" }, min = 2, max = 3 } }");
        let src = "class A:\n    def a(self): ...\n\nclass B:\n    def a(self): ...\n    def b(self): ...\n";
        assert_eq!(hits(&range, src), [("KST900".into(), 4)]);
        let default = m("{ kind = \"class\", children = { match = { kind = \"function\" } } }");
        assert_eq!(
            hits(
                &default,
                "class A:\n    x = 1\nclass B:\n    def f(self): ...\n"
            )
            .len(),
            1
        );
    }

    #[test]
    fn children_counts_the_first_child_and_not_grandchildren() {
        // The first child must count: a `while` test, a call's function.
        let call = m("{ kind = \"while\", children = { match = { kind = \"call\" } } }");
        assert_eq!(
            hits(&call, "while ready():\n    pass\n"),
            [("KST900".into(), 1)]
        );
        // Only `a(...)` is a direct child of the `if`, not the nested `b()`.
        let one = m("{ kind = \"if\", children = { match = { kind = \"call\" }, count = 1 } }");
        assert_eq!(hits(&one, "if a(b()):\n    pass\n"), [("KST900".into(), 1)]);
        // A decorator's call is a child of the class; the call inside it is not.
        let deco = m("{ kind = \"class\", children = { match = { kind = \"call\" }, count = 1 } }");
        assert_eq!(
            hits(&deco, "@d(e())\nclass A:\n    pass\n"),
            [("KST900".into(), 2)]
        );
        // `inside` within `children.match` sees the parent as an ancestor.
        let inside = m("{ kind = \"class\", children = { match = { kind = \"function\", inside = { kind = \"class\" } } } }");
        assert_eq!(
            hits(&inside, "class A:\n    def f(self): ...\n"),
            [("KST900".into(), 1)]
        );
    }

    #[test]
    fn new_matcher_keys_reject_bad_configs() {
        for (why, matcher) in [
            ("empty arg", "{ kind = \"call\", arg = {} }"),
            (
                "name and position",
                "{ kind = \"call\", arg = { name = \"a\", position = 0 } }",
            ),
            (
                "arg with decorated_with",
                "{ arg = { name = \"a\" }, decorated_with = \"x\" }",
            ),
            ("bad arg.name", "{ arg = { name = \"(\" } }"),
            ("bad arg.value", "{ arg = { value = \"(\" } }"),
            ("bad param.name", "{ param = { name = \"(\" } }"),
            ("bad condition", "{ condition = \"(\" }"),
            (
                "count with min",
                "{ children = { match = { kind = \"class\" }, count = 1, min = 1 } }",
            ),
            (
                "min above max",
                "{ children = { match = { kind = \"class\" }, min = 3, max = 1 } }",
            ),
            (
                "stop_by in children",
                "{ children = { match = { kind = \"class\", stop_by = { kind = \"class\" } } } }",
            ),
            ("children without match", "{ children = { count = 1 } }"),
        ] {
            assert!(loaded(&m(matcher)).is_empty(), "{why}");
        }
    }

    #[test]
    fn compound_statements_are_reported_on_their_header_line() {
        let toml = "[[rules]]\nid = \"KST016\"\nmessage = \"m\"\nmatch = { kind = \"try\" }\n";
        let src = "try:\n    pass\nexcept Exception:\n    pass\n";
        let v = &rule().check(&ctx(src), &cfg(toml))[0];
        assert_eq!((v.line, v.col, v.end_line, v.end_col), (1, 0, 1, 4));
    }

    // ── suppression, selection, scope ─────────────────────────────────────

    const FIXTURE_ASSERT_LINE: &str = "import pytest\n\n@pytest.fixture\ndef f():\n    assert 1";

    #[test]
    fn noqa_suppresses_exact_code_and_category() {
        for comment in ["# noqa: KST001", "# noqa: KST", "# noqa"] {
            let src = format!("{FIXTURE_ASSERT_LINE}  {comment}\n");
            assert!(hits(NO_ASSERT_IN_FIXTURE, &src).is_empty(), "{comment}");
        }
        let src = format!("{FIXTURE_ASSERT_LINE}  # noqa: KST002\n");
        assert_eq!(hits(NO_ASSERT_IN_FIXTURE, &src).len(), 1);
    }

    #[test]
    fn ignore_noqa_flag_reports_anyway() {
        let mut c = ctx(&format!("{FIXTURE_ASSERT_LINE}  # noqa\n"));
        c.ignore_noqa = true;
        assert_eq!(rule().check(&c, &cfg(NO_ASSERT_IN_FIXTURE)).len(), 1);
    }

    #[test]
    fn select_and_ignore_gate_each_rule_id() {
        let two = format!(
            "{NO_ASSERT_IN_FIXTURE}\n[[rules]]\nid = \"KST002\"\nmessage = \"m\"\nmatch = {{ kind = \"assert\" }}\n"
        );
        let src = format!("{FIXTURE_ASSERT_LINE}\n");
        let run = |select: &[&str], ignore: &[&str]| {
            let mut c = ctx(&src);
            c.selection = RuleSelection {
                select: select.iter().map(|s| s.to_string()).collect(),
                ignore: ignore.iter().map(|s| s.to_string()).collect(),
                ..Default::default()
            };
            let mut found: Vec<String> = rule()
                .check(&c, &cfg(&two))
                .into_iter()
                .map(|v| v.rule)
                .collect();
            found.sort();
            found
        };
        assert_eq!(run(&[], &[]), ["KST001", "KST002"]);
        assert_eq!(run(&[], &["KST001"]), ["KST002"]);
        assert_eq!(run(&[], &["KST"]), Vec::<String>::new());
        assert_eq!(run(&["KST002"], &[]), ["KST002"]);
    }

    #[test]
    fn files_glob_limits_where_a_rule_runs() {
        let toml = NO_ASSERT_IN_FIXTURE.replace("level = \"error\"", "files = [\"tests/**\"]");
        let src = format!("{FIXTURE_ASSERT_LINE}\n");
        let r = rule();
        let c = cfg(&toml);
        assert_eq!(r.check(&ctx_path("tests/test_a.py", &src), &c).len(), 1);
        assert!(r.check(&ctx_path("src/a.py", &src), &c).is_empty());
    }

    #[test]
    fn non_python_and_broken_files_are_skipped() {
        let src = format!("{FIXTURE_ASSERT_LINE}\n");
        assert!(rule()
            .check(&ctx_path("README.md", &src), &cfg(NO_ASSERT_IN_FIXTURE))
            .is_empty());
        assert!(rule()
            .check(&ctx("def (:\n"), &cfg(NO_ASSERT_IN_FIXTURE))
            .is_empty());
    }

    #[test]
    fn no_rules_means_no_violations() {
        assert!(rule().check(&ctx("assert 1\n"), &cfg("")).is_empty());
    }

    // ── config validation: bad rules are skipped, good ones still run ─────

    fn loaded(rules_toml: &str) -> Vec<String> {
        rule()
            .rules(&cfg(rules_toml))
            .iter()
            .map(|r| r.id.clone())
            .collect()
    }

    fn one(extra: &str) -> String {
        format!("[[rules]]\nid = \"KST900\"\nmessage = \"m\"\n{extra}\n")
    }

    #[test]
    fn invalid_rules_are_skipped() {
        for (why, extra) in [
            ("unknown kind", "match = { kind = \"banana\" }"),
            ("empty matcher", "match = {}"),
            (
                "unknown matcher field",
                "match = { kind = \"assert\", insde = { kind = \"class\" } }",
            ),
            ("bad regex", "match = { name = \"(\" }"),
            (
                "top-level stop_by",
                "match = { kind = \"assert\", stop_by = { kind = \"class\" } }",
            ),
            (
                "stop_by under not",
                "match = { not = { kind = \"assert\", stop_by = { kind = \"class\" } } }",
            ),
            ("empty any", "match = { any = [] }"),
            ("empty kind list", "match = { kind = [] }"),
            (
                "relation without conditions",
                "match = { kind = \"assert\", inside = { stop_by = { kind = \"class\" } } }",
            ),
            ("bad glob", "files = [\"[\"]\nmatch = { kind = \"assert\" }"),
            ("missing match", ""),
            (
                "unknown rule field",
                "colour = \"red\"\nmatch = { kind = \"assert\" }",
            ),
        ] {
            assert!(loaded(&one(extra)).is_empty(), "{why} must be rejected");
        }
    }

    #[test]
    fn config_errors_name_source_rule_and_reason() {
        let toml = format!(
            "{}\n[[rules]]\nid = \"KST901\"\nmessage = \"m\"\nmatch = {{ kind = \"nope\" }}\n",
            one("match = { kind = \"assert\" }")
        );
        let errors = rule().config_errors(&cfg(&toml));
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("rule 'KST901'"), "{errors:?}");
        assert!(errors[0].contains("unknown kind 'nope'"), "{errors:?}");
        assert!(rule()
            .config_errors(&cfg(&one("match = { kind = \"assert\" }")))
            .is_empty());
    }

    #[test]
    fn id_must_have_the_kst_prefix() {
        let toml = "[[rules]]\nid = \"MINE001\"\nmessage = \"m\"\nmatch = { kind = \"assert\" }\n";
        assert!(loaded(toml).is_empty());
    }

    #[test]
    fn duplicate_ids_keep_the_first() {
        let toml = format!(
            "{}\n{}",
            one("match = { kind = \"assert\" }"),
            one("match = { kind = \"raise\" }")
        );
        assert_eq!(loaded(&toml), ["KST900"]);
        assert_eq!(ids(&toml, "assert 1\nraise E\n"), ["KST900"]);
    }

    #[test]
    fn one_bad_rule_does_not_disable_the_others() {
        let toml = format!(
            "{}\n[[rules]]\nid = \"KST901\"\nmessage = \"m\"\nmatch = {{ kind = \"nope\" }}\n",
            one("match = { kind = \"assert\" }")
        );
        assert_eq!(loaded(&toml), ["KST900"]);
    }

    #[test]
    fn invalid_level_falls_back_to_the_default() {
        let toml = format!(
            "level = \"error\"\n{}",
            one("level = \"loud\"\nmatch = { kind = \"assert\" }")
        );
        // `level` before `[[rules]]` is the section default.
        let v = rule().check(&ctx("assert 1\n"), &cfg(&toml));
        assert_eq!(v[0].level, Level::Error);
    }

    // ── loading from files ────────────────────────────────────────────────

    const FILE_RULES: &str =
        "[[rules]]\nid = \"KST100\"\nmessage = \"m\"\n[rules.match]\nkind = \"assert\"\n";

    #[test]
    fn auto_discovers_konform_rules_toml() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("konform_rules.toml"), FILE_RULES).unwrap();
        let r = KstRule::new(Some(dir.path().to_path_buf()));
        assert_eq!(r.check(&ctx("assert 1\n"), &cfg("")).len(), 1);
    }

    #[test]
    fn konform_rules_toml_may_also_hold_kpt_patterns() {
        let dir = tempfile::tempdir().unwrap();
        let shared = format!(
            "{FILE_RULES}\n[[patterns]]\nid = \"KPT001\"\nmessage = \"m\"\npattern = 'x'\n"
        );
        std::fs::write(dir.path().join("konform_rules.toml"), shared).unwrap();
        let r = KstRule::new(Some(dir.path().to_path_buf()));
        assert!(r.config_errors(&cfg("")).is_empty());
        assert_eq!(r.check(&ctx("assert 1\n"), &cfg("")).len(), 1);
    }

    #[test]
    fn rules_file_accepts_toml_and_yaml() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("r.toml"), FILE_RULES).unwrap();
        std::fs::write(
            dir.path().join("r.yaml"),
            "rules:\n  - id: KST101\n    message: m\n    match:\n      kind: assert\n",
        )
        .unwrap();
        let r = KstRule::new(Some(dir.path().to_path_buf()));
        let toml_hits = r.check(&ctx("assert 1\n"), &cfg("rules_file = \"r.toml\""));
        assert_eq!(toml_hits[0].rule, "KST100");
        let yaml_hits = r.check(&ctx("assert 1\n"), &cfg("rules_file = \"r.yaml\""));
        assert_eq!(yaml_hits[0].rule, "KST101");
    }

    #[test]
    fn missing_or_broken_rules_file_yields_nothing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("bad.toml"), "[[rules]\n").unwrap();
        let r = KstRule::new(Some(dir.path().to_path_buf()));
        assert!(r
            .check(&ctx("assert 1\n"), &cfg("rules_file = \"bad.toml\""))
            .is_empty());
        assert!(r
            .check(&ctx("assert 1\n"), &cfg("rules_file = \"nope.toml\""))
            .is_empty());
    }

    #[test]
    fn inline_rules_win_over_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("konform_rules.toml"), FILE_RULES).unwrap();
        let r = KstRule::new(Some(dir.path().to_path_buf()));
        let inline = one("match = { kind = \"assert\" }");
        assert_eq!(r.check(&ctx("assert 1\n"), &cfg(&inline))[0].rule, "KST900");
    }

    // ── caching, fingerprint, docs ────────────────────────────────────────

    #[test]
    fn rules_are_compiled_once_per_config() {
        let c = cfg(NO_ASSERT_IN_FIXTURE);
        let r = rule();
        let first = r.rules(&c);
        r.check(&ctx("x = 1\n"), &c);
        assert!(Arc::ptr_eq(&first, &r.rules(&c)));
        assert!(!Arc::ptr_eq(
            &first,
            &r.rules(&cfg(&one("match = { kind = \"raise\" }")))
        ));
    }

    #[test]
    fn fingerprint_tracks_matcher_and_message_changes() {
        let r = rule();
        let a = r.fingerprint(&cfg(&one("match = { kind = \"assert\" }")));
        assert_eq!(
            a,
            r.fingerprint(&cfg(&one("match = { kind = \"assert\" }")))
        );
        assert_ne!(a, r.fingerprint(&cfg(&one("match = { kind = \"raise\" }"))));
        assert_ne!(a, r.fingerprint(&cfg("")));
    }

    const TESTED_RULE: &str = r#"
[[rules]]
id = "KST001"
message = "no assert in fixtures"
files = ["never/matches/**"]
match = { kind = "assert", inside = { kind = "function", decorated_with = "pytest.fixture" } }

[rules.test]
valid = ["import pytest\n@pytest.fixture\ndef f():\n    return 1\n"]
invalid = ["import pytest\n@pytest.fixture\ndef f():\n    assert 1\n"]
"#;

    #[test]
    fn self_tests_pass_and_ignore_the_files_glob() {
        let reports = rule().self_tests(&cfg(TESTED_RULE));
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].code, "KST001");
        assert_eq!(reports[0].passed, 2);
        assert!(reports[0].failures.is_empty(), "{:?}", reports[0]);
    }

    #[test]
    fn self_tests_report_each_failing_case() {
        let toml = r#"
[[rules]]
id = "KST001"
message = "m"
match = { kind = "assert" }

[rules.test]
valid = ["assert 1\n", "x = 1\n"]
invalid = ["x = 1\n", "def (:\n", "assert 1\n"]
"#;
        let r = &rule().self_tests(&cfg(toml))[0];
        assert_eq!(r.passed, 2, "{r:?}");
        assert_eq!(
            r.failures,
            [
                "valid[0]: expected no violation, found 1",
                "invalid[0]: expected a violation, found none",
                "invalid[1]: snippet does not parse",
            ]
        );
    }

    #[test]
    fn rules_without_tests_report_nothing_to_run() {
        let r = &rule().self_tests(&cfg(&one("match = { kind = \"assert\" }")))[0];
        assert_eq!((r.passed, r.failures.len()), (0, 0));
    }

    #[test]
    fn unknown_test_key_is_a_config_error() {
        let toml = one("match = { kind = \"assert\" }\n[rules.test]\nvalids = []");
        assert_eq!(rule().config_errors(&cfg(&toml)).len(), 1);
    }

    #[test]
    fn self_tests_do_not_change_the_fingerprint() {
        let bare = one("match = { kind = \"assert\" }");
        let tested = format!("{bare}[rules.test]\nvalid = [\"x = 1\\n\"]\n");
        assert_eq!(
            rule().fingerprint(&cfg(&bare)),
            rule().fingerprint(&cfg(&tested))
        );
    }

    #[test]
    fn tags_and_docs_do_not_change_the_fingerprint() {
        let bare = one("match = { kind = \"assert\" }");
        let documented = format!(
            "{bare}tags = [\"a\"]\n[rules.docs]\nrationale = \"why\"\nsee = [\"https://x\"]\n"
        );
        assert_eq!(
            rule().fingerprint(&cfg(&bare)),
            rule().fingerprint(&cfg(&documented))
        );
    }

    #[test]
    fn unknown_docs_key_is_a_config_error() {
        let toml = one("match = { kind = \"assert\" }\n[rules.docs]\nreason = \"x\"");
        assert_eq!(rule().config_errors(&cfg(&toml)).len(), 1);
    }

    #[test]
    fn explain_shows_tags_rationale_and_see() {
        let toml = one(
            "tags = [\"style\", \"tests\"]\nmatch = { kind = \"assert\" }\n[rules.docs]\nrationale = \"Because.\"\nsee = [\"https://x\", \"ADR-1\"]",
        );
        let doc = rule().catalog(&cfg(&toml)).remove(0);
        assert_eq!(doc.tags, ["style", "tests"]);
        assert_eq!(doc.user_docs.rationale.as_deref(), Some("Because."));
        assert!(
            doc.explain.contains("- **Tags:** `style`, `tests`"),
            "{}",
            doc.explain
        );
        assert!(
            doc.explain.contains("- **Rationale:** Because."),
            "{}",
            doc.explain
        );
        assert!(
            doc.explain.contains("- **See:** https://x, ADR-1"),
            "{}",
            doc.explain
        );
    }

    #[test]
    fn fingerprint_tracks_rules_file_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("konform_rules.toml");
        std::fs::write(&path, FILE_RULES).unwrap();
        let before = KstRule::new(Some(dir.path().to_path_buf())).fingerprint(&cfg(""));
        std::fs::write(&path, FILE_RULES.replace("assert", "raise")).unwrap();
        let after = KstRule::new(Some(dir.path().to_path_buf())).fingerprint(&cfg(""));
        assert_ne!(before, after);
    }

    #[test]
    fn codes_are_the_user_rule_ids() {
        assert!(rule().codes(&cfg("")).is_empty());
        assert_eq!(rule().codes(&cfg(NO_ASSERT_IN_FIXTURE)), ["KST001"]);
    }

    #[test]
    fn catalog_lists_user_rules_or_the_umbrella() {
        let r = rule();
        let empty = r.catalog(&cfg(""));
        assert_eq!(empty.len(), 1);
        assert_eq!(empty[0].code, "KST000");

        let docs = r.catalog(&cfg(NO_ASSERT_IN_FIXTURE));
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].code, "KST001");
        assert_eq!(docs[0].description, "no assert in fixtures");
        assert!(docs[0].explain.contains("inline config"));
        assert!(docs[0].explain.contains("decorated_with"));
        assert!(docs[0].explain.contains("# structural-rules (KST*)"));
    }

    #[test]
    fn is_not_fixable_and_gates_per_violation() {
        assert!(!rule().fixable());
        assert!(rule().gates_per_violation());
    }

    // ── coverage of the node vocabulary ───────────────────────────────────

    fn kind_rule(kind: &str) -> String {
        format!("[[rules]]\nid = \"KST900\"\nmessage = \"m\"\nmatch = {{ kind = \"{kind}\" }}\n")
    }

    #[test]
    fn every_node_kind_can_be_matched() {
        for (kind, src) in [
            ("lambda", "f = lambda x: x\n"),
            ("with", "with a as b:\n    pass\n"),
            ("for", "for i in x:\n    pass\n"),
            ("while", "while x:\n    pass\n"),
            ("await", "async def f():\n    await g()\n"),
            ("class", "class C:\n    pass\n"),
            ("try", "try:\n    pass\nexcept E:\n    pass\n"),
            ("if", "if x:\n    pass\n"),
            ("break", "while x:\n    break\n"),
            ("continue", "while x:\n    continue\n"),
        ] {
            assert_eq!(
                ids(&kind_rule(kind), src),
                vec!["KST900".to_owned()],
                "kind {kind}"
            );
        }
    }

    #[test]
    fn name_matches_classes_and_names_but_not_unnamed_nodes() {
        let rules = "[[rules]]\nid = \"KST901\"\nmessage = \"m\"\nmatch = { kind = \"class\", name = \"^Foo$\" }\n";
        assert_eq!(
            ids(rules, "class Foo:\n    pass\nclass Bar:\n    pass\n").len(),
            1
        );
        // A lambda has no identifier, so a `name` condition never matches it.
        let rules = "[[rules]]\nid = \"KST902\"\nmessage = \"m\"\nmatch = { kind = \"lambda\", name = \".\" }\n";
        assert!(ids(rules, "f = lambda x: x\n").is_empty());
    }

    #[test]
    fn name_of_an_attribute_or_method_call_is_the_attribute() {
        let attr = "[[rules]]\nid = \"KST908\"\nmessage = \"m\"\nmatch = { kind = \"attribute\", name = \"^path$\" }\n";
        assert_eq!(ids(attr, "import os\nos.path\nos.sep\n").len(), 1);
        let call = "[[rules]]\nid = \"KST909\"\nmessage = \"m\"\nmatch = { kind = \"call\", name = \"^getcwd$\" }\n";
        assert_eq!(ids(call, "import os\nos.getcwd()\nos.listdir()\n").len(), 1);
    }

    #[test]
    fn resolved_names_only_apply_to_the_nodes_they_describe() {
        // `callee` needs a call, `qualname` a name/attribute,
        // `decorated_with` a function or class.
        for cond in [
            "callee = \"os.getcwd\"",
            "qualname = \"os\"",
            "decorated_with = \"x\"",
        ] {
            let rules = format!(
                "[[rules]]\nid = \"KST903\"\nmessage = \"m\"\nmatch = {{ kind = \"assert\", {cond} }}\n"
            );
            assert!(ids(&rules, "assert 1\n").is_empty(), "{cond}");
        }
        let rules = "[[rules]]\nid = \"KST904\"\nmessage = \"m\"\nmatch = { kind = \"class\", decorated_with = \"dataclasses.dataclass\" }\n";
        let src = "import dataclasses\n\n@dataclasses.dataclass\nclass C:\n    pass\n\nclass D:\n    pass\n";
        assert_eq!(hits(rules, src), vec![("KST904".to_owned(), 4)]);
    }

    #[test]
    fn name_of_a_call_is_its_callee_name_when_there_is_one() {
        let rules = "[[rules]]\nid = \"KST907\"\nmessage = \"m\"\nmatch = { kind = \"call\", name = \"^print$\" }\n";
        assert_eq!(ids(rules, "print(1)\nlen(2)\n").len(), 1);
        // The callee of `(lambda: 1)()` or `f()()` has no simple name.
        assert!(ids(rules, "(lambda: 1)()\nf()()\n").is_empty());
    }

    #[test]
    fn has_stops_at_the_first_descendant_that_matches() {
        let rules = "[[rules]]\nid = \"KST905\"\nmessage = \"m\"\nmatch = { kind = \"function\", has = { kind = \"assert\" } }\n";
        let src = "def f():\n    assert 1\n    assert 2\n    assert 3\n";
        assert_eq!(ids(rules, src).len(), 1);
    }

    #[test]
    fn explain_lists_files_and_help_of_a_rule() {
        let cfg = cfg(
            "[[rules]]\nid = \"KST906\"\nmessage = \"m\"\nhelp = \"do better\"\nfiles = [\"src/**\"]\nmatch = { kind = \"assert\" }\n",
        );
        let explain = rule().catalog(&cfg).remove(0).explain;
        assert!(explain.contains("- **Files:** `src/**`"), "{explain}");
        assert!(explain.contains("- **Help:** do better"), "{explain}");
    }
}
