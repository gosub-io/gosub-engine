//! Starting the engine, making realms, and ending scripts that run too long.

/// How the engine is started, once per process ([`Runtime::init`](crate::Runtime::init)).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProcessOptions {
    /// Interpret only: no executable memory is mapped. What a sandboxed renderer needs. An
    /// engine that cannot do this does not start ([`Runtime::init`](crate::Runtime::init)).
    pub jitless: bool,
    /// Start no worker threads, where the process may not create any. As binding as
    /// `jitless`.
    pub single_threaded: bool,
    /// Further engine flags, each as it would be given on a command line. Engine-specific;
    /// an engine ignores what it does not know. When set, `jitless` and `single_threaded` win
    /// over them: an engine applies those after these, and leaves out the ones that set what
    /// those two set. So do flags an engine needs for `RealmOptions::heap_limit` to hold or
    /// for a script to be stopped (V8: code is built on the realm's thread, Turboshaft does
    /// not unroll JS loops), which an engine leaves out of these.
    pub flags: Vec<String>,
}

/// How a realm is made ([`Realm::new`](crate::Realm::new)).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RealmOptions {
    /// The heap size in bytes at which a script is ended with
    /// [`Ended::OutOfMemory`](crate::Ended::OutOfMemory). A limit, not isolation: an engine
    /// that cannot stop an allocation in time may still abort the process.
    ///
    /// Engines: V8 per isolate, through the near-heap-limit callback. A script that reaches
    /// the limit can still grow the heap to twice the limit, or to 1 GiB past it if that is
    /// more, before it ends: some allocations do not stop for the end. With the JIT on, a limit of a few MiB or less can
    /// abort the process. SpiderMonkey per context, a soft cap (`JSGC_MAX_BYTES`).
    ///
    /// The memory of array buffers is limited to as many bytes again, apart from the heap: an
    /// `ArrayBuffer` that would go past it is a `RangeError`. A resizable or growable buffer
    /// is limited on its own, by its `maxByteLength`, and not counted with the others.
    /// Engines: V8 through its array buffer allocator, and a check of `maxByteLength`.
    pub heap_limit: Option<usize>,
}

/// Where a script came from: for error positions and stack traces.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScriptOrigin {
    pub url: String,
    /// The script's first line in its resource, 0-based: a `<script>` on line 12 of a page
    /// says 11, so error positions are lines of the page.
    pub line: u32,
    pub kind: ScriptKind,
    /// The page may not see what the script's errors say ([`Position::muted`](crate::Position::muted)).
    pub muted_errors: bool,
}

/// What a source is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum ScriptKind {
    /// A classic script.
    #[default]
    Classic,
    // A module is not evaluated from source: it goes through `Scope::compile_module` and
    // `Scope::evaluate_module`, with the host fetching what it imports first.
}

/// Ends a realm's script from any thread.
///
/// A request ends the script running now, or the next one if none is running. It stays
/// until the script it ended has returned to the host, so a binding that catches it cannot
/// go on running JS, or until the realm forgets it
/// ([`Realm::forget_termination`](crate::Realm::forget_termination)).
///
/// A request is not tied to a script. A watchdog that may still fire after its script
/// returned must be stopped before the realm forgets the request for the next script, or it
/// ends that one.
///
/// Engines: V8 `IsolateHandle::terminate_execution`, which V8 drops when the outermost call
/// returns. SpiderMonkey has no lasting request: set a flag and
/// `JS_RequestInterruptCallback`; the interrupt callback answers false while the flag is
/// set, and the realm clears the flag when the outermost call returns ended, and in
/// `forget_termination`.
pub trait Terminator: Clone + Send + Sync + 'static {
    /// Returns false when the realm is gone.
    fn terminate(&self) -> bool;
}
