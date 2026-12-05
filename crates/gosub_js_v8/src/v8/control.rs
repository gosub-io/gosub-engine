use std::ffi::c_void;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use v8::IsolateHandle;

/// How V8 is started. V8 is initialized once per process, so the first initialization wins.
#[derive(Clone, Debug, Default)]
pub struct V8Options {
    /// Interpret only. V8 then maps no executable memory.
    pub jitless: bool,
    /// Start no worker threads. Needed where the process may not create threads.
    pub single_threaded: bool,
    /// Further V8 flags, each as it would be given on a command line.
    pub flags: Vec<String>,
}

/// Stops the script a realm is running. Can be used from any thread.
///
/// The request stays pending when no script is running, and then ends the next one.
#[derive(Clone)]
pub struct V8Terminator(IsolateHandle);

impl V8Terminator {
    pub(crate) fn new(isolate: &v8::Isolate) -> Self {
        Self(isolate.thread_safe_handle())
    }

    /// Returns false when the realm is gone.
    pub fn terminate(&self) -> bool {
        self.0.terminate_execution()
    }
}

pub(crate) struct HeapLimit {
    /// The old-generation limit V8 applied, known once the callback ran. Not the configured
    /// limit: V8 gives part of that to the young generation, and rounds a small one up.
    applied: AtomicUsize,
    hit: AtomicBool,
    /// The termination V8 holds was asked for by `near_heap_limit`. Cleared when V8 drops it,
    /// while the limit can stay raised (`hit`).
    ending: AtomicBool,
    isolate: IsolateHandle,
}

impl HeapLimit {
    /// Installs the limit's callback on `isolate`, for a realm, whose scopes reach it
    /// through the isolate.
    pub(crate) fn install(isolate: &mut v8::Isolate) -> Rc<Self> {
        let heap = Rc::new(Self::new(isolate));
        isolate.add_near_heap_limit_callback(near_heap_limit, heap.data());

        heap
    }

    fn new(isolate: &v8::Isolate) -> Self {
        Self {
            applied: AtomicUsize::new(0),
            hit: AtomicBool::new(false),
            ending: AtomicBool::new(false),
            isolate: isolate.thread_safe_handle(),
        }
    }

    fn data(&self) -> *mut c_void {
        self as *const Self as *mut c_void
    }

    /// Whether the running script was ended for reaching the limit.
    pub(crate) fn was_hit(&self) -> bool {
        self.ending.load(Ordering::SeqCst)
    }

    /// V8 dropped the termination: a script that ends from now on was not ended by the heap.
    pub(crate) fn forget_hit(&self) {
        self.ending.store(false, Ordering::SeqCst);
    }

    /// Puts the limit back after `near_heap_limit` raised it. Says whether the script that
    /// ended was ended for reaching it.
    pub(crate) fn restore(&self, isolate: &mut v8::Isolate) -> bool {
        let ending = self.ending.swap(false, Ordering::SeqCst);
        if !self.hit.swap(false, Ordering::SeqCst) {
            return false;
        }

        // collect what the ended script left behind first, or the old limit is exceeded at once
        isolate.low_memory_notification();
        // back to the limit V8 applied: a smaller one is less than the isolate needs after a
        // full collection, and the next allocation is a fatal OOM
        isolate.remove_near_heap_limit_callback(near_heap_limit, self.applied.load(Ordering::SeqCst));
        isolate.add_near_heap_limit_callback(near_heap_limit, self.data());

        ending
    }

    /// Stops V8 from calling back into this before it goes.
    pub(crate) fn uninstall(&self, isolate: &mut v8::Isolate) {
        isolate.remove_near_heap_limit_callback(near_heap_limit, 0);
    }
}

/// V8 calls this when the heap is about to exceed its limit, and aborts the process if the
/// limit is not raised. So end the script and raise the limit to let it unwind - but to at
/// most twice the limit V8 applied. A script that is still allocating by then takes the
/// process down. Seen with the JIT on, where an optimized allocation loop can run past the
/// termination request; not seen jitless.
unsafe extern "C" fn near_heap_limit(data: *mut c_void, current_limit: usize, initial_limit: usize) -> usize {
    // SAFETY: `data` is the `HeapLimit` the isolate's owner keeps until it uninstalls this
    // or drops the isolate.
    let heap = unsafe { &*(data as *const HeapLimit) };
    heap.hit.store(true, Ordering::SeqCst);
    heap.ending.store(true, Ordering::SeqCst);
    heap.isolate.terminate_execution();

    // count from what V8 applied, which `restore` puts back
    heap.applied.store(initial_limit, Ordering::SeqCst);
    let ceiling = initial_limit.saturating_mul(2);
    current_limit
        .saturating_add(initial_limit / 2)
        .min(ceiling)
        .max(current_limit)
}
