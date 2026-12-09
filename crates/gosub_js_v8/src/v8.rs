use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Once, OnceLock};

use v8::SharedRef;

pub(crate) use control::HeapLimit;
pub use control::{V8Options, V8Terminator};

mod control;

// status of the V8 engine
static V8_INITIALIZING: AtomicBool = AtomicBool::new(false);
static V8_INITIALIZED: Once = Once::new();
/// The platform V8 was initialized with, once it was.
static PLATFORM: OnceLock<SharedRef<v8::Platform>> = OnceLock::new();
/// The options V8 was initialized with, once it was.
static OPTIONS: OnceLock<V8Options> = OnceLock::new();
/// V8 was started with `--expose-gc`, which `V8Scope::collect_garbage_for_testing` needs.
static EXPOSE_GC: AtomicBool = AtomicBool::new(false);

/// Whether `flags`, joined with spaces, ask for `gc()`: one element may hold several flags,
/// and the last of `--expose-gc`, `--expose-gc-as` and `--no-expose-gc` wins. As in V8, a
/// flag starts with one or two `-`, `-` and `_` are the same, and `no` may be followed by
/// either.
///
/// V8 may still read the string otherwise: a flag that takes a value takes the next word when
/// it has no `=`, and `--` or a flag it does not know ends its parse. So when this says yes,
/// `initialize_with` passes `--expose-gc` to V8 on its own.
fn exposes_gc(flags: &[String]) -> bool {
    flags
        .iter()
        .flat_map(|flags| flags.split_whitespace())
        .fold(false, |exposed, flag| {
            // a word without a `-` is no flag (a value, for V8, or nothing)
            let Some(name) = flag.strip_prefix('-') else {
                return exposed;
            };
            let name = name.strip_prefix('-').unwrap_or(name);
            let (name, _) = name.split_once('=').unwrap_or((name, ""));
            let (negated, name) = match name.strip_prefix("no") {
                Some(rest) => (true, rest.strip_prefix(['-', '_']).unwrap_or(rest)),
                None => (false, name),
            };
            if flag_is(name, "expose-gc") || (!negated && flag_is(name, "expose-gc-as")) {
                !negated
            } else {
                exposed
            }
        })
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

            if !options.flags.is_empty() {
                v8::V8::set_flags_from_string(&options.flags.join(" "));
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
            // Sparkplug and Maglev otherwise build code objects on worker threads. An allocation
            // there that fails calls the near-heap-limit callback (`HeapLimit`) on that thread,
            // in a handle scope V8 opens on the isolate while the realm's thread runs it. After
            // the host's flags, so that none of them turns it back on.
            v8::V8::set_flags_from_string("--no-concurrent-sparkplug --no-maglev-build-code-on-background");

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
    use crate::v8::V8_INITIALIZED;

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
}
