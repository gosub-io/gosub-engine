//! The members `Document`, `DocumentFragment` and `Element` share through the `ParentNode`
//! mixin (DOM 4.2.6) and the `getElementsBy*` methods of `Document` and `Element` (DOM 4.5,
//! 4.9).

use gosub_js::{DomString, JsResult, Runtime, Scope};
use gosub_shared::node::NodeId;

use crate::html_collection::{HTMLCollection, HTMLCollectionData};
use crate::node_list::{NodeList, NodeListData};
use crate::realm::{read_matching, throw_dom_error, wrap_opt};

/// `querySelector(selectors)`: the first element below `root` that matches, or `null`. A
/// lone surrogate in `selectors` is read as U+FFFD.
pub(crate) fn query_selector<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    root: NodeId,
    selectors: &DomString,
) -> JsResult<Option<R::Object<'s>>> {
    let selectors = selectors.to_string_lossy();
    let found = read_matching::<R, _>(s, |doc, state| doc.query_selector(state, root, &selectors))?;
    let found = found.map_err(|error| throw_dom_error::<R>(s, error))?;
    wrap_opt::<R>(s, found)
}

/// `querySelectorAll(selectors)`: a static `NodeList` of the elements below `root` that match.
pub(crate) fn query_selector_all<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    root: NodeId,
    selectors: &DomString,
) -> JsResult<R::Object<'s>> {
    let selectors = selectors.to_string_lossy();
    let found = read_matching::<R, _>(s, |doc, state| doc.query_selector_all(state, root, &selectors))?;
    let found = found.map_err(|error| throw_dom_error::<R>(s, error))?;
    s.new_instance::<NodeList>(NodeListData::fixed(found))
}

/// `getElementsByTagName(qualifiedName)`: a live collection, a new one on each call.
pub(crate) fn elements_by_tag_name<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    root: NodeId,
    name: &DomString,
) -> JsResult<R::Object<'s>> {
    s.new_instance::<HTMLCollection>(HTMLCollectionData::tag_name(root, name))
}

/// `getElementsByClassName(classNames)`: a live collection, a new one on each call.
pub(crate) fn elements_by_class_name<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    root: NodeId,
    names: &DomString,
) -> JsResult<R::Object<'s>> {
    s.new_instance::<HTMLCollection>(HTMLCollectionData::class_names(root, names))
}
