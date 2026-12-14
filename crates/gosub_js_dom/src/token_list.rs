//! `DOMTokenList` (DOM 7.1): a live view of an element's attribute as a set of tokens.
//!
//! Written without `#[interface]`, which has no indexed properties: `list[0]` is a WebIDL
//! indexed property getter. The attribute is the state: each member reads or changes it through
//! the document, and the list keeps the tokens it read until the document changes.

use std::cell::RefCell;
use std::pin::Pin;
use std::rc::Rc;

use gosub_js::{
    Args, Class, DomString, ErrorKind, FromJs, IndexedProps, IntoJs, JsResult, Member, Runtime, Scope, Traced,
    ValueKind,
};
use gosub_js_macros::Trace;
use gosub_shared::node::NodeId;

use crate::realm::{change, read};

/// Whose attribute the list shows, and which one.
#[derive(Trace)]
pub struct DOMTokenListData<R: Runtime> {
    #[trace(skip)]
    element: NodeId,
    #[trace(skip)]
    attribute: &'static str,
    /// The tokens as of the document's change count, so an index loop does not split the
    /// attribute on every step.
    #[trace(skip)]
    cached: RefCell<Option<(u64, Rc<[DomString]>)>>,
    /// The element's wrapper, which keeps the element's tree alive while the list lives.
    owner: Pin<Box<Traced<R>>>,
}

impl<R: Runtime> DOMTokenListData<R> {
    pub(crate) fn new(element: NodeId, attribute: &'static str) -> Self {
        Self {
            element,
            attribute,
            cached: RefCell::new(None),
            owner: Traced::boxed(),
        }
    }

    pub(crate) fn owner(&self) -> Pin<&Traced<R>> {
        self.owner.as_ref()
    }
}

pub struct DOMTokenList;

impl<R: Runtime> Class<R> for DOMTokenList {
    type Data = DOMTokenListData<R>;
    const NAME: &'static str = "DOMTokenList";
    const MEMBERS: &'static [Member<R>] = &[
        Member::readonly_attribute("length", length::<R>),
        Member::operation("item", 1, item::<R>),
        Member::operation("contains", 1, contains::<R>),
        Member::operation("add", 0, add::<R>),
        Member::operation("remove", 0, remove::<R>),
        Member::operation("toggle", 1, toggle::<R>),
        Member::operation("replace", 2, replace::<R>),
        Member::operation("supports", 1, supports::<R>),
        Member::attribute("value", value::<R>, set_value::<R>),
        Member::operation("toString", 0, value::<R>),
    ];
    const INDEXED: Option<IndexedProps<R>> = Some(IndexedProps {
        len: indexed_len::<R>,
        get: indexed_get::<R>,
        set: None,
    });
}

fn this<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<&'s DOMTokenListData<R>> {
    let this = args.this();
    match s.as_object(this).and_then(|o| s.unwrap::<DOMTokenList>(o)) {
        Some(data) => Ok(data),
        None => Err(s.throw_error(ErrorKind::TypeError, "Illegal invocation")),
    }
}

/// A `TypeError` unless at least `count` arguments are there, worded as the macros word it.
fn require<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>, count: usize, label: &str) -> JsResult<()> {
    if args.len() >= count {
        return Ok(());
    }
    let plural = if count == 1 { "" } else { "s" };
    let message = format!("DOMTokenList.{label}: at least {count} argument{plural} required");
    Err(s.throw_error(ErrorKind::TypeError, &message))
}

/// Argument `index` as a string.
fn string<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>, index: usize) -> JsResult<DomString> {
    <DomString as FromJs<R>>::from_js(s, args.get(index))
}

/// The tokens now: the ones kept, while the document has not changed since.
fn tokens<'s, R: Runtime>(s: &mut R::Scope<'s>, list: &DOMTokenListData<R>) -> JsResult<Rc<[DomString]>> {
    read::<R, _>(s, |doc| {
        let changes = doc.changes();
        if let Some((at, tokens)) = &*list.cached.borrow() {
            if *at == changes {
                return Rc::clone(tokens);
            }
        }
        let tokens: Rc<[DomString]> = doc.tokens(list.element, list.attribute).into();
        *list.cached.borrow_mut() = Some((changes, Rc::clone(&tokens)));
        tokens
    })
}

fn length<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let len = indexed_len::<R>(s, args)?;
    Ok(s.number(f64::from(len)))
}

/// `item(unsigned long index)`: the token at `index`, `null` past the end.
fn item<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let list = this::<R>(s, args)?;
    require::<R>(s, args, 1, "item")?;
    let index = <u32 as FromJs<R>>::from_js(s, args.get(0))?;
    let token = tokens::<R>(s, list)?
        .get(usize::try_from(index).unwrap_or(usize::MAX))
        .cloned();
    <Option<DomString> as IntoJs<R>>::into_js(token, s)
}

fn contains<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let list = this::<R>(s, args)?;
    require::<R>(s, args, 1, "contains")?;
    let token = string::<R>(s, args, 0)?;
    let present = tokens::<R>(s, list)?.contains(&token);
    Ok(s.boolean(present))
}

fn add<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let list = this::<R>(s, args)?;
    let mut new = Vec::with_capacity(args.len());
    for index in 0..args.len() {
        new.push(string::<R>(s, args, index)?);
    }
    change::<R, _>(s, |doc| doc.add_tokens(list.element, list.attribute, &new))?;
    Ok(s.undefined())
}

fn remove<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let list = this::<R>(s, args)?;
    let mut gone = Vec::with_capacity(args.len());
    for index in 0..args.len() {
        gone.push(string::<R>(s, args, index)?);
    }
    change::<R, _>(s, |doc| doc.remove_tokens(list.element, list.attribute, &gone))?;
    Ok(s.undefined())
}

/// `toggle(token, optional boolean force)`.
fn toggle<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let list = this::<R>(s, args)?;
    require::<R>(s, args, 1, "toggle")?;
    let token = string::<R>(s, args, 0)?;
    let force = match args.len() {
        0 | 1 => None,
        _ if s.kind(args.get(1)) == ValueKind::Undefined => None,
        _ => Some(<bool as FromJs<R>>::from_js(s, args.get(1))?),
    };
    let present = change::<R, _>(s, |doc| doc.toggle_token(list.element, list.attribute, &token, force))?;
    Ok(s.boolean(present))
}

/// `replace(token, newToken)`.
fn replace<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let list = this::<R>(s, args)?;
    require::<R>(s, args, 2, "replace")?;
    let old = string::<R>(s, args, 0)?;
    let new = string::<R>(s, args, 1)?;
    let done = change::<R, _>(s, |doc| doc.replace_token(list.element, list.attribute, &old, &new))?;
    Ok(s.boolean(done))
}

/// `class` defines no supported tokens, so asking throws (DOM 7.1, "validation steps").
fn supports<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    this::<R>(s, args)?;
    require::<R>(s, args, 1, "supports")?;
    string::<R>(s, args, 0)?;
    Err(s.throw_error(
        ErrorKind::TypeError,
        "DOMTokenList.supports: the attribute has no supported tokens",
    ))
}

/// `value`, and the stringifier: the attribute's value as it is, not the token set.
fn value<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let list = this::<R>(s, args)?;
    let value = read::<R, _>(s, |doc| {
        doc.get_attribute(list.element, &DomString::from(list.attribute))
            .cloned()
            .unwrap_or_default()
    })?;
    <DomString as IntoJs<R>>::into_js(value, s)
}

fn set_value<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    // no count check: a setter called without a value sets it from undefined (WebIDL 3.7.6)
    let list = this::<R>(s, args)?;
    let value = string::<R>(s, args, 0)?;
    change::<R, _>(s, |doc| {
        doc.set_attribute(list.element, &DomString::from(list.attribute), value)
    })?;
    Ok(s.undefined())
}

fn indexed_len<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<u32> {
    let list = this::<R>(s, args)?;
    let len = tokens::<R>(s, list)?.len();
    Ok(u32::try_from(len).unwrap_or(u32::MAX))
}

fn indexed_get<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>, index: u32) -> JsResult<Option<R::Value<'s>>> {
    let list = this::<R>(s, args)?;
    match tokens::<R>(s, list)?
        .get(usize::try_from(index).unwrap_or(usize::MAX))
        .cloned()
    {
        Some(token) => Ok(Some(<DomString as IntoJs<R>>::into_js(token, s)?)),
        None => Ok(None),
    }
}
