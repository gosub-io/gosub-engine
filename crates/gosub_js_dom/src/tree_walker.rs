//! `NodeFilter` (DOM 6.3) and `TreeWalker` (DOM 6.2), with the "filter" steps they share
//! (DOM 6.1). `NodeIterator` is not here.

use std::cell::Cell;
use std::pin::Pin;

use gosub_js::{ErrorKind, FromJs, JsResult, Runtime, Scope, Traced, ValueKind};
use gosub_js_api::dom_exception::{self, ErrorName};
use gosub_js_macros::{interface, Trace};
use gosub_shared::node::NodeId;

use crate::node::node_type_value;
use crate::realm::{node_of, read, wrap};
use crate::tree::DomTree;

/// The interface object of the `NodeFilter` callback interface: its constants. A filter a
/// script passes is a function or an object with `acceptNode`, never one of these.
#[derive(Trace)]
pub struct NodeFilter;

#[interface]
impl NodeFilter {
    #[constant]
    pub const FILTER_ACCEPT: u16 = 1;
    #[constant]
    pub const FILTER_REJECT: u16 = 2;
    #[constant]
    pub const FILTER_SKIP: u16 = 3;

    #[constant]
    pub const SHOW_ALL: u32 = 0xFFFF_FFFF;
    #[constant]
    pub const SHOW_ELEMENT: u32 = 0x1;
    #[constant]
    pub const SHOW_ATTRIBUTE: u32 = 0x2;
    #[constant]
    pub const SHOW_TEXT: u32 = 0x4;
    #[constant]
    pub const SHOW_CDATA_SECTION: u32 = 0x8;
    #[constant]
    pub const SHOW_ENTITY_REFERENCE: u32 = 0x10;
    #[constant]
    pub const SHOW_ENTITY: u32 = 0x20;
    #[constant]
    pub const SHOW_PROCESSING_INSTRUCTION: u32 = 0x40;
    #[constant]
    pub const SHOW_COMMENT: u32 = 0x80;
    #[constant]
    pub const SHOW_DOCUMENT: u32 = 0x100;
    #[constant]
    pub const SHOW_DOCUMENT_TYPE: u32 = 0x200;
    #[constant]
    pub const SHOW_DOCUMENT_FRAGMENT: u32 = 0x400;
    #[constant]
    pub const SHOW_NOTATION: u32 = 0x800;
}

/// A walker's root, current node and filter. The ids are what the steps read; the wrappers
/// keep the trees they are in alive while the walker lives.
#[derive(Trace)]
pub struct TreeWalkerData<R: Runtime> {
    #[trace(skip)]
    root: NodeId,
    #[trace(skip)]
    what_to_show: u32,
    #[trace(skip)]
    current: Cell<NodeId>,
    /// Set while the filter runs, so the filter cannot walk the walker that called it.
    #[trace(skip)]
    active: Cell<bool>,
    root_wrapper: Pin<Box<Traced<R>>>,
    current_wrapper: Pin<Box<Traced<R>>>,
    /// The function or `acceptNode` object; empty for none.
    filter: Pin<Box<Traced<R>>>,
}

impl<R: Runtime> TreeWalkerData<R> {
    fn new(root: NodeId, what_to_show: u32) -> Self {
        Self {
            root,
            what_to_show,
            current: Cell::new(root),
            active: Cell::new(false),
            root_wrapper: Traced::boxed(),
            current_wrapper: Traced::boxed(),
            filter: Traced::boxed(),
        }
    }

    fn set_current<'s>(&self, s: &mut R::Scope<'s>, node: NodeId, wrapper: R::Object<'s>) {
        self.current.set(node);
        s.store(self.current_wrapper.as_ref(), Some(wrapper.into()));
    }
}

pub struct TreeWalker;

// interface TreeWalker
#[interface(data = TreeWalkerData<R>)]
impl TreeWalker {
    #[attribute(readonly)]
    fn root<'s, R: Runtime>(this: &TreeWalkerData<R>, s: &mut R::Scope<'s>) -> JsResult<R::Object<'s>> {
        wrap::<R>(s, this.root)
    }

    #[attribute(readonly)]
    fn what_to_show<R: Runtime>(this: &TreeWalkerData<R>) -> u32 {
        this.what_to_show
    }

    #[attribute(readonly)]
    fn filter<'s, R: Runtime>(this: &TreeWalkerData<R>, s: &mut R::Scope<'s>) -> R::Value<'s> {
        match s.load(this.filter.as_ref()) {
            Some(filter) => filter,
            None => s.null(),
        }
    }

    #[attribute]
    fn current_node<'s, R: Runtime>(this: &TreeWalkerData<R>, s: &mut R::Scope<'s>) -> JsResult<R::Object<'s>> {
        wrap::<R>(s, this.current.get())
    }

    fn set_current_node<'s, R: Runtime>(
        this: &TreeWalkerData<R>,
        s: &mut R::Scope<'s>,
        node: R::Object<'s>,
    ) -> JsResult<()> {
        let id = node_of::<R>(s, node, "TreeWalker.currentNode")?;
        this.set_current(s, id, node);
        Ok(())
    }

    #[operation]
    fn parent_node<'s, R: Runtime>(this: &TreeWalkerData<R>, s: &mut R::Scope<'s>) -> JsResult<R::Value<'s>> {
        let mut node = Some(this.current.get());
        while let Some(at) = node {
            if at == this.root {
                break;
            }
            node = read::<R, _>(s, |doc| doc.parent(at))?;
            if let Some(parent) = node {
                if let (FILTER_ACCEPT, wrapper) = filter::<R>(s, this, parent)? {
                    this.set_current(s, parent, wrapper);
                    return Ok(wrapper.into());
                }
            }
        }
        Ok(s.null())
    }

    #[operation]
    fn first_child<'s, R: Runtime>(this: &TreeWalkerData<R>, s: &mut R::Scope<'s>) -> JsResult<R::Value<'s>> {
        traverse_children::<R>(s, this, End::First)
    }

    #[operation]
    fn last_child<'s, R: Runtime>(this: &TreeWalkerData<R>, s: &mut R::Scope<'s>) -> JsResult<R::Value<'s>> {
        traverse_children::<R>(s, this, End::Last)
    }

    #[operation]
    fn previous_sibling<'s, R: Runtime>(this: &TreeWalkerData<R>, s: &mut R::Scope<'s>) -> JsResult<R::Value<'s>> {
        traverse_siblings::<R>(s, this, End::Last)
    }

    #[operation]
    fn next_sibling<'s, R: Runtime>(this: &TreeWalkerData<R>, s: &mut R::Scope<'s>) -> JsResult<R::Value<'s>> {
        traverse_siblings::<R>(s, this, End::First)
    }

    /// The node before the current one in tree order, below the root.
    #[operation]
    fn previous_node<'s, R: Runtime>(this: &TreeWalkerData<R>, s: &mut R::Scope<'s>) -> JsResult<R::Value<'s>> {
        let mut node = this.current.get();
        while node != this.root {
            let mut sibling = read::<R, _>(s, |doc| doc.previous_sibling(node))?;
            while let Some(at) = sibling {
                node = at;
                let (mut result, mut wrapper) = filter::<R>(s, this, node)?;
                while result != FILTER_REJECT {
                    let Some(child) = read::<R, _>(s, |doc| doc.children(node).last().copied())? else {
                        break;
                    };
                    node = child;
                    (result, wrapper) = filter::<R>(s, this, node)?;
                }
                if result == FILTER_ACCEPT {
                    this.set_current(s, node, wrapper);
                    return Ok(wrapper.into());
                }
                sibling = read::<R, _>(s, |doc| doc.previous_sibling(node))?;
            }
            if node == this.root {
                break;
            }
            let Some(parent) = read::<R, _>(s, |doc| doc.parent(node))? else {
                break;
            };
            node = parent;
            if let (FILTER_ACCEPT, wrapper) = filter::<R>(s, this, node)? {
                this.set_current(s, node, wrapper);
                return Ok(wrapper.into());
            }
        }
        Ok(s.null())
    }

    /// The node after the current one in tree order, below the root.
    #[operation]
    fn next_node<'s, R: Runtime>(this: &TreeWalkerData<R>, s: &mut R::Scope<'s>) -> JsResult<R::Value<'s>> {
        let mut node = this.current.get();
        let mut result = FILTER_ACCEPT;
        loop {
            while result != FILTER_REJECT {
                let Some(child) = read::<R, _>(s, |doc| doc.children(node).first().copied())? else {
                    break;
                };
                node = child;
                let wrapper;
                (result, wrapper) = filter::<R>(s, this, node)?;
                if result == FILTER_ACCEPT {
                    this.set_current(s, node, wrapper);
                    return Ok(wrapper.into());
                }
            }
            let root = this.root;
            let following = read::<R, _>(s, |doc| {
                let mut temporary = Some(node);
                while let Some(at) = temporary {
                    if at == root {
                        return None;
                    }
                    if let Some(sibling) = doc.next_sibling(at) {
                        return Some(sibling);
                    }
                    temporary = doc.parent(at);
                }
                None
            })?;
            // nothing follows the current node, which is outside the root
            let Some(sibling) = following else {
                return Ok(s.null());
            };
            node = sibling;
            let wrapper;
            (result, wrapper) = filter::<R>(s, this, node)?;
            if result == FILTER_ACCEPT {
                this.set_current(s, node, wrapper);
                return Ok(wrapper.into());
            }
        }
    }
}

const FILTER_ACCEPT: u16 = NodeFilter::FILTER_ACCEPT;
const FILTER_REJECT: u16 = NodeFilter::FILTER_REJECT;
const FILTER_SKIP: u16 = NodeFilter::FILTER_SKIP;

/// Which end the children are walked from: first child and next sibling, or last child and
/// previous sibling.
#[derive(Clone, Copy)]
enum End {
    First,
    Last,
}

impl End {
    fn child(self, doc: &dyn DomTree, node: NodeId) -> Option<NodeId> {
        match self {
            End::First => doc.children(node).first().copied(),
            End::Last => doc.children(node).last().copied(),
        }
    }

    fn sibling(self, doc: &dyn DomTree, node: NodeId) -> Option<NodeId> {
        match self {
            End::First => doc.next_sibling(node),
            End::Last => doc.previous_sibling(node),
        }
    }
}

/// `document.createTreeWalker(root, whatToShow, filter)`: a walker at `root`.
pub(crate) fn create<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    root: R::Object<'s>,
    what_to_show: u32,
    filter: Option<R::Value<'s>>,
) -> JsResult<R::Object<'s>> {
    let id = node_of::<R>(s, root, "Document.createTreeWalker: the root")?;
    // a callback interface value is an object or null (WebIDL 3.2.16)
    let filter = match filter.map(|filter| (s.kind(filter), filter)) {
        None | Some((ValueKind::Null, _)) => None,
        Some((ValueKind::Function | ValueKind::Object, filter)) => Some(filter),
        Some(_) => {
            return Err(s.throw_error(
                ErrorKind::TypeError,
                "Document.createTreeWalker: the filter is not an object",
            ))
        }
    };
    let walker = s.new_instance::<TreeWalker>(TreeWalkerData::new(id, what_to_show))?;
    let Some(data) = s.unwrap::<TreeWalker>(walker) else {
        return Err(s.throw_error(ErrorKind::TypeError, "the walker has no data"));
    };
    s.store(data.root_wrapper.as_ref(), Some(root.into()));
    s.store(data.current_wrapper.as_ref(), Some(root.into()));
    if filter.is_some() {
        s.store(data.filter.as_ref(), filter);
    }
    Ok(walker)
}

/// "Traverse children" (DOM 6.2), from the first child or the last.
fn traverse_children<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    walker: &TreeWalkerData<R>,
    end: End,
) -> JsResult<R::Value<'s>> {
    let start = walker.current.get();
    let mut node = read::<R, _>(s, |doc| end.child(doc, start))?;
    while let Some(at) = node {
        let (result, wrapper) = filter::<R>(s, walker, at)?;
        if result == FILTER_ACCEPT {
            walker.set_current(s, at, wrapper);
            return Ok(wrapper.into());
        }
        if result == FILTER_SKIP {
            if let Some(child) = read::<R, _>(s, |doc| end.child(doc, at))? {
                node = Some(child);
                continue;
            }
        }
        let root = walker.root;
        // the next sibling of `at` or of its nearest ancestor below the root and the current
        // node, which the filter may have moved; `Err` when there is none
        let current = walker.current.get();
        let next = read::<R, _>(s, |doc| {
            let mut at = at;
            loop {
                if let Some(sibling) = end.sibling(doc, at) {
                    return Ok(sibling);
                }
                match doc.parent(at) {
                    Some(parent) if parent != root && parent != current => at = parent,
                    _ => return Err(()),
                }
            }
        })?;
        match next {
            Ok(sibling) => node = Some(sibling),
            Err(()) => return Ok(s.null()),
        }
    }
    Ok(s.null())
}

/// "Traverse siblings" (DOM 6.2): `End::First` for the next sibling, `End::Last` for the
/// previous one.
fn traverse_siblings<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    walker: &TreeWalkerData<R>,
    end: End,
) -> JsResult<R::Value<'s>> {
    let mut node = walker.current.get();
    if node == walker.root {
        return Ok(s.null());
    }
    loop {
        let mut sibling = read::<R, _>(s, |doc| end.sibling(doc, node))?;
        while let Some(at) = sibling {
            node = at;
            let (result, wrapper) = filter::<R>(s, walker, node)?;
            if result == FILTER_ACCEPT {
                walker.set_current(s, node, wrapper);
                return Ok(wrapper.into());
            }
            sibling = read::<R, _>(s, |doc| end.child(doc, node))?;
            if result == FILTER_REJECT || sibling.is_none() {
                sibling = read::<R, _>(s, |doc| end.sibling(doc, node))?;
            }
        }
        match read::<R, _>(s, |doc| doc.parent(node))? {
            Some(parent) if parent != walker.root => node = parent,
            _ => return Ok(s.null()),
        }
        if filter::<R>(s, walker, node)?.0 == FILTER_ACCEPT {
            return Ok(s.null());
        }
    }
}

/// "Filter" (DOM 6.1): what the walker's whatToShow and filter say of `node`, with the
/// node's wrapper.
fn filter<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    walker: &TreeWalkerData<R>,
    node: NodeId,
) -> JsResult<(u16, R::Object<'s>)> {
    if walker.active.get() {
        return Err(dom_exception::throw::<R>(
            s,
            ErrorName::InvalidStateError,
            "the filter is already running",
        ));
    }
    let node_type = read::<R, _>(s, |doc| node_type_value(doc.node_type(node)))?;
    let wrapper = wrap::<R>(s, node)?;
    if walker.what_to_show & (1 << (node_type - 1)) == 0 {
        return Ok((FILTER_SKIP, wrapper));
    }
    let Some(callback) = s.load(walker.filter.as_ref()) else {
        return Ok((FILTER_ACCEPT, wrapper));
    };
    // the result is converted while the flag is still set: a `valueOf` on it is the filter too
    walker.active.set(true);
    let result = call::<R>(s, callback, wrapper).and_then(|result| <u16 as FromJs<R>>::from_js(s, result));
    walker.active.set(false);
    Ok((result?, wrapper))
}

/// Calls a filter: a function with `this` undefined, or the `acceptNode` of an object on the
/// object (WebIDL 3.12, "call a user object's operation").
fn call<'s, R: Runtime>(s: &mut R::Scope<'s>, callback: R::Value<'s>, node: R::Object<'s>) -> JsResult<R::Value<'s>> {
    let (function, this) = match s.as_function(callback) {
        Some(function) => (function, s.undefined()),
        None => {
            let Some(object) = s.as_object(callback) else {
                return Err(s.throw_error(ErrorKind::TypeError, "the filter is not an object"));
            };
            let accept_node = s.get(object, "acceptNode")?;
            let Some(function) = s.as_function(accept_node) else {
                return Err(s.throw_error(ErrorKind::TypeError, "acceptNode is not a function"));
            };
            (function, callback)
        }
    };
    s.call(function, this, &[node.into()])
}
