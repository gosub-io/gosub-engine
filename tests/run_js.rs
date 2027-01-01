//! `run-js` on a file, as a user runs it.

use std::path::PathBuf;
use std::process::Command;

/// Runs `run-js` on a file holding `source`; its stdout.
fn run_js(name: &str, source: &str) -> String {
    let file = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    std::fs::write(&file, source).expect("write the script");

    let out = Command::new(env!("CARGO_BIN_EXE_run-js"))
        .arg(&file)
        .output()
        .expect("spawn run-js");
    assert!(
        out.status.success(),
        "run-js failed on {source:?}:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn prints_the_value() {
    assert_eq!(run_js("number.js", "20 + 22"), "Got Value: 42\n");
    assert_eq!(run_js("object.js", "({a: [1]})"), "Got Value: {\"a\":[1]}\n");
}

#[test]
fn prints_a_bigint_as_its_decimal_text() {
    assert_eq!(run_js("bigint.js", "1n"), "Got Value: 1\n");
    assert_eq!(run_js("negative-bigint.js", "-5n"), "Got Value: -5\n");
}
