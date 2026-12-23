//! `DOMException` for scripts, bound with `gosub_js_macros` (WebIDL 3.14.1).

use gosub_js::{DomString, JsResult, PropertyFlags, Runtime, Scope, Thrown};
use gosub_js_macros::interface;

use super::{DomException, ErrorName};

pub struct DOMException;

// [Exposed=*, Serializable] interface DOMException
#[interface(name = "DOMException", data = DomException, prototype = Error)]
impl DOMException {
    #[constant]
    pub const INDEX_SIZE_ERR: u16 = DomException::INDEX_SIZE_ERR;
    #[constant]
    pub const DOMSTRING_SIZE_ERR: u16 = DomException::DOMSTRING_SIZE_ERR;
    #[constant]
    pub const HIERARCHY_REQUEST_ERR: u16 = DomException::HIERARCHY_REQUEST_ERR;
    #[constant]
    pub const WRONG_DOCUMENT_ERR: u16 = DomException::WRONG_DOCUMENT_ERR;
    #[constant]
    pub const INVALID_CHARACTER_ERR: u16 = DomException::INVALID_CHARACTER_ERR;
    #[constant]
    pub const NO_DATA_ALLOWED_ERR: u16 = DomException::NO_DATA_ALLOWED_ERR;
    #[constant]
    pub const NO_MODIFICATION_ALLOWED_ERR: u16 = DomException::NO_MODIFICATION_ALLOWED_ERR;
    #[constant]
    pub const NOT_FOUND_ERR: u16 = DomException::NOT_FOUND_ERR;
    #[constant]
    pub const NOT_SUPPORTED_ERR: u16 = DomException::NOT_SUPPORTED_ERR;
    #[constant]
    pub const INUSE_ATTRIBUTE_ERR: u16 = DomException::INUSE_ATTRIBUTE_ERR;
    #[constant]
    pub const INVALID_STATE_ERR: u16 = DomException::INVALID_STATE_ERR;
    #[constant]
    pub const SYNTAX_ERR: u16 = DomException::SYNTAX_ERR;
    #[constant]
    pub const INVALID_MODIFICATION_ERR: u16 = DomException::INVALID_MODIFICATION_ERR;
    #[constant]
    pub const NAMESPACE_ERR: u16 = DomException::NAMESPACE_ERR;
    #[constant]
    pub const INVALID_ACCESS_ERR: u16 = DomException::INVALID_ACCESS_ERR;
    #[constant]
    pub const VALIDATION_ERR: u16 = DomException::VALIDATION_ERR;
    #[constant]
    pub const TYPE_MISMATCH_ERR: u16 = DomException::TYPE_MISMATCH_ERR;
    #[constant]
    pub const SECURITY_ERR: u16 = DomException::SECURITY_ERR;
    #[constant]
    pub const NETWORK_ERR: u16 = DomException::NETWORK_ERR;
    #[constant]
    pub const ABORT_ERR: u16 = DomException::ABORT_ERR;
    #[constant]
    pub const URL_MISMATCH_ERR: u16 = DomException::URL_MISMATCH_ERR;
    #[constant]
    pub const QUOTA_EXCEEDED_ERR: u16 = DomException::QUOTA_EXCEEDED_ERR;
    #[constant]
    pub const TIMEOUT_ERR: u16 = DomException::TIMEOUT_ERR;
    #[constant]
    pub const INVALID_NODE_TYPE_ERR: u16 = DomException::INVALID_NODE_TYPE_ERR;
    #[constant]
    pub const DATA_CLONE_ERR: u16 = DomException::DATA_CLONE_ERR;

    /// The strings are kept as text: a lone surrogate becomes U+FFFD.
    #[constructor]
    fn constructor(
        #[optional(default = "")] message: DomString,
        #[optional(default = "Error")] name: DomString,
    ) -> DomException {
        DomException::new(&message.to_string_lossy(), &name.to_string_lossy())
    }

    #[attribute(readonly)]
    fn name(this: &DomException) -> String {
        this.name().to_owned()
    }

    #[attribute(readonly)]
    fn message(this: &DomException) -> String {
        this.message().to_owned()
    }

    #[attribute(readonly)]
    fn code(this: &DomException) -> u16 {
        this.code()
    }
}

/// Puts `DOMException` on the global. Its prototype inherits from the realm's own
/// `%Error.prototype%` (WebIDL 3.14.1), set when the class is set up, so an instance is
/// `instanceof Error` and has its `toString` whether or not this ran.
pub fn install<'s, R: Runtime>(s: &mut R::Scope<'s>) -> JsResult<()> {
    let global = s.global();
    let constructor = s.constructor::<DOMException>()?;

    // as WebIDL defines an interface object on the global: not enumerable
    s.define(
        global,
        "DOMException",
        constructor.into(),
        PropertyFlags {
            writable: true,
            enumerable: false,
            configurable: true,
        },
    )
}

/// Throws a new `DOMException` named `name`: `return Err(throw(s, name, "..."))`.
pub fn throw<'s, R: Runtime>(s: &mut R::Scope<'s>, name: ErrorName, message: &str) -> Thrown {
    match s.new_instance::<DOMException>(DomException::with_name(name, message)) {
        Ok(exception) => s.throw(exception.into()),
        Err(thrown) => thrown,
    }
}
