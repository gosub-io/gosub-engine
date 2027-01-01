//! Exceptions, termination, and where a script was when it failed.
//!
//! A call into the engine that fails returns `Err(Thrown)`. `Thrown` carries nothing: the
//! exception is pending in the engine, or the script is being ended. Bindings pass it on
//! with `?`, and the engine propagates it when the native returns. Only
//! [`Scope::try_catch`](crate::Scope::try_catch) looks at what it was.

use std::fmt;

use crate::Runtime;

/// An exception is pending in the engine, or the script is being ended.
///
/// Returned by a binding that threw (with a `throw_*` method of the scope, which hands one
/// out) or that called something that threw. A binding passes on the `Thrown` it was given
/// and never makes one: a `Thrown` with nothing pending has no exception for JS to see.
///
/// Engines: when a native returns `Err(Thrown)`, propagate what is pending. V8 rethrows the
/// exception; SpiderMonkey returns `false`, with an exception pending or, for a termination,
/// without one. When nothing is pending (a binding called [`Thrown::pending`] itself), the
/// native call returns `undefined` and throws nothing, and
/// [`Scope::try_catch`](crate::Scope::try_catch) gives a [`Caught::Exception`] whose value
/// is `undefined`. On SpiderMonkey that means checking for a pending exception and a
/// termination request before returning `false`, which would otherwise end the script.
#[derive(Debug)]
#[must_use = "a Thrown has to be returned, or the exception is lost"]
pub struct Thrown(());

impl Thrown {
    /// For engines: something is pending. Not for bindings, which get a `Thrown` from the
    /// scope's `throw_*` methods or from a failed call.
    #[doc(hidden)]
    pub fn pending() -> Self {
        Self(())
    }
}

pub type JsResult<T> = Result<T, Thrown>;

/// What [`Scope::try_catch`](crate::Scope::try_catch) caught.
pub enum Caught<'s, R: Runtime> {
    /// A JS exception, which can be rethrown with [`Scope::throw`](crate::Scope::throw).
    Exception {
        value: R::Value<'s>,
        /// The exception as text, as a console would show it ("Uncaught TypeError: ...").
        message: String,
        position: Position,
    },
    /// The script was ended. Pass it on: code that catches a termination may not go on
    /// running JS (`Err(Thrown)` from the next call, at the latest). A binding returns
    /// `Err(ended.into())`; the engine still has the termination pending.
    Terminated(Ended),
}

/// What no script caught, kept by the engine until the host asks
/// ([`Scope::take_uncaught`](crate::Scope::take_uncaught)): the host reports it to the page
/// (HTML 8.1.4.6, "report an exception", and 8.1.7.3, "notify about rejected promises").
pub enum Uncaught<'s, R: Runtime> {
    /// A job threw (`queueMicrotask`).
    Exception {
        value: R::Value<'s>,
        /// As in [`Caught::Exception`].
        message: String,
        position: Position,
    },
    /// A promise was rejected and still had no handler when the host asked.
    Rejection {
        promise: R::Promise<'s>,
        reason: R::Value<'s>,
        /// The script running when it was rejected has muted errors: the page is not told. False
        /// when none was running, as for a promise job that returned.
        muted: bool,
    },
}

/// A caught termination passed on: the engine still has it pending, so the `Thrown` carries
/// nothing, as for an exception.
impl From<Ended> for Thrown {
    fn from(_: Ended) -> Self {
        Self(())
    }
}

/// Why a script was ended without finishing or throwing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ended {
    /// Through a [`Terminator`](crate::Terminator).
    Requested,
    /// The realm reached its heap limit.
    OutOfMemory,
    /// A native function it called panicked: a bug in the host, not in the script.
    Panicked,
}

impl fmt::Display for Ended {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Requested => f.write_str("script execution was terminated"),
            Self::OutOfMemory => f.write_str("script reached the heap limit"),
            Self::Panicked => f.write_str("script was ended by a panic in a native function"),
        }
    }
}

/// Where an exception was thrown, as far as the engine knows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Position {
    /// The script's URL, as given in its [`ScriptOrigin`](crate::ScriptOrigin).
    pub url: Option<String>,
    /// 1-based.
    pub line: Option<u32>,
    /// 1-based.
    pub column: Option<u32>,
    /// The script that threw has [`muted_errors`](crate::ScriptOrigin::muted_errors): the
    /// host may print the exception, and tells the page only that there was one.
    pub muted: bool,
}

/// The built-in error types a binding throws by name. More may come (`EvalError`,
/// `URIError`): an engine throws a plain `Error` for a kind it does not know.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ErrorKind {
    Error,
    TypeError,
    RangeError,
    ReferenceError,
    SyntaxError,
}

/// An engine or realm that could not be set up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InitError(pub String);

impl fmt::Display for InitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for InitError {}
