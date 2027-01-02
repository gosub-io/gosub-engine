use std::alloc::Layout;
use std::ffi::c_void;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use v8::IsolateHandle;

/// How V8 is started. V8 is initialized once per process, so the first initialization wins.
#[derive(Clone, Debug, Default)]
pub struct V8Options {
    /// Interpret only. V8 then maps no executable memory.
    pub jitless: bool,
    /// Start no worker threads. Needed where the process may not create threads.
    pub single_threaded: bool,
    /// Further V8 flags, each as it would be given on a command line. Code objects are built
    /// on the realm's thread, and Turboshaft does not unroll JS loops, whatever these say
    /// (`V8Engine::initialize_with`): the engine drops `--concurrent-sparkplug`,
    /// `--maglev-build-code-on-background` and `--turboshaft-loop-unrolling`, in any spelling,
    /// from them and turns all three off. With `jitless` or `single_threaded`, it also drops
    /// `--jitless` or `--single-threaded` and every flag that one implies (`--maglev`,
    /// `--concurrent-marking`, ...). A flag whose own implications go against those two
    /// (`--stress-concurrent-inlining-attach-code`) is kept, and can still make V8 refuse to start.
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
    /// `hit` was set once, and is not put back (`HeapLimit::reached`).
    reached: AtomicBool,
    /// The termination V8 holds was asked for by `near_heap_limit`. Cleared when V8 drops it,
    /// while the limit can stay raised (`hit`).
    ending: AtomicBool,
    /// `restore` is collecting. No script runs that a call to `near_heap_limit` could end.
    restoring: AtomicBool,
    /// The realm's array buffer allocator refused a buffer since the last collection started
    /// (`buffer_allocator`).
    buffer_refused: Arc<AtomicBool>,
    isolate: IsolateHandle,
    #[cfg(test)]
    thread: std::thread::ThreadId,
    #[cfg(test)]
    off_thread: AtomicUsize,
}

impl HeapLimit {
    /// Installs the limit's callback on `isolate`, for a realm, whose scopes reach it
    /// through the isolate. `buffer_refused` is the one its array buffer allocator was made
    /// with.
    pub(crate) fn install(isolate: &mut v8::Isolate, buffer_refused: Arc<AtomicBool>) -> Rc<Self> {
        let heap = Rc::new(Self::new(isolate, buffer_refused));
        isolate.add_near_heap_limit_callback(near_heap_limit, heap.data());
        isolate.add_gc_prologue_callback(collecting, heap.data(), v8::GCType::kGCTypeAll);

        heap
    }

    fn new(isolate: &v8::Isolate, buffer_refused: Arc<AtomicBool>) -> Self {
        Self {
            applied: AtomicUsize::new(0),
            hit: AtomicBool::new(false),
            reached: AtomicBool::new(false),
            ending: AtomicBool::new(false),
            restoring: AtomicBool::new(false),
            buffer_refused,
            isolate: isolate.thread_safe_handle(),
            #[cfg(test)]
            thread: std::thread::current().id(),
            #[cfg(test)]
            off_thread: AtomicUsize::new(0),
        }
    }

    fn data(&self) -> *mut c_void {
        self as *const Self as *mut c_void
    }

    /// Whether a script of the realm was ever ended for reaching the limit.
    pub(crate) fn reached(&self) -> bool {
        self.reached.load(Ordering::SeqCst)
    }

    /// Whether the running script was ended for reaching the limit.
    pub(crate) fn was_hit(&self) -> bool {
        self.ending.load(Ordering::SeqCst)
    }

    /// The termination is gone: V8 dropped it, or the realm cancelled a request no script will
    /// see (`V8Scope::take_hit_past_limit`). A script that ends from now on was not ended by
    /// the heap.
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

        // collect what the ended script left behind first, or the old limit is exceeded at once.
        // V8 checks the limit at the end of that collection and can call `near_heap_limit`.
        self.restoring.store(true, Ordering::SeqCst);
        isolate.low_memory_notification();
        self.restoring.store(false, Ordering::SeqCst);
        // back to the limit V8 applied: a smaller one is less than the isolate needs after a
        // full collection, and the next allocation is a fatal OOM
        isolate.remove_near_heap_limit_callback(near_heap_limit, self.applied.load(Ordering::SeqCst));
        isolate.add_near_heap_limit_callback(near_heap_limit, self.data());

        ending
    }

    /// Stops V8 from calling back into this before it goes.
    pub(crate) fn uninstall(&self, isolate: &mut v8::Isolate) {
        isolate.remove_near_heap_limit_callback(near_heap_limit, 0);
        isolate.remove_gc_prologue_callback(collecting, self.data());
    }
}

/// The least `near_heap_limit` raises the limit by. V8 does not say how much it needs, and
/// some allocations do not look at the request to end the script: the table a fill of a
/// dictionary-mode array grows is one allocation, which needed a step of more than 128 MiB
/// (V8 throws for a bigger table). With half of a small limit as the step, that aborts the
/// process.
const MIN_RAISE: usize = 256 << 20;

/// How far past the limit V8 applied `near_heap_limit` raises it, at least. Room for a second
/// such allocation that starts near the limit: a script that keeps the first one's array and
/// fills another went past twice a 512 MiB limit.
const MIN_HEADROOM: usize = 4 * MIN_RAISE;

/// V8 calls this when the heap is about to exceed its limit, and aborts the process if the
/// limit is not raised. So end the script and raise the limit to let it unwind: by half the
/// limit V8 applied or `MIN_RAISE`, to at most twice that limit or `MIN_HEADROOM` past it. A
/// script that is still allocating by then takes the process down. Seen with the JIT on at
/// V8's smallest heap, where an optimized loop sees the request only when its interrupt budget
/// runs out (not seen jitless).
unsafe extern "C" fn near_heap_limit(data: *mut c_void, current_limit: usize, initial_limit: usize) -> usize {
    // SAFETY: `data` is the `HeapLimit` the isolate's owner keeps until it uninstalls this
    // or drops the isolate.
    let heap = unsafe { &*(data as *const HeapLimit) };
    #[cfg(test)]
    if std::thread::current().id() != heap.thread {
        heap.off_thread.fetch_add(1, Ordering::SeqCst);
    }
    // V8 asks this before its last-resort collection for an array buffer it could not
    // allocate, too. The heap is not at its limit then: the buffer was over its own, and is
    // a `RangeError` if that collection frees too little.
    if heap.buffer_refused.swap(false, Ordering::SeqCst) {
        return current_limit;
    }
    // a request made while `restore` collects would end the next script instead
    if !heap.restoring.load(Ordering::SeqCst) {
        heap.hit.store(true, Ordering::SeqCst);
        heap.reached.store(true, Ordering::SeqCst);
        heap.ending.store(true, Ordering::SeqCst);
        heap.isolate.terminate_execution();
    }

    // count from what V8 applied, which `restore` puts back
    heap.applied.store(initial_limit, Ordering::SeqCst);
    let ceiling = initial_limit
        .saturating_mul(2)
        .max(initial_limit.saturating_add(MIN_HEADROOM));
    current_limit
        .saturating_add((initial_limit / 2).max(MIN_RAISE))
        .min(ceiling)
        .max(current_limit)
}

/// The alignment of an array buffer's memory: what `malloc` gives, which V8's own allocator
/// uses.
const BUFFER_ALIGN: usize = 16;

/// Allocates the memory of a realm's array buffers, at most `cap` bytes of it at a time. V8
/// takes a failed allocation as a `RangeError`, after a collection to free buffers that are
/// no longer reachable. Without it, V8 allocates whatever a script asks for, and aborts the
/// process for a buffer of 32 GiB or more.
/// `refused` is set for each buffer it refuses, for the realm's `HeapLimit`.
pub(crate) fn buffer_allocator(cap: usize, refused: Arc<AtomicBool>) -> v8::UniqueRef<v8::Allocator> {
    let budget = Arc::new(Buffers {
        used: AtomicUsize::new(0),
        cap,
        refused,
    });
    // SAFETY: the handle is an `Arc` of the type the vtable takes, given back in `drop_buffers`
    unsafe { v8::new_rust_allocator(Arc::into_raw(budget), &BUFFERS) }
}

/// What the array buffers of a realm use. Shared with V8's sweeper threads, which free them.
struct Buffers {
    used: AtomicUsize,
    cap: usize,
    refused: Arc<AtomicBool>,
}

impl Buffers {
    fn allocate(&self, len: usize, zeroed: bool) -> *mut c_void {
        let Ok(layout) = Layout::from_size_align(len.max(1), BUFFER_ALIGN) else {
            return std::ptr::null_mut();
        };
        // `len` fits a `Layout` (at most `isize::MAX`) and what is in use stays near `cap`: no overflow
        let used = self.used.fetch_add(len, Ordering::SeqCst) + len;
        if used > self.cap {
            self.used.fetch_sub(len, Ordering::SeqCst);
            self.refused.store(true, Ordering::SeqCst);
            return std::ptr::null_mut();
        }
        // SAFETY: `layout` has a size of at least 1
        let data = unsafe {
            if zeroed {
                std::alloc::alloc_zeroed(layout)
            } else {
                std::alloc::alloc(layout)
            }
        };
        if data.is_null() {
            self.used.fetch_sub(len, Ordering::SeqCst);
        }
        data.cast()
    }
}

static BUFFERS: v8::RustAllocatorVtable<Buffers> = v8::RustAllocatorVtable {
    allocate: allocate_buffer,
    allocate_uninitialized: allocate_uninitialized_buffer,
    free: free_buffer,
    drop: drop_buffers,
    // V8's own maximum; `allocate` applies the cap
    max_allocation_size: None,
};

unsafe extern "C" fn allocate_buffer(buffers: &Buffers, len: usize) -> *mut c_void {
    buffers.allocate(len, true)
}

unsafe extern "C" fn allocate_uninitialized_buffer(buffers: &Buffers, len: usize) -> *mut c_void {
    buffers.allocate(len, false)
}

unsafe extern "C" fn free_buffer(buffers: &Buffers, data: *mut c_void, len: usize) {
    if data.is_null() {
        return;
    }
    // SAFETY: allocated by `Buffers::allocate` with this length (V8 frees a buffer with the
    // length it asked for), so the layout was valid then
    unsafe { std::alloc::dealloc(data.cast(), Layout::from_size_align_unchecked(len.max(1), BUFFER_ALIGN)) };
    buffers.used.fetch_sub(len, Ordering::SeqCst);
}

unsafe extern "C" fn drop_buffers(buffers: *const Buffers) {
    // SAFETY: the `Arc` that `buffer_allocator` gave V8; V8 drops the allocator once
    drop(unsafe { Arc::from_raw(buffers) });
}

/// A collection starts. A buffer refused before it is not what a call to `near_heap_limit` after
/// it is about: V8 makes that call for the heap after a collection, and for a buffer between
/// the refusal and the next collection.
unsafe extern "C" fn collecting(
    _isolate: v8::UnsafeRawIsolatePtr,
    _type: v8::GCType,
    _flags: v8::GCCallbackFlags,
    data: *mut c_void,
) {
    // SAFETY: `data` is the `HeapLimit` the isolate's owner keeps until it uninstalls this
    let heap = unsafe { &*(data as *const HeapLimit) };
    heap.buffer_refused.store(false, Ordering::SeqCst);
}

#[cfg(test)]
thread_local! {
    static REACHED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
impl HeapLimit {
    /// Has each full collection that `restore` runs call `near_heap_limit`, as V8 does when
    /// that collection ends near the limit. No script gets there reliably by allocating.
    pub(crate) fn reach_on_restore(&self, isolate: &mut v8::Isolate) {
        REACHED.set(0);
        isolate.add_gc_epilogue_callback(reach_the_limit, self.data(), v8::GCType::kGCTypeAll);
    }

    /// Says how often `near_heap_limit` was called since `reach_on_restore`. Call it after the
    /// limit was put back: it checks that no hit was left behind.
    pub(crate) fn stop_reaching_on_restore(&self, isolate: &mut v8::Isolate) -> usize {
        isolate.remove_gc_epilogue_callback(reach_the_limit, self.data());
        assert!(
            !self.hit.load(Ordering::SeqCst),
            "the limit was hit again while it was put back"
        );
        REACHED.get()
    }

    /// How often V8 called `near_heap_limit` on another thread than the one that installed it.
    pub(crate) fn reached_off_thread(&self) -> usize {
        self.off_thread.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
unsafe extern "C" fn reach_the_limit(
    _isolate: v8::UnsafeRawIsolatePtr,
    _type: v8::GCType,
    flags: v8::GCCallbackFlags,
    data: *mut c_void,
) {
    // the collection `restore` runs; not V8's last resort for a script that runs into the
    // limit, which collects all available garbage too
    let all = v8::GCCallbackFlags::kGCCallbackFlagCollectAllAvailableGarbage;
    let last = v8::GCCallbackFlags::kGCCallbackFlagLastResort;
    if flags & all != all || flags & last == last {
        return;
    }
    // SAFETY: `data` is the `HeapLimit` given to `reach_on_restore`, which the test keeps
    let heap = unsafe { &*(data as *const HeapLimit) };
    let applied = heap.applied.load(Ordering::SeqCst);
    if applied > 0 {
        // SAFETY: as above
        unsafe { near_heap_limit(data, applied, applied) };
        REACHED.set(REACHED.get() + 1);
    }
}
