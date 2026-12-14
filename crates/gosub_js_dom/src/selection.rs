//! `Selection` (Selection API 3), as a stand-in: the page has no selection a script can see.
//! `getSelection()` gives one that is empty, so code that saves and restores the selection
//! around a change (React's commit) finds nothing to restore.

use gosub_js::{Args, JsResult, PropertyFlags, Runtime, Scope};
use gosub_js_api::dom_exception::{throw, ErrorName};
use gosub_js_macros::{interface, Trace};

/// An empty selection: no range, nothing selected.
#[derive(Trace)]
pub struct Selection;

// interface Selection, the members a page reads; the ones that change it do nothing
#[interface]
impl Selection {
    #[attribute(readonly)]
    fn anchor_node<'s, R: Runtime>(&self, s: &mut R::Scope<'s>) -> R::Value<'s> {
        s.null()
    }

    #[attribute(readonly)]
    fn anchor_offset(&self) -> u32 {
        0
    }

    #[attribute(readonly)]
    fn focus_node<'s, R: Runtime>(&self, s: &mut R::Scope<'s>) -> R::Value<'s> {
        s.null()
    }

    #[attribute(readonly)]
    fn focus_offset(&self) -> u32 {
        0
    }

    #[attribute(readonly)]
    fn is_collapsed(&self) -> bool {
        true
    }

    #[attribute(readonly)]
    fn range_count(&self) -> u32 {
        0
    }

    #[attribute(readonly, name = "type")]
    fn kind(&self) -> String {
        "None".to_owned()
    }

    /// There is no range at any index.
    #[operation]
    fn get_range_at<'s, R: Runtime>(&self, s: &mut R::Scope<'s>, index: u32) -> JsResult<()> {
        let message = format!("there is no range at index {index}");
        Err(throw::<R>(s, ErrorName::IndexSizeError, &message))
    }

    #[operation]
    fn remove_all_ranges(&self) {}

    #[operation]
    fn empty(&self) {}

    /// The range it is given is not kept.
    #[operation]
    fn add_range(&self) {}

    #[operation(name = "toString")]
    fn stringify(&self) -> String {
        String::new()
    }
}

/// A new empty selection.
pub(crate) fn get<'s, R: Runtime>(s: &mut R::Scope<'s>) -> JsResult<R::Object<'s>> {
    s.new_instance::<Selection>(Selection)
}

/// The window's `getSelection()`, on `global`.
pub(crate) fn install_window<'s, R: Runtime>(s: &mut R::Scope<'s>, global: R::Object<'s>) -> JsResult<()> {
    let function = s.new_function("getSelection", 0, window_get_selection::<R>)?;
    s.define(global, "getSelection", function.into(), PropertyFlags::DEFAULT)
}

fn window_get_selection<'s, R: Runtime>(s: &mut R::Scope<'s>, _args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    Ok(get::<R>(s)?.into())
}
