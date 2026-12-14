//! `NodeList` (DOM 4.2.10.1): a live list of a node's children (`childNodes`), or a static one
//! (`querySelectorAll`).
//!
//! Written without `#[interface]`, which has no indexed properties: `list[0]` is a WebIDL
//! indexed property getter.

use gosub_js::{Args, Class, ErrorKind, FromJs, IndexedProps, JsResult, Member, Runtime, Scope, TracedList};
use gosub_js_macros::Trace;
use gosub_shared::node::NodeId;

use crate::realm::{read, wrap, wrap_opt};

/// What the list shows: a node's children, read from the document on each access, or the
/// nodes it was made with.
#[derive(Trace)]
pub struct NodeListData<R: Runtime> {
    #[trace(skip)]
    nodes: Nodes,
    /// The wrappers that keep the trees the list reads alive while the list lives: the
    /// parent's for a node's children; for a static list each node's, as its nodes may move
    /// to other trees.
    holds: TracedList<R>,
}

enum Nodes {
    ChildrenOf(NodeId),
    Fixed(Vec<NodeId>),
}

impl<R: Runtime> NodeListData<R> {
    pub(crate) fn children_of(parent: NodeId) -> Self {
        Self {
            nodes: Nodes::ChildrenOf(parent),
            holds: TracedList::new(),
        }
    }

    pub(crate) fn fixed(nodes: Vec<NodeId>) -> Self {
        Self {
            nodes: Nodes::Fixed(nodes),
            holds: TracedList::new(),
        }
    }

    pub(crate) fn hold<'s>(&self, s: &mut R::Scope<'s>, wrapper: R::Object<'s>) {
        self.holds.push(s, wrapper.into());
    }
}

pub struct NodeList;

impl<R: Runtime> Class<R> for NodeList {
    type Data = NodeListData<R>;
    const NAME: &'static str = "NodeList";
    const MEMBERS: &'static [Member<R>] = &[
        Member::operation("item", 1, item::<R>),
        Member::readonly_attribute("length", length::<R>),
    ];
    const INDEXED: Option<IndexedProps<R>> = Some(IndexedProps {
        len: indexed_len::<R>,
        get: indexed_get::<R>,
        set: None,
    });
}

fn this<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<&'s NodeListData<R>> {
    let this = args.this();
    match s.as_object(this).and_then(|o| s.unwrap::<NodeList>(o)) {
        Some(data) => Ok(data),
        None => Err(s.throw_error(ErrorKind::TypeError, "Illegal invocation")),
    }
}

fn len<'s, R: Runtime>(s: &mut R::Scope<'s>, list: &NodeListData<R>) -> JsResult<u32> {
    let len = match &list.nodes {
        Nodes::ChildrenOf(parent) => read::<R, _>(s, |doc| doc.children(*parent).len())?,
        Nodes::Fixed(nodes) => nodes.len(),
    };
    Ok(u32::try_from(len).unwrap_or(u32::MAX))
}

fn at<'s, R: Runtime>(s: &mut R::Scope<'s>, list: &NodeListData<R>, index: u32) -> JsResult<Option<NodeId>> {
    let index = usize::try_from(index).unwrap_or(usize::MAX);
    match &list.nodes {
        Nodes::ChildrenOf(parent) => read::<R, _>(s, |doc| doc.children(*parent).get(index).copied()),
        Nodes::Fixed(nodes) => Ok(nodes.get(index).copied()),
    }
}

fn length<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let list = this::<R>(s, args)?;
    let len = len::<R>(s, list)?;
    Ok(s.number(f64::from(len)))
}

/// `item(unsigned long index)`: the node at `index`, `null` past the end.
fn item<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let list = this::<R>(s, args)?;
    if args.is_empty() {
        return Err(s.throw_error(ErrorKind::TypeError, "NodeList.item: at least 1 argument required"));
    }
    let index = <u32 as FromJs<R>>::from_js(s, args.get(0))?;
    let node = at::<R>(s, list, index)?;
    match wrap_opt::<R>(s, node)? {
        Some(node) => Ok(node.into()),
        None => Ok(s.null()),
    }
}

fn indexed_len<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<u32> {
    let list = this::<R>(s, args)?;
    len::<R>(s, list)
}

fn indexed_get<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>, index: u32) -> JsResult<Option<R::Value<'s>>> {
    let list = this::<R>(s, args)?;
    match at::<R>(s, list, index)? {
        Some(node) => Ok(Some(wrap::<R>(s, node)?.into())),
        None => Ok(None),
    }
}
