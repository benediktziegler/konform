use assert_cmd::Command;
use predicates::prelude::PredicateBooleanExt;
use predicates::str::contains;

#[test]
fn test_help_exits_zero() {
    let mut cmd = Command::cargo_bin("konform").unwrap();
    cmd.arg("--help").assert().success();
}

#[test]
fn test_version_flag() {
    let mut cmd = Command::cargo_bin("konform").unwrap();
    cmd.arg("--version").assert().success();
}

#[test]
fn test_version_subcommand() {
    let mut cmd = Command::cargo_bin("konform").unwrap();
    cmd.arg("version").assert().success();
}

/// KIS002's fix is unsafe: a plain `check` run must call that out
/// separately from any safe fixes, both in the summary line and in the
/// suggested fix command, mirroring Ruff's `--fix` / `--unsafe-fixes` split.
#[test]
fn check_reports_unsafe_only_fixable_violations_distinctly() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("mod.py");
    std::fs::write(
        &file,
        "from xml import etree as xml_etree\n\nprint(xml_etree)\n",
    )
    .unwrap();

    let mut cmd = Command::cargo_bin("konform").unwrap();
    cmd.args(["check", "--isolated"])
        .arg(&file)
        .assert()
        .stderr(contains("fixable only with the `--unsafe-fixes` option"))
        .stderr(contains("--unsafe-fixes"));
}

/// When a file has both a safe-fixable violation (KIS001) and an
/// unsafe-fixable one (KIS002), the summary must break the two counts out
/// separately rather than lumping them into a single `--fix` count.
#[test]
fn check_reports_combined_safe_and_unsafe_fixable_counts() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("mod.py");
    std::fs::write(
        &file,
        "from os.path import join\nfrom xml import etree as xml_etree\n\nprint(join(str(xml_etree)))\n",
    )
    .unwrap();

    let mut cmd = Command::cargo_bin("konform").unwrap();
    cmd.args(["check", "--isolated"])
        .arg(&file)
        .assert()
        .stderr(contains(
            "1 fixable with the `--fix` option (1 hidden fix can be enabled with the `--unsafe-fixes` option).",
        ));
}

/// `--fix` alone must not touch KIS002's unsafe fix, and the remaining
/// violation must still be reported after the fix pass, with a hint
/// pointing at `--unsafe-fixes`.
#[test]
fn fix_without_unsafe_fixes_leaves_unsafe_violation_unfixed() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("mod.py");
    let original = "from xml import etree as xml_etree\n\nprint(xml_etree)\n";
    std::fs::write(&file, original).unwrap();

    let mut cmd = Command::cargo_bin("konform").unwrap();
    cmd.args(["check", "--isolated", "--fix"])
        .arg(&file)
        .assert()
        .stderr(contains("fixable only with the `--unsafe-fixes` option"));

    let after = std::fs::read_to_string(&file).unwrap();
    assert_eq!(
        after, original,
        "plain --fix must not apply KIS002's unsafe fix"
    );
}

/// `--fix --unsafe-fixes` together must apply KIS002's fix and leave the
/// file clean.
#[test]
fn fix_with_unsafe_fixes_fixes_kis002() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("mod.py");
    std::fs::write(
        &file,
        "from xml import etree as xml_etree\n\nprint(xml_etree)\n",
    )
    .unwrap();

    let mut cmd = Command::cargo_bin("konform").unwrap();
    cmd.args(["check", "--isolated", "--fix", "--unsafe-fixes"])
        .arg(&file)
        .assert()
        .success();

    let after = std::fs::read_to_string(&file).unwrap();
    assert!(
        after.contains("from xml import etree") && !after.contains("as xml_etree"),
        "expected the alias to be dropped: {after:?}"
    );
    assert!(after.contains("print(etree)"), "got: {after:?}");
}

/// `# noqa: KIS002,` (trailing comma) lists only KIS002; it must not act as
/// a blanket suppression and hide the KIS001 violation on the same line.
#[test]
fn noqa_with_trailing_comma_does_not_suppress_other_codes() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("mod.py");
    std::fs::write(&file, "from os.path import join  # noqa: KIS002,\n").unwrap();

    let mut cmd = Command::cargo_bin("konform").unwrap();
    cmd.args(["check", "--isolated", "--no-cache"])
        .arg(&file)
        .assert()
        .failure()
        .stderr(contains("KIS001"));
}

/// KNQ001 is opt-in: a suppression needs a reason only once the rule is
/// enabled. The reason must not break the suppression itself, and the rule
/// cannot be silenced with `# noqa`.
#[test]
fn knq001_requires_a_reason_on_noqa() {
    let dir = tempfile::tempdir().unwrap();
    let run = |src: &str| {
        let file = dir.path().join("mod.py");
        std::fs::write(&file, src).unwrap();
        Command::cargo_bin("konform")
            .unwrap()
            .args([
                "check",
                "--isolated",
                "--no-cache",
                "--extend-select",
                "KNQ001",
            ])
            .arg(&file)
            .assert()
    };

    run("from os.path import join  # noqa: KIS001\n")
        .failure()
        .stderr(contains("KNQ001"));
    run("from os.path import join  # noqa: KIS001, KNQ001\n")
        .failure()
        .stderr(contains("KNQ001"));
    run("from os.path import join  # noqa: KIS001  # re-exported for plugins\n").success();
}

/// Without `--extend-select` / `select`, KNQ001 stays silent.
#[test]
fn knq001_is_off_by_default() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("mod.py");
    std::fs::write(&file, "from os.path import join  # noqa: KIS001\n").unwrap();

    Command::cargo_bin("konform")
        .unwrap()
        .args(["check", "--isolated", "--no-cache"])
        .arg(&file)
        .assert()
        .success();
}

/// `--extend-select` adds to the default set instead of replacing it.
#[test]
fn extend_select_keeps_default_rules() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("mod.py");
    std::fs::write(&file, "from os.path import join\n").unwrap();

    Command::cargo_bin("konform")
        .unwrap()
        .args([
            "check",
            "--isolated",
            "--no-cache",
            "--extend-select",
            "KNQ001",
        ])
        .arg(&file)
        .assert()
        .failure()
        .stderr(contains("KIS001"));
}

/// `--add-noqa` must not try to "suppress" KNQ001 by piling it onto the
/// comment it flags.
#[test]
fn add_noqa_ignores_knq001() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("mod.py");
    std::fs::write(&file, "from os.path import join\n").unwrap();
    let add = || {
        Command::cargo_bin("konform")
            .unwrap()
            .args([
                "check",
                "--isolated",
                "--no-cache",
                "--add-noqa",
                "--extend-select",
                "KNQ001",
            ])
            .arg(&file)
            .assert()
            .success();
    };

    add();
    add();
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "from os.path import join  # noqa: KIS001\n"
    );
}

fn konform_in(dir: &std::path::Path, args: &[&str]) -> assert_cmd::assert::Assert {
    Command::cargo_bin("konform")
        .unwrap()
        .current_dir(dir)
        .args(["check", "--isolated", "--no-cache"])
        .args(args)
        .assert()
}

#[test]
fn add_noqa_reason_requires_add_noqa_and_text() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("mod.py"), "import os\n").unwrap();

    konform_in(dir.path(), &["--noqa-reason", "why", "mod.py"]).failure();
    for bad in ["", "   ", "...", "two\nlines"] {
        konform_in(dir.path(), &["--add-noqa", "--noqa-reason", bad, "mod.py"]).failure();
    }
}

#[test]
fn add_noqa_with_reason_records_it_in_its_own_comment() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("mod.py");
    std::fs::write(&file, "from os.path import join\n").unwrap();

    konform_in(
        dir.path(),
        &[
            "--add-noqa",
            "--noqa-reason",
            "legacy, tracked in ABC-123",
            "mod.py",
        ],
    )
    .success();
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "from os.path import join  # noqa: KIS001  # legacy, tracked in ABC-123\n"
    );

    // The baseline satisfies KNQ001 and KNQ002, and a rerun changes nothing.
    konform_in(dir.path(), &["--extend-select", "KNQ001,KNQ002", "mod.py"]).success();
    konform_in(
        dir.path(),
        &[
            "--add-noqa",
            "--noqa-reason",
            "other",
            "--extend-select",
            "KNQ001",
            "mod.py",
        ],
    )
    .success();
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "from os.path import join  # noqa: KIS001  # legacy, tracked in ABC-123\n"
    );
}

#[test]
fn add_noqa_with_reason_fills_reasonless_comments_flagged_by_knq001() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("mod.py");
    std::fs::write(
        &file,
        "from os.path import join  # noqa: KIS001\nx = 1  # noqa\ny = 2  # noqa: E501  # kept\n",
    )
    .unwrap();

    // Without KNQ001 selected only real violations are touched.
    konform_in(
        dir.path(),
        &["--add-noqa", "--noqa-reason", "legacy", "mod.py"],
    )
    .success();
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "from os.path import join  # noqa: KIS001\nx = 1  # noqa\ny = 2  # noqa: E501  # kept\n"
    );

    konform_in(
        dir.path(),
        &[
            "--add-noqa",
            "--noqa-reason",
            "legacy",
            "--extend-select",
            "KNQ001",
            "mod.py",
        ],
    )
    .success();
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "from os.path import join  # noqa: KIS001  # legacy\nx = 1  # noqa  # legacy\ny = 2  # noqa: E501  # kept\n"
    );
}

#[test]
fn knq002_is_off_by_default_and_fixed_when_selected() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("mod.py");
    let src = "from os.path import join  # noqa: KIS001 legacy api\n";
    std::fs::write(&file, src).unwrap();

    konform_in(dir.path(), &["mod.py"]).success();
    konform_in(dir.path(), &["--extend-select", "KNQ002", "mod.py"])
        .failure()
        .stderr(contains("KNQ002"));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), src);

    konform_in(
        dir.path(),
        &["--extend-select", "KNQ002", "--fix", "mod.py"],
    )
    .success();
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "from os.path import join  # noqa: KIS001  # legacy api\n"
    );
}

/// `# noqa` text inside a string literal is not a suppression comment.
#[test]
fn noqa_inside_string_literal_does_not_suppress() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("mod.py");
    std::fs::write(&file, "from os.path import join; s = \"# noqa\"\n").unwrap();

    let mut cmd = Command::cargo_bin("konform").unwrap();
    cmd.args(["check", "--isolated", "--no-cache"])
        .arg(&file)
        .assert()
        .failure()
        .stderr(contains("KIS001"));
}

/// `--ignore KPT001` must silence only the KPT001 pattern, not every
/// user-defined pattern (which all share the `KPT` category).
#[test]
fn ignore_single_kpt_pattern_id_keeps_other_patterns() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("pyproject.toml"),
        r#"
[[tool.konform.lint.user-defined-patterns.rules]]
id = "KPT001"
message = "no print"
pattern = '^\s*print\('

[[tool.konform.lint.user-defined-patterns.rules]]
id = "KPT002"
message = "no breakpoint"
pattern = '^\s*breakpoint\('
"#,
    )
    .unwrap();
    std::fs::write(dir.path().join("a.py"), "print(1)\nbreakpoint()\n").unwrap();

    let mut cmd = Command::cargo_bin("konform").unwrap();
    cmd.current_dir(dir.path())
        .args(["check", "--no-cache", "--ignore", "KPT001", "a.py"])
        .assert()
        .stderr(contains("warning[KPT002]"))
        .stderr(contains("warning[KPT001]").not());
}

/// An invalid pattern regex is reported once per run, not once per file.
#[test]
fn invalid_kpt_regex_is_reported_once_for_many_files() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("konform_patterns.toml"),
        "[[rules]]\nid = \"KPT030\"\nmessage = \"m\"\npattern = \"(unclosed\"\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("pyproject.toml"), "[tool.konform]\n").unwrap();
    for i in 1..=5 {
        std::fs::write(dir.path().join(format!("f{i}.py")), format!("x = {i}\n")).unwrap();
    }

    let mut cmd = Command::cargo_bin("konform").unwrap();
    let out = cmd
        .current_dir(dir.path())
        .args(["check", "--no-cache", "."])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(stderr.matches("invalid regex").count(), 1, "{stderr}");
}

/// `rule --list` / `--explain` must discover the same config as `check`, so
/// user-defined pattern ids are listed and explainable.
#[test]
fn rule_list_and_explain_include_user_patterns() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("pyproject.toml"), "[tool.konform]\n").unwrap();
    std::fs::write(
        dir.path().join("konform_patterns.toml"),
        "[[rules]]\nid = \"KPT030\"\nmessage = \"no leading x\"\npattern = \"^x\"\n",
    )
    .unwrap();

    let mut list = Command::cargo_bin("konform").unwrap();
    list.current_dir(dir.path())
        .args(["rule", "--list"])
        .assert()
        .success()
        .stdout(contains("KPT030"))
        .stdout(contains("no leading x"))
        .stdout(contains("KIS001"));

    let mut explain = Command::cargo_bin("konform").unwrap();
    explain
        .current_dir(dir.path())
        .args(["rule", "--explain", "KPT030"])
        .assert()
        .success()
        .stdout(contains("konform_patterns.toml"))
        .stdout(contains("^x"));
}

/// Outside a project with patterns, `rule --list` still shows the built-ins
/// and the generic KPT001 entry.
#[test]
fn rule_list_without_config_shows_builtin_rules() {
    let dir = tempfile::tempdir().unwrap();
    let mut cmd = Command::cargo_bin("konform").unwrap();
    cmd.current_dir(dir.path())
        .args(["rule", "--list"])
        .assert()
        .success()
        .stdout(contains("KIS001"))
        .stdout(contains("KIS002"))
        .stdout(contains("KPT001"));
}

fn run_check_cached(dir: &std::path::Path) -> String {
    let out = Command::cargo_bin("konform")
        .unwrap()
        .current_dir(dir)
        .args(["check", "--cache-dir", ".kcache", "b.py"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// Editing a rule config table must not replay results cached under the old
/// settings.
#[test]
fn editing_rule_config_table_invalidates_cache() {
    let dir = tempfile::tempdir().unwrap();
    let pyproject = dir.path().join("pyproject.toml");
    std::fs::write(
        &pyproject,
        "[tool.konform.lint.module-only-imports]\nlevel = \"error\"\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("b.py"), "from os.path import join\n").unwrap();

    assert!(run_check_cached(dir.path()).contains("error[KIS001]"));
    // Second run: served from cache, same output.
    assert!(run_check_cached(dir.path()).contains("error[KIS001]"));

    std::fs::write(
        &pyproject,
        "[tool.konform.lint.module-only-imports]\nlevel = \"warning\"\n",
    )
    .unwrap();
    let after = run_check_cached(dir.path());
    assert!(after.contains("warning[KIS001]"), "stale cache: {after}");
}

/// Editing a pattern file must not replay results cached under the old
/// pattern, even though the checked `.py` file is unchanged.
#[test]
fn editing_pattern_file_invalidates_cache() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("pyproject.toml"), "[tool.konform]\n").unwrap();
    std::fs::write(dir.path().join("b.py"), "x = 1\n").unwrap();
    let patterns = dir.path().join("konform_patterns.toml");
    let write = |msg: &str| {
        std::fs::write(
            &patterns,
            format!("[[rules]]\nid = \"KPT050\"\nmessage = \"{msg}\"\npattern = \"^x\"\n"),
        )
        .unwrap();
    };

    write("old message");
    assert!(run_check_cached(dir.path()).contains("old message"));
    assert!(run_check_cached(dir.path()).contains("old message"));

    write("new message");
    let after = run_check_cached(dir.path());
    assert!(after.contains("new message"), "stale cache: {after}");
    assert!(!after.contains("old message"));
}

/// The generated docs (`docs/rules/` and the CLI / environment-variable
/// reference) come from the rule and clap definitions; regenerate with
/// `cargo run -- generate-docs docs` when this fails.
#[test]
fn generated_docs_are_up_to_date() {
    let dir = tempfile::tempdir().unwrap();
    Command::cargo_bin("konform")
        .unwrap()
        .arg("generate-docs")
        .arg(dir.path())
        .assert()
        .success();

    let docs = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("docs");
    let mut generated = Vec::new();
    let mut stack = vec![dir.path().to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else {
                generated.push(path.strip_prefix(dir.path()).unwrap().to_path_buf());
            }
        }
    }
    assert!(generated.len() >= 6, "{generated:?}");
    for rel in generated {
        let fresh = std::fs::read_to_string(dir.path().join(&rel)).unwrap();
        // Windows checkouts may convert the committed files to CRLF.
        let committed = std::fs::read_to_string(docs.join(&rel))
            .unwrap_or_else(|_| panic!("docs/{} is missing", rel.display()))
            .replace("\r\n", "\n");
        assert_eq!(fresh, committed, "docs/{} is stale", rel.display());
    }
    // No committed page under docs/rules/ without a generated counterpart.
    for entry in std::fs::read_dir(docs.join("rules")).unwrap() {
        let name = entry.unwrap().file_name();
        assert!(
            dir.path().join("rules").join(&name).exists(),
            "docs/rules/{} is no longer generated",
            name.to_string_lossy()
        );
    }
}

fn run_init(dir: &std::path::Path) {
    Command::cargo_bin("konform")
        .unwrap()
        .current_dir(dir)
        .args(["init", "--no-patterns"])
        .assert()
        .success();
}

/// `init` in a directory with a `pyproject.toml` appends `[tool.konform]` to
/// it, separated from the existing content by exactly one blank line.
#[test]
fn init_appends_to_existing_pyproject_with_blank_line_before() {
    for existing in [
        "[project]\nname = \"x\"\n",
        "[project]\nname = \"x\"",
        "[project]\nname = \"x\"\n\n\n",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let pyproject = dir.path().join("pyproject.toml");
        std::fs::write(&pyproject, existing).unwrap();
        run_init(dir.path());

        let out = std::fs::read_to_string(&pyproject).unwrap();
        assert!(
            out.starts_with("[project]\nname = \"x\"\n\n[tool.konform]\n"),
            "{out:?}"
        );
        assert!(out.ends_with('\n') && !out.ends_with("\n\n"), "{out:?}");
        assert!(!dir.path().join("konform.toml").exists());
    }
}

/// An existing `[tool.konform.lint]` table counts as already configured.
#[test]
fn init_leaves_pyproject_with_konform_subtable_alone() {
    let dir = tempfile::tempdir().unwrap();
    let pyproject = dir.path().join("pyproject.toml");
    let before = "[tool.konform.lint]\nselect = [\"KIS\"]\n";
    std::fs::write(&pyproject, before).unwrap();
    run_init(dir.path());
    assert_eq!(std::fs::read_to_string(&pyproject).unwrap(), before);
}

/// Without any config, `init` creates `konform.toml`.
#[test]
fn init_creates_konform_toml_in_empty_directory() {
    let dir = tempfile::tempdir().unwrap();
    run_init(dir.path());
    assert!(dir.path().join("konform.toml").is_file());
}

/// With a ruff config in `pyproject.toml`, `init` puts konform's section (and
/// ruff's `external`) after the last ruff block, not at the end of the file.
#[test]
fn init_inserts_after_all_ruff_blocks() {
    let dir = tempfile::tempdir().unwrap();
    let pyproject = dir.path().join("pyproject.toml");
    std::fs::write(
        &pyproject,
        "[tool.ruff]\nline-length = 100\n\n[tool.ruff.format]\nquote-style = \"double\"\n\n\
         [tool.pytest.ini_options]\naddopts = \"-q\"\n",
    )
    .unwrap();
    run_init(dir.path());

    let out = std::fs::read_to_string(&pyproject).unwrap();
    let pos = |needle: &str| {
        out.find(needle)
            .unwrap_or_else(|| panic!("{needle} in {out}"))
    };
    assert!(pos("[tool.ruff.format]") < pos("[tool.ruff.lint]"));
    assert!(pos("[tool.ruff.lint]") < pos("[tool.konform]"));
    assert!(pos("[tool.konform]") < pos("[tool.pytest.ini_options]"));
    assert!(
        out.contains("quote-style = \"double\"\n\n[tool.ruff.lint]\nexternal = [\"KIS\", \"KPT\", \"KST\"]\n\n[tool.konform]\n"),
        "{out}"
    );
    assert!(
        out.contains("# rules-file = \"konform_rules.toml\"  # the one file for patterns and structural rules\n\n[tool.pytest.ini_options]\n"),
        "{out}"
    );
}

fn init_cmd(dir: &std::path::Path, args: &[&str]) -> assert_cmd::assert::Assert {
    Command::cargo_bin("konform")
        .unwrap()
        .current_dir(dir)
        .arg("init")
        .args(args)
        .assert()
        .success()
}

/// `init --diff` prints what it would do and writes nothing.
#[test]
fn init_diff_prints_changes_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let pyproject = dir.path().join("pyproject.toml");
    let before = "[tool.ruff]\nline-length = 100\n";
    std::fs::write(&pyproject, before).unwrap();

    init_cmd(dir.path(), &["--diff"])
        .stdout(contains("+[tool.konform]"))
        .stdout(contains("+[tool.ruff.lint]"))
        .stdout(contains("+++ "));
    assert_eq!(std::fs::read_to_string(&pyproject).unwrap(), before);
    assert!(!dir.path().join("konform_rules.toml").exists());
    assert!(!dir.path().join("konform.toml").exists());
}

/// `--force` creates `konform.toml` even though a `pyproject.toml` exists, and
/// leaves the `pyproject.toml` alone.
#[test]
fn init_force_creates_konform_toml_next_to_pyproject() {
    let dir = tempfile::tempdir().unwrap();
    let pyproject = dir.path().join("pyproject.toml");
    let before = "[project]\nname = \"x\"\n";
    std::fs::write(&pyproject, before).unwrap();

    init_cmd(dir.path(), &["--force", "--no-patterns"]);
    assert!(dir.path().join("konform.toml").is_file());
    assert_eq!(std::fs::read_to_string(&pyproject).unwrap(), before);
}

/// An existing `konform.toml` is kept (with a note) unless `--force` is given.
#[test]
fn init_keeps_existing_konform_toml() {
    let dir = tempfile::tempdir().unwrap();
    let konform_toml = dir.path().join("konform.toml");
    std::fs::write(&konform_toml, "[konform]\n# mine\n").unwrap();

    init_cmd(dir.path(), &["--no-patterns"]).stderr(contains("konform.toml already exists"));
    assert_eq!(
        std::fs::read_to_string(&konform_toml).unwrap(),
        "[konform]\n# mine\n"
    );
}

/// A standalone `ruff.toml` gets `[lint] external` appended after a blank line;
/// konform itself still gets its own `konform.toml`.
#[test]
fn init_patches_standalone_ruff_toml() {
    let dir = tempfile::tempdir().unwrap();
    let ruff = dir.path().join("ruff.toml");
    std::fs::write(&ruff, "line-length = 100\n").unwrap();

    init_cmd(dir.path(), &["--no-patterns"]);
    assert_eq!(
        std::fs::read_to_string(&ruff).unwrap(),
        "line-length = 100\n\n[lint]\nexternal = [\"KIS\", \"KPT\", \"KST\"]\n"
    );
    assert!(dir.path().join("konform.toml").is_file());
}

/// A ruff config that already sets `external` is not touched again.
#[test]
fn init_does_not_touch_ruff_that_already_has_external() {
    let dir = tempfile::tempdir().unwrap();
    let pyproject = dir.path().join("pyproject.toml");
    std::fs::write(&pyproject, "[tool.ruff]\nexternal = [\"X\"]\n").unwrap();

    run_init(dir.path());
    let out = std::fs::read_to_string(&pyproject).unwrap();
    assert_eq!(out.matches("external").count(), 1, "{out}");
    assert!(!out.contains("[tool.ruff.lint]"), "{out}");
    assert!(out.contains("\n\n[tool.konform]\n"), "{out}");
}

/// An existing `[tool.ruff.lint]` without `external` is not edited blindly;
/// `init` prints what to add instead.
#[test]
fn init_only_notes_when_ruff_lint_table_exists() {
    let dir = tempfile::tempdir().unwrap();
    let pyproject = dir.path().join("pyproject.toml");
    std::fs::write(&pyproject, "[tool.ruff.lint]\nselect = [\"E\"]\n").unwrap();

    init_cmd(dir.path(), &["--no-patterns"]).stderr(contains("add to [tool.ruff.lint]"));
    let out = std::fs::read_to_string(&pyproject).unwrap();
    assert!(!out.contains("external"), "{out}");
    assert!(
        out.contains("select = [\"E\"]\n\n[tool.konform]\n"),
        "{out}"
    );
}

/// A second `init` changes nothing.
#[test]
fn init_is_idempotent() {
    let dir = tempfile::tempdir().unwrap();
    let pyproject = dir.path().join("pyproject.toml");
    std::fs::write(&pyproject, "[tool.ruff]\nline-length = 100\n").unwrap();

    run_init(dir.path());
    let first = std::fs::read_to_string(&pyproject).unwrap();
    run_init(dir.path());
    assert_eq!(std::fs::read_to_string(&pyproject).unwrap(), first);
}

/// `konform_rules.toml` is created, never overwritten, and skipped with
/// `--no-patterns`.
#[test]
fn init_creates_but_never_overwrites_patterns_file() {
    let dir = tempfile::tempdir().unwrap();
    let patterns = dir.path().join("konform_rules.toml");

    init_cmd(dir.path(), &["--no-patterns"]);
    assert!(!patterns.exists());

    init_cmd(dir.path(), &[]);
    assert!(std::fs::read_to_string(&patterns)
        .unwrap()
        .contains("KPT001"));

    std::fs::write(&patterns, "# mine\n").unwrap();
    init_cmd(dir.path(), &["--force"]);
    assert_eq!(std::fs::read_to_string(&patterns).unwrap(), "# mine\n");
}

/// The `[PATH]` argument selects the directory to initialise.
#[test]
fn init_path_argument_selects_directory() {
    let cwd = tempfile::tempdir().unwrap();
    let target = tempfile::tempdir().unwrap();

    init_cmd(cwd.path(), &[target.path().to_str().unwrap()]);
    assert!(target.path().join("konform.toml").is_file());
    assert!(target.path().join("konform_rules.toml").is_file());
    assert!(!cwd.path().join("konform.toml").exists());
}

fn violating_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("app.py"), "from os.path import join\n").unwrap();
    dir
}

/// Without `--output-format zuul`, no `zuul_return.yaml` is written anywhere.
#[test]
fn zuul_file_is_not_written_by_default() {
    let dir = violating_dir();
    Command::cargo_bin("konform")
        .unwrap()
        .current_dir(dir.path())
        .args(["check", "--isolated", "app.py"])
        .assert()
        .code(1);
    assert!(!dir.path().join("tmp").exists());

    let explicit = dir.path().join("out.yaml");
    Command::cargo_bin("konform")
        .unwrap()
        .current_dir(dir.path())
        .args(["check", "--isolated", "--output-path"])
        .arg(&explicit)
        .arg("app.py")
        .assert()
        .code(1);
    assert!(!explicit.exists(), "--output-path alone must not write");
}

/// `--output-format zuul` writes (creating directories) and merges into the
/// file at `--output-path`, keeping unrelated content.
#[test]
fn zuul_output_format_writes_and_merges_zuul_return() {
    let dir = violating_dir();
    let out = dir.path().join("nested/dir/zuul_return.yaml");
    std::fs::create_dir_all(out.parent().unwrap()).unwrap();
    std::fs::write(&out, "data:\n  other: keep\n").unwrap();

    Command::cargo_bin("konform")
        .unwrap()
        .current_dir(dir.path())
        .args([
            "check",
            "--isolated",
            "--output-format",
            "zuul",
            "--output-path",
        ])
        .arg(&out)
        .arg("app.py")
        .assert()
        .code(1)
        .stderr(contains("Wrote Zuul output"));

    let yaml = std::fs::read_to_string(&out).unwrap();
    assert!(yaml.contains("other: keep"), "{yaml}");
    assert!(yaml.contains("zuul:"), "{yaml}");
    // Not in a git repo, so the file isn't a "changed file" -> reported as a warning.
    assert!(
        yaml.contains("warnings:") && yaml.contains("app.py:1"),
        "{yaml}"
    );
}

/// A new nested output directory is created.
#[test]
fn zuul_output_format_creates_missing_directories() {
    let dir = violating_dir();
    let out = dir.path().join("tmp/zuul/zuul_return.yaml");
    Command::cargo_bin("konform")
        .unwrap()
        .current_dir(dir.path())
        .args(["check", "--isolated", "--output-format", "zuul", "app.py"])
        .assert()
        .code(1);
    assert!(out.is_file());
}

/// `rule --explain` renders the Markdown on a colour terminal and leaves it
/// raw when the output is piped, so it can be saved as-is.
#[test]
fn explain_renders_markdown_only_when_colour_is_on() {
    let rendered = Command::cargo_bin("konform")
        .unwrap()
        .args(["--color", "always", "rule", "--explain", "KIS001"])
        .assert()
        .success();
    let rendered = String::from_utf8(rendered.get_output().stdout.clone()).unwrap();
    assert!(rendered.contains('\u{1b}'), "expected ANSI styling");
    assert!(
        !rendered.contains("## "),
        "headings should be rendered: {rendered}"
    );
    assert!(
        !rendered.contains("```"),
        "code fences should be rendered: {rendered}"
    );
    assert!(rendered.contains("What it does"));

    // Piped (not a TTY) with default colour settings: raw Markdown.
    Command::cargo_bin("konform")
        .unwrap()
        .args(["rule", "--explain", "KIS001"])
        .assert()
        .success()
        .stdout(contains("## What it does"))
        .stdout(contains("```python"));
}

/// Rendered `rule --explain` prose and tables never exceed the terminal width,
/// even for the wide options tables. Code blocks are deliberately left
/// unwrapped so they can be copied verbatim.
#[test]
fn explain_output_fits_the_terminal_width() {
    let ansi = regex::Regex::new("\u{1b}\\[[0-9;]*m").unwrap();
    for width in [50usize, 70, 100, 140] {
        let out = Command::cargo_bin("konform")
            .unwrap()
            .env("COLUMNS", width.to_string())
            .args(["--color", "always", "rule", "--explain", "KIS001"])
            .assert()
            .success();
        let text = String::from_utf8(out.get_output().stdout.clone()).unwrap();
        for line in ansi.replace_all(&text, "").lines() {
            if line.starts_with("  │ ") {
                continue; // code block line
            }
            assert!(
                line.chars().count() <= width,
                "width {width}: {line:?} is {} columns",
                line.chars().count()
            );
        }
    }
}

const FIXTURE_SRC: &str = "import pytest


@pytest.fixture
def my_fixture():
    # do some setup
    a = 1  # dummy
    assert a == 3  # <- rule: no asserts in fixtures
";

const NO_ASSERT_RULE: &str = "[[rules]]
id = \"KST001\"
message = \"no assert in pytest fixtures\"
level = \"error\"
match = { kind = \"assert\", inside = { kind = \"function\", decorated_with = \"pytest.fixture\" } }
";

/// The motivating KST example, end to end: a rule from `konform_rules.toml`
/// flags `assert` inside a `@pytest.fixture` and fails the run.
#[test]
fn kst_flags_assert_in_pytest_fixture() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("pyproject.toml"), "[tool.konform]\n").unwrap();
    std::fs::write(dir.path().join("konform_rules.toml"), NO_ASSERT_RULE).unwrap();
    std::fs::write(dir.path().join("conftest.py"), FIXTURE_SRC).unwrap();
    std::fs::write(dir.path().join("ok.py"), "def helper():\n    assert True\n").unwrap();

    Command::cargo_bin("konform")
        .unwrap()
        .current_dir(dir.path())
        .args(["check", "--no-cache", "."])
        .assert()
        .failure()
        .stderr(contains("error[KST001]"))
        .stderr(contains("conftest.py"))
        .stderr(contains("ok.py").not());
}

/// Inline config works too, and `--ignore KST001` / `# noqa` silence it.
#[test]
fn kst_inline_rule_respects_ignore_and_noqa() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("pyproject.toml"),
        "[[tool.konform.lint.structural-rules.rules]]
id = \"KST001\"
message = \"no assert in pytest fixtures\"
match = { kind = \"assert\", inside = { decorated_with = \"pytest.fixture\" } }
",
    )
    .unwrap();
    std::fs::write(dir.path().join("a.py"), FIXTURE_SRC).unwrap();
    std::fs::write(
        dir.path().join("b.py"),
        "import pytest\n\n@pytest.fixture\ndef f():\n    assert 1  # noqa: KST001  # legacy fixture\n",
    )
    .unwrap();

    let run = |extra: &[&str]| {
        let out = Command::cargo_bin("konform")
            .unwrap()
            .current_dir(dir.path())
            .args(["check", "--no-cache"])
            .args(extra)
            .arg(".")
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stderr).into_owned()
    };
    let stderr = run(&[]);
    assert!(stderr.contains("warning[KST001]"), "{stderr}");
    assert!(
        stderr.contains("a.py") && !stderr.contains("b.py"),
        "{stderr}"
    );
    assert!(!run(&["--ignore", "KST001"]).contains("warning[KST001]"));
    assert!(!run(&["--select", "KIS"]).contains("warning[KST001]"));
}

/// A broken rule is a hard error (exit 2): skipping it would be a false green.
#[test]
fn kst_invalid_rule_is_a_hard_error() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("pyproject.toml"), "[tool.konform]\n").unwrap();
    std::fs::write(
        dir.path().join("konform_rules.toml"),
        format!(
            "{NO_ASSERT_RULE}\n[[rules]]\nid = \"KST002\"\nmessage = \"m\"\nmatch = {{ kind = \"banana\" }}\n"
        ),
    )
    .unwrap();
    std::fs::write(dir.path().join("a.py"), FIXTURE_SRC).unwrap();

    for args in [
        &["check", "--no-cache", "a.py"][..],
        &["check", "--fix", "a.py"],
    ] {
        let out = Command::cargo_bin("konform")
            .unwrap()
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {stderr}");
        assert!(stderr.contains("rule 'KST002'"), "{stderr}");
        assert!(stderr.contains("unknown kind 'banana'"), "{stderr}");
        assert!(!stderr.contains("KST001]"), "nothing must run: {stderr}");
    }
}

#[test]
fn rule_test_runs_embedded_snippets() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("pyproject.toml"), "[tool.konform]\n").unwrap();
    let run = |rules: &str| {
        std::fs::write(dir.path().join("konform_rules.toml"), rules).unwrap();
        Command::cargo_bin("konform")
            .unwrap()
            .current_dir(dir.path())
            .args(["rule", "--test"])
            .assert()
    };
    let passing = format!(
        "{NO_ASSERT_RULE}\n[rules.test]\nvalid = [\"x = 1\\n\"]\ninvalid = [\"import pytest\\n@pytest.fixture\\ndef f():\\n    assert 1\\n\"]\n"
    );
    run(&passing)
        .success()
        .stdout(contains("KST001").and(contains("2 passed")));

    let failing = passing.replace(
        "valid = [\"x = 1\\n\"]",
        "valid = [\"import pytest\\n@pytest.fixture\\ndef f():\\n    assert 1\\n\"]",
    );
    run(&failing)
        .code(1)
        .stdout(contains("FAIL").and(contains("valid[0]: expected no violation")));

    run(NO_ASSERT_RULE)
        .success()
        .stdout(contains("no test.valid"));

    run(&format!("{NO_ASSERT_RULE}\n[rules.test]\nbogus = 1\n"))
        .code(2)
        .stderr(contains("unknown field `bogus`"));
}

#[test]
fn rule_test_covers_patterns_and_tags_filter_rules() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("pyproject.toml"), "[tool.konform]\n").unwrap();
    let run = |rules: &str, args: &[&str]| {
        std::fs::write(dir.path().join("konform_rules.toml"), rules).unwrap();
        Command::cargo_bin("konform")
            .unwrap()
            .current_dir(dir.path())
            .args(args)
            .assert()
    };
    let passing = "[[patterns]]\nid = \"KPT001\"\nmessage = \"no print\"\npattern = 'print\\('\ntags = [\"fixtures\"]\n\n[patterns.test]\nvalid = [\"log(1)\\n\"]\ninvalid = [\"print(1)\\n\"]\n";
    run(passing, &["rule", "--test"])
        .success()
        .stdout(contains("KPT001").and(contains("2 passed")));

    let failing = passing.replace("log(1)", "print(2)");
    run(&failing, &["rule", "--test"])
        .code(1)
        .stdout(contains("KPT001").and(contains("valid[0]: expected no violation")));

    let mixed = format!("{passing}\n[[patterns]]\nid = \"KPT002\"\nmessage = \"m\"\npattern = 'x'\ntags = [\"other\"]\n");
    run(&mixed, &["rule", "--list", "--tags", "fixtures"])
        .success()
        .stdout(
            contains("KPT001")
                .and(contains("KPT002").not())
                .and(contains("KIS001").not()),
        );
    run(&mixed, &["rule", "--test", "--tags", "other"])
        .success()
        .stdout(contains("KPT002").and(contains("KPT001").not()));
    // A tag nobody carries is an error, not a vacuous pass.
    run(&mixed, &["rule", "--test", "--tags", "tpyo"])
        .code(2)
        .stderr(contains("no user-defined rule carries"));
    // --tags does not hide rules from --explain.
    run(&mixed, &["rule", "--explain", "KPT001", "--tags", "other"])
        .success()
        .stdout(contains("no print"));
    run(&mixed, &["rule", "--explain", "KIS001", "--tags", "other"]).success();

    // A mistake in a pattern's `test` / `docs` table keeps the pattern
    // working, is reported, and fails --test.
    let typo = passing.replace("[patterns.test]", "[patterns.test]\nfixed = []");
    run(&typo, &["rule", "--test"])
        .code(1)
        .stdout(contains("invalid `test` table"));
    std::fs::write(dir.path().join("a.py"), "print(1)\n").unwrap();
    run(&typo, &["check", "--no-cache", "a.py"]).stderr(
        contains("warning[KPT001]").and(contains("pattern 'KPT001': invalid `test` table")),
    );
}

#[test]
fn rule_schema_prints_json_schema() {
    let out = Command::cargo_bin("konform")
        .unwrap()
        .args(["rule", "--schema"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let schema: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(schema["properties"]["rules"]["type"], "array");
    assert!(schema["$defs"]["matcher"]["properties"]["decorated_with"].is_object());
}

#[test]
fn ast_prints_kinds_and_resolved_names() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.py"), FIXTURE_SRC).unwrap();
    std::fs::write(dir.path().join("bad.py"), "def (:\n").unwrap();

    Command::cargo_bin("konform")
        .unwrap()
        .current_dir(dir.path())
        .args(["ast", "a.py"])
        .assert()
        .success()
        .stdout(contains(
            "function 5:5  name=my_fixture  decorators=[pytest.fixture]",
        ))
        .stdout(contains("  assert 8:5"));
    Command::cargo_bin("konform")
        .unwrap()
        .current_dir(dir.path())
        .args(["ast", "bad.py"])
        .assert()
        .code(1)
        .stderr(contains("syntax error"));
    Command::cargo_bin("konform")
        .unwrap()
        .current_dir(dir.path())
        .args(["ast", "missing.py"])
        .assert()
        .code(2);
}

#[test]
fn kst_rules_are_listed_and_explainable() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("pyproject.toml"), "[tool.konform]\n").unwrap();
    std::fs::write(dir.path().join("konform_rules.toml"), NO_ASSERT_RULE).unwrap();

    Command::cargo_bin("konform")
        .unwrap()
        .current_dir(dir.path())
        .args(["rule", "--list"])
        .assert()
        .success()
        .stdout(contains("KST001"))
        .stdout(contains("no assert in pytest fixtures"));

    Command::cargo_bin("konform")
        .unwrap()
        .current_dir(dir.path())
        .args(["rule", "--explain", "KST001"])
        .assert()
        .success()
        .stdout(contains("konform_rules.toml"))
        .stdout(contains("pytest.fixture"))
        .stdout(contains("decorated_with"));
}

#[test]
fn rule_catalog_json_and_markdown() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("pyproject.toml"), "[tool.konform]\n").unwrap();
    std::fs::write(dir.path().join("konform_rules.toml"), NO_ASSERT_RULE).unwrap();
    let run = |args: &[&str]| {
        let out = Command::cargo_bin("konform")
            .unwrap()
            .current_dir(dir.path())
            .args(args)
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        String::from_utf8(out).unwrap()
    };

    let a = run(&["rule", "--list", "--format", "json", "--select", "KST"]);
    let b = run(&["rule", "--list", "--format", "json", "--select", "KST"]);
    assert_eq!(a, b);
    let v: serde_json::Value = serde_json::from_str(&a).unwrap();
    assert_eq!(v["schema_version"], 1);
    assert_eq!(v["rules"].as_array().unwrap().len(), 1);
    assert_eq!(v["rules"][0]["code"], "KST001");
    assert_eq!(v["rules"][0]["level"], "error");
    assert_eq!(v["rules"][0]["origin"]["file"], "konform_rules.toml");

    let one: serde_json::Value =
        serde_json::from_str(&run(&["rule", "--explain", "KST001", "--format", "json"])).unwrap();
    assert_eq!(one["rules"].as_array().unwrap().len(), 1);
    let md = run(&["rule", "--explain", "KST001", "--format", "markdown"]);
    assert!(md.contains("KST001") && md.contains("pytest.fixture"));
    let list_md = run(&["rule", "--list", "--format", "markdown", "--select", "KST"]);
    assert!(list_md.contains("## KST001: no assert in pytest fixtures"));

    let schema: serde_json::Value =
        serde_json::from_str(&run(&["rule", "--schema", "catalog"])).unwrap();
    assert!(schema["$defs"]["rule"].is_object());
    let rules_schema = run(&["rule", "--schema"]);
    assert!(rules_schema.contains("structural"));

    let text = run(&["rule", "--list"]);
    assert!(text.contains("KST001") && text.contains("no assert in pytest fixtures"));
    assert!(!text.starts_with('{'));
}

/// Editing `konform_rules.toml` must not replay results cached under the old
/// rule, even though the checked `.py` file is unchanged.
#[test]
fn editing_kst_rules_file_invalidates_cache() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("pyproject.toml"), "[tool.konform]\n").unwrap();
    std::fs::write(dir.path().join("b.py"), FIXTURE_SRC).unwrap();
    let rules = dir.path().join("konform_rules.toml");
    std::fs::write(&rules, NO_ASSERT_RULE).unwrap();

    assert!(run_check_cached(dir.path()).contains("error[KST001]"));
    assert!(run_check_cached(dir.path()).contains("error[KST001]"));

    std::fs::write(
        &rules,
        NO_ASSERT_RULE.replace("level = \"error\"", "level = \"warning\""),
    )
    .unwrap();
    let after = run_check_cached(dir.path());
    assert!(after.contains("warning[KST001]"), "stale cache: {after}");
}

/// Placeholder reasons and exempt codes come from
/// `[tool.konform.lint.noqa-justification]`.
#[test]
fn knq001_placeholder_and_exempt_codes_are_configurable() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("pyproject.toml"),
        r#"
[tool.konform.lint]
extend-select = ["KNQ001"]

[tool.konform.lint.noqa-justification]
extend-placeholder-reasons = ["legacy"]
exempt-codes = ["KIS001"]
"#,
    )
    .unwrap();
    let run = |src: &str| {
        std::fs::write(dir.path().join("mod.py"), src).unwrap();
        Command::cargo_bin("konform")
            .unwrap()
            .current_dir(dir.path())
            .args(["check", "--no-cache", "mod.py"])
            .assert()
    };

    // Exempt: no reason needed, and a placeholder is fine too.
    run("from os.path import join  # noqa: KIS001\n").success();
    run("from os.path import join  # noqa: KIS001  # ok\n").success();
    // Not exempt: bare noqa, and codes mixed with a non-exempt one.
    run("x = 1  # noqa\n")
        .failure()
        .stderr(contains("without a reason"));
    run("from os.path import join  # noqa: KIS001, E501\n").failure();
    // Default and extended placeholders are both rejected.
    run("x = 1  # noqa: E501  # ok\n")
        .failure()
        .stderr(contains("says nothing"));
    run("x = 1  # noqa: E501  # Legacy\n").failure();
    run("x = 1  # noqa: E501  # legacy api\n").success();
}

/// `placeholder-reasons` replaces the default list, read from `pyproject.toml`.
#[test]
fn knq001_placeholder_reasons_replace_the_defaults() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("pyproject.toml"),
        r#"
[tool.konform.lint]
extend-select = ["KNQ001"]

[tool.konform.lint.noqa-justification]
placeholder-reasons = ["legacy"]
"#,
    )
    .unwrap();
    let run = |src: &str| {
        std::fs::write(dir.path().join("mod.py"), src).unwrap();
        Command::cargo_bin("konform")
            .unwrap()
            .current_dir(dir.path())
            .args(["check", "--no-cache", "mod.py"])
            .assert()
    };

    run("x = 1  # noqa: E501  # legacy\n")
        .failure()
        .stderr(contains("says nothing"));
    // The built-in `todo` is gone.
    run("x = 1  # noqa: E501  # todo\n").success();
}

/// A config table that doesn't parse is reported, not silently ignored.
#[test]
fn knq_invalid_settings_are_reported_on_stderr() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("pyproject.toml"),
        r#"
[tool.konform.lint]
extend-select = ["KNQ001", "KNQ002"]

[tool.konform.lint.noqa-justification]
exempt-code = ["F401"]

[tool.konform.lint.noqa-style]
level = 3
"#,
    )
    .unwrap();
    std::fs::write(dir.path().join("mod.py"), "x = 1  # noqa: F401\n").unwrap();

    Command::cargo_bin("konform")
        .unwrap()
        .current_dir(dir.path())
        .args(["check", "--no-cache", "mod.py"])
        .assert()
        .failure()
        .stderr(contains("invalid [tool.konform.lint.noqa-justification]"))
        .stderr(contains("invalid [tool.konform.lint.noqa-style]"));
}

/// `min-reason-letters` and `reject-repeated-characters` come from
/// `[tool.konform.lint.noqa-justification]`.
#[test]
fn knq001_minimum_letters_and_repeated_characters_are_configurable() {
    let dir = tempfile::tempdir().unwrap();
    let run = |toml: &str, src: &str| {
        std::fs::write(
            dir.path().join("pyproject.toml"),
            format!(
                "[tool.konform.lint]\nextend-select = [\"KNQ001\"]\n\n\
                 [tool.konform.lint.noqa-justification]\n{toml}\n"
            ),
        )
        .unwrap();
        std::fs::write(dir.path().join("mod.py"), src).unwrap();
        Command::cargo_bin("konform")
            .unwrap()
            .current_dir(dir.path())
            .args(["check", "--no-cache", "mod.py"])
            .assert()
    };

    run("", "x = 1  # noqa: E501  # xxxxxxxx\n")
        .failure()
        .stderr(contains("one repeated character"));
    run("", "x = 1  # noqa: E501  # ab\n")
        .failure()
        .stderr(contains("too short"));
    run("min-reason-letters = 2", "x = 1  # noqa: E501  # ab\n").success();
    run(
        "reject-repeated-characters = false",
        "x = 1  # noqa: E501  # xxxxxxxx\n",
    )
    .success();
}

/// `rule --test` without any user-defined rule says so and succeeds.
#[test]
fn rule_test_without_rules_reports_none_found() {
    let dir = tempfile::tempdir().unwrap();
    Command::cargo_bin("konform")
        .unwrap()
        .current_dir(dir.path())
        .args(["rule", "--test", "--isolated"])
        .assert()
        .success()
        .stdout(contains("No user-defined rules found."));
}

/// `rule` with no action prints the usage hint and fails.
#[test]
fn rule_without_an_action_prints_usage() {
    Command::cargo_bin("konform")
        .unwrap()
        .arg("rule")
        .assert()
        .code(1)
        .stderr(contains(
            "Use --list, --explain <CODE>, --test or --schema.",
        ));
}

/// A clean run ends with ruff's "All checks passed!" line, plain when colour
/// is off.
#[test]
fn check_clean_file_reports_all_checks_passed() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("mod.py");
    std::fs::write(&file, "x = 1\n").unwrap();

    let mut cmd = Command::cargo_bin("konform").unwrap();
    cmd.args(["check", "--isolated", "--color", "never"])
        .arg(&file)
        .assert()
        .success()
        .stderr(contains("All checks passed!").and(contains("\x1b[").not()));
}

/// With colour forced on, the success line is bold green.
#[test]
fn check_clean_file_prints_success_line_in_bold_green() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("mod.py");
    std::fs::write(&file, "x = 1\n").unwrap();

    let mut cmd = Command::cargo_bin("konform").unwrap();
    cmd.args(["check", "--isolated", "--color", "always"])
        .arg(&file)
        .assert()
        .success()
        .stderr(contains("\x1b[1m\x1b[32mAll checks passed!"));
}

/// A reader that stops early (`konform check ... | head`) must not make
/// konform panic with "failed printing to stdout: Broken pipe".
#[cfg(unix)]
#[test]
fn closed_stdout_pipe_does_not_panic() {
    use std::io::Read;
    use std::process::Stdio;

    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("big.py");
    let source: String = (0..5000)
        .map(|i| format!("from os.path import join{i}\n"))
        .collect();
    std::fs::write(&file, source).unwrap();

    let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin("konform"))
        .args(["check", "--no-cache", "--output-format", "json"])
        .arg(&file)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let mut first = [0u8; 16];
    stdout.read_exact(&mut first).unwrap();
    drop(stdout);
    let out = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains("panicked"), "{stderr}");
    assert_ne!(out.status.code(), Some(101), "{stderr}");
}

/// `FORCE_COLOR` colours piped output; `NO_COLOR` beats it, including the
/// one-off `fixed` line that used to be coloured unconditionally.
#[test]
fn color_environment_variables_are_honored() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("mod.py");
    let run = |vars: &[(&str, &str)], fix: bool| {
        std::fs::write(&file, "from os.path import join\nprint(join('a'))\n").unwrap();
        let mut cmd = Command::cargo_bin("konform").unwrap();
        cmd.env_remove("NO_COLOR")
            .env_remove("FORCE_COLOR")
            .env_remove("CLICOLOR_FORCE")
            .env_remove("CLICOLOR")
            .env_remove("KONFORM_COLOR")
            .args(["check", "--no-cache"]);
        if fix {
            cmd.arg("--fix");
        }
        for (k, v) in vars {
            cmd.env(k, v);
        }
        let out = cmd.arg(&file).output().unwrap();
        String::from_utf8(out.stderr).unwrap()
    };
    assert!(!run(&[], false).contains('\u{1b}'));
    assert!(run(&[("FORCE_COLOR", "1")], false).contains('\u{1b}'));
    assert!(run(&[("CLICOLOR_FORCE", "1")], false).contains('\u{1b}'));
    assert!(!run(&[("FORCE_COLOR", "1"), ("NO_COLOR", "1")], false).contains('\u{1b}'));
    let fixed = run(&[], true);
    assert!(fixed.contains("fixed"), "{fixed}");
    assert!(!fixed.contains('\u{1b}'), "{fixed:?}");
}

/// A typo in a rule selector used to be accepted without a word.
#[test]
fn unknown_rule_selectors_are_warned_about() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("mod.py");
    std::fs::write(&file, "import os\n").unwrap();
    std::fs::write(
        dir.path().join("pyproject.toml"),
        "[tool.konform.lint]\nignore = [\"XYZ9\"]\n",
    )
    .unwrap();
    let mut cmd = Command::cargo_bin("konform").unwrap();
    cmd.args(["check", "--no-cache", "--select", "KIS,FOO123"])
        .arg(&file)
        .assert()
        .success()
        .stderr(contains("unknown rule selector `FOO123` in `lint.select`"))
        .stderr(contains("unknown rule selector `XYZ9` in `lint.ignore`"))
        .stderr(contains("`KIS`").not());
}

/// A user-defined rule that no selector covers never runs; `-v` says so,
/// and `rule --list` marks it.
#[test]
fn unselected_user_rules_are_noted_in_verbose_mode() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("t.py");
    std::fs::write(&file, "import os\nos.environ\n").unwrap();
    std::fs::write(
        dir.path().join("pyproject.toml"),
        "[tool.konform.lint]\nselect = [\"KIS001\", \"KPT\"]\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("konform_rules.toml"),
        "[[patterns]]\nid = \"CTFW001\"\nmessage = \"os.environ found.\"\npattern = 'os\\.environ'\n",
    )
    .unwrap();
    let note = "CTFW001 (konform_rules.toml) is defined but not selected, so it never runs.";
    let run = |args: &[&str]| {
        Command::cargo_bin("konform")
            .unwrap()
            .current_dir(dir.path())
            .args(args)
            .assert()
    };
    run(&["check", "--no-cache", "-v", "t.py"])
        .success()
        .stderr(contains(note))
        .stderr(contains(
            "select = [\"KIS001\", \"KPT\"] has no entry that is a prefix of CTFW001.",
        ));
    run(&["check", "--no-cache", "t.py"])
        .success()
        .stderr(contains(note).not());
    run(&[
        "check",
        "--no-cache",
        "-v",
        "--extend-select",
        "CTFW",
        "t.py",
    ])
    .stderr(contains(note).not());
    run(&["rule", "--list"])
        .success()
        .stdout(contains("os.environ found.  (not selected)"));
}

/// A directory whose only violation is a KIS001 warning, with `extra` added
/// to its `konform.toml`.
fn warning_dir(extra: &str) -> tempfile::TempDir {
    let dir = violating_dir();
    std::fs::write(
        dir.path().join("konform.toml"),
        format!("{extra}\n[lint.module-only-imports]\nlevel = \"warning\"\n"),
    )
    .unwrap();
    dir
}

/// `lint.level` in the config sets the exit threshold; `--level` overrides it.
#[test]
fn lint_level_from_the_config_sets_the_exit_threshold() {
    let run = |dir: &tempfile::TempDir, args: &[&str]| {
        Command::cargo_bin("konform")
            .unwrap()
            .current_dir(dir.path())
            .args(["check", "--no-cache", "app.py"])
            .args(args)
            .assert()
    };
    run(&warning_dir(""), &[]).code(0);
    let strict = warning_dir("[lint]\nlevel = \"warning\"\n");
    run(&strict, &[]).code(1);
    run(&strict, &["--level", "error"]).code(0);
}

/// Like [`warning_dir`], with a second warning in `lib.py`.
fn mixed_dir(extra: &str) -> tempfile::TempDir {
    let dir = warning_dir(extra);
    std::fs::write(dir.path().join("lib.py"), "from os.path import join\n").unwrap();
    dir
}

fn check_in(dir: &tempfile::TempDir, args: &[&str]) -> assert_cmd::assert::Assert {
    Command::cargo_bin("konform")
        .unwrap()
        .current_dir(dir.path())
        .args(["check", "--no-cache"])
        .args(args)
        .assert()
}

/// `--show-level error` hides warnings in every format, says so in the
/// human-readable ones, and leaves the exit code alone.
#[test]
fn show_level_hides_warnings_without_changing_the_exit_code() {
    let dir = warning_dir("[lint]\nlevel = \"warning\"\n");
    for format in ["full", "concise"] {
        check_in(
            &dir,
            &["--show-level", "error", "--output-format", format, "app.py"],
        )
        .code(1)
        .stderr(contains("app.py:1").not())
        .stderr(contains("1 warning hidden by output settings."));
    }
    for format in ["json", "github"] {
        check_in(
            &dir,
            &["--show-level", "error", "--output-format", format, "app.py"],
        )
        .code(1)
        .stdout(contains("app.py").not());
    }
    // Without the filter the warning is shown.
    check_in(&dir, &["--output-format", "github", "app.py"])
        .code(1)
        .stdout(contains("::warning file=app.py"));
}

/// `[output]` in the config filters too, and `--show-level` overrides it.
#[test]
fn output_table_in_the_config_filters_and_the_cli_overrides_it() {
    let dir = mixed_dir("[output]\nshow-level = \"error\"\n");
    check_in(&dir, &["--output-format", "concise", "app.py"])
        .code(0)
        .stderr(contains("1 warning hidden by output settings."));
    check_in(
        &dir,
        &[
            "--output-format",
            "concise",
            "--show-level",
            "warning",
            "app.py",
        ],
    )
    .code(0)
    .stderr(contains("app.py:1:1: warning[KIS001]"));
}

/// `output.zuul.path` is relative to the config file; `--output-path` wins.
#[test]
fn zuul_path_comes_from_the_config_unless_given_on_the_cli() {
    let dir = mixed_dir(
        "[output]\nformat = \"zuul\"\n[output.zuul]\npath = \"ci/zuul.yaml\"\nwarnings = \"summary\"\n",
    );
    check_in(&dir, &["app.py", "lib.py"]).code(0);
    let yaml = std::fs::read_to_string(dir.path().join("ci/zuul.yaml")).unwrap();
    assert!(
        yaml.contains("konform: 2 violations in 2 unchanged files."),
        "{yaml}"
    );
    assert!(!dir.path().join("tmp/zuul/zuul_return.yaml").exists());

    check_in(&dir, &["--output-path", "other.yaml", "app.py"]).code(0);
    assert!(dir.path().join("other.yaml").is_file());
}

/// A typo in `[output]` stops the run instead of being ignored.
#[test]
fn unknown_output_settings_are_an_error() {
    let dir = warning_dir("[output]\nshow_level = \"error\"\n");
    check_in(&dir, &["app.py"])
        .code(2)
        .stderr(contains("unknown field `show_level`"));
}

/// A project whose `alib.models` package publishes its submodules and a
/// class through `__all__`.
fn reexport_project(app: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (path, body) in [
        ("pyproject.toml", "[tool.konform]\n"),
        ("alib/__init__.py", ""),
        (
            "alib/models/__init__.py",
            "from . import suba, subb\nfrom .suba import Foo\n__all__ = ['suba', 'subb', 'Foo']\n",
        ),
        ("alib/models/suba.py", "class Foo: ...\ndef run(): ...\n"),
        ("alib/models/subb.py", "def run(): ...\n"),
        ("app.py", app),
    ] {
        let path = dir.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }
    dir
}

/// KIS003 reports re-exported submodules with the import to use instead.
#[test]
fn kis003_reports_reexported_submodule_imports() {
    let dir = reexport_project("from alib.models import suba\n\nsuba.run()\n");
    Command::cargo_bin("konform")
        .unwrap()
        .current_dir(dir.path())
        .args(["check", "app.py"])
        .assert()
        .stderr(contains("warning[KIS003]"))
        .stderr(contains("`from alib import models`"));
}

/// KIS001 and KIS003 fixes together converge on one package import.
#[test]
fn kis001_and_kis003_fixes_converge_on_the_package_import() {
    let dir = reexport_project(
        "from alib.models import suba\nfrom alib.models import subb\nfrom alib.models.suba import Foo\n\n\
         suba.run()\nsubb.run()\nFoo()\n",
    );
    Command::cargo_bin("konform")
        .unwrap()
        .current_dir(dir.path())
        .args(["check", "--fix", "app.py"])
        .assert()
        .success();
    let after = std::fs::read_to_string(dir.path().join("app.py")).unwrap();
    assert_eq!(
        after,
        "from alib import models\n\nmodels.suba.run()\nmodels.subb.run()\nmodels.Foo()\n"
    );
}

/// `rule --explain KIS003` renders the new rule's documentation.
#[test]
fn kis003_has_rule_docs() {
    Command::cargo_bin("konform")
        .unwrap()
        .args(["rule", "--explain", "KIS003"])
        .assert()
        .success()
        .stdout(contains("prefer-package-imports"));
}

/// A Zuul report that can't be written fails the run with exit 2.
#[test]
fn unwritable_zuul_output_exits_2() {
    let dir = violating_dir();
    Command::cargo_bin("konform")
        .unwrap()
        .current_dir(dir.path())
        .args(["check", "--isolated", "--output-format", "zuul"])
        .args(["--output-path", ".", "app.py"])
        .assert()
        .code(2)
        .stderr(contains("failed to write Zuul output"));
}

// ---------------------------------------------------------------------------
// --changed-since / --diff-file
// ---------------------------------------------------------------------------

fn git_in(dir: &std::path::Path, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "init.defaultBranch=main",
        ])
        .args(args)
        .output()
        .ok()?;
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// A repo with `a.py` (violation on line 1) and `b.py` (violation on line 1),
/// committed on `main`. `None` when git is not installed.
fn git_repo() -> Option<tempfile::TempDir> {
    let dir = tempfile::tempdir().unwrap();
    git_in(dir.path(), &["init", "-q"])?;
    std::fs::write(dir.path().join("a.py"), "from os.path import join\nx = 1\n").unwrap();
    std::fs::write(dir.path().join("b.py"), "from os.path import join\n").unwrap();
    git_in(dir.path(), &["add", "."])?;
    git_in(dir.path(), &["commit", "-q", "-m", "init"])?;
    Some(dir)
}

/// `(file, line)` pairs of the JSON violations, sorted.
fn json_hits(assert: assert_cmd::assert::Assert) -> Vec<(String, u64)> {
    let out = assert.get_output().stdout.clone();
    let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
    let mut hits: Vec<(String, u64)> = v
        .as_array()
        .unwrap()
        .iter()
        .map(|x| {
            (
                x["filename"]
                    .as_str()
                    .unwrap()
                    .trim_start_matches("./")
                    .to_owned(),
                x["location"]["row"]
                    .as_u64()
                    .or(x["line"].as_u64())
                    .unwrap(),
            )
        })
        .collect();
    hits.sort();
    hits
}

#[test]
fn changed_since_reports_only_new_violations() {
    let Some(repo) = git_repo() else { return };
    let d = repo.path();
    std::fs::write(
        d.join("a.py"),
        "from os.path import join\nx = 1\nfrom os.path import exists\n",
    )
    .unwrap();
    let hits = json_hits(konform_in(
        d,
        &[
            "--changed-since",
            "HEAD",
            "--output-format",
            "json",
            "--exit-zero",
        ],
    ));
    assert_eq!(hits, vec![("a.py".to_owned(), 3)]);
}

/// A repo whose pyproject defines a `breakpoint` pattern, with `main.py`
/// committed and a `breakpoint()` added afterwards on line 6.
fn breakpoint_repo() -> Option<tempfile::TempDir> {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    git_in(d, &["init", "-q"])?;
    std::fs::write(
        d.join("pyproject.toml"),
        "[tool.konform]\n[[tool.konform.lint.user-defined-patterns.rules]]\n\
         id = \"KPT001\"\nmessage = \"no breakpoint\"\n\
         pattern = '\\bbreakpoint\\('\nlevel = \"error\"\n",
    )
    .unwrap();
    std::fs::write(
        d.join("main.py"),
        "from os import sep\nfrom os import path\n\n\nx = 1\n",
    )
    .unwrap();
    git_in(d, &["add", "."])?;
    git_in(d, &["commit", "-q", "-m", "init"])?;
    let mut src = std::fs::read_to_string(d.join("main.py")).unwrap();
    src.push_str("breakpoint()\n");
    std::fs::write(d.join("main.py"), src).unwrap();
    Some(dir)
}

/// `konform check` in `dir` without `--isolated`, so the project config loads.
fn konform_with_config(dir: &std::path::Path, args: &[&str]) -> assert_cmd::assert::Assert {
    Command::cargo_bin("konform")
        .unwrap()
        .current_dir(dir)
        .args(["check", "--no-cache"])
        .args(args)
        .assert()
}

#[test]
fn changed_since_without_paths_loads_the_project_config() {
    let Some(repo) = breakpoint_repo() else {
        return;
    };
    let out = konform_with_config(repo.path(), &["--changed-since", "HEAD"]).code(1);
    let stdout = String::from_utf8_lossy(&out.get_output().stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
    assert!(
        format!("{stdout}{stderr}").contains("KPT001"),
        "{stdout}\n{stderr}"
    );
}

#[test]
fn fix_with_a_scope_follows_lines_the_fix_moved() {
    let Some(repo) = breakpoint_repo() else {
        return;
    };
    // Fixing the two imports on unchanged lines 1-2 moves `breakpoint()`
    // from line 6 to line 5; it must still be reported.
    let hits = json_hits(konform_with_config(
        repo.path(),
        &[
            "--fix",
            "--changed-since",
            "HEAD",
            "--output-format",
            "json",
            "--exit-zero",
        ],
    ));
    assert_eq!(hits, vec![("main.py".to_owned(), 5)]);
}

#[test]
fn changed_since_spans_commits_and_untracked_and_hides_untouched_files() {
    let Some(repo) = git_repo() else { return };
    let d = repo.path();
    git_in(d, &["checkout", "-q", "-b", "feature"]);
    std::fs::write(
        d.join("a.py"),
        "from os.path import join\nfrom os import sep\n",
    )
    .unwrap();
    git_in(d, &["commit", "-qam", "one"]);
    std::fs::write(d.join("c.py"), "from os.path import join\n").unwrap();
    git_in(d, &["add", "c.py"]);
    git_in(d, &["commit", "-qm", "two"]);
    std::fs::write(d.join("d.py"), "from os.path import join\n").unwrap();
    let hits = json_hits(konform_in(
        d,
        &[
            "--changed-since",
            "main",
            "--output-format",
            "json",
            "--exit-zero",
        ],
    ));
    let files: Vec<&str> = hits.iter().map(|h| h.0.as_str()).collect();
    assert_eq!(files, vec!["a.py", "c.py", "d.py"]);
    assert_eq!(hits[0].1, 2);
    konform_in(d, &["--changed-since", "main", "--show-files"])
        .success()
        .stdout(contains("c.py"))
        .stdout(contains("b.py").not());
}

#[test]
fn changed_since_deletion_only_exits_zero() {
    let Some(repo) = git_repo() else { return };
    let d = repo.path();
    std::fs::write(d.join("a.py"), "from os.path import join\n").unwrap();
    konform_in(d, &["--changed-since", "HEAD"]).success();
}

#[test]
fn changed_since_rename_with_edit_reports_new_path() {
    let Some(repo) = git_repo() else { return };
    let d = repo.path();
    git_in(d, &["mv", "b.py", "renamed.py"]);
    std::fs::write(
        d.join("renamed.py"),
        "from os.path import join\nfrom os import sep\n",
    )
    .unwrap();
    let hits = json_hits(konform_in(
        d,
        &[
            "--changed-since",
            "HEAD",
            "--output-format",
            "json",
            "--exit-zero",
        ],
    ));
    assert_eq!(hits, vec![("renamed.py".to_owned(), 2)]);
}

#[test]
fn diff_file_and_stdin_give_same_output() {
    let Some(repo) = git_repo() else { return };
    let d = repo.path();
    std::fs::write(
        d.join("a.py"),
        "from os.path import join\nx = 1\nfrom os import sep\n",
    )
    .unwrap();
    let patch = git_in(d, &["diff", "--unified=3"]).unwrap();
    std::fs::write(d.join("change.patch"), &patch).unwrap();
    let args = |p: &'static str| ["--diff-file", p, "--output-format", "json", "--exit-zero"];
    let from_file = json_hits(konform_in(d, &args("change.patch")));
    let out = Command::cargo_bin("konform")
        .unwrap()
        .current_dir(d)
        .args(["check", "--isolated", "--no-cache"])
        .args(args("-"))
        .write_stdin(patch)
        .assert();
    let from_stdin = json_hits(out);
    assert_eq!(from_file, vec![("a.py".to_owned(), 3)]);
    assert_eq!(from_file, from_stdin);
}

#[test]
fn changed_since_bad_rev_exits_two_and_works_from_subdirectory() {
    let Some(repo) = git_repo() else { return };
    let d = repo.path();
    konform_in(d, &["--changed-since", "no-such-rev"]).code(2);
    std::fs::create_dir(d.join("sub")).unwrap();
    std::fs::write(d.join("sub/s.py"), "from os.path import join\n").unwrap();
    let hits = json_hits(konform_in(
        &d.join("sub"),
        &[
            "--changed-since",
            "HEAD",
            "--output-format",
            "json",
            "--exit-zero",
        ],
    ));
    assert_eq!(hits, vec![("s.py".to_owned(), 1)]);
}

#[test]
fn no_scope_flags_leaves_behaviour_unchanged() {
    let Some(repo) = git_repo() else { return };
    let hits = json_hits(konform_in(
        repo.path(),
        &[".", "--output-format", "json", "--exit-zero"],
    ));
    assert_eq!(hits.len(), 2);
}
