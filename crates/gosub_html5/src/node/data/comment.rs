use gosub_shared::dom_string::DomString;

#[derive(Debug, PartialEq, Clone)]
/// Data structure for comment nodes
pub struct CommentData {
    /// The actual comment value
    pub value: DomString,
}

impl Default for CommentData {
    fn default() -> Self {
        Self::new()
    }
}

impl CommentData {
    #[must_use]
    fn new() -> Self {
        Self {
            value: DomString::default(),
        }
    }

    pub(crate) fn with_value(value: impl Into<DomString>) -> Self {
        Self { value: value.into() }
    }

    /// The text, with a lone surrogate as U+FFFD.
    pub fn value(&self) -> &str {
        self.value.lossy()
    }
}
