//! End-to-end checks that a syntax error fails the run and reaches the
//! machine-readable formats.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "test code"
)]

use serde_json::Value;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

const BROKEN: &str = "SELECT FROM FROM;\n";
const CLEAN: &str = "SELECT 1 AS a;\n";
/// Fixable ORDER BY in a CTE, followed by a statement that does not parse.
const FIXABLE_THEN_BROKEN: &str =
    "WITH s AS (SELECT id FROM t ORDER BY id) SELECT id FROM s;\nSELECT FROM FROM;\n";

fn bqvalid(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_bqvalid"))
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap()
}

fn bqvalid_stdin(args: &[&str], input: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_bqvalid"))
        .args(args)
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

fn json_of(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap()
}

fn dir_with(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (name, sql) in files {
        fs::write(dir.path().join(name), sql).unwrap();
    }
    dir
}

#[test]
fn syntax_error_alone_fails_the_run() {
    let dir = dir_with(&[("bad.sql", BROKEN)]);
    let out = bqvalid(dir.path(), &["bad.sql"]);
    assert!(!out.status.success());
}

#[test]
fn one_broken_file_among_clean_ones_fails_the_run() {
    let dir = dir_with(&[("ok.sql", CLEAN), ("bad.sql", BROKEN)]);
    let out = bqvalid(dir.path(), &["."]);
    assert!(!out.status.success());
}

#[test]
fn clean_files_still_exit_zero() {
    let dir = dir_with(&[("ok.sql", CLEAN)]);
    let out = bqvalid(dir.path(), &["ok.sql"]);
    assert!(out.status.success());
}

#[test]
fn plain_keeps_reporting_the_syntax_error_on_stderr_only() {
    let dir = dir_with(&[("bad.sql", BROKEN)]);
    let out = bqvalid(dir.path(), &["bad.sql"]);
    assert!(out.stdout.is_empty());
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_eq!(
        stderr.matches("bad.sql: Error parsing SQL input: ").count(),
        1,
        "{stderr}"
    );
}

#[test]
fn syntax_error_on_stdin_fails_the_run() {
    let out = bqvalid_stdin(&[], BROKEN);
    assert!(!out.status.success());
}

#[test]
fn fix_fails_on_a_syntax_error() {
    let dir = dir_with(&[("bad.sql", FIXABLE_THEN_BROKEN)]);
    let out = bqvalid(dir.path(), &["--fix", "bad.sql"]);
    assert!(!out.status.success());
}

#[test]
fn diff_fails_on_a_syntax_error() {
    let dir = dir_with(&[("bad.sql", BROKEN)]);
    let out = bqvalid(dir.path(), &["--diff", "bad.sql"]);
    assert!(!out.status.success());
}

#[test]
fn fix_on_stdin_fails_on_a_syntax_error() {
    let out = bqvalid_stdin(&["--fix"], BROKEN);
    assert!(!out.status.success());
}

#[test]
fn json_lists_parse_errors_per_file_and_keeps_diagnostics() {
    let dir = dir_with(&[("ok.sql", CLEAN), ("bad.sql", BROKEN)]);
    let out = bqvalid(dir.path(), &["--format", "json", "."]);

    assert!(!out.status.success());
    let doc = json_of(&out);
    assert!(doc["diagnostics"].as_array().unwrap().is_empty());
    let errors = doc["parse_errors"].as_array().unwrap();
    assert_eq!(errors.len(), 1);
    assert!(errors[0]["path"].as_str().unwrap().ends_with("bad.sql"));
    assert!(!errors[0]["message"].as_str().unwrap().is_empty());
}

#[test]
fn json_parse_errors_is_empty_for_clean_input() {
    let dir = dir_with(&[("ok.sql", CLEAN)]);
    let out = bqvalid(dir.path(), &["--format", "json", "ok.sql"]);

    assert!(out.status.success());
    assert!(json_of(&out)["parse_errors"].as_array().unwrap().is_empty());
}

#[test]
fn json_parse_error_on_stdin_is_labelled_stdin() {
    let out = bqvalid_stdin(&["--format", "json"], BROKEN);

    assert!(!out.status.success());
    assert_eq!(json_of(&out)["parse_errors"][0]["path"], "<stdin>");
}

#[test]
fn sarif_reports_parse_errors_as_notifications_not_results() {
    let dir = dir_with(&[("bad.sql", BROKEN)]);
    let out = bqvalid(dir.path(), &["--format", "sarif", "bad.sql"]);

    assert!(!out.status.success());
    let run = &json_of(&out)["runs"][0];
    assert!(run["results"].as_array().unwrap().is_empty());
    let invocation = &run["invocations"][0];
    assert_eq!(invocation["executionSuccessful"], false);
    let notification = &invocation["toolExecutionNotifications"][0];
    assert_eq!(notification["level"], "error");
    assert!(!notification["message"]["text"].as_str().unwrap().is_empty());
    assert_eq!(
        notification["locations"][0]["physicalLocation"]["artifactLocation"]["uri"],
        "bad.sql"
    );
}

#[test]
fn sarif_is_successful_for_clean_input() {
    let dir = dir_with(&[("ok.sql", CLEAN)]);
    let out = bqvalid(dir.path(), &["--format", "sarif", "ok.sql"]);

    assert!(out.status.success());
    let invocation = &json_of(&out)["runs"][0]["invocations"][0];
    assert_eq!(invocation["executionSuccessful"], true);
    assert!(
        invocation["toolExecutionNotifications"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

/// `read_to_string` rejects invalid UTF-8, giving a deterministic unreadable
/// file that still exists (a nonexistent path is a walk error, not a read error).
fn write_unreadable(dir: &Path, name: &str) {
    fs::write(dir.join(name), [0xff, 0xfe, 0xfd]).unwrap();
}

#[test]
fn json_lists_an_unreadable_file_in_read_errors_next_to_parse_errors() {
    let dir = dir_with(&[("bad.sql", BROKEN)]);
    write_unreadable(dir.path(), "unreadable.sql");
    let out = bqvalid(dir.path(), &["--format", "json", "."]);

    assert!(!out.status.success());
    let doc = json_of(&out);
    assert!(doc["diagnostics"].as_array().unwrap().is_empty());
    assert_eq!(doc["parse_errors"].as_array().unwrap().len(), 1);
    let errors = doc["read_errors"].as_array().unwrap();
    assert_eq!(errors.len(), 1);
    assert!(
        errors[0]["path"]
            .as_str()
            .unwrap()
            .ends_with("unreadable.sql")
    );
    assert!(!errors[0]["message"].as_str().unwrap().is_empty());
}

#[test]
fn json_read_errors_is_empty_for_clean_input() {
    let dir = dir_with(&[("ok.sql", CLEAN)]);
    let out = bqvalid(dir.path(), &["--format", "json", "ok.sql"]);

    assert!(out.status.success());
    assert!(json_of(&out)["read_errors"].as_array().unwrap().is_empty());
}

#[test]
fn sarif_reports_an_unreadable_file_as_a_notification_not_a_result() {
    let dir = dir_with(&[("ok.sql", CLEAN)]);
    write_unreadable(dir.path(), "unreadable.sql");
    let out = bqvalid(
        dir.path(),
        &["--format", "sarif", "ok.sql", "unreadable.sql"],
    );

    assert!(!out.status.success());
    let run = &json_of(&out)["runs"][0];
    assert!(run["results"].as_array().unwrap().is_empty());
    let invocation = &run["invocations"][0];
    assert_eq!(invocation["executionSuccessful"], false);
    let notification = &invocation["toolExecutionNotifications"][0];
    assert_eq!(notification["level"], "error");
    assert_eq!(
        notification["locations"][0]["physicalLocation"]["artifactLocation"]["uri"],
        "unreadable.sql"
    );
}

#[test]
fn plain_keeps_reporting_an_unreadable_file_on_stderr_only() {
    let dir = dir_with(&[("ok.sql", CLEAN)]);
    write_unreadable(dir.path(), "unreadable.sql");
    let out = bqvalid(dir.path(), &["ok.sql", "unreadable.sql"]);

    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("unreadable.sql: Error reading file"));
}
