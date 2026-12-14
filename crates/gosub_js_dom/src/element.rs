//! `Element` (DOM 4.9), `HTMLElement` (HTML 3.2.8) and `HTMLTemplateElement` (HTML 4.12.3).

use gosub_js::{DomString, ErrorKind, IntoJs, JsResult, Runtime, Scope};
use gosub_js_macros::interface;

use crate::node::{remove_node, tag_name, Node, NodeData};
use crate::parent_node;
use crate::realm::{self, change, class_list, read, read_matching, throw_dom_error, wrap, wrap_opt, write};

pub struct Element;

// interface Element : Node, with ParentNode, NonDocumentTypeChildNode and ChildNode
#[interface(extends = Node)]
impl Element {
    #[operation]
    fn remove<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<()> {
        remove_node::<R>(s, this.id())
    }

    #[attribute(readonly, name = "namespaceURI")]
    fn namespace_uri<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<Option<String>> {
        read::<R, _>(s, |doc| doc.namespace(this.id()).map(str::to_owned))
    }

    #[attribute(readonly)]
    fn local_name<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<String> {
        read::<R, _>(s, |doc| doc.local_name(this.id()).unwrap_or_default().to_owned())
    }

    #[attribute(readonly)]
    fn tag_name<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<String> {
        read::<R, _>(s, |doc| tag_name(doc, this.id()))
    }

    /// Reflects the `id` attribute.
    #[attribute]
    fn id<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<DomString> {
        attribute_or_empty::<R>(s, this, "id")
    }

    fn set_id<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, value: DomString) -> JsResult<()> {
        set::<R>(s, this, "id", value)
    }

    /// Reflects the `class` attribute.
    #[attribute]
    fn class_name<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<DomString> {
        attribute_or_empty::<R>(s, this, "class")
    }

    fn set_class_name<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, value: DomString) -> JsResult<()> {
        set::<R>(s, this, "class", value)
    }

    /// `[SameObject, PutForwards=value]`: the same list each time, and assigning to it sets
    /// the list's value. `#[same_object]` is for readonly attributes, so the cache is by hand.
    #[attribute]
    fn class_list<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<R::Object<'s>> {
        class_list::<R>(s, this.id())
    }

    /// `[PutForwards=value]` (WebIDL 3.7.6): `this.classList.value = value`, through whatever
    /// getter and setter a script put there, with the value as it came. A refused write is
    /// ignored, as in sloppy mode.
    fn set_class_list<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, value: R::Value<'s>) -> JsResult<()> {
        let element = wrap::<R>(s, this.id())?;
        let list = s.get(element, "classList")?;
        let Some(list) = s.as_object(list) else {
            return Err(s.throw_error(ErrorKind::TypeError, "Element.classList is not an object"));
        };
        s.try_set(list, "value", value)?;
        Ok(())
    }

    #[operation]
    fn has_attributes<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<bool> {
        read::<R, _>(s, |doc| doc.has_attributes(this.id()))
    }

    #[operation]
    fn get_attribute_names<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<R::Object<'s>> {
        let names = read::<R, _>(s, |doc| doc.attribute_names(this.id()))?;
        let mut values = Vec::with_capacity(names.len());
        for name in names {
            values.push(<DomString as IntoJs<R>>::into_js(name, s)?);
        }
        s.new_array(&values)
    }

    #[operation]
    fn get_attribute<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        qualified_name: DomString,
    ) -> JsResult<Option<DomString>> {
        read::<R, _>(s, |doc| doc.get_attribute(this.id(), &qualified_name).cloned())
    }

    #[operation]
    fn has_attribute<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        qualified_name: DomString,
    ) -> JsResult<bool> {
        read::<R, _>(s, |doc| doc.get_attribute(this.id(), &qualified_name).is_some())
    }

    #[operation]
    fn set_attribute<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        qualified_name: DomString,
        value: DomString,
    ) -> JsResult<()> {
        change::<R, _>(s, |doc| doc.set_attribute(this.id(), &qualified_name, value))
    }

    #[operation]
    fn remove_attribute<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        qualified_name: DomString,
    ) -> JsResult<()> {
        write::<R, _>(s, |doc| doc.remove_attribute(this.id(), &qualified_name))
    }

    #[operation]
    fn toggle_attribute<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        qualified_name: DomString,
        #[optional] force: Option<bool>,
    ) -> JsResult<bool> {
        change::<R, _>(s, |doc| doc.toggle_attribute(this.id(), &qualified_name, force))
    }

    #[attribute(readonly)]
    fn first_element_child<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
    ) -> JsResult<Option<R::Object<'s>>> {
        let child = read::<R, _>(s, |doc| doc.first_element_child(this.id()))?;
        wrap_opt::<R>(s, child)
    }

    #[attribute(readonly)]
    fn last_element_child<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<Option<R::Object<'s>>> {
        let child = read::<R, _>(s, |doc| doc.last_element_child(this.id()))?;
        wrap_opt::<R>(s, child)
    }

    #[attribute(readonly)]
    fn child_element_count<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<u32> {
        let count = read::<R, _>(s, |doc| doc.child_element_count(this.id()))?;
        Ok(u32::try_from(count).unwrap_or(u32::MAX))
    }

    #[attribute(readonly)]
    fn previous_element_sibling<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
    ) -> JsResult<Option<R::Object<'s>>> {
        let sibling = read::<R, _>(s, |doc| doc.previous_element_sibling(this.id()))?;
        wrap_opt::<R>(s, sibling)
    }

    #[attribute(readonly)]
    fn next_element_sibling<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
    ) -> JsResult<Option<R::Object<'s>>> {
        let sibling = read::<R, _>(s, |doc| doc.next_element_sibling(this.id()))?;
        wrap_opt::<R>(s, sibling)
    }

    #[attribute(readonly)]
    fn children<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<R::Object<'s>> {
        realm::children::<R>(s, this.id())
    }

    #[operation]
    fn query_selector<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        selectors: DomString,
    ) -> JsResult<Option<R::Object<'s>>> {
        parent_node::query_selector::<R>(s, this.id(), &selectors)
    }

    #[operation]
    fn query_selector_all<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        selectors: DomString,
    ) -> JsResult<R::Object<'s>> {
        parent_node::query_selector_all::<R>(s, this.id(), &selectors)
    }

    #[operation]
    fn matches<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, selectors: DomString) -> JsResult<bool> {
        matches::<R>(s, this, &selectors)
    }

    /// The legacy name of `matches`.
    #[operation]
    fn webkit_matches_selector<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        selectors: DomString,
    ) -> JsResult<bool> {
        matches::<R>(s, this, &selectors)
    }

    #[operation]
    fn closest<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        selectors: DomString,
    ) -> JsResult<Option<R::Object<'s>>> {
        let selectors = selectors.to_string_lossy();
        let found = read_matching::<R, _>(s, |doc, state| doc.closest(state, this.id(), &selectors))?;
        let found = found.map_err(|error| throw_dom_error::<R>(s, error))?;
        wrap_opt::<R>(s, found)
    }

    #[operation]
    fn get_elements_by_tag_name<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        qualified_name: DomString,
    ) -> JsResult<R::Object<'s>> {
        parent_node::elements_by_tag_name::<R>(s, this.id(), &qualified_name)
    }

    #[operation]
    fn get_elements_by_class_name<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        class_names: DomString,
    ) -> JsResult<R::Object<'s>> {
        parent_node::elements_by_class_name::<R>(s, this.id(), &class_names)
    }
}

pub struct HTMLElement;

// interface HTMLElement : Element, none of its own members yet
#[interface(name = "HTMLElement", extends = Element)]
impl HTMLElement {}

pub struct HTMLTemplateElement;

// interface HTMLTemplateElement : HTMLElement, without the shadowRoot* reflections
#[interface(name = "HTMLTemplateElement", extends = HTMLElement)]
impl HTMLTemplateElement {
    /// The template's contents: a fragment whose node document is the inert document.
    #[attribute(readonly)]
    fn content<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<Option<R::Object<'s>>> {
        let contents = read::<R, _>(s, |doc| doc.template_contents(this.id()))?;
        wrap_opt::<R>(s, contents)
    }
}

/// `matches(selectors)`, for it and `webkitMatchesSelector`. A lone surrogate in `selectors`
/// is read as U+FFFD.
fn matches<'s, R: Runtime>(s: &mut R::Scope<'s>, this: &NodeData<R>, selectors: &DomString) -> JsResult<bool> {
    let selectors = selectors.to_string_lossy();
    let matched = read_matching::<R, _>(s, |doc, state| doc.matches(state, this.id(), &selectors))?;
    matched.map_err(|error| throw_dom_error::<R>(s, error))
}

fn attribute_or_empty<'s, R: Runtime>(s: &mut R::Scope<'s>, this: &NodeData<R>, name: &str) -> JsResult<DomString> {
    let name = DomString::from(name);
    read::<R, _>(s, |doc| {
        doc.get_attribute(this.id(), &name).cloned().unwrap_or_default()
    })
}

fn set<'s, R: Runtime>(s: &mut R::Scope<'s>, this: &NodeData<R>, name: &str, value: DomString) -> JsResult<()> {
    let name = DomString::from(name);
    change::<R, _>(s, |doc| doc.set_attribute(this.id(), &name, value))
}
