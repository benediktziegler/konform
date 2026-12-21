//! Pieces shared by the user-defined rule kinds (KST rules, KPT patterns):
//! documentation metadata and the valid/invalid self-test runner.
//!
//! None of this affects what a rule reports, so none of it is part of a
//! rule's cache fingerprint.

use super::SelfTestReport;
use serde::{Deserialize, Serialize};

/// The `docs` table of a rule or pattern.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct UserRuleDocs {
    /// Why the rule exists.
    #[serde(default)]
    pub rationale: Option<String>,
    /// Links or references for further reading.
    #[serde(default)]
    pub see: Vec<String>,
}

impl UserRuleDocs {
    /// Markdown bullet lines for `--explain`; empty entries are skipped.
    pub fn explain_lines(&self, tags: &[String]) -> String {
        let mut out = String::new();
        if !tags.is_empty() {
            out.push_str(&format!("- **Tags:** `{}`\n", tags.join("`, `")));
        }
        if let Some(r) = self.rationale.as_deref().filter(|r| !r.trim().is_empty()) {
            out.push_str(&format!("- **Rationale:** {}\n", r.trim()));
        }
        if !self.see.is_empty() {
            out.push_str(&format!("- **See:** {}\n", self.see.join(", ")));
        }
        out
    }
}

/// Embedded `valid` / `invalid` snippets of a pattern.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DetectionTests {
    /// Snippets that must not be flagged.
    #[serde(default)]
    pub(super) valid: Vec<String>,
    /// Snippets that must be flagged at least once.
    #[serde(default)]
    pub(super) invalid: Vec<String>,
}

/// Run `valid` / `invalid` snippets, recording results in `report`. `count`
/// returns how many violations a snippet produces, or why it can't be checked.
pub(super) fn run_detection_cases(
    report: &mut SelfTestReport,
    valid: &[String],
    invalid: &[String],
    count: impl Fn(&str) -> Result<usize, String>,
) {
    let cases = valid
        .iter()
        .enumerate()
        .map(|(i, src)| (format!("valid[{i}]"), src, false))
        .chain(
            invalid
                .iter()
                .enumerate()
                .map(|(i, src)| (format!("invalid[{i}]"), src, true)),
        );
    for (label, src, want_violation) in cases {
        let outcome = count(src).and_then(|hits| match (want_violation, hits) {
            (true, 0) => Err("expected a violation, found none".to_owned()),
            (false, 0) | (true, _) => Ok(()),
            (false, n) => Err(format!("expected no violation, found {n}")),
        });
        match outcome {
            Ok(()) => report.passed += 1,
            Err(why) => report.failures.push(format!("{label}: {why}")),
        }
    }
}
