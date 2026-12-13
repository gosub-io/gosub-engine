//! `Element` (DOM 4.9), `HTMLElement` (HTML 3.2.8, with `style` and `dataset`) and
//! `HTMLTemplateElement` (HTML 4.12.3).

use gosub_interface::node::NodeType;
use gosub_js::{DomString, ErrorKind, JsResult, Runtime, Scope};
use gosub_js_api::dom_exception::{self, ErrorName};
use gosub_js_macros::interface;

use crate::node::{remove_node, tag_name, Node, NodeData};
use crate::parent_node;
use crate::realm::{self, change, class_list, read, wrap, wrap_opt, write};
use crate::token_list::probe;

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
    fn id<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<String> {
        attribute_or_empty::<R>(s, this, "id")
    }

    fn set_id<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, value: DomString) -> JsResult<()> {
        set::<R>(s, this, "id", &value)
    }

    /// Reflects the `class` attribute.
    #[attribute]
    fn class_name<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<String> {
        attribute_or_empty::<R>(s, this, "class")
    }

    fn set_class_name<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, value: DomString) -> JsResult<()> {
        set::<R>(s, this, "class", &value)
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
            values.push(s.string(&name)?.into());
        }
        s.new_array(&values)
    }

    /// A name that is not valid text (a lone surrogate) names no attribute: the document
    /// keeps names as text. The same holds for `hasAttribute` and `removeAttribute`.
    #[operation]
    fn get_attribute<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        qualified_name: DomString,
    ) -> JsResult<Option<String>> {
        let Some(name) = qualified_name.as_str() else {
            return Ok(None);
        };
        read::<R, _>(s, |doc| doc.get_attribute(this.id(), name).map(str::to_owned))
    }

    #[operation]
    fn has_attribute<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        qualified_name: DomString,
    ) -> JsResult<bool> {
        let Some(name) = qualified_name.as_str() else {
            return Ok(false);
        };
        read::<R, _>(s, |doc| doc.get_attribute(this.id(), name).is_some())
    }

    /// A name or value that is not valid text is stored lossy.
    #[operation]
    fn set_attribute<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        qualified_name: DomString,
        value: DomString,
    ) -> JsResult<()> {
        set::<R>(s, this, &qualified_name.to_string_lossy(), &value)
    }

    #[operation]
    fn remove_attribute<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        qualified_name: DomString,
    ) -> JsResult<()> {
        let Some(name) = qualified_name.as_str() else {
            return Ok(());
        };
        write::<R, _>(s, |doc| doc.remove_attribute(this.id(), name))
    }

    #[operation]
    fn toggle_attribute<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        qualified_name: DomString,
        #[optional] force: Option<bool>,
    ) -> JsResult<bool> {
        let lossy = qualified_name.to_string_lossy();
        let name = probe(&qualified_name, &lossy);
        change::<R, _>(s, |doc| doc.toggle_attribute(this.id(), name, force))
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
}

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

fn attribute_or_empty<'s, R: Runtime>(s: &mut R::Scope<'s>, this: &NodeData<R>, name: &str) -> JsResult<String> {
    read::<R, _>(s, |doc| {
        doc.get_attribute(this.id(), name).unwrap_or_default().to_owned()
    })
}

fn set<'s, R: Runtime>(s: &mut R::Scope<'s>, this: &NodeData<R>, name: &str, value: &DomString) -> JsResult<()> {
    let value = value.to_string_lossy();
    change::<R, _>(s, |doc| doc.set_attribute(this.id(), name, &value))
}
