//! The V8 flags `--jitless` and `--single-threaded` set, through V8's flag implications.
//!
//! V8 checks each flag the command line sets against every implication that changes it, and
//! under `--flag-processing-mode=abort-on-error` (or `exit-on-error`) ends the process on such
//! a conflict. That holds for a flag the host only sets to V8's default (`--maglev`), and for
//! one an implication reaches through other flags (`--single-threaded` turns
//! `--single-threaded-gc` on, which turns `--concurrent-marking` off). So when the engine sets
//! `--jitless` or `--single-threaded`, it leaves these out of the host's flags too
//! (`V8Engine::initialize_with`).
//!
//! A host flag whose own implications go against `--jitless` or `--single-threaded`
//! (`--stress-concurrent-inlining-attach-code` turns `--turbofan` on) is not among these, and still
//! conflicts.
//!
//! Taken from V8 158.1.0 `src/flags/flag-definitions.h`, over every build configuration the
//! header has: a few hold only in some (`--wasm-jitless`, and `--experimental` through it,
//! follow from `--jitless` only where V8 is built with DrumBrake or for tvOS). A test computes
//! the same lists from the header of the v8 crate in use, so a V8 update that changes them
//! fails there.

/// How V8 reads a flag's value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Kind {
    /// On or off: `--name` or `--no-name`, and no value.
    Bool,
    /// A number, after `=` or else in the next word, read with C `strtol`.
    Int,
}

/// A V8 flag. V8 reads `name` with `-` or `_` between words.
#[derive(Clone, Copy, Debug)]
pub(super) struct Flag {
    pub(super) name: &'static str,
    pub(super) kind: Kind,
}

/// The bool flag `name`.
pub(super) const fn flag(name: &'static str) -> Flag {
    Flag { name, kind: Kind::Bool }
}

/// The flags `--jitless` sets, and their aliases (`--opt` is `--turbofan`).
pub(super) const JITLESS: &[Flag] = &[
    flag("additive-safe-int-feedback"),
    flag("always-osr-from-maglev"),
    flag("always-sparkplug"),
    flag("concurrent-sparkplug"),
    // through `--wasm-jitless`, an experimental feature where it is implied
    flag("experimental"),
    flag("function-context-cells"),
    flag("interpreted-frames-native-stack"),
    flag("maglev"),
    flag("maglev-as-top-tier"),
    flag("maglev-future"),
    flag("opt"),
    // a bitset since V8 158; `--turbofan` off sets it to 0
    Flag {
        name: "osr-from-maglev",
        kind: Kind::Int,
    },
    flag("regexp-assemble-from-bytecode"),
    flag("regexp-interpret-all"),
    flag("regexp-jit-all"),
    flag("regexp-tier-up"),
    flag("script-context-cells"),
    flag("sparkplug"),
    flag("stress-maglev"),
    flag("track-field-types"),
    flag("turbofan"),
    flag("turbolev"),
    flag("turbolev-future"),
    flag("turboshaft"),
    flag("wasm-in-js-inlining-body"),
    flag("wasm-in-js-inlining-wrapper"),
    flag("wasm-jitless"),
    flag("wasm-lazy-compilation"),
    flag("wasm-tier-up"),
];

/// The flags `--single-threaded` sets.
pub(super) const SINGLE_THREADED: &[Flag] = &[
    flag("concurrent-array-buffer-sweeping"),
    flag("concurrent-builtin-generation"),
    flag("concurrent-marking"),
    flag("concurrent-minor-ms-marking"),
    flag("concurrent-recompilation"),
    flag("concurrent-sparkplug"),
    flag("concurrent-sweeping"),
    flag("cppheap-concurrent-marking"),
    flag("fuzzing-and-concurrent-recompilation"),
    flag("lazy-compile-dispatcher"),
    flag("maglev-build-code-on-background"),
    flag("maglev-deopt-data-on-background"),
    flag("parallel-compaction"),
    flag("parallel-compile-tasks-for-eager-toplevel"),
    flag("parallel-compile-tasks-for-lazy"),
    flag("parallel-gc-clearing"),
    flag("parallel-marking"),
    flag("parallel-pointer-update"),
    flag("parallel-scavenge"),
    flag("single-threaded-gc"),
    flag("stress-concurrent-allocation"),
    flag("stress-concurrent-inlining"),
    Flag {
        name: "wasm-num-compilation-tasks",
        kind: Kind::Int,
    },
    flag("wasm-sync-tier-up"),
];

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use std::collections::{BTreeMap, BTreeSet};
    use std::path::PathBuf;
    use std::process::Command;

    use super::{Flag, Kind, JITLESS, SINGLE_THREADED};

    /// The target triple of the host, from `rustc -vV`.
    fn host_triple() -> String {
        let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_owned());
        let output = Command::new(rustc).arg("-vV").output().expect("rustc -vV runs");
        let output = String::from_utf8(output.stdout).unwrap();
        output
            .lines()
            .find_map(|line| line.strip_prefix("host: "))
            .expect("rustc -vV names the host")
            .to_owned()
    }

    /// `src/flags/flag-definitions.h` of the v8 crate this crate builds against.
    fn flag_definitions() -> String {
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
        let manifest = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");
        // for the host only: offline, cargo cannot read the manifests of crates for other
        // platforms (objc2) when they were never downloaded, as on CI
        let output = Command::new(cargo)
            .args([
                "metadata",
                "--format-version",
                "1",
                "--offline",
                "--filter-platform",
                &host_triple(),
                "--manifest-path",
                manifest,
            ])
            .output()
            .expect("cargo metadata runs");
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let metadata: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let packages = metadata["packages"].as_array().unwrap();
        // the v8 package gosub_js_v8 depends on, by its id in the resolve graph
        let node = metadata["resolve"]["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| {
                packages
                    .iter()
                    .any(|p| p["id"] == node["id"] && p["name"] == "gosub_js_v8")
            })
            .unwrap();
        let v8 = &node["deps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|dep| dep["name"] == "v8")
            .unwrap()["pkg"];
        let package = packages.iter().find(|p| &p["id"] == v8).unwrap();
        let manifest = PathBuf::from(package["manifest_path"].as_str().unwrap());
        let header = manifest.parent().unwrap().join("v8/src/flags/flag-definitions.h");
        std::fs::read_to_string(&header).unwrap_or_else(|err| panic!("{}: {err}", header.display()))
    }

    /// The header without comments.
    fn strip_comments(source: &str) -> String {
        let mut out = String::with_capacity(source.len());
        let mut rest = source;
        while let Some(start) = rest.find('/') {
            out.push_str(&rest[..start]);
            let tail = &rest[start..];
            if tail.starts_with("//") {
                rest = tail.find('\n').map_or("", |end| &tail[end..]);
            } else if tail.starts_with("/*") {
                rest = tail.find("*/").map_or("", |end| &tail[end + 2..]);
            } else {
                out.push('/');
                rest = &tail[1..];
            }
        }
        out.push_str(rest);
        out
    }

    /// `source` without its preprocessor lines (`#define`, `#if`, ...), each with the lines a
    /// `\\` at the end continues it on: a macro's own body is no call.
    fn strip_directives(source: &str) -> String {
        let mut out = String::with_capacity(source.len());
        let mut continued = false;
        for line in source.lines() {
            let directive = continued || line.trim_start().starts_with('#');
            continued = directive && line.trim_end().ends_with('\\');
            if !directive {
                out.push_str(line);
                out.push('\n');
            }
        }
        out
    }

    /// The calls of `DEFINE_<kind>(args)` in `source`, as (kind, args split at top-level
    /// commas, whitespace collapsed).
    fn calls(source: &str) -> Vec<(String, Vec<String>)> {
        let mut found = Vec::new();
        let mut rest = source;
        while let Some(start) = rest.find("DEFINE_") {
            let tail = &rest[start + "DEFINE_".len()..];
            let kind_len = tail
                .find(|c: char| !(c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'))
                .unwrap_or(tail.len());
            let kind = &tail[..kind_len];
            let after = tail[kind_len..].trim_start();
            rest = &tail[kind_len..];
            if !after.starts_with('(') {
                continue;
            }
            let mut depth = 0;
            let mut args = vec![String::new()];
            for (i, c) in after.char_indices() {
                match c {
                    '(' => {
                        depth += 1;
                        if depth == 1 {
                            continue;
                        }
                    }
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            rest = &after[i + 1..];
                            break;
                        }
                    }
                    ',' if depth == 1 => {
                        args.push(String::new());
                        continue;
                    }
                    _ => {}
                }
                args.last_mut().unwrap().push(c);
            }
            let args = args
                .iter()
                .map(|arg| arg.split_whitespace().collect::<Vec<_>>().join(" "))
                .collect();
            found.push((kind.to_owned(), args));
        }
        found
    }

    /// The `#define`s of `source` that take parameters and make implications, as (name,
    /// parameters, body), with the lines a `\\` at the end continues joined. Not the
    /// implication macros themselves (`DEFINE_*IMPLICATION`).
    fn generators(source: &str) -> Vec<(String, Vec<String>, String)> {
        let mut found = Vec::new();
        let mut lines = source.lines();
        while let Some(line) = lines.next() {
            let Some(define) = line.trim_start().strip_prefix("#define") else {
                continue;
            };
            let mut define = define.trim().to_owned();
            while define.ends_with('\\') {
                define.pop();
                define.push(' ');
                define.push_str(lines.next().unwrap_or_default());
            }
            let Some((name, rest)) = define.split_once('(') else {
                continue;
            };
            let implication_macro = name.starts_with("DEFINE_") && name.ends_with("IMPLICATION");
            if name.contains(' ') || implication_macro || !rest.contains("IMPLICATION(") {
                continue;
            }
            let (params, body) = rest.split_once(')').unwrap();
            let params = params.split(',').map(|param| param.trim().to_owned()).collect();
            found.push((name.to_owned(), params, body.to_owned()));
        }
        found
    }

    /// `body` with each identifier in `params` replaced by the matching one of `args`.
    fn substitute(body: &str, params: &[String], args: &[String]) -> String {
        let mut out = String::with_capacity(body.len());
        let mut word = String::new();
        for c in body.chars().chain(std::iter::once(' ')) {
            if c.is_ascii_alphanumeric() || c == '_' {
                word.push(c);
                continue;
            }
            match params.iter().position(|param| *param == word) {
                Some(i) => out.push_str(args.get(i).map_or("", String::as_str)),
                None => out.push_str(&word),
            }
            word.clear();
            out.push(c);
        }
        out
    }

    /// `calls` with the calls of the generators in it expanded (`DEFINE_DEVELOPER_FLAG(f, ..)`
    /// also makes `DEFINE_IMPLICATION(f, developer_only_features)`), and the flags that an
    /// implication a generator makes has as its condition, where that generator is not called
    /// as `DEFINE_..`: V8 applies those through `FOREACH_*` lists this does not read.
    fn expand(calls: &[(String, Vec<String>)], source: &str) -> (Vec<(String, Vec<String>)>, BTreeSet<String>) {
        let generators = generators(source);
        let mut expanded = calls.to_vec();
        let mut unread = BTreeSet::new();
        for (name, params, body) in &generators {
            let called = name
                .strip_prefix("DEFINE_")
                .is_some_and(|kind| calls.iter().any(|(k, _)| k == kind));
            if called {
                let kind = &name["DEFINE_".len()..];
                for (_, args) in calls.iter().filter(|(k, _)| k == kind) {
                    let generated = super::tests::calls(&substitute(body, params, args));
                    expanded.extend(generated.into_iter().filter(|(k, _)| k.contains("IMPLICATION")));
                }
            } else {
                for (kind, args) in super::tests::calls(body) {
                    let cond = args[0].trim_start_matches('!').trim();
                    if kind.contains("IMPLICATION") && !params.iter().any(|param| param == cond) {
                        unread.insert(cond.to_owned());
                    }
                }
            }
        }
        (expanded, unread)
    }

    /// The value an implication sets, as far as this needs it.
    #[derive(Clone, Debug, PartialEq)]
    enum Value {
        Bool(bool),
        Other,
    }

    /// The flags `start` sets, transitively, through implications that a command-line setting
    /// conflicts with, over every build configuration (`#if` is not read). Weak implications
    /// give way to the command line, so their flags are not in it, though the implications of
    /// those flags are followed. Fails on an implication macro it does not know, and when it
    /// reaches a flag in `unread` (see `expand`) or one not defined by a `DEFINE_` call in
    /// `defined` (a flag a `FOREACH` list defines, whose implications this does not read).
    fn implied_by(
        calls: &[(String, Vec<String>)],
        unread: &BTreeSet<String>,
        defined: &BTreeMap<String, String>,
        start: &str,
    ) -> BTreeSet<String> {
        let mut values: BTreeMap<String, Value> = BTreeMap::from([(start.to_owned(), Value::Bool(true))]);
        let mut strong = BTreeSet::new();
        loop {
            let mut changed = false;
            for (kind, args) in calls {
                if !kind.contains("IMPLICATION") {
                    continue;
                }
                // these set no other flag
                if matches!(
                    kind.as_str(),
                    "GENERIC_IMPLICATION" | "MIN_VALUE_IMPLICATION" | "MAX_VALUE_IMPLICATION"
                ) {
                    continue;
                }
                // a condition is a flag, or `!flag`; other expressions name no flag here
                let (negated, cond) = match args[0].strip_prefix('!') {
                    Some(cond) => (true, cond.trim()),
                    None => (false, args[0].as_str()),
                };
                if !cond.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    continue;
                }
                let is_true = values.get(cond).map(|value| value != &Value::Bool(false));
                let (holds, then) = match kind.as_str() {
                    "IMPLICATION" | "WEAK_IMPLICATION" | "PERF_PROF_IMPLICATION" => {
                        (is_true.map(|t| t != negated), Some(Value::Bool(true)))
                    }
                    "NEG_IMPLICATION" | "WEAK_NEG_IMPLICATION" | "DISABLE_FLAG_IMPLICATION" => {
                        (is_true.map(|t| t != negated), Some(Value::Bool(false)))
                    }
                    "VALUE_IMPLICATION" | "WEAK_VALUE_IMPLICATION" => {
                        let then = match args.get(2).map(String::as_str) {
                            Some("true") => Value::Bool(true),
                            Some("false") => Value::Bool(false),
                            _ => Value::Other,
                        };
                        (is_true.map(|t| t != negated), Some(then))
                    }
                    "NEG_NEG_IMPLICATION" => (is_true.map(|t| !t), Some(Value::Bool(false))),
                    "NEG_VALUE_IMPLICATION" => (is_true.map(|t| !t), Some(Value::Other)),
                    // sets nothing, but a command-line setting of the flag is an error
                    "NOT_EXPLICITLY_SET_IMPLICATION" => (is_true.map(|t| t != negated), None),
                    other => panic!("an implication this does not know: DEFINE_{other}{args:?}"),
                };
                if holds != Some(true) {
                    continue;
                }
                let target = args[1].clone();
                if let Some(then) = then {
                    if !values.contains_key(&target) {
                        values.insert(target.clone(), then);
                        changed = true;
                    }
                }
                if !kind.starts_with("WEAK") && strong.insert(target) {
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        if let Some(flag) = values.keys().find(|flag| unread.contains(*flag)) {
            panic!("{start} reaches {flag}, whose implications come from a FOREACH list this does not read");
        }
        if let Some(flag) = values.keys().find(|flag| !defined.contains_key(*flag)) {
            panic!("{start} reaches {flag}, which no DEFINE_ call defines");
        }
        strong.remove(start);
        strong
    }

    /// How V8 reads each flag of the header (`BOOL`, `INT`, or the macro's own kind), and the
    /// aliases of each flag. Fails on a flag defined with two kinds.
    fn flag_kinds(calls: &[(String, Vec<String>)]) -> (BTreeMap<String, String>, BTreeMap<String, Vec<String>>) {
        let mut kinds: BTreeMap<String, String> = BTreeMap::new();
        let mut aliases: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (kind, args) in calls {
            let Some(name) = args.first() else { continue };
            let read_as = match kind.as_str() {
                "BOOL"
                | "BOOL_READONLY"
                | "DEBUG_BOOL"
                | "DEVELOPER_FLAG"
                | "EXPERIMENTAL_FEATURE"
                | "MAYBE_BOOL"
                | "PERF_PROF_BOOL"
                | "SLOW_TRACING_BOOL"
                | "TEST_ONLY_FLAG" => "BOOL",
                "INT" | "SMI" => "INT",
                "UINT" | "POSITIVE_SMI" | "UINT64" | "SIZE_T" | "FLOAT" | "STRING" => kind.as_str(),
                _ if kind.starts_with("ALIAS_") => {
                    if let Some(target) = args.get(1) {
                        aliases.entry(target.clone()).or_default().push(name.clone());
                    }
                    continue;
                }
                _ => continue,
            };
            if let Some(earlier) = kinds.insert(name.clone(), read_as.to_owned()) {
                assert_eq!(earlier, read_as, "{name} is defined as {earlier} and as {read_as}");
            }
        }
        (kinds, aliases)
    }

    /// The flags `start` implies and their aliases, as (name written with `-`, kind). An alias
    /// is read as its flag. Fails on a flag of a kind the lists cannot hold.
    fn expected(calls: &[(String, Vec<String>)], unread: &BTreeSet<String>, start: &str) -> BTreeSet<(String, Kind)> {
        let (kinds, aliases) = flag_kinds(calls);
        let mut flags = BTreeSet::new();
        for name in implied_by(calls, unread, &kinds, start) {
            let kind = match kinds.get(&name).map(String::as_str) {
                Some("BOOL") => Kind::Bool,
                Some("INT") => Kind::Int,
                other => panic!("{start} implies {name}, of kind {other:?}, which the lists cannot hold"),
            };
            for name in std::iter::once(&name).chain(aliases.get(&name).into_iter().flatten()) {
                let dashed = name.chars().map(|c| if c == '_' { '-' } else { c }).collect();
                flags.insert((dashed, kind));
            }
        }
        flags
    }

    fn listed(flags: &[Flag]) -> BTreeSet<(String, Kind)> {
        flags.iter().map(|flag| (flag.name.to_owned(), flag.kind)).collect()
    }

    #[test]
    fn the_lists_are_what_v8_implies() {
        let source = strip_comments(&flag_definitions());
        let (calls, unread) = expand(&calls(&strip_directives(&source)), &source);
        let jitless = expected(&calls, &unread, "jitless");
        let single_threaded = expected(&calls, &unread, "single_threaded");
        // the header has these, so the parse found its implications
        assert!(jitless.contains(&("maglev".to_owned(), Kind::Bool)));
        assert!(single_threaded.contains(&("concurrent-marking".to_owned(), Kind::Bool)));
        assert_eq!(listed(JITLESS), jitless, "JITLESS");
        assert_eq!(listed(SINGLE_THREADED), single_threaded, "SINGLE_THREADED");
    }
}
