//! Machine-readable rule catalog: `konform rule --list --format json|markdown`.
//!
//! The catalog is deterministic: sorted by code, fixed field order, optional
//! keys omitted, no timestamps, versions or absolute paths.

use super::{Rule, RuleDoc};
use crate::config::Config;
use crate::types::Level;
use serde::Serialize;
use serde_json::{json, Value};
use std::path::Path;

/// Where a rule comes from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Origin {
    #[default]
    Builtin,
    /// A user rule; `None` = defined inline in the config file.
    User { file: Option<String> },
}

/// Safety of a rule's fix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum FixSafety {
    Safe,
    Unsafe,
}

/// Example snippets of a rule.
#[derive(Debug, Clone, Default)]
pub struct Examples {
    pub invalid: Vec<String>,
    pub valid: Vec<String>,
    /// `(input, output)` pairs.
    pub fixed: Vec<(String, String)>,
}

/// Catalog metadata of one rule, beyond what [`RuleDoc`] already holds.
#[derive(Debug, Clone, Default)]
pub struct RuleMeta {
    pub level: Option<Level>,
    /// Empty = all files.
    pub files: Vec<String>,
    pub help: Option<String>,
    pub origin: Origin,
    pub fix: Option<FixSafety>,
    pub examples: Examples,
    /// The umbrella entry of a user-rule family with no rules defined
    /// (`KST000`, `KPT001`): it documents the feature but can never fire,
    /// so the machine-readable catalog leaves it out.
    pub placeholder: bool,
}

#[derive(Debug, Serialize)]
pub struct Catalog {
    pub schema_version: u32,
    pub rules: Vec<Entry>,
}

#[derive(Debug, Serialize)]
pub struct Entry {
    pub code: String,
    pub category: String,
    pub name: String,
    pub config: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub help: Option<String>,
    pub level: String,
    pub files: Vec<String>,
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<FixSafety>,
    pub origin: EntryOrigin,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub docs: Option<EntryDocs>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub examples: Option<EntryExamples>,
}

#[derive(Debug, Serialize)]
pub struct EntryOrigin {
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct EntryDocs {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rationale: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub see: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct EntryExamples {
    pub invalid: Vec<String>,
    pub valid: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fixed: Vec<FixedExample>,
}

#[derive(Debug, Serialize)]
pub struct FixedExample {
    pub input: String,
    pub output: String,
}

/// Level of a built-in rule: its own `level` setting, else the documented
/// default of its `level` option.
pub(crate) fn builtin_level<R: Rule + ?Sized>(rule: &R, cfg: &toml::Value) -> Option<Level> {
    let parse = |s: &str| match s
        .trim()
        .trim_matches('"')
        .trim_matches('`')
        .trim_matches('"')
    {
        "error" => Some(Level::Error),
        "warning" => Some(Level::Warning),
        _ => None,
    };
    if let Some(l) = cfg
        .get("level")
        .and_then(toml::Value::as_str)
        .and_then(parse)
    {
        return Some(l);
    }
    rule.docs()
        .options
        .iter()
        .find(|o| o.name == "level")
        .and_then(|o| parse(&o.default))
}

/// `file` relative to the config directory, with `/` separators. A file
/// outside it gets `..` steps; one on another root (a different Windows
/// drive) gets its bare name. Never an absolute path.
fn origin_file(file: &str, config: &Config) -> String {
    use std::path::Component;
    let path = Path::new(file);
    let parts = |p: &Path| -> Vec<String> {
        p.components()
            .filter(|c| !matches!(c, Component::CurDir))
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect()
    };
    let rel: Vec<String> = match config.config_dir.as_deref() {
        // `has_root`, not `is_absolute`: on Windows `/p/x` has no drive
        // letter and is not absolute, but it is still not a relative path.
        Some(dir) if path.has_root() => {
            let (f, d) = (parts(path), parts(dir));
            let common = f.iter().zip(&d).take_while(|(a, b)| a == b).count();
            if common == 0 {
                f.last().cloned().into_iter().collect()
            } else {
                std::iter::repeat_n("..".to_owned(), d.len() - common)
                    .chain(f[common..].iter().cloned())
                    .collect()
            }
        }
        _ if path.has_root() => parts(path).last().cloned().into_iter().collect(),
        _ => parts(path),
    };
    rel.join("/")
}

/// Where a user rule is defined, relative to the config directory: its
/// rules file, or the config file's name for an inline rule. `None` for a
/// built-in rule.
pub(crate) fn user_rule_source(origin: &Origin, config: &Config) -> Option<String> {
    match origin {
        Origin::Builtin => None,
        Origin::User { file: Some(f) } => Some(origin_file(f, config)),
        Origin::User { file: None } => Some(
            config
                .config_file
                .as_deref()
                .and_then(Path::file_name)
                .map_or_else(
                    || "inline config".to_owned(),
                    |n| n.to_string_lossy().into_owned(),
                ),
        ),
    }
}

/// Build the catalog from rule docs (paired with the rule's `opt_in`).
pub fn build(docs: &[(RuleDoc, bool)], config: &Config, select: &[String]) -> Catalog {
    let mut rules: Vec<Entry> = docs
        .iter()
        .filter(|(d, _)| !d.meta.placeholder)
        .filter(|(d, _)| select.is_empty() || select.iter().any(|p| d.code.starts_with(p.as_str())))
        .map(|(d, opt_in)| {
            let m = &d.meta;
            let origin = EntryOrigin {
                kind: match m.origin {
                    Origin::Builtin => "builtin",
                    Origin::User { .. } => "user",
                },
                file: user_rule_source(&m.origin, config),
            };
            let ud = &d.user_docs;
            let docs_block = (ud.rationale.is_some() || !ud.see.is_empty()).then(|| EntryDocs {
                rationale: ud.rationale.clone(),
                see: ud.see.clone(),
            });
            let ex = &m.examples;
            let examples = (!ex.invalid.is_empty() || !ex.valid.is_empty() || !ex.fixed.is_empty())
                .then(|| EntryExamples {
                    invalid: ex.invalid.clone(),
                    valid: ex.valid.clone(),
                    fixed: ex
                        .fixed
                        .iter()
                        .map(|(i, o)| FixedExample {
                            input: i.clone(),
                            output: o.clone(),
                        })
                        .collect(),
                });
            Entry {
                code: d.code.clone(),
                category: d.category.clone(),
                name: d.name.clone(),
                config: d.config_name.clone(),
                message: d.description.clone(),
                help: m.help.clone(),
                level: m.level.unwrap_or(Level::Warning).to_string(),
                files: m.files.clone(),
                enabled: config.runs_rule(&d.code, *opt_in),
                fix: m.fix,
                origin,
                tags: d.tags.clone(),
                docs: docs_block,
                examples,
            }
        })
        .collect();
    rules.sort_by(|a, b| a.code.cmp(&b.code));
    Catalog {
        schema_version: 1,
        rules,
    }
}

fn esc(s: &str) -> String {
    s.replace('|', "\\|").replace('\n', " ")
}

/// A fenced Python block longer than any backtick run inside `code`.
fn code_block(code: &str) -> String {
    let longest = code.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let ticks = "`".repeat(longest.max(2) + 1);
    format!("{ticks}python\n{}\n{ticks}\n\n", code.trim_end())
}

fn fence(out: &mut String, label: &str, snippets: &[String]) {
    for s in snippets {
        out.push_str(&format!("**{label}**\n\n{}", code_block(s)));
    }
}

/// Render the catalog as a human-readable Markdown page.
pub fn render_markdown(cat: &Catalog) -> String {
    let mut out = String::from(
        "<!-- Generated by `konform rule --list --format markdown`. Do not edit. -->\n\n# Rules\n\n",
    );
    out.push_str("| Code | Level | Files | Description |\n| --- | --- | --- | --- |\n");
    for r in &cat.rules {
        let files = if r.files.is_empty() {
            "all".to_owned()
        } else {
            r.files.join(", ")
        };
        out.push_str(&format!(
            "| {} | {} | {} | {} |\n",
            r.code,
            r.level,
            esc(&files),
            esc(&r.message)
        ));
    }
    out.push('\n');
    for r in &cat.rules {
        // A multi-line message would end the heading early.
        let title = r.message.split_whitespace().collect::<Vec<_>>().join(" ");
        out.push_str(&format!("## {}: {title}\n\n", r.code));
        out.push_str(&format!("- Level: {}\n", r.level));
        if r.files.is_empty() {
            out.push_str("- Files: all\n");
        } else {
            out.push_str(&format!("- Files: `{}`\n", r.files.join("`, `")));
        }
        match (&r.origin.kind, &r.origin.file) {
            (_, Some(f)) => out.push_str(&format!("- Origin: user rule (`{f}`)\n")),
            (k, None) => out.push_str(&format!("- Origin: {k}\n")),
        }
        if let Some(f) = r.fix {
            out.push_str(&format!(
                "- Fix: {}\n",
                match f {
                    FixSafety::Safe => "safe",
                    FixSafety::Unsafe => "unsafe",
                }
            ));
        }
        if let Some(h) = &r.help {
            out.push_str(&format!("- Help: {h}\n"));
        }
        if !r.tags.is_empty() {
            out.push_str(&format!("- Tags: {}\n", r.tags.join(", ")));
        }
        if let Some(d) = &r.docs {
            if let Some(why) = &d.rationale {
                out.push_str(&format!("- Rationale: {why}\n"));
            }
            if !d.see.is_empty() {
                out.push_str(&format!("- See: {}\n", d.see.join(", ")));
            }
        }
        out.push('\n');
        if let Some(ex) = &r.examples {
            fence(&mut out, "Invalid", &ex.invalid);
            fence(&mut out, "Valid", &ex.valid);
            for f in &ex.fixed {
                out.push_str(&format!(
                    "**Fixed**\n\n{}becomes\n\n{}",
                    code_block(&f.input),
                    code_block(&f.output)
                ));
            }
        }
    }
    out.truncate(out.trim_end().len());
    out.push('\n');
    out
}

/// JSON Schema (draft 2020-12) of the catalog JSON.
pub fn schema() -> Value {
    let examples = json!({
        "type": "object",
        "required": ["invalid", "valid"],
        "additionalProperties": false,
        "properties": {
            "invalid": { "type": "array", "items": { "type": "string" } },
            "valid": { "type": "array", "items": { "type": "string" } },
            "fixed": {
                "type": "array",
                "items": {
                    "type": "object",
                    "required": ["input", "output"],
                    "additionalProperties": false,
                    "properties": {
                        "input": { "type": "string" },
                        "output": { "type": "string" }
                    }
                }
            }
        }
    });
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": "konform rule catalog (`konform rule --list --format json`)",
        "type": "object",
        "required": ["schema_version", "rules"],
        "additionalProperties": false,
        "properties": {
            "schema_version": { "const": 1 },
            "rules": { "type": "array", "items": { "$ref": "#/$defs/rule" } }
        },
        "$defs": {
            "rule": {
                "type": "object",
                "required": ["code", "category", "name", "config", "message", "level", "files", "enabled", "origin"],
                "additionalProperties": false,
                "properties": {
                    "code": { "type": "string" },
                    "category": { "type": "string", "description": "Code prefix, e.g. KIS." },
                    "name": { "type": "string" },
                    "config": { "type": "string", "description": "Config table name under [tool.konform.lint]." },
                    "message": { "type": "string", "description": "One-line description." },
                    "help": { "type": "string" },
                    "level": { "enum": ["error", "warning"] },
                    "files": { "type": "array", "items": { "type": "string" }, "description": "Globs the rule applies to; empty = all files." },
                    "enabled": { "type": "boolean", "description": "Whether the rule runs under the current config." },
                    "fix": { "enum": ["safe", "unsafe"], "description": "Present when the rule can fix violations." },
                    "origin": {
                        "type": "object",
                        "required": ["kind"],
                        "additionalProperties": false,
                        "properties": {
                            "kind": { "enum": ["builtin", "user"] },
                            "file": { "type": "string", "description": "Rules file (relative to the config directory) or the config file for inline rules." }
                        }
                    },
                    "tags": { "type": "array", "items": { "type": "string" } },
                    "docs": {
                        "type": "object",
                        "additionalProperties": false,
                        "properties": {
                            "rationale": { "type": "string" },
                            "see": { "type": "array", "items": { "type": "string" } }
                        }
                    },
                    "examples": examples,
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::load_config;
    use crate::module_probe::ModuleProbe;
    use crate::rules::all_rules;
    use std::sync::Arc;

    const RULES: &str = "[[rules]]
id = \"KST001\"
message = \"no assert | in fixtures\"
help = \"raise instead\"
level = \"error\"
files = [\"tests/**\"]
match = { kind = \"assert\" }
[rules.fix]
replace = \"raise AssertionError()\"
safe = true
[rules.test]
valid = [\"x = 1\\n\"]
invalid = [\"assert x\\n\"]
fixed = [{ input = \"assert x\\n\", output = \"raise AssertionError()\\n\" }]
";

    fn paired(dir: &Path) -> (Config, Vec<(RuleDoc, bool)>) {
        let config = load_config(Some(dir), None);
        let all = all_rules(Arc::new(ModuleProbe::default()), config.config_dir.clone());
        let docs = all
            .iter()
            .flat_map(|r| {
                r.catalog(config.rule_config(r.config_name()))
                    .into_iter()
                    .map(move |d| (d, r.opt_in()))
            })
            .collect();
        (config, docs)
    }

    fn project(pyproject: &str, rules: Option<&str>) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("pyproject.toml"), pyproject).unwrap();
        if let Some(r) = rules {
            std::fs::write(dir.path().join("konform_rules.toml"), r).unwrap();
        }
        dir
    }

    #[test]
    fn rules_file_entry_has_all_metadata_and_relative_origin() {
        let dir = project("[tool.konform]\n", Some(RULES));
        let (config, docs) = paired(dir.path());
        let cat = build(&docs, &config, &["KST".to_owned()]);
        assert_eq!(cat.rules.len(), 1);
        let e = &cat.rules[0];
        assert_eq!(e.code, "KST001");
        assert_eq!(e.level, "error");
        assert_eq!(e.files, ["tests/**"]);
        assert_eq!(e.help.as_deref(), Some("raise instead"));
        assert_eq!(e.fix, Some(FixSafety::Safe));
        assert_eq!(e.origin.kind, "user");
        assert_eq!(e.origin.file.as_deref(), Some("konform_rules.toml"));
        let ex = e.examples.as_ref().unwrap();
        assert_eq!(ex.valid.len(), 1);
        assert_eq!(ex.invalid.len(), 1);
        assert_eq!(ex.fixed[0].output, "raise AssertionError()\n");
        let json = serde_json::to_string(&cat).unwrap();
        assert!(!json.contains(dir.path().to_str().unwrap()));
    }

    #[test]
    fn inline_rule_origin_is_the_config_file_name() {
        let toml = "[tool.konform]\n[[tool.konform.lint.structural-rules.rules]]\nid = \"KST001\"\nmessage = \"m\"\nmatch = { kind = \"assert\" }\n";
        let dir = project(toml, None);
        let (config, docs) = paired(dir.path());
        let cat = build(&docs, &config, &["KST001".to_owned()]);
        assert_eq!(cat.rules[0].origin.file.as_deref(), Some("pyproject.toml"));
        assert_eq!(cat.rules[0].level, "warning");
        assert!(cat.rules[0].files.is_empty());
    }

    #[test]
    fn tags_docs_and_pattern_tests_reach_the_catalog() {
        let toml = r#"[tool.konform]
[[tool.konform.lint.structural-rules.rules]]
id = "KST001"
message = "m"
match = { kind = "assert" }
tags = ["fixtures"]
docs = { rationale = "why", see = ["docs/a.md"] }

[[tool.konform.lint.user-defined-patterns.rules]]
id = "KPT001"
message = "no print"
pattern = '\bprint\('
test = { valid = ["x = 1\n"], invalid = ["print(1)\n"] }
"#;
        let dir = project(toml, None);
        let (config, docs) = paired(dir.path());
        let cat = build(&docs, &config, &["KST001".to_owned(), "KPT001".to_owned()]);
        let kst = cat.rules.iter().find(|r| r.code == "KST001").unwrap();
        assert_eq!(kst.tags, ["fixtures"]);
        let d = kst.docs.as_ref().unwrap();
        assert_eq!(d.rationale.as_deref(), Some("why"));
        assert_eq!(d.see, ["docs/a.md"]);
        let kpt = cat.rules.iter().find(|r| r.code == "KPT001").unwrap();
        let ex = kpt.examples.as_ref().unwrap();
        assert_eq!(ex.invalid, ["print(1)\n"]);
        assert_eq!(ex.valid, ["x = 1\n"]);
    }

    #[test]
    fn placeholders_of_empty_rule_families_are_left_out() {
        let dir = project("[tool.konform]\n", None);
        let (config, docs) = paired(dir.path());
        let cat = build(&docs, &config, &[]);
        assert!(cat
            .rules
            .iter()
            .all(|r| r.code != "KST000" && r.code != "KPT001"));
        assert!(!cat.rules.is_empty());
    }

    #[test]
    fn sorted_by_code_and_select_filters_by_prefix() {
        let dir = project("[tool.konform]\n", Some(RULES));
        let (config, docs) = paired(dir.path());
        let all = build(&docs, &config, &[]);
        let codes: Vec<&str> = all.rules.iter().map(|r| r.code.as_str()).collect();
        let mut sorted = codes.clone();
        sorted.sort_unstable();
        assert_eq!(codes, sorted);
        let kis = build(&docs, &config, &["KIS".to_owned()]);
        assert!(!kis.rules.is_empty());
        assert!(kis.rules.iter().all(|r| r.code.starts_with("KIS")));
    }

    #[test]
    fn markdown_has_sections_and_python_fences() {
        let dir = project("[tool.konform]\n", Some(RULES));
        let (config, docs) = paired(dir.path());
        let md = render_markdown(&build(&docs, &config, &["KST".to_owned()]));
        assert!(md.starts_with("<!-- Generated by `konform rule --list --format markdown`"));
        assert!(md.contains("## KST001: no assert | in fixtures"));
        assert!(md.contains("no assert \\| in fixtures"));
        assert!(md.contains("```python\nassert x\n```"));
        assert!(md.ends_with("```\n") && !md.ends_with("\n\n"));
    }

    #[test]
    fn origin_file_is_never_absolute() {
        let cfg = |dir: &str| Config {
            config_dir: Some(std::path::PathBuf::from(dir)),
            ..Config::default()
        };
        assert_eq!(origin_file("/p/rules/a.toml", &cfg("/p")), "rules/a.toml");
        assert_eq!(
            origin_file("/shared/rules.toml", &cfg("/p/q")),
            "../../shared/rules.toml"
        );
        assert_eq!(origin_file("rules.toml", &cfg("/p")), "rules.toml");
        assert_eq!(
            origin_file("/x/rules.toml", &Config::default()),
            "rules.toml"
        );
    }

    #[test]
    fn markdown_survives_backticks_newlines_and_shows_fixes() {
        assert_eq!(code_block("a = 1"), "```python\na = 1\n```\n\n");
        assert!(code_block("s = \"\"\"\n```\n\"\"\"").starts_with("````python\n"));
        let rules = RULES.replace(
            "message = \"no assert | in fixtures\"",
            "message = \"\"\"two\nlines\"\"\"",
        );
        let dir = project("[tool.konform]\n", Some(&rules));
        let (config, docs) = paired(dir.path());
        let md = render_markdown(&build(&docs, &config, &["KST".to_owned()]));
        assert!(md.contains("## KST001: two lines\n"), "{md}");
        assert!(md.contains("**Fixed**"), "{md}");
        assert!(md.contains("raise AssertionError()"), "{md}");
    }

    #[test]
    fn builtin_level_resolves_for_every_rule() {
        let all = all_rules(Arc::new(ModuleProbe::default()), None);
        let empty = toml::Value::Table(Default::default());
        for r in all.iter().filter(|r| !r.gates_per_violation()) {
            assert!(
                builtin_level(r.as_ref(), &empty).is_some(),
                "{} has no resolvable level",
                r.code()
            );
        }
    }

    #[test]
    fn serialised_entry_keys_exist_in_the_schema() {
        let dir = project("[tool.konform]\n", Some(RULES));
        let (config, docs) = paired(dir.path());
        let cat = build(&docs, &config, &[]);
        let schema = schema();
        let props = schema["$defs"]["rule"]["properties"].as_object().unwrap();
        for e in &cat.rules {
            let v = serde_json::to_value(e).unwrap();
            for k in v.as_object().unwrap().keys() {
                assert!(props.contains_key(k), "key {k} missing in schema");
            }
        }
        let v = serde_json::to_value(&cat).unwrap();
        assert_eq!(v["schema_version"], 1);
    }
}
