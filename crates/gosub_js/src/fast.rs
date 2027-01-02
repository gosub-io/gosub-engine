//! Reserved: typed fast paths for hot members, for engines that call them from optimised
//! code. Nothing uses this yet, and jitless engines never would.
//!
//! A member may carry a [`FastPath`]: a C-callable function with a fixed, typed signature.
//! V8 takes the same description as a fast API call (`CFunctionInfo`), SpiderMonkey as
//! `JSJitInfo`. An engine that has fast calls uses it next to the member's ordinary
//! function; one that does not ignores it. Either way the ordinary function stays the
//! reference behaviour, and the fast one must do the same.

// `FastPath::new` is unsafe: the engine calls through the pointer it is given.
#![allow(unsafe_code)]

/// The argument and return types a fast path may use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FastType {
    Void,
    Bool,
    I32,
    U32,
    F64,
    /// The receiver, as the engine's object handle.
    Receiver,
}

/// A typed fast path for a member.
#[derive(Debug)]
pub struct FastPath {
    args: &'static [FastType],
    ret: FastType,
    function: unsafe extern "C" fn(),
}

impl FastPath {
    /// # Safety
    ///
    /// `function`'s real signature is the one `args` and `ret` describe, the receiver
    /// included (as the engine's object handle). The engine casts the pointer to that
    /// signature and calls it, so a mismatch is undefined behaviour.
    ///
    /// ```compile_fail,E0133
    /// extern "C" fn nothing() {}
    /// let _ = gosub_js::FastPath::new(&[], gosub_js::FastType::I32, nothing);
    /// ```
    pub const unsafe fn new(args: &'static [FastType], ret: FastType, function: unsafe extern "C" fn()) -> Self {
        Self { args, ret, function }
    }

    pub fn args(&self) -> &'static [FastType] {
        self.args
    }

    pub fn ret(&self) -> FastType {
        self.ret
    }

    /// For engines: the function, to be cast to the signature [`FastPath::args`] and
    /// [`FastPath::ret`] describe. Its type erases that signature, so calling it as it is
    /// is `unsafe`:
    ///
    /// ```compile_fail,E0133
    /// extern "C" fn nothing() {}
    /// // SAFETY: `nothing` takes and returns nothing, as described
    /// let fast = unsafe { gosub_js::FastPath::new(&[], gosub_js::FastType::Void, nothing) };
    /// (fast.function())();
    /// ```
    pub fn function(&self) -> unsafe extern "C" fn() {
        self.function
    }
}
