//! The proxy settings of macOS, as the system has them. What they mean is up to the caller.

use std::ffi::c_void;
use system_configuration::core_foundation::array::CFArray;
use system_configuration::core_foundation::base::{CFType, TCFType};
use system_configuration::core_foundation::dictionary::CFDictionary;
use system_configuration::core_foundation::number::CFNumber;
use system_configuration::core_foundation::string::CFString;
use system_configuration::dynamic_store::SCDynamicStoreBuilder;

/// The settings at the time they were read.
pub struct ProxySettings(CFDictionary<CFString, CFType>);

impl ProxySettings {
    /// `None` when they cannot be read, as in a sandbox without access to configd.
    pub fn read() -> Option<Self> {
        let store = SCDynamicStoreBuilder::new("gosub").build()?;
        // The system gives nothing when no settings are defined.
        let settings = store
            .get_proxies()
            .unwrap_or_else(|| CFDictionary::from_CFType_pairs(&[]));
        Some(Self(settings))
    }

    pub fn number(&self, key: &str) -> Option<i64> {
        self.0.find(CFString::new(key))?.downcast::<CFNumber>()?.to_i64()
    }

    pub fn text(&self, key: &str) -> Option<String> {
        let text = self.0.find(CFString::new(key))?.downcast::<CFString>()?;
        Some(text.to_string())
    }

    /// The texts in a list; anything else in it is left out.
    pub fn list(&self, key: &str) -> Option<Vec<String>> {
        let list = self.0.find(CFString::new(key))?.downcast::<CFArray<*const c_void>>()?;
        let texts = list.iter().filter_map(|item| {
            // SAFETY: an array in the settings holds CoreFoundation objects, and `list` keeps
            // them alive while this takes its own reference.
            #[allow(unsafe_code)] // core-foundation has no safe way to the items of such an array
            let item = unsafe { CFType::wrap_under_get_rule(*item) };
            item.downcast::<CFString>().map(|text| text.to_string())
        });
        Some(texts.collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whatever this machine has set, outside the sandbox it can be read.
    #[test]
    fn the_settings_of_this_machine_are_read() {
        assert!(ProxySettings::read().is_some());
    }

    #[test]
    fn a_value_is_taken_by_its_type() {
        let items = [
            CFString::new("*.local").as_CFType(),
            CFNumber::from(1).as_CFType(),
            CFString::new("169.254/16").as_CFType(),
        ];
        let settings = ProxySettings(CFDictionary::from_CFType_pairs(&[
            (CFString::new("HTTPPort"), CFNumber::from(3128).as_CFType()),
            (CFString::new("HTTPProxy"), CFString::new("proxy.test").as_CFType()),
            (
                CFString::new("ExceptionsList"),
                CFArray::from_CFTypes(&items).into_untyped().as_CFType(),
            ),
        ]));
        assert_eq!(settings.number("HTTPPort"), Some(3128));
        assert_eq!(settings.text("HTTPProxy").as_deref(), Some("proxy.test"));
        let list = settings.list("ExceptionsList").unwrap();
        assert_eq!(list, ["*.local", "169.254/16"]);
        assert_eq!(settings.number("HTTPProxy"), None);
        assert_eq!(settings.text("HTTPPort"), None);
        assert_eq!(settings.list("HTTPProxy"), None);
        assert_eq!(settings.number("HTTPEnable"), None);
    }
}
