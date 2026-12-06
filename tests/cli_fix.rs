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
