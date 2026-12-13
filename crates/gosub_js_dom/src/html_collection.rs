//! `HTMLCollection` (DOM 4.2.10.2): a live list of elements. It keeps the elements it read
//! until the document changes; any change makes it read them again.
//!
//! Written without `#[interface]`, which has no indexed properties: `coll[0]` is a WebIDL
//! indexed property getter. `Class` has no named properties either, so `coll.someId` is not
//! there; `namedItem` is.

use std::cell::RefCell;
use std::pin::Pin;
use std::rc::Rc;

use gosub_html5::document::query::Collection;
use gosub_js::{Args, Class, DomString, ErrorKind, FromJs, IndexedProps, JsResult, Member, Runtime, Scope, Traced};
use gosub_js_macros::Trace;
use gosub_shared::node::NodeId;

use crate::realm::{read, wrap, wrap_opt};
use crate::tree::DomTree;

/// Which elements the collection holds, under which node. Holds no nodes: it is live.
#[derive(Trace)]
pub struct HTMLCollectionData<R: Runtime> {
    #[trace(skip)]
    root: NodeId,
    #[trace(skip)]
    collection: Collection,
    /// The elements as of the document's change count, so an index loop does not walk the
    /// tree on every step.
    #[trace(skip)]
    cached: RefCell<Option<(u64, Rc<[NodeId]>)>>,
    /// The root's wrapper, which keeps the root's tree alive while the collection lives.
    owner: Pin<Box<Traced<R>>>,
}

impl<R: Runtime> HTMLCollectionData<R> {
    pub(crate) fn children(root: NodeId) -> Self {
        Self {
            root,
            collection: Collection::Children,
            cached: RefCell::new(None),
            owner: Traced::boxed(),
        }
    }

    /// `name` as a script passed it: one that is not valid text matches no element.
    pub(crate) fn tag_name(root: NodeId, name: &DomString) -> Self {
        let collection = name.as_str().map_or(Collection::Nothing, Collection::tag_name);
        Self {
            root,
            collection,
            cached: RefCell::new(None),
            owner: Traced::boxed(),
        }
    }

    /// `names` as a script passed them: a list that is not valid text has a class no element
    /// has, so it matches none.
    pub(crate) fn class_names(root: NodeId, names: &DomString) -> Self {
        let collection = names.as_str().map_or(Collection::Nothing, Collection::class_names);
        Self {
            root,
            collection,
            cached: RefCell::new(None),
            owner: Traced::boxed(),
        }
    }

    pub(crate) fn root(&self) -> NodeId {
        self.root
    }

    pub(crate) fn owner(&self) -> Pin<&Traced<R>> {
        self.owner.as_ref()
    }

    /// The elements now: the ones kept, while the document has not changed since.
    fn elements(&self, doc: &dyn DomTree) -> Rc<[NodeId]> {
        let changes = doc.changes();
        if let Some((at, elements)) = &*self.cached.borrow() {
            if *at == changes {
                return Rc::clone(elements);
            }
        }
        let elements: Rc<[NodeId]> = doc.collection(self.root, &self.collection).into();
        *self.cached.borrow_mut() = Some((changes, Rc::clone(&elements)));
        elements
    }
}

pub struct HTMLCollection;

impl<R: Runtime> Class<R> for HTMLCollection {
    type Data = HTMLCollectionData<R>;
    const NAME: &'static str = "HTMLCollection";
    const MEMBERS: &'static [Member<R>] = &[
        Member::readonly_attribute("length", length::<R>),
        Member::operation("item", 1, item::<R>),
        Member::operation("namedItem", 1, named_item::<R>),
    ];
    const INDEXED: Option<IndexedProps<R>> = Some(IndexedProps {
        len: indexed_len::<R>,
        get: indexed_get::<R>,
        set: None,
    });
}

fn this<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<&'s HTMLCollectionData<R>> {
    let this = args.this();
    match s.as_object(this).and_then(|o| s.unwrap::<HTMLCollection>(o)) {
        Some(data) => Ok(data),
        None => Err(s.throw_error(ErrorKind::TypeError, "Illegal invocation")),
    }
}

fn require<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>, label: &str) -> JsResult<()> {
    if args.is_empty() {
        let message = format!("HTMLCollection.{label}: at least 1 argument required");
        return Err(s.throw_error(ErrorKind::TypeError, &message));
    }
    Ok(())
}

fn at<'s, R: Runtime>(s: &mut R::Scope<'s>, list: &HTMLCollectionData<R>, index: u32) -> JsResult<Option<NodeId>> {
    let index = usize::try_from(index).unwrap_or(usize::MAX);
    read::<R, _>(s, |doc| list.elements(doc).get(index).copied())
}

fn length<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let len = indexed_len::<R>(s, args)?;
    Ok(s.number(f64::from(len)))
}

/// `item(unsigned long index)`: the element at `index`, `null` past the end.
fn item<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let list = this::<R>(s, args)?;
    require::<R>(s, args, "item")?;
    let index = <u32 as FromJs<R>>::from_js(s, args.get(0))?;
    let element = at::<R>(s, list, index)?;
    match wrap_opt::<R>(s, element)? {
        Some(element) => Ok(element.into()),
        None => Ok(s.null()),
    }
}

/// `namedItem(key)`: the first element whose id is `key`, or, for an HTML element, whose
/// `name` attribute is; `null` for the empty key or none (DOM 4.2.10.2).
fn named_item<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let list = this::<R>(s, args)?;
    require::<R>(s, args, "namedItem")?;
    let key = <DomString as FromJs<R>>::from_js(s, args.get(0))?;
    let found = match key.as_str() {
        Some(key) => read::<R, _>(s, |doc| doc.named_item(&list.elements(doc), key))?,
        None => None,
    };
    match wrap_opt::<R>(s, found)? {
        Some(element) => Ok(element.into()),
        None => Ok(s.null()),
    }
}

fn indexed_len<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<u32> {
    let list = this::<R>(s, args)?;
    let len = read::<R, _>(s, |doc| list.elements(doc).len())?;
    Ok(u32::try_from(len).unwrap_or(u32::MAX))
}

fn indexed_get<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>, index: u32) -> JsResult<Option<R::Value<'s>>> {
    let list = this::<R>(s, args)?;
    match at::<R>(s, list, index)? {
        Some(element) => Ok(Some(wrap::<R>(s, element)?.into())),
        None => Ok(None),
    }
}
