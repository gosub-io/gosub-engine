//! Gates a test can hold a page script at, so it decides when the script ends instead of
//! racing a time limit. A console call whose text is `gate:<name>` waits there until the
//! test opens `<name>`.
//!
//! A test can also ask which thread code ran on: a console call whose text is
//! `thread:<name>` notes its thread under `<name>`, as [`note_thread`] does for code a test
//! posts.
//!
//! Gate and thread names are process-wide: give each test its own.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use parking_lot::{Condvar, Mutex};

#[derive(Default)]
struct Gates {
    open: HashSet<String>,
    /// Scripts waiting at each gate, so a test can tell one is there before it opens it.
    waiting: HashMap<String, usize>,
}

static GATES: LazyLock<(Mutex<Gates>, Condvar)> = LazyLock::new(Default::default);

/// Called on the script thread with the text of every console call.
pub(crate) fn pass(text: &str) {
    if let Some(name) = text.strip_prefix("thread:") {
        note_thread(name);
    }
    let Some(name) = text.strip_prefix("gate:") else {
        return;
    };
    let (gates, changed) = &*GATES;
    let mut gates = gates.lock();
    *gates.waiting.entry(name.to_owned()).or_default() += 1;
    while !gates.open.contains(name) {
        changed.wait(&mut gates);
    }
    *gates.waiting.entry(name.to_owned()).or_default() -= 1;
}

/// Lets every script waiting at `name` go on, and any that reach it later.
pub(crate) fn open(name: &str) {
    let (gates, changed) = &*GATES;
    gates.lock().open.insert(name.to_owned());
    changed.notify_all();
}

/// How many scripts wait at `name`.
pub(crate) fn waiting(name: &str) -> usize {
    GATES.0.lock().waiting.get(name).copied().unwrap_or_default()
}

/// A thread as noted: its id and its name.
pub(crate) type Noted = (std::thread::ThreadId, Option<String>);

static THREADS: LazyLock<Mutex<HashMap<String, Noted>>> = LazyLock::new(Default::default);

/// Note the thread this runs on, and its name, under `name`.
pub(crate) fn note_thread(name: &str) {
    let thread = std::thread::current();
    THREADS
        .lock()
        .insert(name.to_owned(), (thread.id(), thread.name().map(str::to_owned)));
}

/// The thread noted under `name`, and its name.
pub(crate) fn thread_of(name: &str) -> Option<Noted> {
    THREADS.lock().get(name).cloned()
}

/// Opens `name` when dropped, so a test that fails before it opens the gate does not leave
/// a script thread waiting at it.
pub(crate) struct OpenOnDrop(pub(crate) &'static str);

impl Drop for OpenOnDrop {
    fn drop(&mut self) {
        open(self.0);
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn a_dropped_guard_lets_a_waiting_script_go() {
        const GATE: &str = "a-dropped-guard-lets-a-waiting-script-go";
        let script = std::thread::spawn(|| pass(&format!("gate:{GATE}")));
        // dropped only once the script waits, or this shows no more than an open gate
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while waiting(GATE) == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "the script never reached the gate"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(OpenOnDrop(GATE));
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !script.is_finished() {
            assert!(
                std::time::Instant::now() < deadline,
                "the script still waits at the gate"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(waiting(GATE), 0);
    }
}
