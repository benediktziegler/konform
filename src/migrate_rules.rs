//! `konform migrate`: fold the legacy `konform_patterns.toml` / `.yaml` into
//! the single rules file (`konform_rules.toml`, or the configured
//! `rules-file`), where user-defined patterns live as `[[patterns]]` next to
//! the structural `[[rules]]`.

use std::path::{Path, PathBuf};

/// Default name of the single rules file.
pub const DEFAULT_RULES_FILE: &str = "konform_rules.toml";

const LEGACY_FILES: [&str; 2] = ["konform_patterns.toml", "konform_patterns.yaml"];

/// What a migration did, or would do.
#[derive(Debug, PartialEq, Eq)]
pub struct Plan {
    /// The legacy file that is folded in and then removed.
    pub source: PathBuf,
    /// The rules file that receives its patterns.
    pub target: PathBuf,
    /// The target's new content.
    pub new_target: String,
    /// The target's current content (empty if it does not exist yet).
    pub old_target: String,
}

/// Work out the migration for the project in `dir`. `rules_file` is the
/// configured `rules-file`, if any. `Ok(None)` means there is nothing to do.
pub fn plan(dir: &Path, rules_file: Option<&str>) -> Result<Option<Plan>, String> {
    let Some(source) = LEGACY_FILES
        .iter()
        .map(|n| dir.join(n))
        .find(|p| p.is_file())
    else {
        return Ok(None);
    };
    let target = match rules_file {
        Some(f) if Path::new(f).is_absolute() => PathBuf::from(f),
        Some(f) => dir.join(f),
        None => dir.join(DEFAULT_RULES_FILE),
    };
    if target.extension().is_some_and(|e| e != "toml") {
        return Err(format!(
            "{} is not a .toml file; patterns can only be moved into a TOML rules file",
            target.display()
        ));
    }
    let old_target = if target.is_file() {
        std::fs::read_to_string(&target).map_err(|e| format!("{}: {e}", target.display()))?
    } else {
        String::new()
    };
    let existing: toml::Value = toml::from_str(&old_target)
        .map_err(|e| format!("{}: invalid TOML: {e}", target.display()))?;
    if existing.get("patterns").is_some() {
        return Err(format!(
            "{} already has [[patterns]]; merge {} into it by hand and delete it",
            target.display(),
            source.display()
        ));
    }
    let patterns = patterns_as_toml(&source)?;
    let mut new_target = old_target.trim_end().to_owned();
    if !new_target.is_empty() {
        new_target.push_str("\n\n");
    }
    new_target.push_str(patterns.trim());
    new_target.push('\n');
    Ok(Some(Plan {
        source,
        target,
        new_target,
        old_target,
    }))
}

/// The legacy file's entries, written as `[[patterns]]` TOML. A TOML source
/// keeps its comments; a YAML one is converted.
fn patterns_as_toml(source: &Path) -> Result<String, String> {
    let content =
        std::fs::read_to_string(source).map_err(|e| format!("{}: {e}", source.display()))?;
    let fail = |e: String| format!("{}: {e}", source.display());
    if source.extension().is_some_and(|e| e == "toml") {
        let mut doc: toml_edit::DocumentMut = content.parse().map_err(|e| fail(format!("{e}")))?;
        let Some(rules) = doc.remove("rules") else {
            return Err(fail("has no [[rules]] to move".to_owned()));
        };
        doc.insert("patterns", rules);
        return Ok(doc.to_string());
    }
    let value: serde_yaml::Value =
        serde_yaml::from_str(&content).map_err(|e| fail(e.to_string()))?;
    let rules = value
        .get("rules")
        .cloned()
        .ok_or_else(|| fail("has no `rules` to move".to_owned()))?;
    let mut table = toml::map::Map::new();
    let rules: toml::Value = serde_yaml::from_value(rules).map_err(|e| fail(e.to_string()))?;
    table.insert("patterns".to_owned(), rules);
    toml::to_string(&toml::Value::Table(table)).map_err(|e| fail(e.to_string()))
}

/// Write the migration: update the target, then remove the legacy file.
pub fn apply(plan: &Plan) -> Result<(), String> {
    std::fs::write(&plan.target, &plan.new_target)
        .map_err(|e| format!("{}: {e}", plan.target.display()))?;
    std::fs::remove_file(&plan.source).map_err(|e| format!("{}: {e}", plan.source.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, name: &str, content: &str) {
        std::fs::write(dir.join(name), content).unwrap();
    }

    #[test]
    fn nothing_to_do_without_a_legacy_file() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(plan(dir.path(), None), Ok(None));
    }

    #[test]
    fn moves_toml_patterns_into_a_new_rules_file_keeping_comments() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "konform_patterns.toml",
            "# my patterns\n[[rules]]\nid = \"KPT001\"\nmessage = \"m\"\npattern = 'x'\n",
        );
        let p = plan(dir.path(), None).unwrap().unwrap();
        assert_eq!(p.target, dir.path().join("konform_rules.toml"));
        assert!(p.new_target.contains("# my patterns"));
        assert!(p.new_target.contains("[[patterns]]"));
        assert!(!p.new_target.contains("[[rules]]"));
        apply(&p).unwrap();
        assert!(!dir.path().join("konform_patterns.toml").exists());
        let written: toml::Value =
            toml::from_str(&std::fs::read_to_string(&p.target).unwrap()).unwrap();
        assert_eq!(written["patterns"][0]["id"].as_str(), Some("KPT001"));
    }

    #[test]
    fn appends_to_existing_structural_rules() {
        let dir = tempfile::tempdir().unwrap();
        let kst = "[[rules]]\nid = \"KST001\"\nmessage = \"m\"\nmatch = { kind = \"assert\" }\n";
        write(dir.path(), "konform_rules.toml", kst);
        write(
            dir.path(),
            "konform_patterns.toml",
            "[[rules]]\nid = \"KPT001\"\nmessage = \"m\"\npattern = 'x'\n",
        );
        let p = plan(dir.path(), None).unwrap().unwrap();
        let merged: toml::Value = toml::from_str(&p.new_target).unwrap();
        assert_eq!(merged["rules"][0]["id"].as_str(), Some("KST001"));
        assert_eq!(merged["patterns"][0]["id"].as_str(), Some("KPT001"));
    }

    #[test]
    fn converts_yaml_patterns() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "konform_patterns.yaml",
            "rules:\n  - id: KPT001\n    message: m\n    pattern: 'x'\n",
        );
        let p = plan(dir.path(), None).unwrap().unwrap();
        let v: toml::Value = toml::from_str(&p.new_target).unwrap();
        assert_eq!(v["patterns"][0]["pattern"].as_str(), Some("x"));
    }

    #[test]
    fn honours_a_custom_rules_file_name() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "konform_patterns.toml",
            "[[rules]]\nid = \"KPT001\"\nmessage = \"m\"\npattern = 'x'\n",
        );
        let p = plan(dir.path(), Some("lint/custom.toml")).unwrap();
        assert_eq!(p.unwrap().target, dir.path().join("lint/custom.toml"));
    }

    #[test]
    fn refuses_when_the_target_already_has_patterns() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "konform_rules.toml",
            "[[patterns]]\nid = \"KPT002\"\nmessage = \"m\"\npattern = 'y'\n",
        );
        write(
            dir.path(),
            "konform_patterns.toml",
            "[[rules]]\nid = \"KPT001\"\nmessage = \"m\"\npattern = 'x'\n",
        );
        assert!(plan(dir.path(), None).unwrap_err().contains("already has"));
    }

    #[test]
    fn rejects_a_non_toml_target() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "konform_patterns.toml",
            "[[rules]]\nid = \"K\"\nmessage = \"m\"\npattern = 'x'\n",
        );
        let err = plan(dir.path(), Some("rules.yaml")).unwrap_err();
        assert!(err.contains("not a .toml file"), "{err}");
    }

    #[test]
    fn rejects_a_legacy_file_without_rules() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "konform_patterns.toml", "# empty\n");
        assert!(plan(dir.path(), None).unwrap_err().contains("no [[rules]]"));
        std::fs::remove_file(dir.path().join("konform_patterns.toml")).unwrap();
        write(dir.path(), "konform_patterns.yaml", "other: 1\n");
        assert!(plan(dir.path(), None).unwrap_err().contains("no `rules`"));
    }

    #[test]
    fn rejects_invalid_toml_in_either_file() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "konform_patterns.toml", "[[rules\n");
        assert!(plan(dir.path(), None).is_err());
        write(
            dir.path(),
            "konform_patterns.toml",
            "[[rules]]\nid = \"K\"\nmessage = \"m\"\npattern = 'x'\n",
        );
        write(dir.path(), "konform_rules.toml", "[[rules\n");
        assert!(plan(dir.path(), None).unwrap_err().contains("invalid TOML"));
    }
}
