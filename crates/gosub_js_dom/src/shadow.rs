//! `ShadowRoot` (DOM 4.8) and `attachShadow()` (DOM 4.9, "attach a shadow root").
//!
//! A shadow root a script attaches is the same kind of node the parser makes for a declarative
//! one, so it is styled and rendered, slots included, the same way. Not here: manual slot
//! assignment (`slotAssignment` is not read), a custom element's `disabledFeatures`, events
//! crossing from a shadow tree to its host, and `adoptedStyleSheets`.

use gosub_interface::node::{ShadowRootInit, ShadowRootMode, SlotAssignmentMode};
use gosub_js::{DomString, ErrorKind, JsResult, Runtime, Scope, ValueKind};
use gosub_js_api::dom_exception::{self, ErrorName};
use gosub_js_macros::interface;
use gosub_shared::node::NodeId;

use crate::document::DocumentFragment;
use crate::event::member;
use crate::node::NodeData;
use crate::realm::{gone, held, read, read_matching, settle, wrap, wrap_opt, write};

pub struct ShadowRoot;

// interface ShadowRoot : DocumentFragment, with DocumentOrShadowRoot
#[interface(extends = DocumentFragment)]
impl ShadowRoot {
    #[attribute(readonly)]
    fn mode<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<String> {
        Ok(init::<R>(s, this.id())?.mode.as_attribute().to_owned())
    }

    #[attribute(readonly)]
    fn delegates_focus<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<bool> {
        Ok(init::<R>(s, this.id())?.delegates_focus)
    }

    #[attribute(readonly)]
    fn slot_assignment<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<String> {
        let assignment = match init::<R>(s, this.id())?.slot_assignment {
            SlotAssignmentMode::Named => "named",
            SlotAssignmentMode::Manual => "manual",
        };
        Ok(assignment.to_owned())
    }

    #[attribute(readonly)]
    fn clonable<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<bool> {
        Ok(init::<R>(s, this.id())?.clonable)
    }

    #[attribute(readonly)]
    fn serializable<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<bool> {
        Ok(init::<R>(s, this.id())?.serializable)
    }

    #[attribute(readonly)]
    fn host<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<R::Object<'s>> {
        match read::<R, _>(s, |doc| doc.shadow_host(this.id()))? {
            Some(host) => wrap::<R>(s, host),
            None => Err(gone::<R>(s)),
        }
    }

    /// The focused element retargeted against this root (DOM 2.5, as HTML 6.6.4 asks): the focused element when it
    /// is in this tree, the host of the shadow tree holding it when that host is, and so on out;
    /// `null` when focus is outside.
    #[attribute(readonly)]
    fn active_element<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<Option<R::Object<'s>>> {
        let root = this.id();
        let active = read_matching::<R, _>(s, |doc, state| {
            let mut node = state.focus.filter(|&focus| doc.is_connected(focus))?;
            loop {
                let mut top = node;
                while let Some(parent) = doc.parent(top) {
                    top = parent;
                }
                if top == root {
                    return Some(node);
                }
                node = doc.shadow_host(top)?;
            }
        })?;
        wrap_opt::<R>(s, active)
    }

    #[operation]
    fn get_element_by_id<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        element_id: DomString,
    ) -> JsResult<Option<R::Object<'s>>> {
        let found = read::<R, _>(s, |doc| doc.element_by_id(this.id(), &element_id))?;
        wrap_opt::<R>(s, found)
    }

    /// The fragment serialization of the children (HTML 8.5).
    #[attribute(name = "innerHTML")]
    fn inner_html<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<String> {
        read::<R, _>(s, |doc| doc.serialize_children(this.id()))
    }

    /// Parses the value with the host as the context and puts the nodes in place of the
    /// children. `null` clears them, as `[LegacyNullToEmptyString]` asks.
    fn set_inner_html<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        value: Option<DomString>,
    ) -> JsResult<()> {
        let markup = value.map(|v| v.to_string_lossy().into_owned()).unwrap_or_default();
        let root = this.id();
        held::<R>(s, root)?;
        let (nodes, former) = write::<R, _>(s, |doc| {
            let host = doc.shadow_host(root);
            let nodes = doc.parse_fragment(host, &markup);
            let former = doc.children(root).to_vec();
            doc.replace_all(root, &nodes);
            (nodes, former)
        })?;
        settle::<R>(s, &former)?;
        crate::image::request_in::<R>(s, &nodes)?;
        crate::custom::tree_changed::<R>(s, &nodes)
    }
}

/// The flags of shadow root `id`.
fn init<'s, R: Runtime>(s: &mut R::Scope<'s>, id: NodeId) -> JsResult<ShadowRootInit> {
    match read::<R, _>(s, |doc| doc.shadow_root_init(id))? {
        Some(init) => Ok(init),
        None => Err(gone::<R>(s)),
    }
}

/// `element.attachShadow(init)` on `host` (DOM 4.9): a new shadow root, or the declarative one
/// the parser made for it, emptied, when the mode is the same.
pub(crate) fn attach_shadow<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    host: NodeId,
    init: R::Value<'s>,
) -> JsResult<R::Object<'s>> {
    let init = shadow_root_init::<R>(s, init)?;
    held::<R>(s, host)?;
    let current = read::<R, _>(s, |doc| {
        doc.shadow_root(host).map(|root| {
            let reusable = doc.is_declarative_shadow_root(root)
                && doc
                    .shadow_root_init(root)
                    .is_some_and(|current| current.mode == init.mode);
            (root, reusable)
        })
    })?;
    let root = match current {
        Some((root, true)) => {
            let former = write::<R, _>(s, |doc| {
                let former = doc.children(root).to_vec();
                doc.replace_all(root, &[]);
                doc.set_declarative_shadow_root(root, false);
                former
            })?;
            settle::<R>(s, &former)?;
            root
        }
        Some((_, false)) => {
            return Err(dom_exception::throw::<R>(
                s,
                ErrorName::NotSupportedError,
                "the element already has a shadow root",
            ))
        }
        None => match write::<R, _>(s, |doc| doc.attach_shadow_root(host, init))? {
            Some(root) => root,
            None => {
                return Err(dom_exception::throw::<R>(
                    s,
                    ErrorName::NotSupportedError,
                    "the element cannot have a shadow root",
                ))
            }
        },
    };
    wrap::<R>(s, root)
}

/// The `ShadowRootInit` dictionary (DOM 4.9), its members read in WebIDL's order. `mode` is
/// required.
fn shadow_root_init<'s, R: Runtime>(s: &mut R::Scope<'s>, value: R::Value<'s>) -> JsResult<ShadowRootInit> {
    let object = match s.kind(value) {
        ValueKind::Undefined | ValueKind::Null => None,
        _ => match s.as_object(value) {
            Some(object) => Some(object),
            None => return Err(s.throw_error(ErrorKind::TypeError, "Element.attachShadow: the init is not an object")),
        },
    };
    let Some(object) = object else {
        return Err(s.throw_error(ErrorKind::TypeError, "Element.attachShadow: mode is required"));
    };
    let clonable = member::<R>(s, object, "clonable")?.unwrap_or(false);
    let delegates_focus = member::<R>(s, object, "delegatesFocus")?.unwrap_or(false);
    let mode = s.get(object, "mode")?;
    if s.kind(mode) == ValueKind::Undefined {
        return Err(s.throw_error(ErrorKind::TypeError, "Element.attachShadow: mode is required"));
    }
    let mode = match s.to_string(mode)?.as_str() {
        "open" => ShadowRootMode::Open,
        "closed" => ShadowRootMode::Closed,
        other => {
            let message = format!("Element.attachShadow: '{other}' is not a valid ShadowRootMode");
            return Err(s.throw_error(ErrorKind::TypeError, &message));
        }
    };
    let serializable = member::<R>(s, object, "serializable")?.unwrap_or(false);
    Ok(ShadowRootInit {
        mode,
        delegates_focus,
        clonable,
        serializable,
        slot_assignment: SlotAssignmentMode::Named,
    })
}
