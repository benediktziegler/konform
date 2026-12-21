//! Command-line interface definitions.
//!
//! `konform <PATHS>` with no subcommand is silently rewritten to
//! `konform check <PATHS>` in `main::inject_default_subcommand` so that the
//! prototype invocation style still works.

use crate::output::OutputFormat;
use crate::theme::{self, ColorWhen};
use crate::types::Level;
use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;

fn parse_level(s: &str) -> Result<Level, String> {
    s.parse::<Level>()
}

/// A `--noqa-reason` must be a single line with something readable in it.
fn parse_reason(s: &str) -> Result<String, String> {
    let reason = s.trim();
    if reason.contains(['\n', '\r']) {
        return Err("the reason must be a single line".to_owned());
    }
    if !reason.chars().any(char::is_alphanumeric) {
        return Err("the reason must contain at least one letter or digit".to_owned());
    }
    Ok(reason.to_owned())
}

// ---------------------------------------------------------------------------
// Top-level Cli
// ---------------------------------------------------------------------------

#[derive(Parser, Debug)]
#[command(
    name = "konform",
    version,
    about = "Konform: A fast and extendable multi-rule Python linter.",
    styles = theme::clap_styles(),
    after_help = "For help with a specific command, see: `konform help <command>`.",
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,

    /// Control when coloured output is used.
    #[arg(
        long,
        global = true,
        value_enum,
        default_value = "auto",
        env = "KONFORM_COLOR",
        help_heading = "Global options"
    )]
    pub color: ColorWhen,

    /// Enable verbose logging.
    #[arg(
        short = 'v',
        long,
        global = true,
        default_value_t = false,
        help_heading = "Log levels"
    )]
    pub verbose: bool,

    /// Print violations only; suppress hints, summary, and progress output.
    #[arg(
        short = 'q',
        long,
        global = true,
        default_value_t = false,
        help_heading = "Log levels"
    )]
    pub quiet: bool,

    /// Suppress all output. Exits 1 on violations, 0 otherwise.
    #[arg(
        short = 's',
        long,
        global = true,
        default_value_t = false,
        help_heading = "Log levels"
    )]
    pub silent: bool,

    /// Ignore all configuration files; use built-in defaults.
    #[arg(
        long,
        global = true,
        default_value_t = false,
        help_heading = "Global options"
    )]
    pub isolated: bool,
}

// ---------------------------------------------------------------------------
// Subcommands
// ---------------------------------------------------------------------------

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Lint Python files for rule violations (default when no subcommand given).
    Check(Box<CheckArgs>),

    /// Start the Language Server (communicates over stdin/stdout).
    Server,

    /// List or explain rules.
    Rule(RuleArgs),

    /// Print the syntax tree as KST rules see it (kinds, names, resolved
    /// qualified names). Use it to write `match` conditions.
    Ast(AstArgs),

    /// Print konform's version.
    Version,

    /// Clear any caches in the current directory or directories.
    Clean(CleanArgs),

    /// Initialise konform in the current directory.
    Init(InitArgs),

    /// Move user-defined patterns from the legacy `konform_patterns.toml` /
    /// `.yaml` into the single rules file (`konform_rules.toml`, or the
    /// configured `rules-file`).
    Migrate(MigrateArgs),

    /// Print a shell completion script to stdout.
    ///
    /// Example: `konform completions zsh > ~/.zfunc/_konform`
    Completions(CompletionsArgs),

    /// Write the generated reference docs (rules, CLI, environment variables)
    /// into DIR. Used to build the docs site.
    #[command(hide = true)]
    GenerateDocs {
        /// The docs directory, e.g. `docs`.
        dir: PathBuf,
    },
}

// ---------------------------------------------------------------------------
// Shared args (flattened into check)
// ---------------------------------------------------------------------------

/// Arguments shared by subcommands that operate on source files.
#[derive(Args, Debug)]
pub struct CommonArgs {
    /// Files or directories to process. Use '.' for the current directory.
    #[arg(required_unless_present_any = ["changed_since", "diff_file"])]
    pub file_paths: Vec<PathBuf>,

    // ── Rule selection ────────────────────────────────────────────────────
    /// Enable only these rule codes or category prefixes (comma-separated).
    ///
    /// Overrides the `select` list in `[tool.konform.lint]`.
    /// Example: `--select KIS` enables all KIS* rules.
    #[arg(long, value_delimiter = ',', help_heading = "Rule selection")]
    pub select: Vec<String>,

    /// Disable these rule codes or category prefixes (comma-separated).
    ///
    /// Merged with the `ignore` list in `[tool.konform.lint]`.
    #[arg(long, value_delimiter = ',', help_heading = "Rule selection")]
    pub ignore: Vec<String>,

    /// Like `--select`, but adds codes on top of those already configured.
    ///
    /// Unlike `--select`, this does not override the configured list.
    /// Example: `--extend-select KPT` also runs all KPT* rules.
    #[arg(long, value_delimiter = ',', help_heading = "Rule selection")]
    pub extend_select: Vec<String>,

    /// Like `--ignore`, but adds codes on top of those already configured.
    #[arg(long, value_delimiter = ',', help_heading = "Rule selection")]
    pub extend_ignore: Vec<String>,

    // ── File selection ────────────────────────────────────────────────────
    /// Exclude files matching these glob patterns.
    ///
    /// Comma-separated. Replaces the `exclude` list in `[tool.konform]`.
    /// Example: `--exclude "tests/**,**/migrations/**"`
    #[arg(long, value_delimiter = ',', help_heading = "File selection")]
    pub exclude: Vec<String>,

    /// Like `--exclude`, but adds patterns on top of those already configured.
    #[arg(long, value_delimiter = ',', help_heading = "File selection")]
    pub extend_exclude: Vec<String>,

    /// Suppress specific rules for files matching a glob pattern.
    ///
    /// Format: `GLOB:CODE[,CODE,...]`.  The glob is matched against the file
    /// path relative to the project root.  Codes support the same prefix
    /// matching as `--ignore`.  Overrides the `per-file-ignores` table from
    /// the config file.
    ///
    /// Example: `--per-file-ignores "tests/**:KIS001,KPT"`
    #[arg(long, help_heading = "File selection")]
    pub per_file_ignores: Vec<String>,

    /// Like `--per-file-ignores`, but merges with the configured list instead
    /// of replacing it.
    #[arg(long, help_heading = "File selection")]
    pub extend_per_file_ignores: Vec<String>,

    // ── Global options ────────────────────────────────────────────────────
    /// Path to a custom config file (`pyproject.toml` or `konform.toml`).
    #[arg(long, help_heading = "Global options")]
    pub config: Option<PathBuf>,
}

// ---------------------------------------------------------------------------
// check
// ---------------------------------------------------------------------------

#[derive(Args, Debug)]
pub struct CheckArgs {
    #[command(flatten)]
    pub common: CommonArgs,

    // ── Options (default heading) ─────────────────────────────────────────
    /// Filename to use when reading from stdin (`-`).
    ///
    /// Sets the displayed path for violations and is used for config-path
    /// matching (e.g. `--exclude` glob patterns).  Ignored when `-` is not
    /// in FILE_PATHS.
    #[arg(long)]
    pub stdin_filename: Option<PathBuf>,

    /// Apply auto-fixes in-place, then report any remaining violations.
    #[arg(long, default_value_t = false)]
    pub fix: bool,

    /// Also apply fixes marked unsafe (may not preserve exact behavior).
    ///
    /// Ruff-style separation: some rules' fixes can't fully rule out
    /// changing program behavior in edge cases (e.g. KIS002), so they're
    /// excluded from plain `--fix` unless this flag is also passed.
    #[arg(long, default_value_t = false)]
    pub unsafe_fixes: bool,

    /// Print a unified diff of what `check --fix` would change to stdout.
    ///
    /// Exits 1 if any file would be modified, 0 if all files are already clean.
    #[arg(long, default_value_t = false)]
    pub diff: bool,

    /// Print the list of files konform would check, then exit 0.
    #[arg(long, default_value_t = false)]
    pub show_files: bool,

    /// Print the settings in effect (config file, `extend` chain, CLI
    /// overrides applied, enabled rules) as TOML, then exit 0.
    #[arg(long, default_value_t = false)]
    pub show_settings: bool,

    /// Output serialisation format for violations.
    ///
    /// `json` writes a JSON array to stdout; all other formats write to stderr.
    /// Defaults to `output.format` in the config file, else `full`.
    #[arg(long, value_enum)]
    pub output_format: Option<OutputFormat>,

    /// Show only violations at or above this severity.
    ///
    /// Overrides `show-level` in `[output]` and the format's own table. It
    /// changes only what is shown: the exit code still follows `--level`.
    #[arg(long, value_parser = parse_level)]
    pub show_level: Option<Level>,

    /// Show violation counts grouped by rule code after the summary.
    #[arg(long, default_value_t = false)]
    pub statistics: bool,

    /// Apply fixes but do not report or exit non-zero for remaining violations.
    ///
    /// Implies `--fix`.
    #[arg(long, default_value_t = false)]
    pub fix_only: bool,

    /// Exit with a non-zero status code if any files were modified by `--fix`.
    #[arg(long, default_value_t = false)]
    pub exit_non_zero_on_fix: bool,

    /// Ignore all `# noqa` suppression comments; report every violation.
    #[arg(long, default_value_t = false)]
    pub ignore_noqa: bool,

    /// Append `# noqa: CODE` to every line that has a violation, then exit 0.
    ///
    /// Codes are merged into an existing `# noqa: ...` list (sorted, no
    /// duplicates); a bare `# noqa` already suppresses everything and is
    /// left untouched.
    /// When `-` is used as a FILE_PATH, the annotated source is written to
    /// stdout instead of back to disk.
    #[arg(long, default_value_t = false)]
    pub add_noqa: bool,

    /// Reason to record with `--add-noqa`, as `# noqa: CODE  # TEXT`.
    ///
    /// Also fills in the reason of existing `# noqa` comments reported by
    /// KNQ001 (enable it with `--extend-select KNQ001`).
    #[arg(long, value_name = "TEXT", requires = "add_noqa", value_parser = parse_reason)]
    pub noqa_reason: Option<String>,

    /// Write output to this file instead of stderr.
    ///
    /// For `--output-format json` the JSON is written here; for other
    /// formats the text output is written here instead of stderr.
    #[arg(short = 'o', long)]
    pub output_file: Option<PathBuf>,

    // ── Miscellaneous ─────────────────────────────────────────────────────
    /// Minimum severity level that causes a non-zero exit.
    ///
    /// Defaults to `lint.level` in the config file, else `error`.
    #[arg(long, value_parser = parse_level, help_heading = "Miscellaneous")]
    pub level: Option<Level>,

    /// Override the exit severity for changed-file violations. Defaults to `--level`.
    #[arg(long, value_parser = parse_level, help_heading = "Miscellaneous")]
    pub changed_files_level: Option<Level>,

    /// Bypass the file-level result cache.
    #[arg(
        short = 'n',
        long,
        default_value_t = false,
        help_heading = "Miscellaneous"
    )]
    pub no_cache: bool,

    /// Override the cache directory for this run.
    #[arg(long, help_heading = "Miscellaneous")]
    pub cache_dir: Option<PathBuf>,

    /// Exit with status code 0 even when violations are found.
    ///
    /// Useful in pre-commit hooks and editor integrations.
    #[arg(
        short = 'e',
        long,
        default_value_t = false,
        help_heading = "Miscellaneous"
    )]
    pub exit_zero: bool,

    /// Re-run the check whenever a watched `.py` file changes.
    ///
    /// Watches every path given in FILE_PATHS recursively.  Press Ctrl-C to
    /// stop.  The initial check pass runs immediately before the watch loop
    /// starts.
    #[arg(
        short = 'w',
        long,
        default_value_t = false,
        help_heading = "Miscellaneous"
    )]
    pub watch: bool,

    /// Path of the Zuul `zuul_return.yaml` written by `--output-format zuul`.
    ///
    /// Existing content is preserved; only `data.zuul.file_comments` and
    /// `data.zuul.warnings` are replaced. Violations in changed files become
    /// file comments, all others warnings. Ignored for other output formats.
    /// Defaults to `output.zuul.path` in the config file, else
    /// `tmp/zuul/zuul_return.yaml`.
    #[arg(long, help_heading = "Miscellaneous")]
    pub output_path: Option<PathBuf>,

    /// Report only violations on lines changed since REV.
    ///
    /// Compares the working tree (committed, staged, unstaged and untracked
    /// changes) against the merge base of REV and HEAD. Files the change does
    /// not touch are not linted. FILE_PATHS defaults to `.`. With `--fix`,
    /// fixes still apply to whole files, but only those in the change.
    #[arg(
        long,
        value_name = "REV",
        conflicts_with_all = ["diff_file", "watch"],
        help_heading = "File selection"
    )]
    pub changed_since: Option<String>,

    /// Report only violations on lines added or modified by this unified diff.
    ///
    /// Reads PATCH, or stdin for `-`. Paths in the diff are resolved against
    /// the git top-level directory (else the current directory). FILE_PATHS
    /// defaults to `.`. With `--fix`, fixes still apply to whole files, but
    /// only those in the diff.
    #[arg(
        long,
        value_name = "PATCH",
        conflicts_with = "watch",
        help_heading = "File selection"
    )]
    pub diff_file: Option<PathBuf>,
}

// ---------------------------------------------------------------------------
// rule
// clean
// ---------------------------------------------------------------------------

/// Arguments for the `completions` subcommand.
#[derive(Args, Debug)]
pub struct CompletionsArgs {
    /// Shell to generate the completion script for.
    pub shell: clap_complete::Shell,
}

/// Arguments for the `clean` subcommand.
#[derive(Args, Debug)]
pub struct CleanArgs {
    /// Path to a custom config file (used to discover `cache_dir`).
    #[arg(long, help_heading = "Global options")]
    pub config: Option<PathBuf>,
}

// ---------------------------------------------------------------------------
// init
// ---------------------------------------------------------------------------

/// Arguments for the `migrate` subcommand.
#[derive(Args, Debug)]
pub struct MigrateArgs {
    /// Project directory (where the config file lives). Defaults to the
    /// current working directory.
    #[arg(default_value = ".")]
    pub path: PathBuf,

    /// Show what would change without writing any files.
    #[arg(long, default_value_t = false)]
    pub diff: bool,
}

/// Arguments for the `init` subcommand.
#[derive(Args, Debug)]
pub struct InitArgs {
    /// Directory to initialise. Defaults to the current working directory.
    #[arg(default_value = ".")]
    pub path: PathBuf,

    /// Overwrite an existing configuration (creates `konform.toml`
    /// even when `pyproject.toml` or `konform.toml` already exists).
    #[arg(long, default_value_t = false)]
    pub force: bool,

    /// Skip creating `konform_rules.toml`.
    #[arg(long = "no-patterns", default_value_t = false)]
    pub no_patterns: bool,

    /// Show what would be created or changed without writing any files.
    #[arg(long, default_value_t = false)]
    pub diff: bool,
}

// ---------------------------------------------------------------------------
// rule
// ---------------------------------------------------------------------------

#[derive(Args, Debug)]
pub struct AstArgs {
    /// Python file to print the tree of.
    pub file: std::path::PathBuf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum RuleFormat {
    Text,
    Json,
    Markdown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum SchemaKind {
    /// The structural rules file (konform_rules.toml).
    Rules,
    /// The rule catalog JSON.
    Catalog,
}

#[derive(Args, Debug)]
pub struct RuleArgs {
    /// List all available rules and exit.
    #[arg(long, default_value_t = false)]
    pub list: bool,

    /// Print full documentation for a rule code and exit.
    ///
    /// Example: `konform rule --explain KIS001`
    #[arg(long)]
    pub explain: Option<String>,

    /// Print a JSON Schema and exit: `rules` (default) is the structural
    /// rules file, `catalog` is the output of `--list --format json`.
    ///
    /// Save it and point your editor at it for completion, e.g. with taplo:
    /// `#:schema ./konform-rules.schema.json` at the top of konform_rules.toml.
    #[arg(long, value_enum, num_args = 0..=1, default_missing_value = "rules")]
    pub schema: Option<SchemaKind>,

    /// Output format of `--list` and `--explain`. `json` is the machine-readable
    /// rule catalog; `markdown` a generated rules page. Ignored by `--test`.
    #[arg(long, value_enum, default_value = "text")]
    pub format: RuleFormat,

    /// Only list rules whose code starts with one of these prefixes
    /// (comma-separated), e.g. `--select KIS,KST001`.
    #[arg(long, value_delimiter = ',')]
    pub select: Vec<String>,

    /// Run the `test.valid` / `test.invalid` snippets embedded in user rules
    /// (KST rules and KPT patterns).
    ///
    /// Exits 1 if any snippet fails, 2 if a rule definition is invalid.
    #[arg(long, default_value_t = false)]
    pub test: bool,

    /// Only consider user rules carrying any of these tags (comma-separated).
    ///
    /// Applies to --list and --test; built-in rules have no tags, so they are
    /// left out. Tags are case-sensitive.
    #[arg(long, value_delimiter = ',')]
    pub tags: Vec<String>,
}
