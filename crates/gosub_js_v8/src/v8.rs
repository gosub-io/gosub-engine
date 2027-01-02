use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Once, OnceLock};

use v8::SharedRef;

pub(crate) use control::{buffer_allocator, HeapLimit};
pub use control::{V8Options, V8Terminator};
use implied::{flag, Flag, Kind};

mod control;
mod implied;

// status of the V8 engine
static V8_INITIALIZING: AtomicBool = AtomicBool::new(false);
static V8_INITIALIZED: Once = Once::new();
/// The platform V8 was initialized with, once it was.
static PLATFORM: OnceLock<SharedRef<v8::Platform>> = OnceLock::new();
/// The options V8 was initialized with, once it was.
static OPTIONS: OnceLock<V8Options> = OnceLock::new();
/// V8 was started with `--expose-gc`, which `V8Scope::collect_garbage_for_testing` needs.
static EXPOSE_GC: AtomicBool = AtomicBool::new(false);

/// Flags V8 always runs with off, whatever the host's flags say (`V8Engine::initialize_with`).
///
/// Sparkplug and Maglev otherwise build code objects on worker threads. An allocation there
/// that fails calls the near-heap-limit callback (`HeapLimit`) on that thread, in a handle
/// scope V8 opens on the isolate while the realm's thread runs it.
///
/// Turboshaft's loop unrolling drops the stack check of each loop it counts fewer than 5000
/// iterations for, and when such a loop has no check of its own it drops the next one: the
/// enclosing loop's. `for (;;) new Array(1000).fill(0)` then never sees a termination request,
/// from the terminator or from `HeapLimit`.
const OFF_FLAGS: &[&str] = &[
    "concurrent-sparkplug",
    "maglev-build-code-on-background",
    "turboshaft-loop-unrolling",
];

/// Set to 0 by `initialize_with`: V8 then has no size past which it aborts for memory outside
/// its heap.
const MAX_REASONABLE_FLAG: &str = "external-memory-max-reasonable-size";

/// Whether `flags`, joined with spaces, ask for `gc()`: one element may hold several flags,
/// and the last of `--expose-gc`, `--expose-gc-as` and `--no-expose-gc` wins.
///
/// V8 may still read the string otherwise: a flag that takes a value takes the next word when
/// it has no `=`, and `--` or a flag it does not know ends its parse. So when this says yes,
/// `initialize_with` passes `--expose-gc` to V8 on its own.
fn exposes_gc(flags: &[String]) -> bool {
    flags
        .iter()
        .flat_map(|flags| flags.split_whitespace())
        .fold(false, |exposed, word| match flag_name(word) {
            Some((name, negated)) if flag_is(name, "expose-gc") || (!negated && flag_is(name, "expose-gc-as")) => {
                !negated
            }
            _ => exposed,
        })
}

/// The flags `initialize_with` sets after the host's flags: `OFF_FLAGS`, `MAX_REASONABLE_FLAG`, and `jitless` and
/// `single-threaded` when `options` ask for them, with the flags those two imply.
fn flags_set_after_the_host(options: &V8Options) -> Vec<Flag> {
    let mut flags: Vec<Flag> = OFF_FLAGS.iter().copied().map(flag).collect();
    flags.push(Flag {
        name: MAX_REASONABLE_FLAG,
        kind: Kind::Int,
    });
    if options.jitless {
        flags.push(flag("jitless"));
        flags.extend_from_slice(implied::JITLESS);
    }
    if options.single_threaded {
        flags.push(flag("single-threaded"));
        flags.extend_from_slice(implied::SINGLE_THREADED);
    }
    flags
}

/// `flags`, joined with spaces, without the words that set one of `names`, on or off.
///
/// `initialize_with` sets those after the host's flags, or they follow from one it sets. A
/// host flag that sets one of them too would be a command-line setting the engine's
/// contradicts, and under `--flag-processing-mode=abort-on-error` (or `exit-on-error`) V8
/// ends the process on that. A bool flag never takes the next word as its value, so dropping
/// such a word leaves the others as they were, unless V8 would have read it as the value of
/// the flag before it. Given a value (`=`), V8 sets a bool flag, reports the value and ends
/// its parse there, so the words after it go too; V8 then prints no such report. A flag that
/// takes a value goes with its value: after `=`, or else the next word. V8 ends its parse
/// there too when that value is not a number, or the flag has `no` in front.
fn without_flags(flags: &[String], names: &[Flag]) -> String {
    let flags = flags.join(" ");
    // V8 reads the string up to its first NUL
    let flags = flags.split('\0').next().unwrap_or_default();
    let mut kept = Vec::new();
    // split as V8 does (C `isspace`)
    let mut words = flags
        .split(|c: char| c.is_ascii_whitespace() || c == '\x0b')
        .filter(|word| !word.is_empty());
    while let Some(word) = words.next() {
        let Some((name, negated)) = flag_name(word) else {
            kept.push(word);
            continue;
        };
        match names.iter().find(|flag| flag_is(name, flag.name)).map(|flag| flag.kind) {
            Some(Kind::Int) => {
                let value = match word.split_once('=') {
                    Some((_, value)) => Some(value),
                    None => words.next(),
                };
                if negated || !value.is_some_and(is_strtol_number) {
                    break;
                }
            }
            Some(Kind::Bool) => {
                if word.contains('=') {
                    break;
                }
            }
            None => kept.push(word),
        }
    }
    kept.join(" ")
}

/// The name of the flag `word` sets and whether it has `no` in front, as V8 reads it: a flag
/// starts with one or two `-`, `no` may be followed by `-` or `_`, and a value follows `=`.
/// `None` for a word without a `-`, which is no flag (a value, for V8, or nothing).
fn flag_name(word: &str) -> Option<(&str, bool)> {
    let name = word.strip_prefix('-')?;
    let name = name.strip_prefix('-').unwrap_or(name);
    let (name, _) = name.split_once('=').unwrap_or((name, ""));
    Some(match name.strip_prefix("no") {
        Some(rest) => (rest.strip_prefix(['-', '_']).unwrap_or(rest), true),
        None => (name, false),
    })
}

/// Whether C `strtol` reads all of `value` as a number in base 10, as V8 needs for an int
/// flag: an optional sign, then digits, or nothing at all. (`value` has no whitespace.)
fn is_strtol_number(value: &str) -> bool {
    let digits = value.strip_prefix(['+', '-']).unwrap_or(value);
    value.is_empty() || (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
}

/// Whether `name` is the V8 flag `flag` (written with `-`).
fn flag_is(name: &str, flag: &str) -> bool {
    name.len() == flag.len()
        && name
            .bytes()
            .zip(flag.bytes())
            .all(|(a, b)| a == b || (a == b'_' && b == b'-'))
}

//V8 keeps track of the state internally, so this is just a dummy struct for the wrapper
pub struct V8Engine;

impl Default for V8Engine {
    fn default() -> Self {
        Self::new()
    }
}

const MAX_V8_INIT_SECONDS: u64 = 10;

impl V8Engine {
    pub fn initialize() {
        Self::initialize_with(&V8Options::default());
    }

    /// Returns false when V8 was already initialized, in which case `options` had no effect.
    #[allow(clippy::panic)] // deliberate fail-fast: a hung V8 initialization cannot be recovered from
    pub fn initialize_with(options: &V8Options) -> bool {
        let mut wait_time = MAX_V8_INIT_SECONDS * 1000;

        if V8_INITIALIZING.load(Ordering::SeqCst) {
            while !V8_INITIALIZED.is_completed() {
                std::thread::sleep(std::time::Duration::from_millis(10));
                wait_time -= 10;
                if wait_time <= 9 {
                    panic!("V8 initialization timed out after {MAX_V8_INIT_SECONDS} seconds");
                }
            }
            return false;
        }

        let mut applied = false;

        V8_INITIALIZED.call_once(|| {
            V8_INITIALIZING.store(true, Ordering::SeqCst);

            let flags = without_flags(&options.flags, &flags_set_after_the_host(options));
            if !flags.is_empty() {
                v8::V8::set_flags_from_string(&flags);
            }
            // each on its own, after the host's flags: in the same string, the last of those
            // could take it as its value, and `--` or an unknown flag would end the parse
            // before it
            if options.jitless {
                v8::V8::set_flags_from_string("--jitless");
            }
            if options.single_threaded {
                v8::V8::set_flags_from_string("--single-threaded");
            }
            let expose_gc = exposes_gc(&options.flags);
            if expose_gc {
                // on its own, so that no flag before it can take it as its value
                v8::V8::set_flags_from_string("--expose-gc");
            }
            // after the host's flags, which do not set them (`without_flags`)
            let off = OFF_FLAGS.iter().map(|flag| format!("--no-{flag}")).collect::<Vec<_>>();
            v8::V8::set_flags_from_string(&off.join(" "));
            // V8 aborts for an array buffer of 32 GiB or more that it allocates itself, which a
            // realm with a heap limit refuses (`limit_resizable_buffers`): this is in case one
            // gets past that. A realm without a limit is not limited here either.
            v8::V8::set_flags_from_string(&format!("--{MAX_REASONABLE_FLAG}=0"));

            // V8 otherwise opens /dev/urandom for every isolate and context
            v8::V8::set_entropy_source(|buf| getrandom::fill(buf).is_ok());

            let platform = if options.single_threaded {
                v8::new_single_threaded_default_platform(false)
            } else {
                //https://github.com/denoland/rusty_v8/issues/1381
                v8::new_unprotected_default_platform(0, false)
            }
            .make_shared();
            v8::V8::initialize_platform(platform.clone());
            v8::V8::initialize();
            // A realm makes its own cppgc heap on this platform (`V8Realm::new`). No
            // `cppgc::initialize_process`: `V8::initialize` did that, and a second call aborts.
            let _ = PLATFORM.set(platform);
            let _ = OPTIONS.set(options.clone());
            EXPOSE_GC.store(expose_gc, Ordering::SeqCst);
            V8_INITIALIZING.store(false, Ordering::SeqCst);
            applied = true;
        });

        applied
    }

    pub fn new() -> Self {
        Self::initialize();
        Self
    }

    /// The options V8 was initialized with; `None` before it is initialized.
    pub(crate) fn options() -> Option<V8Options> {
        OPTIONS.get().cloned()
    }

    /// The platform V8 runs on; `None` before it is initialized.
    pub(crate) fn platform() -> Option<SharedRef<v8::Platform>> {
        PLATFORM.get().cloned()
    }

    pub(crate) fn gc_exposed() -> bool {
        EXPOSE_GC.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use crate::v8::{V8Options, V8_INITIALIZED};

    #[test]
    fn v8_engine_initialization() {
        let _engine = crate::v8::V8Engine::new();

        assert!(V8_INITIALIZED.is_completed());
    }

    #[test]
    fn expose_gc_is_found_in_any_flag_string() {
        let flags = |flags: &[&str]| flags.iter().map(|flag| (*flag).to_owned()).collect::<Vec<_>>();
        assert!(!crate::v8::exposes_gc(&flags(&[])));
        assert!(crate::v8::exposes_gc(&flags(&["--expose-gc"])));
        assert!(crate::v8::exposes_gc(&flags(&["--expose_gc"])));
        assert!(crate::v8::exposes_gc(&flags(&["--expose-gc --allow-natives-syntax"])));
        assert!(crate::v8::exposes_gc(&flags(&["--allow-natives-syntax  --expose-gc"])));
        assert!(!crate::v8::exposes_gc(&flags(&["--expose-gc", "--no-expose-gc"])));
        assert!(!crate::v8::exposes_gc(&flags(&["--expose-gc --noexpose_gc"])));
        assert!(crate::v8::exposes_gc(&flags(&["--no-expose-gc", "--expose-gc"])));
        assert!(!crate::v8::exposes_gc(&flags(&["--expose-gc --no_expose_gc"])));
        assert!(!crate::v8::exposes_gc(&flags(&["--expose-gc", "--no_expose-gc"])));
        // V8: `--expose-gc-as` implies `--expose-gc`
        assert!(crate::v8::exposes_gc(&flags(&["--expose-gc-as=collect"])));
        assert!(!crate::v8::exposes_gc(&flags(&["--expose-gc-ass"])));
        assert!(crate::v8::exposes_gc(&flags(&["-expose-gc"])));
        assert!(!crate::v8::exposes_gc(&flags(&["---expose-gc"])));
        assert!(!crate::v8::exposes_gc(&flags(&["expose-gc"])));
        assert!(!crate::v8::exposes_gc(&flags(&["--logfile expose-gc"])));
    }

    #[test]
    fn off_flags_are_taken_out_of_the_host_flags() {
        let without = |flags: &[&str]| {
            crate::v8::without_flags(
                &flags.iter().map(|flag| (*flag).to_owned()).collect::<Vec<_>>(),
                &crate::v8::flags_set_after_the_host(&V8Options::default()),
            )
        };
        assert_eq!(without(&[]), "");
        assert_eq!(without(&["--concurrent-sparkplug"]), "");
        assert_eq!(without(&["--maglev-build-code-on-background"]), "");
        assert_eq!(without(&["--turboshaft-loop-unrolling"]), "");
        // every spelling V8 takes, on or off
        assert_eq!(without(&["--concurrent_sparkplug -concurrent-sparkplug"]), "");
        assert_eq!(without(&["--no-concurrent-sparkplug --noconcurrent-sparkplug"]), "");
        assert_eq!(
            without(&["--no_maglev_build_code_on_background -nomaglev-build_code-on-background"]),
            ""
        );
        assert_eq!(
            without(&["-turboshaft_loop-unrolling --no_turboshaft-loop_unrolling"]),
            ""
        );
        // V8 sets a bool flag given a value, reports the value and reads no further
        assert_eq!(
            without(&["--expose-gc --concurrent-sparkplug=false --jitless"]),
            "--expose-gc"
        );
        assert_eq!(without(&["--no-concurrent-sparkplug=1", "--jitless"]), "");
        assert_eq!(without(&["--maglev-build-code-on-background=true"]), "");
        // nor past a NUL
        assert_eq!(without(&["--expose-gc\0junk --jitless"]), "--expose-gc");
        assert_eq!(without(&["--concurrent-sparkplug\0junk"]), "");
        // the other words stay, in order, with V8's whitespace between words
        assert_eq!(
            without(&[
                "--flag-processing-mode=abort-on-error\t--concurrent-sparkplug\n--expose-gc",
                " --logfile  log.txt\x0b--maglev-build-code-on-background ",
            ]),
            "--flag-processing-mode=abort-on-error --expose-gc --logfile log.txt"
        );
        // not these flags
        assert_eq!(
            without(&["--concurrent-sparkplug-max-threads=2 --concurrent-sparkplug-high-priority-threads"]),
            "--concurrent-sparkplug-max-threads=2 --concurrent-sparkplug-high-priority-threads"
        );
        assert_eq!(without(&["---concurrent-sparkplug"]), "---concurrent-sparkplug");
        assert_eq!(without(&["concurrent-sparkplug"]), "concurrent-sparkplug");
        assert_eq!(without(&["--No-concurrent-sparkplug"]), "--No-concurrent-sparkplug");
    }

    #[test]
    fn jitless_and_single_threaded_are_taken_out_when_the_engine_sets_them() {
        let without = |jitless: bool, single_threaded: bool, flags: &str| {
            let options = V8Options {
                jitless,
                single_threaded,
                flags: vec![flags.to_owned()],
            };
            crate::v8::without_flags(&options.flags, &crate::v8::flags_set_after_the_host(&options))
        };
        let flags = "--no-jitless --nojitless --no_single_threaded -single-threaded --expose-gc";
        assert_eq!(without(true, true, flags), "--expose-gc");
        assert_eq!(
            without(true, false, flags),
            "--no_single_threaded -single-threaded --expose-gc"
        );
        assert_eq!(without(false, true, flags), "--no-jitless --nojitless --expose-gc");
        assert_eq!(without(false, false, flags), flags);
        // the off flags go either way
        assert_eq!(without(false, false, "--concurrent-sparkplug --jitless"), "--jitless");
        // a value ends V8's parse, as for the off flags
        assert_eq!(
            without(true, false, "--expose-gc --jitless=false --no-jitless"),
            "--expose-gc"
        );
        // not these flags
        let flags = "--wasm-jitless-if-available-for-testing --single-threaded-gc-in-background";
        assert_eq!(without(true, true, flags), flags);
    }

    #[test]
    fn flags_jitless_and_single_threaded_imply_are_taken_out_when_the_engine_sets_them() {
        let without = |jitless: bool, single_threaded: bool, flags: &str| {
            let options = V8Options {
                jitless,
                single_threaded,
                flags: vec![flags.to_owned()],
            };
            crate::v8::without_flags(&options.flags, &crate::v8::flags_set_after_the_host(&options))
        };
        // directly, through another flag, and by an alias (`--opt` is `--turbofan`)
        let flags = "--maglev --no-sparkplug --osr_from_maglev=1 --opt --expose-gc";
        assert_eq!(without(true, false, flags), "--expose-gc");
        assert_eq!(without(false, true, flags), flags);
        let flags = "--concurrent-recompilation --concurrent_marking --nosingle-threaded-gc --expose-gc";
        assert_eq!(without(false, true, flags), "--expose-gc");
        assert_eq!(without(true, false, flags), flags);
        assert_eq!(without(false, false, flags), flags);
        // a flag that takes a value goes with it, given after `=` or as the next word, and
        // the parse goes on after it
        assert_eq!(
            without(false, true, "--wasm-num-compilation-tasks=4 --expose-gc"),
            "--expose-gc"
        );
        assert_eq!(
            without(false, true, "--wasm-num-compilation-tasks 4 --expose-gc"),
            "--expose-gc"
        );
        assert_eq!(
            without(false, false, "--wasm-num-compilation-tasks 4 --expose-gc"),
            "--wasm-num-compilation-tasks 4 --expose-gc"
        );
        // a bool flag given a value still ends V8's parse
        assert_eq!(
            without(true, false, "--expose-gc --maglev=false --sparkplug"),
            "--expose-gc"
        );
        // and so does an int flag whose value V8 cannot read, or with `no` in front
        for flags in [
            "--wasm_num_compilation_tasks abc --allow-natives-syntax",
            "--wasm-num-compilation-tasks=4x --allow-natives-syntax",
            "--wasm-num-compilation-tasks=0x10 --allow-natives-syntax",
            "--wasm-num-compilation-tasks=+ --allow-natives-syntax",
            "--no-wasm-num-compilation-tasks=4 --allow-natives-syntax",
            "--nowasm-num-compilation-tasks 4 --allow-natives-syntax",
        ] {
            assert_eq!(without(false, true, flags), "", "{flags}");
        }
        for flags in [
            "--wasm-num-compilation-tasks=-4 --allow-natives-syntax",
            "--wasm-num-compilation-tasks=+4 --allow-natives-syntax",
            "--wasm-num-compilation-tasks= --allow-natives-syntax",
        ] {
            assert_eq!(without(false, true, flags), "--allow-natives-syntax", "{flags}");
        }
        // the last word, without its value
        assert_eq!(
            without(false, true, "--expose-gc --wasm-num-compilation-tasks"),
            "--expose-gc"
        );
        // both options: both lists go
        assert_eq!(
            without(
                true,
                true,
                "--maglev --concurrent-marking --opt --single-threaded-gc --expose-gc"
            ),
            "--expose-gc"
        );
    }
}
