//! End-to-end checks that a nonexistent path argument (a directory walk error)
//! fails the run, keeps analysing the other files, and reaches json/sarif.

#![allow(clippy::unwrap_used, clippy::indexing_slicing, reason = "test code")]

use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

const CLEAN: &str = "SELECT 1 AS a;\n";
/// Fixable ORDER BY in a CTE.
const FIXABLE: &str = "WITH s AS (SELECT id FROM t ORDER BY id) SELECT id FROM s;\n";

fn bqvalid(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_bqvalid"))
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap()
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
fn a_nonexistent_path_fails_the_run_and_is_reported_on_stderr() {
    let dir = dir_with(&[]);
    let out = bqvalid(dir.path(), &["missing.sql"]);

    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("missing.sql"), "stderr: {stderr}");
}

#[test]
fn other_files_are_still_analysed_next_to_a_nonexistent_path() {
    let dir = dir_with(&[("bad.sql", FIXABLE)]);
    let out = bqvalid(dir.path(), &["bad.sql", "missing.sql"]);

    assert!(!out.status.success());
    assert!(String::from_utf8(out.stdout).unwrap().contains("bad.sql"));
}

#[test]
fn a_clean_file_with_a_nonexistent_path_still_fails() {
    let dir = dir_with(&[("ok.sql", CLEAN)]);
    let out = bqvalid(dir.path(), &["--format", "json", "ok.sql", "missing.sql"]);

    assert!(!out.status.success());
    assert!(json_of(&out)["diagnostics"].as_array().unwrap().is_empty());
}

#[test]
fn json_lists_a_nonexistent_path_in_read_errors() {
    let dir = dir_with(&[("ok.sql", CLEAN)]);
    let out = bqvalid(dir.path(), &["--format", "json", "ok.sql", "missing.sql"]);

    let errors = json_of(&out)["read_errors"].as_array().unwrap().clone();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0]["path"], "missing.sql");
    assert!(!errors[0]["message"].as_str().unwrap().is_empty());
}

#[test]
fn sarif_reports_a_nonexistent_path_as_a_notification_not_a_result() {
    let dir = dir_with(&[("ok.sql", CLEAN)]);
    let out = bqvalid(dir.path(), &["--format", "sarif", "ok.sql", "missing.sql"]);

    assert!(!out.status.success());
    let run = &json_of(&out)["runs"][0];
    assert!(run["results"].as_array().unwrap().is_empty());
    let invocation = &run["invocations"][0];
    assert_eq!(invocation["executionSuccessful"], false);
    let notification = &invocation["toolExecutionNotifications"][0];
    assert_eq!(notification["level"], "error");
    assert_eq!(
        notification["locations"][0]["physicalLocation"]["artifactLocation"]["uri"],
        "missing.sql"
    );
}

#[test]
fn fix_and_diff_fail_on_a_nonexistent_path_but_still_fix_the_rest() {
    for flag in ["--fix", "--diff"] {
        let dir = dir_with(&[("ok.sql", CLEAN)]);
        let out = bqvalid(dir.path(), &[flag, "ok.sql", "missing.sql"]);
        assert!(!out.status.success(), "{flag}");
    }

    let dir = dir_with(&[("bad.sql", FIXABLE)]);
    let out = bqvalid(dir.path(), &["--fix", "bad.sql", "missing.sql"]);
    assert!(!out.status.success());
    assert!(
        !fs::read_to_string(dir.path().join("bad.sql"))
            .unwrap()
            .contains("ORDER BY")
    );
}

#[test]
fn existing_paths_alone_still_succeed() {
    let dir = dir_with(&[("ok.sql", CLEAN)]);
    let out = bqvalid(dir.path(), &["--format", "json", "ok.sql", "."]);

    assert!(out.status.success());
    assert!(json_of(&out)["read_errors"].as_array().unwrap().is_empty());
}
