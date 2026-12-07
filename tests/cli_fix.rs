//! End-to-end checks of `--fix` / `--diff` against the real binary.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "test code"
)]

use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

const DIRTY: &str = "WITH s AS (SELECT id FROM t ORDER BY id) SELECT id, CURRENT_DATE() FROM s";
const FIXED: &str = "WITH s AS (SELECT id FROM t) SELECT id, CURRENT_DATE() FROM s";
const DIAGNOSTIC: &str = "CURRENT_DATE is used!";

fn bqvalid(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_bqvalid"))
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap()
}

fn git_apply(dir: &Path, flag: &str, patch: &[u8]) -> Output {
    let mut child = Command::new("git")
        .args(["apply", flag, "-"])
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(patch).unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn diff_stdout_is_a_pure_patch_that_git_apply_accepts() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("q.sql"), DIRTY).unwrap();

    let out = bqvalid(dir.path(), &["--diff", "q.sql"]);

    let stdout = String::from_utf8(out.stdout.clone()).unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stdout.starts_with("--- a/q.sql\n+++ b/q.sql\n"), "{stdout}");
    assert!(!stdout.contains(DIAGNOSTIC), "diagnostics leaked: {stdout}");
    assert!(stderr.contains(DIAGNOSTIC), "{stderr}");
    assert!(!out.status.success(), "remaining issues must fail the run");
    assert_eq!(fs::read_to_string(dir.path().join("q.sql")).unwrap(), DIRTY);

    let check = git_apply(dir.path(), "--check", &out.stdout);
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stderr)
    );
    let applied = git_apply(dir.path(), "--unsafe-paths", &out.stdout);
    assert!(
        applied.status.success(),
        "{}",
        String::from_utf8_lossy(&applied.stderr)
    );
    assert_eq!(fs::read_to_string(dir.path().join("q.sql")).unwrap(), FIXED);
}

#[test]
fn fix_on_files_reports_diagnostics_on_stderr_only() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("q.sql"), DIRTY).unwrap();

    let out = bqvalid(dir.path(), &["--fix", "q.sql"]);

    assert!(
        out.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(
        stderr.contains("fixed 1 issue(s)") && stderr.contains(DIAGNOSTIC),
        "{stderr}"
    );
    assert_eq!(fs::read_to_string(dir.path().join("q.sql")).unwrap(), FIXED);
}

#[test]
fn fixing_the_same_file_twice_on_the_command_line_fixes_it_once() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("q.sql"), DIRTY).unwrap();

    let out = bqvalid(dir.path(), &["--fix", "q.sql", "q.sql"]);

    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_eq!(stderr.matches("fixed 1 issue(s)").count(), 1, "{stderr}");
    assert!(!stderr.contains("changed"), "{stderr}");
    assert!(
        !stderr.contains("Unnecessary ORDER BY"),
        "stale diagnostic: {stderr}"
    );
    assert_eq!(fs::read_to_string(dir.path().join("q.sql")).unwrap(), FIXED);
}

#[test]
fn diff_headers_are_applicable_however_the_path_is_spelled() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("q.sql");
    fs::write(&file, DIRTY).unwrap();
    let absolute = file.display().to_string();

    for target in [".", "./q.sql", absolute.as_str()] {
        let out = bqvalid(dir.path(), &["--diff", target]);

        let stdout = String::from_utf8(out.stdout.clone()).unwrap();
        assert!(
            stdout.starts_with("--- a/q.sql\n+++ b/q.sql\n"),
            "{target}: {stdout}"
        );
        let check = git_apply(dir.path(), "--check", &out.stdout);
        assert!(
            check.status.success(),
            "{target}: {}",
            String::from_utf8_lossy(&check.stderr)
        );
    }
}

#[test]
fn diff_on_stdin_is_an_explicit_error() {
    let dir = tempfile::tempdir().unwrap();

    let out = bqvalid(dir.path(), &["--diff"]);

    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--diff"));
}

fn bqvalid_stdin(dir: &Path, args: &[&str], input: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_bqvalid"))
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn stdin_fix_prints_only_the_fixed_sql_and_reports_the_rest_on_stderr() {
    let dir = tempfile::tempdir().unwrap();

    let out = bqvalid_stdin(dir.path(), &["--fix"], DIRTY);

    assert_eq!(String::from_utf8_lossy(&out.stdout), FIXED);
    assert!(String::from_utf8_lossy(&out.stderr).contains(DIAGNOSTIC));
    // The CURRENT_DATE diagnostic has no fix, so the run still fails.
    assert!(!out.status.success());
}

#[test]
fn stdin_fix_echoes_input_unchanged_when_nothing_is_fixable() {
    let dir = tempfile::tempdir().unwrap();

    let out = bqvalid_stdin(dir.path(), &["--fix"], "SELECT 1");

    assert_eq!(String::from_utf8_lossy(&out.stdout), "SELECT 1");
    assert!(out.status.success());
}

#[test]
fn stdin_fix_echoes_input_unchanged_when_it_does_not_parse() {
    let dir = tempfile::tempdir().unwrap();

    let out = bqvalid_stdin(dir.path(), &["--fix"], "SELECT FROM WHERE");

    assert_eq!(String::from_utf8_lossy(&out.stdout), "SELECT FROM WHERE");
}

#[test]
fn fix_cannot_be_combined_with_a_machine_readable_format() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("q.sql"), DIRTY).unwrap();

    let out = bqvalid(dir.path(), &["--fix", "--format", "json", "q.sql"]);

    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--format"));
    assert_eq!(fs::read_to_string(dir.path().join("q.sql")).unwrap(), DIRTY);
}

#[test]
fn fix_rewrites_the_file_and_reports_the_count() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("q.sql");
    fs::write(&file, DIRTY).unwrap();

    let out = bqvalid(dir.path(), &["--fix", "q.sql"]);

    assert_eq!(fs::read_to_string(&file).unwrap(), FIXED);
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("q.sql: fixed 1 issue(s)"));
}

#[test]
fn fix_leaves_a_file_with_a_syntax_error_untouched_and_reports_the_parse_error() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("bad.sql");
    let broken = "SELECT id FROM t ORDER BY id; SELECT FROM";
    fs::write(&file, broken).unwrap();

    let out = bqvalid(dir.path(), &["--fix", "bad.sql"]);

    assert_eq!(fs::read_to_string(&file).unwrap(), broken);
    assert!(String::from_utf8_lossy(&out.stderr).contains("Error parsing SQL input"));
}

#[cfg(unix)]
#[test]
fn fix_leaves_a_read_only_file_alone_and_fails() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("ro.sql");
    fs::write(&file, DIRTY).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();

    let out = bqvalid(dir.path(), &["--fix", "ro.sql"]);

    assert_eq!(fs::read_to_string(&file).unwrap(), DIRTY);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("read-only"));
}

#[test]
fn fix_reports_a_missing_file_without_touching_others() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("q.sql");
    fs::write(&file, DIRTY).unwrap();

    let out = bqvalid(dir.path(), &["--fix", "q.sql", "missing.sql"]);

    assert_eq!(fs::read_to_string(&file).unwrap(), FIXED);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("missing.sql"));
}

#[test]
fn fix_skips_a_script_whose_later_statement_does_not_parse() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("bad.sql");
    // The first statement is fixable, but rewriting a script that already has
    // a syntax error could hide what the parser could not see.
    let broken = format!("{DIRTY}; SELECT FROM");
    fs::write(&file, &broken).unwrap();

    let out = bqvalid(dir.path(), &["--fix", "bad.sql"]);

    assert_eq!(fs::read_to_string(&file).unwrap(), broken);
    assert!(String::from_utf8_lossy(&out.stderr).contains("skipping autofix"));
}

#[test]
fn without_fix_diagnostics_stay_on_stdout_and_files_are_not_touched() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("q.sql");
    fs::write(&file, DIRTY).unwrap();

    let out = bqvalid(dir.path(), &["q.sql"]);

    assert!(String::from_utf8_lossy(&out.stdout).contains(DIAGNOSTIC));
    assert_eq!(fs::read_to_string(&file).unwrap(), DIRTY);
    assert!(!out.status.success());
}

const UNUSED_DIRTY: &str = "\
WITH s AS (
  SELECT
    id,
    un1,
    name,
    un2,
    un3
  FROM t
)
SELECT id, name FROM s
";
const UNUSED_FIXED: &str = "\
WITH s AS (
  SELECT
    id,
    name
  FROM t
)
SELECT id, name FROM s
";

#[test]
fn fix_removes_unused_cte_columns_and_is_idempotent() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("q.sql");
    fs::write(&file, UNUSED_DIRTY).unwrap();

    let out = bqvalid(dir.path(), &["--fix", "q.sql"]);

    assert_eq!(fs::read_to_string(&file).unwrap(), UNUSED_FIXED);
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("q.sql: fixed 3 issue(s)"), "{stderr}");
    assert!(out.status.success(), "{stderr}");

    // The result parses and is clean: a second run changes nothing.
    let again = bqvalid(dir.path(), &["--fix", "q.sql"]);
    assert_eq!(fs::read_to_string(&file).unwrap(), UNUSED_FIXED);
    let stderr = String::from_utf8(again.stderr).unwrap();
    assert!(!stderr.contains("fixed"), "{stderr}");
    assert!(!stderr.contains("Error parsing"), "{stderr}");
    assert!(again.status.success(), "{stderr}");
}

#[test]
fn diff_previews_the_column_removal_as_an_applicable_patch() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("q.sql");
    fs::write(&file, UNUSED_DIRTY).unwrap();

    let out = bqvalid(dir.path(), &["--diff", "q.sql"]);

    let stdout = String::from_utf8(out.stdout.clone()).unwrap();
    assert!(stdout.starts_with("--- a/q.sql\n+++ b/q.sql\n"), "{stdout}");
    for removed in ["-    un1,\n", "-    un2,\n", "-    un3\n"] {
        assert!(stdout.contains(removed), "missing {removed:?}: {stdout}");
    }
    assert_eq!(fs::read_to_string(&file).unwrap(), UNUSED_DIRTY);

    let applied = git_apply(dir.path(), "--unsafe-paths", &out.stdout);
    assert!(
        applied.status.success(),
        "{}",
        String::from_utf8_lossy(&applied.stderr)
    );
    assert_eq!(fs::read_to_string(&file).unwrap(), UNUSED_FIXED);
}

#[test]
fn stdin_fix_removes_unused_columns() {
    let dir = tempfile::tempdir().unwrap();

    let out = bqvalid_stdin(dir.path(), &["--fix"], UNUSED_DIRTY);

    assert_eq!(String::from_utf8_lossy(&out.stdout), UNUSED_FIXED);
    assert!(out.status.success());
}

#[test]
fn unsafe_removals_are_diagnosed_but_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("q.sql");
    // DISTINCT: dropping `un` would merge rows that differ only in it.
    let distinct = "WITH s AS (SELECT DISTINCT id, un FROM t) SELECT id FROM s\n";
    fs::write(&file, distinct).unwrap();

    let out = bqvalid(dir.path(), &["--fix", "q.sql"]);

    assert_eq!(fs::read_to_string(&file).unwrap(), distinct);
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("Unused column: un"), "{stderr}");
    assert!(!out.status.success());
}

#[test]
fn column_removal_and_order_by_removal_apply_in_one_pass() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("q.sql");
    fs::write(
        &file,
        "WITH s AS (SELECT id, un FROM t ORDER BY id) SELECT id FROM s\n",
    )
    .unwrap();

    let out = bqvalid(dir.path(), &["--fix", "q.sql"]);

    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        "WITH s AS (SELECT id FROM t) SELECT id FROM s\n"
    );
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("fixed 2 issue(s)"), "{stderr}");
}

#[test]
fn adjacent_column_and_order_by_edits_do_not_collide() {
    // With no FROM the last select item sits right against the ORDER BY, so the
    // two deletions touch without overlapping.
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("q.sql");
    fs::write(
        &file,
        "WITH s AS (SELECT 1 AS id, 2 AS un ORDER BY id) SELECT id FROM s\n",
    )
    .unwrap();

    let out = bqvalid(dir.path(), &["--fix", "q.sql"]);

    let fixed = fs::read_to_string(&file).unwrap();
    assert_eq!(fixed, "WITH s AS (SELECT 1 AS id) SELECT id FROM s\n");
    assert!(out.status.success());
}

#[test]
fn ordinal_order_by_defers_column_removal_to_the_next_pass() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("q.sql");
    fs::write(
        &file,
        "WITH s AS (SELECT id, un FROM t ORDER BY 1) SELECT id FROM s\n",
    )
    .unwrap();

    // While `ORDER BY 1` is there the item positions matter, so only the
    // ORDER BY goes; once it is gone `un` is free to follow.
    bqvalid(dir.path(), &["--fix", "q.sql"]);
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        "WITH s AS (SELECT id, un FROM t) SELECT id FROM s\n"
    );
    bqvalid(dir.path(), &["--fix", "q.sql"]);
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        "WITH s AS (SELECT id FROM t) SELECT id FROM s\n"
    );
}
