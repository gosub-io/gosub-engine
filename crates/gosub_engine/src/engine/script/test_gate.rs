//! Gates a test can hold a page script at, so it decides when the script ends instead of
//! racing a time limit. A console call whose text is `gate:<name>` waits there until the
//! test opens `<name>`. Names are process-wide: give each test its own.

use std::collections::HashSet;
use std::sync::LazyLock;

use parking_lot::{Condvar, Mutex};

static OPEN: LazyLock<(Mutex<HashSet<String>>, Condvar)> = LazyLock::new(Default::default);

/// Called on the script thread with the text of every console call.
pub(crate) fn pass(text: &str) {
    let Some(name) = text.strip_prefix("gate:") else {
        return;
    };
    let (open, changed) = &*OPEN;
    let mut open = open.lock();
    while !open.contains(name) {
        changed.wait(&mut open);
    }
}

/// Lets every script waiting at `name` go on, and any that reach it later.
pub(crate) fn open(name: &str) {
    let (open, changed) = &*OPEN;
    open.lock().insert(name.to_owned());
    changed.notify_all();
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
        let waiting = std::thread::spawn(|| pass(&format!("gate:{GATE}")));
        drop(OpenOnDrop(GATE));
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !waiting.is_finished() {
            assert!(
                std::time::Instant::now() < deadline,
                "the script still waits at the gate"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
