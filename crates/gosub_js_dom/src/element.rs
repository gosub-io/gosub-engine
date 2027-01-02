//! `Element` (DOM 4.9), `HTMLElement` (HTML 3.2.8, with `style`, `dataset` and `click()`),
//! `HTMLTemplateElement` (HTML 4.12.3) and `HTMLIFrameElement` (HTML 4.8.5) without its members.

use gosub_interface::node::{NodeType, ShadowRootMode};
use gosub_js::{DomString, ErrorKind, IntoJs, JsResult, Runtime, Scope};
use gosub_js_api::dom_exception::{self, ErrorName};
use gosub_js_macros::interface;
use gosub_shared::node::NodeId;

use crate::child_node;
use crate::event::{fire_mouse, MouseInit};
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

    #[operation]
    fn before<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        #[variadic] nodes: Vec<R::Value<'s>>,
    ) -> JsResult<()> {
        child_node::before::<R>(s, this.id(), nodes)
    }

    #[operation]
    fn after<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        #[variadic] nodes: Vec<R::Value<'s>>,
    ) -> JsResult<()> {
        child_node::after::<R>(s, this.id(), nodes)
    }

    #[operation]
    fn replace_with<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        #[variadic] nodes: Vec<R::Value<'s>>,
    ) -> JsResult<()> {
        child_node::replace_with::<R>(s, this.id(), nodes)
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
        let id = this.id();
        crate::custom::attribute_changing::<R, _>(s, id, &qualified_name, true, |s| {
            change::<R, _>(s, |doc| doc.set_attribute(id, &qualified_name, value))
        })?;
        crate::event::handler_attribute_set::<R>(s, this.id(), &qualified_name)?;
        crate::image::attribute_changed::<R>(s, this.id(), &qualified_name)
    }

    #[operation]
    fn remove_attribute<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        qualified_name: DomString,
    ) -> JsResult<()> {
        let id = this.id();
        crate::custom::attribute_changing::<R, _>(s, id, &qualified_name, false, |s| {
            write::<R, _>(s, |doc| doc.remove_attribute(id, &qualified_name))
        })?;
        crate::image::attribute_changed::<R>(s, this.id(), &qualified_name)
    }

    #[operation]
    fn toggle_attribute<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        qualified_name: DomString,
        #[optional] force: Option<bool>,
    ) -> JsResult<bool> {
        let id = this.id();
        let present = crate::custom::attribute_changing::<R, _>(s, id, &qualified_name, false, |s| {
            change::<R, _>(s, |doc| doc.toggle_attribute(id, &qualified_name, force))
        })?;
        crate::image::attribute_changed::<R>(s, this.id(), &qualified_name)?;
        Ok(present)
    }

    #[operation]
    fn attach_shadow<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        init: R::Value<'s>,
    ) -> JsResult<R::Object<'s>> {
        crate::shadow::attach_shadow::<R>(s, this.id(), init)
    }

    /// The shadow root, when it is open.
    #[attribute(readonly)]
    fn shadow_root<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<Option<R::Object<'s>>> {
        let root = read::<R, _>(s, |doc| {
            doc.shadow_root(this.id()).filter(|&root| {
                doc.shadow_root_init(root)
                    .is_some_and(|init| init.mode == ShadowRootMode::Open)
            })
        })?;
        wrap_opt::<R>(s, root)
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
    fn prepend<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        #[variadic] nodes: Vec<R::Value<'s>>,
    ) -> JsResult<()> {
        child_node::prepend::<R>(s, this.id(), nodes)
    }

    #[operation]
    fn append<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        #[variadic] nodes: Vec<R::Value<'s>>,
    ) -> JsResult<()> {
        child_node::append::<R>(s, this.id(), nodes)
    }

    #[operation]
    fn replace_children<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        #[variadic] nodes: Vec<R::Value<'s>>,
    ) -> JsResult<()> {
        child_node::replace_children::<R>(s, this.id(), nodes)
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
        let (nodes, former) = write::<R, _>(s, |doc| {
            let nodes = doc.parse_fragment(Some(this.id()), &markup);
            let target = doc.template_contents(this.id()).unwrap_or(this.id());
            let former = doc.children(target).to_vec();
            doc.replace_all(target, &nodes);
            (nodes, former)
        })?;
        crate::image::request_in::<R>(s, &nodes)?;
        crate::custom::tree_changed::<R>(s, &former)?;
        crate::custom::tree_changed::<R>(s, &nodes)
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
        let nodes = change::<R, _>(s, |doc| {
            let nodes = doc.parse_fragment(context, &markup);
            for &node in &nodes {
                doc.pre_insert(node, parent, Some(id))?;
            }
            doc.pre_remove(id, parent).map(|_| nodes)
        })?;
        crate::image::request_in::<R>(s, &nodes)?;
        crate::custom::tree_changed::<R>(s, &[id])?;
        crate::custom::tree_changed::<R>(s, &nodes)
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
            let Some(parent) = parent else { return Ok(Vec::new()) };
            for &node in &nodes {
                doc.pre_insert(node, parent, before)?;
            }
            Ok(nodes)
        })
        .and_then(|nodes| {
            crate::image::request_in::<R>(s, &nodes)?;
            crate::custom::tree_changed::<R>(s, &nodes)
        })
    }

    /// Inserts `element` before this element, as its first or last child, or after it (DOM
    /// 4.9). `null` when the place needs a parent and there is none.
    #[operation]
    fn insert_adjacent_element<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        position: DomString,
        element: R::Object<'s>,
    ) -> JsResult<Option<R::Object<'s>>> {
        let Some(node) = s.unwrap::<Element>(element).map(|data| data.id()) else {
            return Err(s.throw_error(
                ErrorKind::TypeError,
                "Element.insertAdjacentElement: the element is not an Element",
            ));
        };
        let position = child_node::adjacent_position::<R>(s, &position)?;
        let inserted = child_node::insert_adjacent::<R>(s, this.id(), position, node)?;
        wrap_opt::<R>(s, inserted)
    }

    /// Inserts a new text node with `data` where `insertAdjacentElement` would (DOM 4.9).
    #[operation]
    fn insert_adjacent_text<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        position: DomString,
        data: DomString,
    ) -> JsResult<()> {
        let id = this.id();
        let position = child_node::adjacent_position::<R>(s, &position)?;
        realm::held::<R>(s, id)?;
        let text = write::<R, _>(s, |doc| {
            let document = doc.owner_document(id);
            doc.create_text(document, data)
        })?;
        child_node::insert_adjacent::<R>(s, id, position, text).map(|_| ())
    }
}

pub struct HTMLElement;

// interface HTMLElement : Element, with ElementCSSInlineStyle and HTMLOrSVGElement
#[interface(name = "HTMLElement", extends = Element)]
impl HTMLElement {
    /// For a subclass defined as a custom element only (HTML 3.2.3): `new HTMLElement()`
    /// throws, as does a class that is not defined.
    #[constructor]
    fn constructor<'s, R: Runtime>(
        s: &mut R::Scope<'s>,
        #[new_target] new_target: R::Object<'s>,
    ) -> JsResult<R::Object<'s>> {
        crate::custom::construct::<R>(s, new_target)
    }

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

    /// Reflects the `hidden` attribute, as a boolean: `until-found` is not told apart.
    #[attribute]
    fn hidden<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<bool> {
        read::<R, _>(s, |doc| {
            doc.get_attribute(this.id(), &DomString::from("hidden")).is_some()
        })
    }

    fn set_hidden<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, value: bool) -> JsResult<()> {
        let name = DomString::from("hidden");
        change::<R, _>(s, |doc| doc.toggle_attribute(this.id(), &name, Some(value)).map(|_| ()))
    }

    /// Reflects the `title` attribute.
    #[attribute]
    fn title<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<DomString> {
        attribute_or_empty::<R>(s, this, "title")
    }

    fn set_title<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, value: DomString) -> JsResult<()> {
        set::<R>(s, this, "title", value)
    }

    /// Reflects the `lang` attribute.
    #[attribute]
    fn lang<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<DomString> {
        attribute_or_empty::<R>(s, this, "lang")
    }

    fn set_lang<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, value: DomString) -> JsResult<()> {
        set::<R>(s, this, "lang", value)
    }

    /// Reflects the `dir` attribute, limited to known values: `ltr`, `rtl` or `auto` in lower
    /// case, else `""`.
    #[attribute]
    fn dir<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<String> {
        let dir = attribute_or_empty::<R>(s, this, "dir")?
            .to_ascii_lowercase()
            .to_string_lossy()
            .into_owned();
        Ok(match dir.as_str() {
            "ltr" | "rtl" | "auto" => dir,
            _ => String::new(),
        })
    }

    fn set_dir<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, value: DomString) -> JsResult<()> {
        set::<R>(s, this, "dir", value)
    }

    /// The `tabindex` attribute as an integer (HTML 6.6.3), or when it has none that parses,
    /// 0 for an element that can have focus by default and -1 for the rest.
    #[attribute]
    fn tab_index<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<i32> {
        read::<R, _>(s, |doc| {
            let id = this.id();
            let written = doc
                .get_attribute(id, &DomString::from("tabindex"))
                .and_then(|value| parse_integer(&value.to_string_lossy()));
            written.unwrap_or_else(|| if focusable_by_default(doc, id) { 0 } else { -1 })
        })
    }

    fn set_tab_index<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, value: i32) -> JsResult<()> {
        set::<R>(s, this, "tabindex", DomString::from(value.to_string()))
    }

    /// The `contenteditable` attribute's state (HTML 6.8.1): `true`, `false`,
    /// `plaintext-only`, or `inherit` for a missing or unknown value.
    #[attribute]
    fn content_editable<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<String> {
        read::<R, _>(s, |doc| editable_state(doc, this.id()).unwrap_or("inherit").to_owned())
    }

    /// `inherit` removes the attribute, the other states set it; anything else is a
    /// `SyntaxError`. Case is ignored.
    fn set_content_editable<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        value: DomString,
    ) -> JsResult<()> {
        let value = value.to_ascii_lowercase().to_string_lossy().into_owned();
        let name = DomString::from("contenteditable");
        match value.as_str() {
            "inherit" => change::<R, _>(s, |doc| {
                doc.remove_attribute(this.id(), &name);
                Ok(())
            }),
            "true" | "false" | "plaintext-only" => set::<R>(s, this, "contenteditable", DomString::from(value)),
            _ => Err(dom_exception::throw::<R>(
                s,
                ErrorName::SyntaxError,
                "contentEditable is true, false, plaintext-only or inherit",
            )),
        }
    }

    /// Whether the element is editable: the nearest `contenteditable` state on it or an
    /// ancestor is `true` or `plaintext-only`. `designMode` is not looked at.
    #[attribute(readonly)]
    fn is_content_editable<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<bool> {
        read::<R, _>(s, |doc| {
            let mut current = Some(this.id());
            while let Some(id) = current {
                if doc.is_html_element(id) {
                    match editable_state(doc, id) {
                        Some("false") => return false,
                        Some(_) => return true,
                        None => {}
                    }
                }
                current = doc.parent(id);
            }
            false
        })
    }

    /// The `draggable` attribute: `true` and `false` as written, otherwise true for an image
    /// and a link with an `href` (HTML 6.11.6).
    #[attribute]
    fn draggable<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<bool> {
        read::<R, _>(s, |doc| {
            let id = this.id();
            let written = doc
                .get_attribute(id, &DomString::from("draggable"))
                .map(|value| value.to_ascii_lowercase().to_string_lossy().into_owned());
            match written.as_deref() {
                Some("true") => true,
                Some("false") => false,
                _ => {
                    doc.is_html_named(id, "img")
                        || (doc.is_html_named(id, "a") && doc.get_attribute(id, &DomString::from("href")).is_some())
                }
            }
        })
    }

    fn set_draggable<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, value: bool) -> JsResult<()> {
        set::<R>(
            s,
            this,
            "draggable",
            DomString::from(if value { "true" } else { "false" }),
        )
    }

    /// HTML 6.4.4, `click()`: a `click` that is not trusted, unless one of this element's is
    /// running or it is a disabled form control; what it activates is
    /// [`crate::activation`]'s.
    #[operation]
    fn click<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<()> {
        click_element::<R>(s, this.id())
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

/// HTML 2.3.4.1, "rules for parsing integers": leading white space, a sign, then digits; the
/// rest is ignored. `None` for no digits or a value out of range.
fn parse_integer(value: &str) -> Option<i32> {
    let value = value.trim_start_matches(|c: char| c.is_ascii_whitespace());
    let (negative, rest) = match value.as_bytes().first() {
        Some(b'-') => (true, &value[1..]),
        Some(b'+') => (false, &value[1..]),
        _ => (false, value),
    };
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    let number: i64 = rest[..digits].parse().ok()?;
    i32::try_from(if negative { -number } else { number }).ok()
}

/// Whether `tabIndex` defaults to 0 for `id` (HTML 6.6.3): `a`, `area`, `button`, `frame`,
/// `iframe`, `input`, `object`, `select`, `textarea`, and the summary of a `details`.
fn focusable_by_default(doc: &dyn DomTree, id: NodeId) -> bool {
    match doc.is_html_element(id).then(|| doc.local_name(id)).flatten() {
        Some("a" | "area" | "button" | "frame" | "iframe" | "input" | "object" | "select" | "textarea") => true,
        Some("summary") => doc.parent(id).is_some_and(|details| {
            doc.is_html_named(details, "details")
                && doc
                    .children(details)
                    .iter()
                    .find(|&&child| doc.is_html_named(child, "summary"))
                    == Some(&id)
        }),
        _ => false,
    }
}

/// The state of `id`'s `contenteditable` attribute, `None` for none or an unknown value.
fn editable_state(doc: &dyn DomTree, id: NodeId) -> Option<&'static str> {
    let value = doc.get_attribute(id, &DomString::from("contenteditable"))?;
    match value.to_ascii_lowercase().to_string_lossy().into_owned().as_str() {
        "" | "true" => Some("true"),
        "false" => Some("false"),
        "plaintext-only" => Some("plaintext-only"),
        _ => None,
    }
}

/// Whether `id` is a form control with its own `disabled` attribute (a disabled `fieldset`
/// around it is not looked at).
pub(crate) fn disabled_control(doc: &dyn DomTree, id: NodeId) -> bool {
    ["input", "button", "select", "textarea"]
        .iter()
        .any(|name| doc.is_html_named(id, name))
        && doc.get_attribute(id, &DomString::from("disabled")).is_some()
}

/// HTML's `click()` steps (6.4.4): a click fired at `id` as a script fires it, with what it
/// activates (see [`crate::activation`]). Not for a disabled control, nor for one whose
/// click is running already.
pub(crate) fn click_element<'s, R: Runtime>(s: &mut R::Scope<'s>, id: NodeId) -> JsResult<()> {
    let dom = realm::dom::<R>(s)?;
    if dom.clicking.borrow().contains(&id) || read::<R, _>(s, |doc| disabled_control(doc, id))? {
        return Ok(());
    }
    dom.clicking.borrow_mut().push(id);
    // HTML's synthetic pointer event leaves `detail` 0, as Chrome does
    let result = fire_mouse::<R>(s, id, "click", MouseInit::default(), false);
    dom.clicking.borrow_mut().retain(|clicking| *clicking != id);
    result.map(|_| ())
}

pub struct HTMLIFrameElement;

// interface HTMLIFrameElement : HTMLElement, only contentDocument and contentWindow: there is
// no nested browsing context
#[interface(name = "HTMLIFrameElement", extends = HTMLElement)]
impl HTMLIFrameElement {
    /// Null: the iframe shows no document (HTML 4.8.5, an iframe without a content navigable).
    #[attribute(readonly)]
    fn content_document<'s, R: Runtime>(_this: &NodeData<R>, s: &mut R::Scope<'s>) -> R::Value<'s> {
        s.null()
    }

    /// Null, as `contentDocument`.
    #[attribute(readonly)]
    fn content_window<'s, R: Runtime>(_this: &NodeData<R>, s: &mut R::Scope<'s>) -> R::Value<'s> {
        s.null()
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
    let id = this.id();
    crate::custom::attribute_changing::<R, _>(s, id, &name, true, |s| {
        change::<R, _>(s, |doc| doc.set_attribute(id, &name, value))
    })
}
