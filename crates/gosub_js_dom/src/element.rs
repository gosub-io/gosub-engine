//! `Element` (DOM 4.9), `HTMLElement` (HTML 3.2.8, with `style`, `dataset` and `click()`),
//! `HTMLTemplateElement` (HTML 4.12.3) and `HTMLIFrameElement` (HTML 4.8.5) without its members.

use gosub_interface::node::NodeType;
use gosub_js::{DomString, ErrorKind, IntoJs, JsResult, Runtime, Scope};
use gosub_js_api::dom_exception::{self, ErrorName};
use gosub_js_macros::interface;
use gosub_shared::node::NodeId;

use crate::event::{fire, fire_mouse, FireAt, MouseInit};
use crate::html_element::{checkedness, radio_group, set_checkedness};
use crate::node::{remove_node, tag_name, Node, NodeData};
use crate::parent_node;
use crate::realm::{self, change, class_list, read, read_matching, throw_dom_error, wrap, wrap_opt, write};
use crate::tree::DomTree;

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
        class_list::<R>(s, this)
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
        change::<R, _>(s, |doc| doc.set_attribute(this.id(), &qualified_name, value))?;
        crate::event::handler_attribute_set::<R>(s, this.id(), &qualified_name)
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
        realm::children::<R>(s, this)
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

    /// The fragment serialization of the children (HTML 8.5), a template's contents' for a
    /// template.
    #[attribute(name = "innerHTML")]
    fn inner_html<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<String> {
        read::<R, _>(s, |doc| doc.serialize_children(this.id()))
    }

    /// Parses the value with this element as the context and puts the nodes in place of the
    /// children, or of a template's contents' children. `null` clears them, as
    /// `[LegacyNullToEmptyString]` asks.
    fn set_inner_html<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        value: Option<DomString>,
    ) -> JsResult<()> {
        let markup = value.map(|v| v.to_string_lossy().into_owned()).unwrap_or_default();
        write::<R, _>(s, |doc| {
            let nodes = doc.parse_fragment(Some(this.id()), &markup);
            let target = doc.template_contents(this.id()).unwrap_or(this.id());
            doc.replace_all(target, &nodes);
        })
    }

    /// The serialization of the element itself (HTML 8.5).
    #[attribute(name = "outerHTML")]
    fn outer_html<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<String> {
        read::<R, _>(s, |doc| doc.serialize(this.id()))
    }

    /// Replaces the element with the nodes the value parses into, with its parent as the
    /// context, or a `body` element when the parent is a fragment. Nothing happens to an
    /// element without a parent; one whose parent is the document cannot be replaced.
    fn set_outer_html<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        value: Option<DomString>,
    ) -> JsResult<()> {
        let markup = value.map(|v| v.to_string_lossy().into_owned()).unwrap_or_default();
        let id = this.id();
        let parent = read::<R, _>(s, |doc| doc.parent(id).map(|parent| (parent, doc.node_type(parent))))?;
        let Some((parent, parent_type)) = parent else {
            return Ok(());
        };
        let context = match parent_type {
            NodeType::DocumentNode => {
                return Err(dom_exception::throw::<R>(
                    s,
                    ErrorName::NoModificationAllowedError,
                    "the document element cannot be replaced by markup",
                ))
            }
            NodeType::ElementNode => Some(parent),
            _ => None,
        };
        change::<R, _>(s, |doc| {
            for node in doc.parse_fragment(context, &markup) {
                doc.pre_insert(node, parent, Some(id))?;
            }
            doc.pre_remove(id, parent).map(|_| ())
        })
    }

    /// Parses `text` and inserts the nodes before the element, as its first or last children,
    /// or after it (HTML 8.5).
    #[operation(name = "insertAdjacentHTML")]
    fn insert_adjacent_html<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        position: DomString,
        text: DomString,
    ) -> JsResult<()> {
        let id = this.id();
        let given = position.to_string_lossy();
        let Some(position) = ["beforebegin", "afterbegin", "beforeend", "afterend"]
            .into_iter()
            .find(|p| p.eq_ignore_ascii_case(&given))
        else {
            return Err(dom_exception::throw::<R>(
                s,
                ErrorName::SyntaxError,
                "the position is not one of beforebegin, afterbegin, beforeend and afterend",
            ));
        };
        let markup = text.to_string_lossy();
        let outside = matches!(position, "beforebegin" | "afterend");
        let context = if outside {
            let parent = read::<R, _>(s, |doc| {
                doc.parent(id)
                    .filter(|&parent| doc.node_type(parent) != NodeType::DocumentNode)
            })?;
            match parent {
                Some(parent) => parent,
                None => {
                    return Err(dom_exception::throw::<R>(
                        s,
                        ErrorName::NoModificationAllowedError,
                        "the element has no parent to insert into",
                    ))
                }
            }
        } else {
            id
        };
        change::<R, _>(s, |doc| {
            // a fragment or the html element parses as if in a body
            let context = Some(context).filter(|&c| doc.is_element(c) && !doc.is_html_named(c, "html"));
            let nodes = doc.parse_fragment(context, &markup);
            let (parent, before) = match position {
                "beforebegin" => (doc.parent(id), Some(id)),
                "afterbegin" => (Some(id), doc.children(id).first().copied()),
                "beforeend" => (Some(id), None),
                _ => (doc.parent(id), doc.next_sibling(id)),
            };
            let Some(parent) = parent else { return Ok(()) };
            for node in nodes {
                doc.pre_insert(node, parent, before)?;
            }
            Ok(())
        })
    }
}

pub struct HTMLElement;

// interface HTMLElement : Element, with ElementCSSInlineStyle and HTMLOrSVGElement
#[interface(name = "HTMLElement", extends = Element)]
impl HTMLElement {
    /// `[SameObject, PutForwards=cssText]`: the same declaration each time, and assigning to
    /// it sets the declaration's `cssText`. Cached by hand, as `classList` is.
    #[attribute]
    fn style<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<R::Object<'s>> {
        realm::style::<R>(s, this.id())
    }

    /// `[PutForwards=cssText]` (WebIDL 3.7.6), as `classList`'s setter does it.
    fn set_style<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, value: R::Value<'s>) -> JsResult<()> {
        let element = wrap::<R>(s, this.id())?;
        let style = s.get(element, "style")?;
        let Some(style) = s.as_object(style) else {
            return Err(s.throw_error(ErrorKind::TypeError, "HTMLElement.style is not an object"));
        };
        s.try_set(style, "cssText", value)?;
        Ok(())
    }

    /// `[SameObject]`.
    #[attribute(readonly)]
    fn dataset<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<R::Object<'s>> {
        realm::dataset::<R>(s, this.id())
    }

    /// HTML 6.4.4, `click()`: a `click` that is not trusted, unless one of this element's is
    /// running or it is a disabled form control. A checkbox is toggled and a radio button
    /// checked before it, and set back when the click is canceled; when it is not, `input` and
    /// `change` follow for a connected one. Following a link is not done yet.
    #[operation]
    fn click<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<()> {
        let id = this.id();
        let dom = realm::dom::<R>(s)?;
        if dom.clicking.borrow().contains(&id) || read::<R, _>(s, |doc| disabled_control(doc, id))? {
            return Ok(());
        }
        dom.clicking.borrow_mut().push(id);
        let result = click_now::<R>(s, id);
        dom.clicking.borrow_mut().retain(|clicking| *clicking != id);
        result
    }

    /// HTMLOrSVGElement's `focus(options)`; `preventScroll` changes nothing, as focus does not
    /// scroll here.
    #[operation]
    fn focus<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        #[optional] _options: Option<R::Value<'s>>,
    ) -> JsResult<()> {
        crate::focus::focus::<R>(s, this.id())
    }

    #[operation]
    fn blur<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<()> {
        crate::focus::blur::<R>(s, this.id())
    }
}

/// Whether `id` is a form control with its own `disabled` attribute (a disabled `fieldset`
/// around it is not looked at).
fn disabled_control(doc: &dyn DomTree, id: NodeId) -> bool {
    ["input", "button", "select", "textarea"]
        .iter()
        .any(|name| doc.is_html_named(id, name))
        && doc.get_attribute(id, &DomString::from("disabled")).is_some()
}

/// Whether `id` is an `input` of type `checkbox` (`Some(false)`) or `radio` (`Some(true)`).
fn checkable(doc: &dyn DomTree, id: NodeId) -> Option<bool> {
    if !doc.is_html_named(id, "input") {
        return None;
    }
    let kind = doc
        .get_attribute(id, &DomString::from("type"))
        .and_then(DomString::as_str)?;
    if kind.eq_ignore_ascii_case("checkbox") {
        Some(false)
    } else if kind.eq_ignore_ascii_case("radio") {
        Some(true)
    } else {
        None
    }
}

fn click_now<'s, R: Runtime>(s: &mut R::Scope<'s>, id: NodeId) -> JsResult<()> {
    let (radio, group) = read::<R, _>(s, |doc| {
        let radio = checkable(doc, id);
        let group = match radio {
            Some(true) => radio_group(doc, id),
            _ => Vec::new(),
        };
        (radio, group)
    })?;
    // what a canceled click sets back: the checkedness of the control and of its group
    let mut before = Vec::new();
    let was = match radio {
        Some(radio) => {
            let was = checkedness::<R>(s, id)?;
            before = realm::change_interaction::<R, _>(s, |state| {
                std::iter::once(id)
                    .chain(group)
                    .map(|node| (node, state.checked.get(&node).copied()))
                    .collect::<Vec<_>>()
            })?;
            set_checkedness::<R>(s, id, radio || !was)?;
            Some(was)
        }
        None => None,
    };
    let init = MouseInit {
        detail: 1,
        ..MouseInit::default()
    };
    let not_canceled = fire_mouse::<R>(s, id, "click", init, false)?;
    if let Some(was) = was {
        if !not_canceled {
            realm::change_interaction::<R, _>(s, |state| {
                for (node, checked) in before {
                    state.set_checked(node, checked);
                }
            })?;
        } else if checkedness::<R>(s, id)? != was && read::<R, _>(s, |doc| doc.is_connected(id))? {
            fire::<R>(s, FireAt::Node(id), "input", true)?;
            fire::<R>(s, FireAt::Node(id), "change", true)?;
        }
    }
    Ok(())
}

pub struct HTMLIFrameElement;

// interface HTMLIFrameElement : HTMLElement, none of its members: there is no nested browsing
// context, so a page can only tell an iframe from another element
#[interface(name = "HTMLIFrameElement", extends = HTMLElement)]
impl HTMLIFrameElement {}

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
