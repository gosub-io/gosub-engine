//! `HTMLCollection` (DOM 4.2.10.2): a live list of elements. It keeps the elements it read
//! until the document has a change it can see: a tree change, or for a class collection a
//! class or quirks mode change. Any other attribute leaves it alone.
//!
//! Written without `#[interface]`, which has neither indexed nor named properties: `coll[0]`
//! is a WebIDL indexed property getter, and `coll.someId` goes to the named property getter,
//! `namedItem`. Named properties are not enumerable (`[LegacyUnenumerableNamedProperties]`)
//! and cannot be set or deleted.

use std::cell::RefCell;
use std::collections::HashMap;
use std::pin::Pin;
use std::rc::Rc;

use gosub_html5::document::query::Collection;
use gosub_js::{
    Args, Class, DomString, ErrorKind, FromJs, IndexedProps, JsResult, Member, NamedProps, Runtime, Scope, Traced,
};
use gosub_js_macros::Trace;
use gosub_shared::node::NodeId;

use crate::realm::{read, wrap, wrap_opt};
use crate::tree::DomTree;

/// The counts [`DomTree::collection_changes`] gives.
type Changes = (u64, u64);

/// Those and [`DomTree::name_changes`]: what a collection's supported names can see.
type NameChanges = (Changes, u64);

/// Which elements the collection holds, under which node. Holds no nodes: it is live.
#[derive(Trace)]
pub struct HTMLCollectionData<R: Runtime> {
    #[trace(skip)]
    root: NodeId,
    #[trace(skip)]
    collection: Collection,
    /// The elements as of the document's [`DomTree::collection_changes`], so an index loop
    /// does not walk the tree on every step, also when it writes attributes.
    #[trace(skip)]
    cached: RefCell<Option<(Changes, Rc<[NodeId]>)>>,
    /// The root's wrapper, which keeps the root's tree alive while the collection lives.
    owner: Pin<Box<Traced<R>>>,
    /// What named lookups learnt, as of the elements' changes and the document's `id` and
    /// `name` writes (see `find`).
    #[trace(skip)]
    names: RefCell<Option<(NameChanges, Named)>>,
}

/// What named lookups learnt since the last change they can see.
enum Named {
    /// One name was looked up, by scanning the elements. A property read asks twice (is it
    /// supported, then its value), so this answers the second time.
    Scanned { key: String, found: Option<NodeId> },
    /// More than one name was asked for, or all of them: the names are made.
    Made(Rc<Names>),
}

/// A collection's supported names, in order, and the element each gives.
struct Names {
    list: Vec<Rc<str>>,
    by_name: HashMap<Rc<str>, NodeId>,
}

impl<R: Runtime> HTMLCollectionData<R> {
    pub(crate) fn children(root: NodeId) -> Self {
        Self {
            root,
            collection: Collection::Children,
            cached: RefCell::new(None),
            names: RefCell::new(None),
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
            names: RefCell::new(None),
            owner: Traced::boxed(),
        }
    }

    /// The elements of `collection` under `root`.
    pub(crate) fn of(root: NodeId, collection: Collection) -> Self {
        Self {
            root,
            collection,
            cached: RefCell::new(None),
            names: RefCell::new(None),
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
            names: RefCell::new(None),
            owner: Traced::boxed(),
        }
    }

    pub(crate) fn root(&self) -> NodeId {
        self.root
    }

    pub(crate) fn owner(&self) -> Pin<&Traced<R>> {
        self.owner.as_ref()
    }

    /// The elements now: the ones kept, while the document has had no change they can see.
    fn elements(&self, doc: &dyn DomTree) -> Rc<[NodeId]> {
        let changes = doc.collection_changes(&self.collection);
        if let Some((at, elements)) = &*self.cached.borrow() {
            if *at == changes {
                return Rc::clone(elements);
            }
        }
        let elements: Rc<[NodeId]> = doc.collection(self.root, &self.collection).into();
        *self.cached.borrow_mut() = Some((changes, Rc::clone(&elements)));
        elements
    }

    fn names_key(&self, doc: &dyn DomTree) -> NameChanges {
        (doc.collection_changes(&self.collection), doc.name_changes())
    }

    /// The supported names now, made again after a change they can see.
    fn names(&self, doc: &dyn DomTree) -> Rc<Names> {
        let changes = self.names_key(doc);
        if let Some((at, Named::Made(names))) = &*self.names.borrow() {
            if *at == changes {
                return Rc::clone(names);
            }
        }
        let found = doc.supported_names(&self.elements(doc));
        let mut list = Vec::with_capacity(found.len());
        let mut by_name = HashMap::with_capacity(found.len());
        for (name, id) in found {
            let name: Rc<str> = name.into();
            by_name.insert(Rc::clone(&name), id);
            list.push(name);
        }
        let names = Rc::new(Names { list, by_name });
        *self.names.borrow_mut() = Some((changes, Named::Made(Rc::clone(&names))));
        names
    }

    /// The element `namedItem(key)` gives. `coll.length` asks this too, before the prototype
    /// (WebIDL 3.9), so it must be cheap: a key no element has as id or name is answered by the
    /// document, and after a change the first name looked up is found by a scan; the names are
    /// made only when another is asked for before the next change.
    fn find(&self, doc: &dyn DomTree, key: &str) -> Option<NodeId> {
        if !doc.may_name(key) {
            return None;
        }
        let changes = self.names_key(doc);
        // `None`: nothing learnt since the last change, so scan; `Some(None)`: another name was
        // scanned, so make the names
        let known = match &*self.names.borrow() {
            Some((at, Named::Made(names))) if *at == changes => Some(Some(names.by_name.get(key).copied())),
            Some((at, Named::Scanned { key: scanned, found })) if *at == changes => {
                Some((scanned == key).then_some(*found))
            }
            _ => None,
        };
        let Some(known) = known else {
            let found = doc.named_item(&self.elements(doc), key);
            let scanned = Named::Scanned {
                key: key.to_owned(),
                found,
            };
            *self.names.borrow_mut() = Some((changes, scanned));
            return found;
        };
        known.unwrap_or_else(|| self.names(doc).by_name.get(key).copied())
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
    const NAMED: Option<NamedProps<R>> = Some(NamedProps {
        names: named_names::<R>,
        supports: Some(named_supports::<R>),
        get: named_get::<R>,
        set: None,
        delete: None,
        override_builtins: false,
        unenumerable: true,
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
    let found = find::<R>(s, list, &key)?;
    match wrap_opt::<R>(s, found)? {
        Some(element) => Ok(element.into()),
        None => Ok(s.null()),
    }
}

/// The element `namedItem(key)` gives; a key that is not valid text is no element's id or name.
fn find<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    list: &HTMLCollectionData<R>,
    key: &DomString,
) -> JsResult<Option<NodeId>> {
    match key.as_str() {
        Some(key) => read::<R, _>(s, |doc| list.find(doc, key)),
        None => Ok(None),
    }
}

fn named_names<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<Vec<DomString>> {
    let list = this::<R>(s, args)?;
    let names = read::<R, _>(s, |doc| list.names(doc))?;
    Ok(names.list.iter().map(|name| DomString::from(&**name)).collect())
}

fn named_supports<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>, name: &DomString) -> JsResult<bool> {
    let list = this::<R>(s, args)?;
    Ok(find::<R>(s, list, name)?.is_some())
}

fn named_get<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    args: &Args<'s, R>,
    name: &DomString,
) -> JsResult<Option<R::Value<'s>>> {
    let list = this::<R>(s, args)?;
    match find::<R>(s, list, name)? {
        Some(element) => Ok(Some(wrap::<R>(s, element)?.into())),
        None => Ok(None),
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
