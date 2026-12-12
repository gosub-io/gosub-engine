//! Runs the covered WPT suites through the `gosub-wpt` binary and compares the result
//! against the committed expectations.
//!
//! Point `WPT_ROOT` at a web-platform-tests checkout on the commit in
//! `tests/wpt/wpt-commit.txt`. Without `WPT_ROOT` the test skips, so a normal `cargo test`
//! needs no checkout.
//!
//! The baseline records what passes, so a subtest that stops passing is a REGRESSION and fails
//! this test. When behaviour improves it goes stale instead and fails with UNEXPECTED PASS.
//! That is the point - regenerate and commit the diff:
//!
//! ```text
//! cargo run --release -p gosub-wpt -- "$WPT_ROOT" --write-expectations \
//!     $(cd "$WPT_ROOT" && find dom/events html/dom -name '*.html' | sort) \
//!     > tests/wpt/expectations.txt
//! ```

// Panics are how a test helper fails.
#![allow(clippy::panic, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::process::Command;

fn workspace_file(relative: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").join(relative)
}

#[test]
fn suites_match_the_expectations() {
    run_against("tests/wpt/expectations.txt", &[]);
}

/// The same suites on V8, against its own baseline.
#[test]
fn v8_suites_match_the_expectations() {
    run_against("tests/wpt/expectations-v8.txt", &["--engine", "v8"]);
}

fn run_against(baseline: &str, engine: &[&str]) {
    let Ok(wpt_root) = std::env::var("WPT_ROOT") else {
        eprintln!("WPT_ROOT is not set, skipping the WPT conformance run");
        return;
    };
    let expectations = workspace_file(baseline);
    assert!(
        expectations.exists(),
        "missing {} - the expectations file lists the suites to run",
        expectations.display()
    );

    let output = Command::new(env!("CARGO_BIN_EXE_gosub-wpt"))
        .arg(&wpt_root)
        .args(engine)
        .arg("--all")
        .arg("--expect")
        .arg(&expectations)
        .output()
        .expect("running gosub-wpt");

    let report = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() {
        // Only the lines that disagree with the expectations, so the failure is readable.
        let interesting: Vec<&str> = report
            .lines()
            // Every line the runner uses to report a disagreement. `MISSING` has to be here in
            // its own right: it is counted among the regressions but printed under its own name,
            // so a run that fails only because subtests stopped being reported would otherwise
            // panic with an empty list and say nothing about why.
            .filter(|line| {
                line.contains("REGRESSION")
                    || line.contains("MISSING")
                    || line.contains("UNEXPECTED")
                    || line.contains(": CRASH ")
                    || line.contains(": ERROR ")
            })
            .collect();
        // The run itself can die as well: on V8 a panic in a binding aborts the process instead
        // of unwinding to the runner, so there is no CRASH line. Its message is the first
        // `panicked at` on stderr; the backtrace the abort forces comes after it.
        let died = output.status.code().is_none() || interesting.is_empty();
        if died {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let lines: Vec<&str> = stderr.lines().collect();
            let from = lines
                .iter()
                .position(|line| line.contains("panicked at"))
                .unwrap_or(lines.len().saturating_sub(20));
            let end = (from + 20).min(lines.len());
            panic!(
                "gosub-wpt ended ({}) against {baseline}:\n{}\n{}",
                output.status,
                interesting.join("\n"),
                lines[from..end].join("\n")
            );
        }
        panic!("WPT results no longer match {baseline}:\n{}", interesting.join("\n"));
    }
}
