use bqvalid::ast::Ast;
use bqvalid::config::{self, Config};
use bqvalid::diagnostic::Diagnostic;
use bqvalid::fix::{apply_fixes_counted, unified_diff};
use bqvalid::output::{self, FileResult, OutputFormat};
use bqvalid::rules::{known_rule_ids, run_rules_ignoring};
use clap::Parser;
use clap_verbosity_flag::Verbosity;
use googlesql::Module;
use log::debug;
use rayon::prelude::*;
use std::collections::HashSet;
use std::fs;
use std::io::{self, Read, Stdin, Write};
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;
use walkdir::{DirEntry, WalkDir};

fn get_version() -> &'static str {
    option_env!("CARGO_PKG_VERSION")
        .filter(|&v| v != "0.0.0")
        .or(option_env!("BUILD_VERSION"))
        .unwrap_or("unknown")
}

#[derive(Debug, Parser)]
#[clap(
    name = env!("CARGO_PKG_NAME"),
    author = env!("CARGO_PKG_AUTHORS"),
    about = env!("CARGO_PKG_DESCRIPTION"),
    version = get_version(),
)]
struct Args {
    files: Vec<String>,

    /// Output format for diagnostics.
    #[clap(long, value_enum, default_value_t = OutputFormat::Plain)]
    format: OutputFormat,

    /// Rule id to ignore (suppress its diagnostics). Accepts a comma-separated
    /// list and is repeatable. When given, overrides the `ignore` list from the
    /// config file.
    #[clap(long, value_name = "RULE_ID", value_delimiter = ',')]
    ignore: Vec<String>,

    /// Path to a TOML config file. Defaults to `bqvalid.toml` in the current
    /// directory when present.
    #[clap(long, value_name = "PATH")]
    config: Option<PathBuf>,

    /// Apply automatic fixes. Files are rewritten in place; with stdin the
    /// fixed SQL is written to stdout and diagnostics go to stderr. Only
    /// supported with the plain output format.
    #[clap(long)]
    fix: bool,

    /// Print the changes autofix would make as a unified diff instead of
    /// writing them. Implies fix computation; never modifies files.
    #[clap(long)]
    diff: bool,

    #[clap(flatten)]
    verbose: Verbosity,
}

/// What to do with the fixes computed for each input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FixMode {
    /// Rewrite files (or print the fixed SQL for stdin).
    Write,
    /// Only print a unified diff.
    Diff,
}

impl Args {
    /// The requested fix mode. `--diff` wins over `--fix` so it can never write.
    const fn fix_mode(&self) -> Option<FixMode> {
        if self.diff {
            Some(FixMode::Diff)
        } else if self.fix {
            Some(FixMode::Write)
        } else {
            None
        }
    }

    /// Reject flag combinations that cannot work together.
    fn validate(&self) -> Result<(), String> {
        if self.fix_mode().is_some() && self.format != OutputFormat::Plain {
            return Err("--fix/--diff cannot be combined with --format json/sarif".to_string());
        }
        // A patch for stdin has no real path, so `git apply` / `patch` could not
        // use it; fail loudly instead of printing something unusable.
        if self.fix_mode() == Some(FixMode::Diff) && self.files.is_empty() {
            return Err("--diff needs file arguments; it cannot be applied to stdin".to_string());
        }
        Ok(())
    }
}

/// One input's analysis: the diagnostics of the text as given, and the fixed
/// SQL when any fix was applied.
struct Analysis {
    diagnostics: Vec<Diagnostic>,
    fixed: Option<Fixed>,
    skipped: Option<SkipReason>,
    /// The error that stopped parsing the text as given, if any.
    parse_error: Option<String>,
}

/// Why fixes were found but not applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SkipReason {
    /// The input already has a syntax error.
    InvalidInput,
    /// Applying the fixes would produce SQL that does not parse.
    InvalidOutput,
}

impl SkipReason {
    const fn explanation(self) -> &'static str {
        match self {
            Self::InvalidInput => "the file has a syntax error",
            Self::InvalidOutput => "the result would not parse cleanly",
        }
    }
}

struct Fixed {
    sql: String,
    count: usize,
    /// Diagnostics of the fixed text (positions refer to it). Only filled for
    /// `--fix`, and only reported once the fixed text has actually been written.
    remaining: Vec<Diagnostic>,
}

fn main() -> ExitCode {
    let stdin = io::stdin();
    let args = Args::parse();
    env_logger::Builder::new()
        .filter_level(args.verbose.log_level_filter())
        .init();
    debug!("verbose mode");

    if let Err(e) = args.validate() {
        eprintln!("Error: {}", e);
        return ExitCode::FAILURE;
    }
    let fix_mode = args.fix_mode();

    let ignore = match resolve_ignore(args.config, args.ignore) {
        Ok(ignore) => ignore,
        Err(e) => {
            eprintln!("Error: {}", e);
            return ExitCode::FAILURE;
        }
    };

    // Both inputs converge on `Vec<FileResult>`; `show_paths` only distinguishes
    // the two in the plain format (files prefix the path, stdin does not).
    let (mut processed, show_paths) = if args.files.is_empty() {
        match analyse_stdin(&stdin, &ignore, fix_mode) {
            Some(processed) => (processed, false),
            None => return ExitCode::FAILURE,
        }
    } else {
        let (targets, walk_errors) = collect_targets(args.files);
        let mut processed = analyse_paths(targets, &ignore, fix_mode);
        processed.extend(walk_errors.into_iter().map(Processed::unfixed));
        processed.sort_by(|a, b| a.result.path.cmp(&b.result.path));
        (processed, true)
    };

    let mut err = io::stderr().lock();
    // Emitted here, in path order, rather than from the worker threads, so the
    // stderr order does not depend on scheduling.
    // A failing stderr must not stop the stdout write below, which may carry the
    // only copy of the fixed SQL.
    let mut write_failed = processed
        .iter()
        .flat_map(|p| &p.notes)
        .any(|note| writeln!(err, "{}", note).is_err());
    if let Some(mode) = fix_mode {
        match apply_outcomes(
            &mut processed,
            mode,
            show_paths,
            &mut io::stdout().lock(),
            &mut err,
        ) {
            Ok(failed) => write_failed = failed,
            Err(e) => {
                eprintln!("Error writing output: {}", e);
                write_failed = true;
            }
        }
    }
    let results: Vec<FileResult> = processed.into_iter().map(|p| p.result).collect();

    // In fix mode stdout carries fixed SQL or a patch, so lint diagnostics move
    // to stderr to keep that stream machine-consumable (`| patch`, `| git apply`).
    let mut sink: Box<dyn Write> = if fix_mode.is_some() {
        Box::new(io::stderr())
    } else {
        Box::new(io::stdout().lock())
    };
    let emitted = output::emit(
        &results,
        args.format,
        get_version(),
        show_paths,
        &mut sink,
        &mut err,
    );
    match emitted {
        Ok(has_problem) if has_problem || write_failed => ExitCode::FAILURE,
        Ok(_) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Error writing output: {}", e);
            ExitCode::FAILURE
        }
    }
}

/// A file's lint result together with the fixed SQL, if any fix was applied.
struct Processed {
    result: FileResult,
    /// The original text; only kept when fixing (empty otherwise) for diffs and
    /// for echoing stdin back unchanged when nothing needed fixing.
    source: String,
    fixed: Option<Fixed>,
    /// Per-file stderr messages (parse error, skipped autofix) in emission
    /// order, collected so they can be printed after the results are sorted.
    notes: Vec<String>,
    /// What acting on the fix produced, once it has been acted on. File
    /// workers settle their own file so the source and fixed text are freed
    /// right away; stdin is settled by `apply_outcomes`.
    settled: Option<Settled>,
}

/// The output of acting on one file's fix: the stdout and stderr text to emit
/// (kept per file so the sorted, sequential pass can still print it in path
/// order) and whether the write failed.
struct Settled {
    stdout: String,
    stderr: String,
    write_failed: bool,
}

impl Processed {
    /// A result with no fix, for inputs that were not (or could not be) analysed.
    const fn unfixed(result: FileResult) -> Self {
        Self {
            result,
            source: String::new(),
            fixed: None,
            notes: Vec::new(),
            settled: None,
        }
    }
}

/// Act on the computed fixes: write files / print fixed stdin SQL (`Write`) or
/// print unified diffs (`Diff`). Returns `true` when a file could not be
/// written.
///
/// A file's reported diagnostics become those of its fixed text only once that
/// text is out (written, or printed for stdin); when the write fails the file
/// still holds the original problems, so those stay reported.
fn apply_outcomes<O: Write, E: Write>(
    processed: &mut [Processed],
    mode: FixMode,
    is_files: bool,
    out: &mut O,
    err: &mut E,
) -> io::Result<bool> {
    let mut write_failed = false;
    let cwd = std::env::current_dir()?;
    for p in processed {
        let settled = p
            .settled
            .take()
            .unwrap_or_else(|| settle(p, mode, is_files, &cwd));
        write!(out, "{}", settled.stdout)?;
        write!(err, "{}", settled.stderr)?;
        write_failed |= settled.write_failed;
    }
    Ok(write_failed)
}

/// Act on one file's fix (write it, or format its diff) and release the source
/// and fixed text. Safe to run on a worker thread; the caller emits the result.
fn settle(p: &mut Processed, mode: FixMode, is_files: bool, cwd: &Path) -> Settled {
    let source = std::mem::take(&mut p.source);
    let fixed = p.fixed.take();
    let mut settled = Settled {
        stdout: String::new(),
        stderr: String::new(),
        write_failed: false,
    };
    let path = p.result.path.display().to_string();
    let Some(mut fixed) = fixed else {
        if mode == FixMode::Write && !is_files {
            settled.stdout = source;
        }
        return settled;
    };
    match (mode, is_files) {
        (FixMode::Diff, _) => {
            let patch_path = patch_path(&p.result.path, cwd);
            settled.stdout = unified_diff(&patch_path, &source, &fixed.sql);
        }
        (FixMode::Write, false) => {
            settled.stdout = fixed.sql;
            p.result.diagnostics = std::mem::take(&mut fixed.remaining);
        }
        (FixMode::Write, true) => match write_fixed(&p.result.path, &source, &fixed.sql) {
            Ok(Written::Done) => {
                settled.stderr = format!("{}: fixed {} issue(s)\n", path, fixed.count);
                p.result.diagnostics = std::mem::take(&mut fixed.remaining);
            }
            Ok(Written::Changed) => {
                settled.stderr = format!(
                    "{}: Warning: file changed since it was read; skipping autofix\n",
                    path
                );
            }
            Err(e) => {
                settled.stderr = format!("{}: Error writing file: {}\n", path, e);
                settled.write_failed = true;
            }
        },
    }
    settled
}

/// The path to put in a patch header: relative to `cwd`, without `./` segments
/// and with `/` separators, so `git apply` / `patch -p1` accept it however the
/// file was named on the command line. A path outside `cwd` keeps its own
/// components (minus the root), since no relative form exists.
fn patch_path(path: &Path, cwd: &Path) -> String {
    let resolved = if path.is_absolute() {
        let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let cwd = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
        canonical
            .strip_prefix(&cwd)
            .unwrap_or(&canonical)
            .to_path_buf()
    } else {
        path.to_path_buf()
    };
    resolved
        .components()
        .filter_map(|c| match c {
            Component::Normal(part) => Some(part.to_string_lossy()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

enum Written {
    Done,
    /// The file no longer holds the text that was analysed, so it was left alone.
    Changed,
}

/// Replace `path` with `fixed` atomically: write a temporary file in the same
/// directory and rename it over the target, so an interrupted run cannot leave a
/// truncated file. `original` is the text the fix was computed from; if the file
/// has changed since, nothing is written (a small window remains between this
/// check and the rename).
///
/// The target is resolved through symlinks so a link stays a link, and the
/// original file's permissions carry over to the replacement. Read-only files
/// are refused, as a rename would otherwise bypass the file's own permissions.
fn write_fixed(path: &Path, original: &str, fixed: &str) -> io::Result<Written> {
    let target = fs::canonicalize(path)?;
    let permissions = fs::metadata(&target)?.permissions();
    if permissions.readonly() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "file is read-only",
        ));
    }
    if fs::read_to_string(&target)? != original {
        return Ok(Written::Changed);
    }
    let dir = target.parent().unwrap_or_else(|| Path::new("."));
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    temp.write_all(fixed.as_bytes())?;
    temp.as_file().set_permissions(permissions)?;
    temp.as_file().sync_all()?;
    temp.persist(&target).map_err(|e| e.error)?;
    Ok(Written::Done)
}

/// Read SQL from stdin and analyse it as a single `<stdin>` result. Returns
/// `None` (after logging to stderr) when the input cannot be read or the parser
/// module fails to load, so the caller can exit with a failure code.
fn analyse_stdin(
    stdin: &Stdin,
    ignore: &HashSet<String>,
    mode: Option<FixMode>,
) -> Option<Vec<Processed>> {
    let mut sql = String::new();
    let read_result = stdin.lock().read_to_string(&mut sql);
    if let Err(e) = read_result {
        eprintln!("Error reading stdin: {}", e);
        return None;
    }
    let mut module = new_module()?;
    Some(vec![process_sql(
        &mut module,
        PathBuf::from("<stdin>"),
        sql,
        ignore,
        mode,
    )])
}

/// Analyse `sql` and, when `fix` is set, compute its autofix.
fn process_sql(
    module: &mut Module,
    path: PathBuf,
    sql: String,
    ignore: &HashSet<String>,
    mode: Option<FixMode>,
) -> Processed {
    let fix = mode.is_some();
    let Analysis {
        diagnostics,
        fixed,
        skipped,
        parse_error,
    } = analyse_and_fix(module, &sql, ignore, mode);
    let mut notes = Vec::new();
    if let Some(error) = &parse_error {
        notes.push(format!(
            "{}: Error parsing SQL input: {}",
            path.display(),
            error
        ));
    }
    if let Some(reason) = skipped {
        notes.push(format!(
            "{}: skipping autofix because {}",
            path.display(),
            reason.explanation()
        ));
    }
    Processed {
        result: FileResult {
            path,
            diagnostics,
            read_error: None,
            parse_error,
        },
        source: if fix { sql } else { String::new() },
        fixed,
        notes,
        settled: None,
    }
}

/// Expand the CLI file arguments into the set of `.sql` files to analyse,
/// walking directories recursively. A walk error (a nonexistent path, an
/// unreadable directory) does not stop the walk; it is returned as a
/// `FileResult` with `read_error` set so it fails the run and reaches the
/// machine-readable formats. A file reached more than once (`a.sql a.sql`, or a
/// directory plus a file inside it) is kept once, at its first occurrence:
/// analysing it twice would make `--fix` race with itself and `--diff` print the
/// patch twice.
fn collect_targets(files: Vec<String>) -> (Vec<PathBuf>, Vec<FileResult>) {
    let mut seen = HashSet::new();
    let mut walk_errors = Vec::new();
    let mut targets = Vec::new();
    for file in files {
        for entry in WalkDir::new(&file) {
            match entry {
                Ok(entry) if is_sql(&entry) => {
                    let path = entry.into_path();
                    if seen.insert(fs::canonicalize(&path).unwrap_or_else(|_| path.clone())) {
                        targets.push(path);
                    }
                }
                Ok(_) => {}
                Err(err) => walk_errors.push(FileResult {
                    path: err
                        .path()
                        .map_or_else(|| PathBuf::from(&file), Path::to_path_buf),
                    diagnostics: Vec::new(),
                    read_error: Some(
                        err.io_error()
                            .map_or_else(|| err.to_string(), ToString::to_string),
                    ),
                    parse_error: None,
                }),
            }
        }
    }
    (targets, walk_errors)
}

fn is_sql(entry: &DirEntry) -> bool {
    entry
        .path()
        .extension()
        .map(|s| s == "sql")
        .unwrap_or(false)
}

/// Build a googlesql (ZetaSQL) parser module. Returns `None` if the module fails
/// to initialize (logged to stderr).
///
/// The parser uses googlesql's native-ffi backend; see [`bqvalid::build_module`].
fn new_module() -> Option<Module> {
    match bqvalid::build_module() {
        Ok(module) => Some(module),
        Err(e) => {
            eprintln!("Error initializing googlesql parser: {}", e);
            None
        }
    }
}

/// Analyse many files in parallel. Each worker thread builds its parser module
/// once (via `map_init`) and reuses it across the files it handles, so the
/// module is initialized per thread rather than per file. A `None` module means
/// initialization failed and was already reported; that thread's files then
/// yield no diagnostics. Results are sorted by path so the output is stable
/// regardless of scheduling.
///
/// The `Module` is large, so it is boxed to keep the per-item closure state
/// small.
fn analyse_paths(
    paths: Vec<PathBuf>,
    ignore: &HashSet<String>,
    mode: Option<FixMode>,
) -> Vec<Processed> {
    // A missing cwd is left for `apply_outcomes`, which reports it; settling is
    // then deferred to its sequential pass.
    let cwd = mode.and_then(|_| std::env::current_dir().ok());
    let mut processed: Vec<Processed> = paths
        .par_iter()
        .map_init(
            || new_module().map(Box::new),
            |module, path| match (fs::read_to_string(path), module.as_mut()) {
                (Ok(sql), Some(module)) => {
                    let mut p = process_sql(module.as_mut(), path.clone(), sql, ignore, mode);
                    // Settling here parallelises the writes and frees the
                    // texts per file instead of once every file is analysed.
                    if let (Some(mode), Some(cwd)) = (mode, &cwd) {
                        p.settled = Some(settle(&mut p, mode, true, cwd));
                    }
                    p
                }
                (Ok(_), None) => Processed::unfixed(FileResult {
                    path: path.clone(),
                    diagnostics: Vec::new(),
                    read_error: None,
                    parse_error: None,
                }),
                (Err(e), _) => Processed::unfixed(FileResult {
                    path: path.clone(),
                    diagnostics: Vec::new(),
                    read_error: Some(e.to_string()),
                    parse_error: None,
                }),
            },
        )
        .collect();
    processed.sort_by(|a, b| a.result.path.cmp(&b.result.path));
    processed
}

/// Analyse `sql`; with a fix mode, apply every available autofix.
///
/// The fixed SQL is only accepted when it still parses cleanly: a fix that would
/// break the script (or any script that already has a syntax error) is left
/// untouched rather than risk corrupting the input. Each text is parsed exactly
/// once: the fixed text's single parse both validates it and yields the
/// diagnostics that remain.
fn analyse_and_fix(
    module: &mut Module,
    sql: &str,
    ignore: &HashSet<String>,
    mode: Option<FixMode>,
) -> Analysis {
    let original = scan(module, sql, ignore);
    let mut parse_error = original.error;
    let mut unfixed = |diagnostics, skipped| Analysis {
        diagnostics,
        fixed: None,
        skipped,
        parse_error: parse_error.take(),
    };
    if mode.is_none() {
        return unfixed(original.diagnostics, None);
    }
    let (fixed_sql, count) =
        apply_fixes_counted(sql, original.diagnostics.iter().filter_map(Diagnostic::fix));
    if count == 0 {
        return unfixed(original.diagnostics, None);
    }
    let after = scan(module, &fixed_sql, ignore);
    if !after.syntax_ok {
        let reason = if original.syntax_ok {
            SkipReason::InvalidOutput
        } else {
            SkipReason::InvalidInput
        };
        return unfixed(original.diagnostics, Some(reason));
    }
    // `--diff` writes nothing, so the original diagnostics stay the report.
    let remaining = if mode == Some(FixMode::Write) {
        after.diagnostics
    } else {
        Vec::new()
    };
    Analysis {
        diagnostics: original.diagnostics,
        fixed: Some(Fixed {
            sql: fixed_sql,
            count,
            remaining,
        }),
        skipped: None,
        parse_error,
    }
}

/// The result of parsing and linting one script.
struct Scan {
    diagnostics: Vec<Diagnostic>,
    /// False when the script did not parse completely.
    syntax_ok: bool,
    /// The error that halted parsing, if any.
    error: Option<String>,
}

/// Analyse `sql` with the googlesql (ZetaSQL) backend.
///
/// ZetaSQL parses one statement at a time and cannot recover past a syntax
/// error, so `parse_statements` returns every statement it parsed before
/// stopping plus the error that stopped it. We run the rules over each parsed
/// statement (byte offsets are relative to the whole script, so positions stay
/// correct) and return the halting error alongside the diagnostics for the
/// statements it could parse. Reporting the error is left to the caller.
fn scan(module: &mut Module, sql: &str, ignore: &HashSet<String>) -> Scan {
    let parsed = match module.parse_statements(sql) {
        Ok(parsed) => parsed,
        Err(e) => {
            return Scan {
                diagnostics: Vec::new(),
                syntax_ok: false,
                error: Some(e.to_string()),
            };
        }
    };
    let error = parsed.error().map(|e| e.to_string());
    let syntax_ok = error.is_none();

    let mut diagnostics = Vec::new();
    for statement in parsed.statements() {
        let ast = Ast::from_googlesql_root(statement.root(), sql);
        diagnostics.extend(run_rules_ignoring(&ast, sql, ignore));
    }
    Scan {
        diagnostics,
        syntax_ok,
        error,
    }
}

/// Resolve the effective set of ignored rule ids from the config file and CLI.
/// Discovers the config by walking up from the current directory to the git
/// repository root, lets a non-empty CLI `--ignore` override it, and warns
/// about ids that match no known rule. Returns an error string when the config
/// cannot be loaded.
fn resolve_ignore(
    config_path: Option<PathBuf>,
    cli_ignore: Vec<String>,
) -> Result<HashSet<String>, String> {
    let cwd = std::env::current_dir()
        .map_err(|e| format!("cannot determine current directory: {}", e))?;
    resolve_ignore_in(&cwd, config_path, cli_ignore)
}

/// Core of [`resolve_ignore`], parameterized by the directory used to discover
/// the default config file so it can be exercised without touching the process
/// working directory.
fn resolve_ignore_in(
    cwd: &Path,
    config_path: Option<PathBuf>,
    cli_ignore: Vec<String>,
) -> Result<HashSet<String>, String> {
    let config = match config::discover_config(config_path, cwd) {
        Some(path) => Config::load(&path).map_err(|e| e.to_string())?,
        None => Config::default(),
    };
    let ignore = config::effective_ignore(cli_ignore, config.ignore);
    for id in config::unknown_ignore_ids(&ignore, &known_rule_ids()) {
        eprintln!("Warning: unknown rule id in ignore list: {}", id);
    }
    Ok(ignore.into_iter().collect())
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "test code"
)]
mod tests {
    #[test]
    fn skip_reasons_explain_which_side_failed_to_parse() {
        assert_eq!(
            SkipReason::InvalidInput.explanation(),
            "the file has a syntax error"
        );
        assert_eq!(
            SkipReason::InvalidOutput.explanation(),
            "the result would not parse cleanly"
        );
    }

    use super::*;
    use std::fs::{self, File};
    use tempfile::tempdir;

    /// Diagnostics for `sql`, reporting parse errors to stderr.
    fn analyse_sql_googlesql(
        module: &mut Module,
        sql: &str,
        ignore: &HashSet<String>,
    ) -> Vec<Diagnostic> {
        scan(module, sql, ignore).diagnostics
    }

    /// Build a googlesql module and run the full rule set over `sql`, mirroring
    /// how the binary drives `scan`.
    fn analyse(sql: &str) -> Vec<Diagnostic> {
        let mut module = new_module().expect("googlesql module builds");
        analyse_sql_googlesql(&mut module, sql, &HashSet::new())
    }

    #[test]
    fn flags_current_date_end_to_end() {
        // The whole pipeline (ZetaSQL parse -> neutral AST -> rules) must surface
        // the use_current_date rule with a 1-based position.
        let diagnostics = analyse("SELECT CURRENT_DATE() FROM t");
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].row(), 1);
        assert_eq!(diagnostics[0].col(), 8);
    }

    #[test]
    fn column_is_char_based_with_non_ascii_text_end_to_end() {
        // Regression: a multibyte literal earlier on the line must not inflate
        // the reported column. Every output format reads `Diagnostic::col`, so
        // pinning it here covers text, JSON and SARIF.
        let ascii = analyse("SELECT 'abc', x FROM (SELECT x FROM t ORDER BY x)");
        let japanese = analyse("SELECT '日本語', x FROM (SELECT x FROM t ORDER BY x)");
        assert_eq!(ascii.len(), 1);
        assert_eq!(japanese.len(), 1);
        assert_eq!((japanese[0].row(), japanese[0].col()), (1, 39));
        assert_eq!(japanese[0].col(), ascii[0].col());
    }

    #[test]
    fn analyses_every_statement_in_a_script() {
        // parse_statements recovers at statement boundaries, so a CURRENT_DATE in
        // the second statement is still flagged, with a position relative to the
        // whole script (row 2).
        let sql = "SELECT id FROM a;\nSELECT CURRENT_DATE() FROM b";
        let diagnostics = analyse(sql);
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].row(), 2);
    }

    #[test]
    fn test_is_sql_true() {
        let filename = "sample.sql";
        let dir = tempdir().unwrap();
        let file_path = dir.path().join(filename);
        let _ = File::create(&file_path).unwrap();

        for e in WalkDir::new(file_path).into_iter().filter_map(|e| e.ok()) {
            assert!(is_sql(&e));
        }
    }

    #[test]
    fn test_is_sql_false() {
        let filename = "sample.txt";
        let dir = tempdir().unwrap();
        let file_path = dir.path().join(filename);
        let _ = File::create(&file_path).unwrap();

        for e in WalkDir::new(file_path).into_iter().filter_map(|e| e.ok()) {
            assert!(!is_sql(&e));
        }
    }

    #[test]
    fn multiple_messages_in_single_sql_file() {
        // A single statement that trips more than one rule (use_current_date and
        // compare_table_suffix_with_subquery) yields multiple diagnostics.
        let sql = "\
select
  current_date,
  column_a
from
  dataset.table
where
  _table_suffix between '2022-06-01'
  and (
    select dt from dates
  )
";
        let diagnostics = analyse(sql);
        assert!(diagnostics.len() > 1);
    }

    #[test]
    fn analyse_sql_empty_input_yields_no_diagnostics() {
        assert!(analyse("").is_empty());
    }

    #[test]
    fn analyse_sql_clean_query_yields_no_diagnostics() {
        // A plain, well-formed query with none of the linted anti-patterns.
        assert!(analyse("SELECT id, name FROM users").is_empty());
    }

    #[test]
    fn analyse_sql_reuses_a_single_module_across_calls() {
        // One module instance handles many inputs without reinitializing. Each
        // parse must stay independent (no state leaking between calls), so a clean
        // query after a dirty one still yields nothing.
        let mut module = new_module().expect("googlesql module builds");
        let dirty = analyse_sql_googlesql(&mut module, "SELECT CURRENT_DATE()", &HashSet::new());
        let clean = analyse_sql_googlesql(&mut module, "SELECT id FROM users", &HashSet::new());
        assert!(!dirty.is_empty(), "dirty query should produce diagnostics");
        assert!(clean.is_empty(), "clean query should produce none");
    }

    #[test]
    fn analyse_sql_aggregates_multiple_rules_from_a_single_query() {
        // Triggers both use_current_date and compare_table_suffix_with_subquery,
        // proving analysis fans a query out across every rule and merges results.
        let sql = "SELECT CURRENT_DATE() AS d \
                   FROM t \
                   WHERE _TABLE_SUFFIX = (SELECT MAX(suffix) FROM u)";
        let diagnostics = analyse(sql);

        assert!(
            diagnostics
                .iter()
                .any(|d| d.to_string().contains("CURRENT_DATE")),
            "expected a CURRENT_DATE diagnostic, got: {:?}",
            diagnostics
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        );
        assert!(
            diagnostics
                .iter()
                .any(|d| d.to_string().contains("Full scan")),
            "expected a full-scan diagnostic, got: {:?}",
            diagnostics
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn analyse_sql_does_not_panic_on_garbage_input() {
        // Unparseable input must degrade gracefully (the parse error is reported
        // to stderr and yields no diagnostics), not crash the tool.
        assert!(analyse("!@#$ not really ;; SQL (((").is_empty());
        assert!(analyse("SELECT FROM WHERE").is_empty());
    }

    #[test]
    fn analyse_paths_sorts_results_by_path_and_aggregates_all_files() {
        // P3 runs files in parallel, so scheduling order is nondeterministic.
        // analyse_paths must still return one result per file, ordered by path,
        // and carry every file's diagnostics.
        let dir = tempdir().unwrap();
        // Create in non-alphabetical order; each file trips CURRENT_DATE.
        for name in ["c.sql", "a.sql", "b.sql"] {
            fs::write(dir.path().join(name), "SELECT CURRENT_DATE()").unwrap();
        }
        let paths = vec![
            dir.path().join("c.sql"),
            dir.path().join("a.sql"),
            dir.path().join("b.sql"),
        ];

        let results = analyse_paths(paths, &HashSet::new(), None);

        let ordered: Vec<PathBuf> = results.iter().map(|r| r.result.path.clone()).collect();
        let mut expected = ordered.clone();
        expected.sort();
        assert_eq!(ordered, expected, "results must be sorted by path");

        assert_eq!(results.len(), 3, "every file must be represented");
        assert!(
            results.iter().all(|r| !r.result.diagnostics.is_empty()),
            "each file's diagnostics must be aggregated"
        );
    }

    #[test]
    fn analyse_paths_records_read_errors_for_missing_files() {
        // A path that cannot be read surfaces as a read_error, not a silent drop.
        let dir = tempdir().unwrap();
        let missing = dir.path().join("does_not_exist.sql");

        let results = analyse_paths(vec![missing.clone()], &HashSet::new(), None);

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].result.path, missing);
        assert!(results[0].result.read_error.is_some());
        assert!(results[0].result.diagnostics.is_empty());
    }

    #[test]
    fn resolve_ignore_reads_the_config_ignore_list() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("bqvalid.toml"),
            "ignore = [\"use_current_date\"]",
        )
        .unwrap();

        let ignore = resolve_ignore_in(dir.path(), None, Vec::new()).expect("loads config");
        assert_eq!(
            ignore,
            std::iter::once("use_current_date".to_string()).collect()
        );
    }

    #[test]
    fn resolve_ignore_cli_overrides_config_file() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("bqvalid.toml"),
            "ignore = [\"use_current_date\"]",
        )
        .unwrap();

        let ignore = resolve_ignore_in(dir.path(), None, vec!["invalid_group_by".to_string()])
            .expect("loads config");
        assert_eq!(
            ignore,
            std::iter::once("invalid_group_by".to_string()).collect(),
            "CLI --ignore replaces the config list"
        );
    }

    #[test]
    fn resolve_ignore_is_empty_without_config_or_cli() {
        let dir = tempdir().unwrap();
        let ignore = resolve_ignore_in(dir.path(), None, Vec::new()).expect("no config is fine");
        assert!(ignore.is_empty());
    }

    #[test]
    fn ignore_flag_accepts_comma_separated_rules() {
        let args = Args::try_parse_from([
            "bqvalid",
            "--ignore",
            "use_current_date,unnecessary_order_by",
            "x.sql",
        ])
        .expect("parses");
        assert_eq!(
            args.ignore,
            vec![
                "use_current_date".to_string(),
                "unnecessary_order_by".to_string()
            ]
        );
    }

    #[test]
    fn ignore_flag_still_accepts_repeated_flags() {
        let args = Args::try_parse_from(["bqvalid", "--ignore", "a", "--ignore", "b", "x.sql"])
            .expect("parses");
        assert_eq!(args.ignore, vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn resolve_ignore_reports_a_broken_config() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("custom.toml");
        fs::write(&path, "ignore = not-a-list").unwrap();

        let err = resolve_ignore_in(dir.path(), Some(path), Vec::new());
        assert!(err.is_err(), "a malformed config must be a hard error");
    }

    #[test]
    fn resolve_ignore_reports_a_missing_explicit_config() {
        // An explicit --config that cannot be read must fail loudly rather than
        // being silently treated as "no config".
        let dir = tempdir().unwrap();
        let missing = dir.path().join("does_not_exist.toml");

        let err = resolve_ignore_in(dir.path(), Some(missing), Vec::new());
        assert!(err.is_err(), "a missing explicit config must be an error");
    }

    #[test]
    fn resolve_ignore_keeps_unknown_ids_without_failing() {
        // An unknown rule id is warned about on stderr but must not be dropped
        // or turned into an error: downstream it simply matches no rule.
        let dir = tempdir().unwrap();

        let ignore = resolve_ignore_in(
            dir.path(),
            None,
            vec!["use_current_date".to_string(), "not_a_rule".to_string()],
        )
        .expect("unknown ids are not an error");

        let expected: HashSet<String> = ["use_current_date".to_string(), "not_a_rule".to_string()]
            .into_iter()
            .collect();
        assert_eq!(ignore, expected, "unknown ids are retained, not dropped");
    }

    const DIRTY: &str = "WITH s AS (SELECT id FROM t ORDER BY id) SELECT id, CURRENT_DATE() FROM s";
    const FIXED: &str = "WITH s AS (SELECT id FROM t) SELECT id, CURRENT_DATE() FROM s";

    #[test]
    fn fix_with_machine_format_is_rejected() {
        for flags in [
            ["--fix", "--format", "json"],
            ["--diff", "--format", "sarif"],
        ] {
            let args =
                Args::try_parse_from(std::iter::once("bqvalid").chain(flags)).expect("parses");
            assert!(args.validate().is_err(), "{flags:?} must be rejected");
        }
        let ok = Args::try_parse_from(["bqvalid", "--fix"]).expect("parses");
        assert!(ok.validate().is_ok());
        let json_only = Args::try_parse_from(["bqvalid", "--format", "json"]).expect("parses");
        assert!(json_only.validate().is_ok());
    }

    #[test]
    fn diff_wins_over_fix_so_it_never_writes() {
        let args = Args::try_parse_from(["bqvalid", "--fix", "--diff"]).expect("parses");
        assert_eq!(args.fix_mode(), Some(FixMode::Diff));
        let args = Args::try_parse_from(["bqvalid", "--fix"]).expect("parses");
        assert_eq!(args.fix_mode(), Some(FixMode::Write));
        let args = Args::try_parse_from(["bqvalid"]).expect("parses");
        assert_eq!(args.fix_mode(), None);
    }

    #[test]
    fn analyse_and_fix_applies_fixes_and_reports_remaining_diagnostics() {
        let mut module = new_module().expect("googlesql module builds");
        let analysis = analyse_and_fix(&mut module, DIRTY, &HashSet::new(), Some(FixMode::Write));
        let fixed = analysis.fixed.expect("a fix is applied");
        assert_eq!((fixed.sql.as_str(), fixed.count), (FIXED, 1));
        // use_current_date has no autofix, so exactly that diagnostic remains in
        // the fixed text; the original also carried the ORDER BY one.
        assert_eq!(fixed.remaining.len(), 1);
        assert_eq!(fixed.remaining[0].rule_id(), "use_current_date");
        assert_eq!(analysis.diagnostics.len(), 2);
    }

    #[test]
    fn analyse_and_fix_is_idempotent() {
        let mut module = new_module().expect("googlesql module builds");
        let again = analyse_and_fix(&mut module, FIXED, &HashSet::new(), Some(FixMode::Write));
        assert!(again.fixed.is_none());
    }

    #[test]
    fn analyse_and_fix_without_fix_flag_leaves_sql_alone() {
        let mut module = new_module().expect("googlesql module builds");
        let analysis = analyse_and_fix(&mut module, DIRTY, &HashSet::new(), None);
        assert!(analysis.fixed.is_none());
        assert_eq!(analysis.diagnostics.len(), 2);
    }

    #[test]
    fn analyse_and_fix_leaves_scripts_with_syntax_errors_untouched() {
        let mut module = new_module().expect("googlesql module builds");
        let sql = format!("{DIRTY};\nSELECT FROM WHERE");
        let analysis = analyse_and_fix(&mut module, &sql, &HashSet::new(), Some(FixMode::Write));
        assert!(analysis.fixed.is_none());
    }

    #[test]
    fn write_mode_rewrites_files_and_reports_the_count_on_stderr() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.sql");
        fs::write(&path, DIRTY).unwrap();
        let mut processed =
            analyse_paths(vec![path.clone()], &HashSet::new(), Some(FixMode::Write));
        let (mut out, mut err) = (Vec::new(), Vec::new());

        let failed =
            apply_outcomes(&mut processed, FixMode::Write, true, &mut out, &mut err).unwrap();

        assert!(!failed);
        assert_eq!(fs::read_to_string(&path).unwrap(), FIXED);
        assert!(out.is_empty());
        let err = String::from_utf8(err).unwrap();
        assert!(
            err.contains("fixed 1 issue(s)") && err.contains("q.sql"),
            "{err}"
        );
    }

    #[test]
    fn diff_mode_prints_a_diff_and_does_not_write() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.sql");
        fs::write(&path, DIRTY).unwrap();
        let mut processed = analyse_paths(vec![path.clone()], &HashSet::new(), Some(FixMode::Diff));
        let (mut out, mut err) = (Vec::new(), Vec::new());

        apply_outcomes(&mut processed, FixMode::Diff, true, &mut out, &mut err).unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), DIRTY);
        let out = String::from_utf8(out).unwrap();
        assert!(
            out.contains("-WITH s AS (SELECT id FROM t ORDER BY id)"),
            "{out}"
        );
        assert!(out.contains("+WITH s AS (SELECT id FROM t)"), "{out}");
        // Nothing was written, so the original issues must still be reported
        // (otherwise `--diff` would exit 0 in CI while problems remain).
        let rules: Vec<_> = processed[0]
            .result
            .diagnostics
            .iter()
            .map(|d| d.rule_id())
            .collect();
        assert!(rules.contains(&"unnecessary_order_by"), "{rules:?}");
    }

    #[test]
    fn skip_reason_distinguishes_bad_input_from_bad_output() {
        let mut module = new_module().expect("googlesql module builds");
        let sql = format!("{DIRTY};\nSELECT FROM WHERE");
        let analysis = analyse_and_fix(&mut module, &sql, &HashSet::new(), Some(FixMode::Write));
        assert_eq!(analysis.skipped, Some(SkipReason::InvalidInput));
    }

    #[test]
    fn stdin_write_mode_emits_fixed_sql_or_the_original_when_clean() {
        let mut module = new_module().expect("googlesql module builds");
        let run = |module: &mut Module, sql: &str| {
            let mut processed = vec![process_sql(
                module,
                PathBuf::from("<stdin>"),
                sql.to_string(),
                &HashSet::new(),
                Some(FixMode::Write),
            )];
            let mut out = Vec::new();
            apply_outcomes(
                &mut processed,
                FixMode::Write,
                false,
                &mut out,
                &mut Vec::new(),
            )
            .unwrap();
            String::from_utf8(out).unwrap()
        };
        assert_eq!(run(&mut module, DIRTY), FIXED);
        assert_eq!(run(&mut module, "SELECT 1"), "SELECT 1");
    }

    #[test]
    fn unwritable_file_keeps_reporting_its_original_diagnostics() {
        // If the fixed text cannot be written, the file still contains the
        // original problems, so they must not be replaced by the diagnostics of
        // the (never written) fixed text.
        let dir = tempdir().unwrap();
        let path = dir.path().join("a.sql");
        fs::write(&path, DIRTY).unwrap();
        let mut permissions = fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&path, permissions).unwrap();
        let mut processed =
            analyse_paths(vec![path.clone()], &HashSet::new(), Some(FixMode::Write));
        let (mut out, mut err) = (Vec::new(), Vec::new());

        let failed =
            apply_outcomes(&mut processed, FixMode::Write, true, &mut out, &mut err).unwrap();

        assert!(failed, "a write failure must be reported");
        assert_eq!(fs::read_to_string(&path).unwrap(), DIRTY);
        let rules: Vec<_> = processed[0]
            .result
            .diagnostics
            .iter()
            .map(|d| d.rule_id())
            .collect();
        assert!(rules.contains(&"unnecessary_order_by"), "{rules:?}");
    }

    #[test]
    fn file_changed_after_reading_is_not_overwritten() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("a.sql");
        fs::write(&path, DIRTY).unwrap();
        let mut module = new_module().expect("googlesql module builds");
        let mut processed = vec![process_sql(
            &mut module,
            path.clone(),
            DIRTY.to_string(),
            &HashSet::new(),
            Some(FixMode::Write),
        )];
        // Someone edits the file between the analysis and the write-back.
        let edited = format!("{DIRTY}\n-- edited meanwhile\n");
        fs::write(&path, &edited).unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());

        apply_outcomes(&mut processed, FixMode::Write, true, &mut out, &mut err).unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), edited);
        let err = String::from_utf8(err).unwrap();
        assert!(err.contains("changed") && err.contains("a.sql"), "{err}");
        let rules: Vec<_> = processed[0]
            .result
            .diagnostics
            .iter()
            .map(|d| d.rule_id())
            .collect();
        assert!(rules.contains(&"unnecessary_order_by"), "{rules:?}");
    }

    #[test]
    fn atomic_write_leaves_no_temp_files_and_keeps_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let path = dir.path().join("a.sql");
        fs::write(&path, DIRTY).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        let mut processed =
            analyse_paths(vec![path.clone()], &HashSet::new(), Some(FixMode::Write));

        apply_outcomes(
            &mut processed,
            FixMode::Write,
            true,
            &mut Vec::new(),
            &mut Vec::new(),
        )
        .unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), FIXED);
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o640
        );
        let names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("a.sql")]);
    }

    #[test]
    fn writing_through_a_symlink_keeps_the_link() {
        let dir = tempdir().unwrap();
        let real = dir.path().join("real.sql");
        let link = dir.path().join("link.sql");
        fs::write(&real, DIRTY).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let mut processed =
            analyse_paths(vec![link.clone()], &HashSet::new(), Some(FixMode::Write));

        apply_outcomes(
            &mut processed,
            FixMode::Write,
            true,
            &mut Vec::new(),
            &mut Vec::new(),
        )
        .unwrap();

        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(&real).unwrap(), FIXED);
    }

    #[test]
    fn workers_write_and_release_the_texts_before_the_sequential_pass() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.sql");
        fs::write(&path, DIRTY).unwrap();

        let processed = analyse_paths(vec![path.clone()], &HashSet::new(), Some(FixMode::Write));

        // Written by the worker already, with nothing left holding the texts.
        assert_eq!(fs::read_to_string(&path).unwrap(), FIXED);
        assert!(processed[0].source.is_empty());
        assert!(processed[0].fixed.is_none());
        let settled = processed[0].settled.as_ref().expect("settled by worker");
        assert!(settled.stderr.contains("fixed 1 issue(s)"));
    }

    #[test]
    fn diff_output_stays_in_path_order_across_workers() {
        let dir = tempdir().unwrap();
        let paths: Vec<PathBuf> = ["c.sql", "a.sql", "b.sql"]
            .iter()
            .map(|name| {
                let path = dir.path().join(name);
                fs::write(&path, DIRTY).unwrap();
                path
            })
            .collect();
        let mut processed = analyse_paths(paths, &HashSet::new(), Some(FixMode::Diff));
        let mut out = Vec::new();

        apply_outcomes(
            &mut processed,
            FixMode::Diff,
            true,
            &mut out,
            &mut Vec::new(),
        )
        .unwrap();

        let out = String::from_utf8(out).unwrap();
        let headers: Vec<&str> = out
            .lines()
            .filter(|l| l.starts_with("+++ "))
            .map(|l| l.rsplit('/').next().unwrap_or(l))
            .collect();
        assert_eq!(headers, vec!["a.sql", "b.sql", "c.sql"]);
    }

    #[test]
    fn collect_targets_drops_files_reached_more_than_once() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("a.sql");
        fs::write(&file, "SELECT 1").unwrap();
        let (dir_arg, file_arg) = (dir.path().display().to_string(), file.display().to_string());

        for args in [
            [file_arg.as_str(), file_arg.as_str()],
            [dir_arg.as_str(), file_arg.as_str()],
            [dir_arg.as_str(), dir_arg.as_str()],
        ] {
            let args: Vec<String> = args.iter().map(ToString::to_string).collect();
            let (targets, walk_errors) = collect_targets(args.clone());
            assert_eq!(targets, vec![file.clone()], "{args:?}");
            assert!(walk_errors.is_empty(), "{args:?}");
        }
    }

    #[test]
    fn patch_path_is_relative_to_the_working_directory() {
        let cwd = tempdir().unwrap();
        let file = cwd.path().join("sub").join("q.sql");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "SELECT 1").unwrap();

        assert_eq!(patch_path(Path::new("q.sql"), cwd.path()), "q.sql");
        assert_eq!(patch_path(Path::new("./q.sql"), cwd.path()), "q.sql");
        assert_eq!(
            patch_path(Path::new("./sub/./q.sql"), cwd.path()),
            "sub/q.sql"
        );
        assert_eq!(patch_path(&file, cwd.path()), "sub/q.sql");
    }

    #[test]
    fn diff_on_stdin_is_rejected_because_it_cannot_be_applied() {
        let stdin_diff = Args::try_parse_from(["bqvalid", "--diff"]).expect("parses");
        assert!(stdin_diff.validate().is_err());
        let stdin_fix_diff = Args::try_parse_from(["bqvalid", "--fix", "--diff"]).expect("parses");
        assert!(stdin_fix_diff.validate().is_err());
        let files_diff = Args::try_parse_from(["bqvalid", "--diff", "q.sql"]).expect("parses");
        assert!(files_diff.validate().is_ok());
        let stdin_fix = Args::try_parse_from(["bqvalid", "--fix"]).expect("parses");
        assert!(stdin_fix.validate().is_ok());
    }
}
