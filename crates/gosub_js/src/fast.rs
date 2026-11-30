//! Reserved: typed fast paths for hot members, for engines that call them from optimised
//! code. Nothing uses this yet, and jitless engines never would.
//!
//! A member may carry a [`FastPath`]: a C-callable function with a fixed, typed signature.
//! V8 takes the same description as a fast API call (`CFunctionInfo`), SpiderMonkey as
//! `JSJitInfo`. An engine that has fast calls uses it next to the member's ordinary
//! function; one that does not ignores it. Either way the ordinary function stays the
//! reference behaviour, and the fast one must do the same.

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
#[non_exhaustive]
pub struct FastPath {
    pub args: &'static [FastType],
    pub ret: FastType,
    /// The function. Its real signature is given by `args` and `ret`; the engine casts it.
    pub function: extern "C" fn(),
}

impl FastPath {
    pub const fn new(args: &'static [FastType], ret: FastType, function: extern "C" fn()) -> Self {
        Self { args, ret, function }
    }
}
