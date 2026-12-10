//! `Element` (DOM 4.9) and `HTMLElement` (HTML 3.2.8).

use gosub_js::{JsResult, Runtime};
use gosub_js_macros::interface;

use crate::node::{remove_node, tag_name, Node, NodeData};
use crate::realm::{read, wrap_opt};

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
}

pub struct HTMLElement;

// interface HTMLElement : Element, none of its own members yet
#[interface(name = "HTMLElement", extends = Element)]
impl HTMLElement {}
