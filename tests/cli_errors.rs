//! End-to-end checks of how parse errors and autofix warnings reach stderr.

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

/// The first statement has a fixable ORDER BY; the second one does not parse.
const FIXABLE_THEN_BROKEN: &str =
    "WITH s AS (SELECT id FROM t ORDER BY id) SELECT id FROM s;\nSELECT FROM FROM;\n";
const BROKEN: &str = "SELECT FROM FROM;\n";

fn bqvalid(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_bqvalid"))
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap()
}

fn stderr_of(out: &Output) -> String {
    String::from_utf8(out.stderr.clone()).unwrap()
}

#[test]
fn parse_error_names_the_file() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("bad.sql"), BROKEN).unwrap();

    let out = bqvalid(dir.path(), &["bad.sql"]);

    let stderr = stderr_of(&out);
    assert!(
        stderr.contains("bad.sql: Error parsing SQL input: "),
        "{stderr}"
    );
}

#[test]
fn parse_error_on_stdin_is_labelled_stdin() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_bqvalid"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(BROKEN.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();

    let stderr = stderr_of(&out);
    assert!(
        stderr.contains("<stdin>: Error parsing SQL input: "),
        "{stderr}"
    );
}

#[test]
fn parse_errors_keep_their_exit_code() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("bad.sql"), BROKEN).unwrap();

    let out = bqvalid(dir.path(), &["bad.sql"]);

    assert!(
        out.status.success(),
        "a parse error alone has never failed the run"
    );
}

#[test]
fn per_file_messages_come_out_in_path_order_when_run_in_parallel() {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..40 {
        fs::write(dir.path().join(format!("f{i:02}.sql")), FIXABLE_THEN_BROKEN).unwrap();
    }

    for _ in 0..3 {
        let out = bqvalid(dir.path(), &["--fix", "."]);
        let stderr = stderr_of(&out);
        let paths: Vec<&str> = stderr
            .lines()
            .filter(|l| l.contains("skipping autofix"))
            .map(|l| l.split(':').next().unwrap())
            .collect();
        assert_eq!(paths.len(), 40, "{stderr}");
        let mut sorted = paths.clone();
        sorted.sort_unstable();
        assert_eq!(paths, sorted, "{stderr}");

        // Each file's parse error sits right before its own skip warning.
        let lines: Vec<&str> = stderr.lines().collect();
        for (i, line) in lines.iter().enumerate() {
            if line.contains("skipping autofix") {
                assert!(i > 0, "{stderr}");
                let path = line.split(':').next().unwrap();
                assert!(
                    lines[i - 1].starts_with(&format!("{path}: Error parsing SQL input: ")),
                    "{stderr}"
                );
            }
        }
    }
}
