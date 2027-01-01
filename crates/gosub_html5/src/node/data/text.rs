use gosub_shared::dom_string::DomString;

#[derive(Clone, Debug, PartialEq)]
/// Data structure for text nodes
pub struct TextData {
    /// Actual text
    pub value: DomString,
}

impl Default for TextData {
    fn default() -> Self {
        Self::new()
    }
}

impl TextData {
    #[must_use]
    pub fn new() -> Self {
        Self {
            value: DomString::default(),
        }
    }

    #[must_use]
    pub fn with_value(value: impl Into<DomString>) -> Self {
        Self { value: value.into() }
    }

    /// The text, with a lone surrogate as U+FFFD.
    pub fn value(&self) -> &str {
        self.value.lossy()
    }

    pub fn string_value(&self) -> String {
        self.value().to_owned()
    }

    pub fn value_mut(&mut self) -> &mut DomString {
        &mut self.value
    }
}
