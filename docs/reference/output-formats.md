# Output formats

Select with `--output-format` (or [`output.format`](settings.md#format)); redirect with
`-o/--output-file`.

| Format    | Destination | Description                                                         |
| --------- | ----------- | ------------------------------------------------------------------- |
| `full`    | stderr      | Ruff-style output with arrows and help lines (default)              |
| `concise` | stderr      | One line per violation: `file:line:col: level[RULE] message`; `[*]` marks fixable |
| `json`    | stdout      | JSON array, machine-readable                                        |
| `github`  | stdout      | GitHub Actions workflow-command annotations                         |
| `gitlab`  | stdout      | GitLab Code Quality JSON report                                     |
| `sarif`   | stdout      | SARIF 2.1.0 JSON                                                    |
| `junit`   | stdout      | JUnit XML report                                                    |
| `zuul`    | file        | Zuul `zuul_return.yaml`, written to `--output-path`                 |

## Hiding warnings

`--show-level error`, or [`[tool.konform.output]`](settings.md#output-toolkonformoutput)
in the config, hides warnings in any format; `hide` hides rules by code or prefix. A
format's own table overrides these for that format only. Only the display changes:
the exit code still follows `--level`.

```toml
[tool.konform.output.zuul]
show-level = "error"    # only errors in the Zuul report
```

## GitHub Actions

```yaml
- uses: actions/checkout@v7
- uses: benediktziegler/konform@v0.4.0
```

The action installs konform with `uv` and runs `konform check --output-format github .`.
Inputs: `version` (konform version, default latest), `args` (arguments for `konform check`)
and `working-directory`. Without the action:

```yaml
- run: pip install konform
- run: konform check --output-format github .
```

## Zuul

`--output-format zuul` writes a Zuul `zuul_return.yaml` to `--output-path` (else
[`output.zuul.path`](settings.md#path), else `tmp/zuul/zuul_return.yaml`; directories
are created) and prints nothing else. Nothing is written for the other formats.

Existing content of the file is preserved; only `data.zuul.file_comments` and
`data.zuul.warnings` are replaced. Violations in files changed in the current git
change (staged/unstaged changes, or the last commit) become file comments; all others
become warnings. With `--changed-since` or `--diff-file`, that scope replaces git
change detection: every reported violation is on a changed line and becomes a file
comment. The `help` text of a violation is appended to its message.

[`[tool.konform.output.zuul]`](settings.md#zuul-toolkonformoutputzuul) changes the
report: turn off the file comments, count the warnings in one line or leave them out,
cap how many are listed, or drop the help text.

```toml
[tool.konform.output.zuul]
show-level = "error"    # only errors
warnings = "summary"    # "konform: 37 violations in 12 unchanged files."
```

```console
$ konform check --output-format zuul --output-path zuul_return.yaml .
```

With `--output-file`, the violations are additionally written to that file as JSON.

## Exit codes

| Code | Meaning                                                                   |
| ---- | ------------------------------------------------------------------------- |
| 0    | No violations at or above `--level`, or `--exit-zero`/`--fix-only` given  |
| 1    | Violations found (`--silent` also exits 1 on violations)                  |
