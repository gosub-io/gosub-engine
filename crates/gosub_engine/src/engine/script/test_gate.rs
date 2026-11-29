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
