//! `HTMLImageElement` (HTML 4.8.3) and what a script sees of an image loading: `complete`,
//! the natural size, and the `load` or `error` event once the image came or could not.
//!
//! The host fetches an image when its `img` gets a `src` ("update the image data"): a script
//! sets it, inserts markup with an `img`, or the parser made one, which the host asks for at
//! `DOMContentLoaded` ([`request_images`]). It hands back the natural size, or nothing for an
//! image that could not be had or read ([`image_loaded`]). Each request has a generation, so
//! when `src` changes before the image came only the last one fires. While a request is on
//! its way its element is held, so a `new Image()` nothing else refers to still gets its event.
//! `srcset` and `<picture>` are not looked at: an `img` with only a `srcset` fetches nothing.

use std::rc::Rc;

use gosub_js::{DomString, JsResult, ResolverRoot, Root, Runtime, Scope};
use gosub_js_api::dom_exception::{DOMException, DomException, ErrorName};
use gosub_js_macros::interface;
use gosub_shared::node::NodeId;

use crate::element::HTMLElement;
use crate::event::{fire, FireAt};
use crate::node::NodeData;
use crate::realm::{change, dom, read};
use crate::window::shim;

/// Starts fetching the image of an `img` element for its request generation, from the
/// absolute URL; `None` for a `src` that is empty or no URL, which fails at once. False when it
/// fetches no images at all: then nothing fires. The last argument is the element's
/// `referrerpolicy` attribute, `""` without one. Must not call back into the realm: the host
/// hands back what came later, with [`image_loaded`].
pub type ImageLoader = dyn Fn(NodeId, u64, Option<String>, String) -> bool;

/// Where the request of an `img` is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Fetched {
    Pending,
    /// Its natural width and height.
    Loaded(u32, u32),
    Broken,
}

/// The current request of an `img` (HTML 4.8.4.1, "current request").
#[derive(Clone, Debug)]
pub(crate) struct ImageRequest {
    generation: u64,
    /// Absolute; empty for a `src` that is empty or no URL.
    url: String,
    fetched: Fetched,
}

/// What a request on its way holds: its element, so the wrapper and with it the listeners
/// live until the event fired, and the `decode()` promises waiting for it.
pub(crate) struct Held<R: Runtime> {
    /// Only held, never read.
    _element: Root<R>,
    decodes: Vec<ResolverRoot<R>>,
}

/// The images of the realm's `img` elements are fetched by `loader` from now on.
pub fn set_image_loader<'s, R: Runtime>(s: &mut R::Scope<'s>, loader: Rc<ImageLoader>) -> JsResult<()> {
    *dom::<R>(s)?.image_loader.borrow_mut() = Some(loader);
    Ok(())
}

/// Asks for the image of each `img` in the document with a `src` and no request yet: the ones
/// the parser made. For the host, once the document is parsed.
pub fn request_images<'s, R: Runtime>(s: &mut R::Scope<'s>) -> JsResult<()> {
    let root = read::<R, _>(s, |doc| doc.root())?;
    request_in::<R>(s, &[root])
}

/// The image of `element`'s request `generation` came with its natural size, or could not be
/// had (`None`): `complete` and the size say so, then `load` or `error` fires at it, as the
/// task HTML queues. What a request that is no longer current brought is dropped. For the
/// host, outside any script.
pub fn image_loaded<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    element: NodeId,
    generation: u64,
    size: Option<(u32, u32)>,
) -> JsResult<()> {
    let dom = dom::<R>(s)?;
    {
        let mut images = dom.images.borrow_mut();
        let Some(request) = images.get_mut(&element).filter(|r| r.generation == generation) else {
            return Ok(());
        };
        request.fetched = size.map_or(Fetched::Broken, |(w, h)| Fetched::Loaded(w, h));
    }
    // dropped only once the event fired: the element must live through it
    let held = dom.image_holds.borrow_mut().remove(&element);
    let kind = if size.is_some() { "load" } else { "error" };
    let fired = fire::<R>(s, FireAt::Node(element), kind, false);
    if let Some(held) = held {
        settle::<R>(s, held.decodes, size.is_some())?;
    }
    fired
}

/// Resolves the `decode()` promises of a request, or rejects them with an `EncodingError`.
fn settle<'s, R: Runtime>(s: &mut R::Scope<'s>, decodes: Vec<ResolverRoot<R>>, loaded: bool) -> JsResult<()> {
    for decode in decodes {
        let Some(resolver) = s.rooted_resolver(&decode) else {
            continue;
        };
        if loaded {
            let undefined = s.undefined();
            s.resolve(resolver, undefined)?;
        } else {
            let broken = encoding_error::<R>(s)?;
            s.reject(resolver, broken)?;
        }
    }
    Ok(())
}

fn encoding_error<'s, R: Runtime>(s: &mut R::Scope<'s>) -> JsResult<R::Value<'s>> {
    let exception = DomException::with_name(ErrorName::EncodingError, "the image could not be decoded");
    Ok(s.new_instance::<DOMException>(exception)?.into())
}

/// Drops the request of `id` and what it held: its `decode()` promises are rejected.
fn drop_request<'s, R: Runtime>(s: &mut R::Scope<'s>, id: NodeId) -> JsResult<()> {
    let dom = dom::<R>(s)?;
    dom.images.borrow_mut().remove(&id);
    let held = dom.image_holds.borrow_mut().remove(&id);
    match held {
        Some(held) => settle::<R>(s, held.decodes, false),
        None => Ok(()),
    }
}

/// After `copy` was cloned from a node: the `img` elements in it with a `src` ask for their
/// image, as setting the copied attributes does.
pub(crate) fn cloned<'s, R: Runtime>(s: &mut R::Scope<'s>, copy: NodeId) -> JsResult<()> {
    request_in::<R>(s, &[copy])
}

/// Forgets the requests of the freed nodes `ids`: none of them can be on its way, as a
/// request holds its element.
pub(crate) fn freed<R: Runtime>(dom: &crate::realm::DomData<R>, ids: &[NodeId]) {
    let mut images = dom.images.borrow_mut();
    for id in ids {
        images.remove(id);
    }
}

/// Asks for the images of the `img` elements with a `src` under `roots`, themselves included,
/// that have no request yet.
pub(crate) fn request_in<'s, R: Runtime>(s: &mut R::Scope<'s>, roots: &[NodeId]) -> JsResult<()> {
    let found = read::<R, _>(s, |doc| {
        let mut found = Vec::new();
        let mut stack: Vec<NodeId> = roots.iter().rev().copied().collect();
        while let Some(node) = stack.pop() {
            if doc.is_html_named(node, "img") && doc.get_attribute(node, &DomString::from("src")).is_some() {
                found.push(node);
            }
            stack.extend(doc.children(node).iter().rev());
        }
        found
    })?;
    let fresh: Vec<NodeId> = {
        let images = dom::<R>(s)?.images.borrow();
        found.into_iter().filter(|id| !images.contains_key(id)).collect()
    };
    for id in fresh {
        update::<R>(s, id)?;
    }
    Ok(())
}

/// After attribute `name` of `id` was set or removed: an `img` whose `src` or `srcset` changed
/// asks for its image again.
pub(crate) fn attribute_changed<'s, R: Runtime>(s: &mut R::Scope<'s>, id: NodeId, name: &DomString) -> JsResult<()> {
    let relevant = name
        .as_str()
        .is_some_and(|name| name.eq_ignore_ascii_case("src") || name.eq_ignore_ascii_case("srcset"));
    if relevant && read::<R, _>(s, |doc| doc.is_html_named(id, "img"))? {
        update::<R>(s, id)?;
    }
    Ok(())
}

/// HTML 4.8.4.3 "update the image data", for `src` only: a new request for what `src` says,
/// which replaces the one before. Without `src` there is none, and nothing fires; nor for an
/// `img` of a document that is not the page's, such as a template's contents. Without a
/// loader, as in a realm no host loads for, nothing is asked.
fn update<'s, R: Runtime>(s: &mut R::Scope<'s>, id: NodeId) -> JsResult<()> {
    let dom = dom::<R>(s)?;
    let Some(loader) = dom.image_loader.borrow().clone() else {
        return Ok(());
    };
    let src = read::<R, _>(s, |doc| {
        let active = doc.owner_document(id) == doc.owner_document(doc.root());
        let src = doc.get_attribute(id, &DomString::from("src")).filter(|_| active);
        src.map(|src| {
            let src = src.to_string_lossy();
            (!src.is_empty()).then(|| doc.resolve_url(&src)).flatten()
        })
    })?;
    // the request before is replaced, whatever comes of this one
    drop_request::<R>(s, id)?;
    let Some(url) = src else {
        return Ok(());
    };
    let policy = read::<R, _>(s, |doc| {
        doc.get_attribute(id, &DomString::from("referrerpolicy"))
            .map(|policy| policy.to_string_lossy().into_owned())
            .unwrap_or_default()
    })?;
    let generation = dom.image_generation.get() + 1;
    dom.image_generation.set(generation);
    if !loader(id, generation, url.clone(), policy) {
        return Ok(());
    }
    dom.images.borrow_mut().insert(
        id,
        ImageRequest {
            generation,
            url: url.unwrap_or_default(),
            fetched: Fetched::Pending,
        },
    );
    let element = crate::realm::wrap::<R>(s, id)?;
    let element = s.root(element.into());
    dom.image_holds.borrow_mut().insert(
        id,
        Held {
            _element: element,
            decodes: Vec::new(),
        },
    );
    Ok(())
}

pub struct HTMLImageElement;

// interface HTMLImageElement : HTMLElement, without srcset, sizes, crossOrigin, useMap,
// isMap, referrerPolicy, decoding, loading and fetchPriority
#[interface(name = "HTMLImageElement", extends = HTMLElement)]
impl HTMLImageElement {
    /// The `src` attribute, resolved against the document's URL.
    #[attribute]
    fn src<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<String> {
        read::<R, _>(s, |doc| match doc.get_attribute(this.id(), &DomString::from("src")) {
            Some(value) => {
                let value = value.to_string_lossy();
                doc.resolve_url(&value).unwrap_or_else(|| value.into_owned())
            }
            None => String::new(),
        })
    }

    fn set_src<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, value: DomString) -> JsResult<()> {
        let name = DomString::from("src");
        change::<R, _>(s, |doc| doc.set_attribute(this.id(), &name, value))?;
        update::<R>(s, this.id())
    }

    #[attribute]
    fn alt<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<DomString> {
        read::<R, _>(s, |doc| {
            doc.get_attribute(this.id(), &DomString::from("alt"))
                .cloned()
                .unwrap_or_default()
        })
    }

    fn set_alt<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, value: DomString) -> JsResult<()> {
        let name = DomString::from("alt");
        change::<R, _>(s, |doc| doc.set_attribute(this.id(), &name, value))
    }

    /// The `width` attribute, else the natural width; the rendered width is not known to
    /// scripts here.
    #[attribute]
    fn width<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<u32> {
        dimension::<R>(s, this.id(), "width")
    }

    fn set_width<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, value: u32) -> JsResult<()> {
        let name = DomString::from("width");
        change::<R, _>(s, |doc| {
            doc.set_attribute(this.id(), &name, DomString::from(value.to_string()))
        })
    }

    /// As `width`.
    #[attribute]
    fn height<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<u32> {
        dimension::<R>(s, this.id(), "height")
    }

    fn set_height<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, value: u32) -> JsResult<()> {
        let name = DomString::from("height");
        change::<R, _>(s, |doc| {
            doc.set_attribute(this.id(), &name, DomString::from(value.to_string()))
        })
    }

    /// True without a `src` or with an empty one, and once the image came or could not;
    /// false while it is on its way, or not asked for yet.
    #[attribute(readonly)]
    fn complete<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<bool> {
        let id = this.id();
        let empty = read::<R, _>(s, |doc| {
            doc.get_attribute(id, &DomString::from("src"))
                .is_none_or(DomString::is_empty)
        })?;
        if empty {
            return Ok(true);
        }
        Ok(request::<R>(s, id)?.is_some_and(|r| r.fetched != Fetched::Pending))
    }

    /// 0 until the image came.
    #[attribute(readonly)]
    fn natural_width<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<u32> {
        Ok(natural::<R>(s, this.id())?.map_or(0, |(width, _)| width))
    }

    #[attribute(readonly)]
    fn natural_height<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<u32> {
        Ok(natural::<R>(s, this.id())?.map_or(0, |(_, height)| height))
    }

    /// The URL of the current request, `""` before there is one.
    #[attribute(readonly)]
    fn current_src<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<String> {
        Ok(request::<R>(s, this.id())?.map(|r| r.url).unwrap_or_default())
    }

    /// Resolves once the image came, rejects with an `EncodingError` when it could not, when
    /// there is none to come, or when `src` changes first. Nothing is decoded ahead of painting
    /// here, so coming is enough.
    #[operation]
    fn decode<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<R::Value<'s>> {
        let id = this.id();
        let resolver = s.new_promise()?;
        let promise = s.promise(resolver);
        let fetched = request::<R>(s, id)?.map(|r| r.fetched);
        match fetched {
            Some(Fetched::Pending) => {
                let decode = s.root_resolver(resolver);
                let dom = dom::<R>(s)?;
                match dom.image_holds.borrow_mut().get_mut(&id) {
                    Some(held) => held.decodes.push(decode),
                    None => drop(decode),
                }
            }
            Some(Fetched::Loaded(..)) => {
                let undefined = s.undefined();
                s.resolve(resolver, undefined)?;
            }
            Some(Fetched::Broken) | None => {
                let broken = encoding_error::<R>(s)?;
                s.reject(resolver, broken)?;
            }
        }
        Ok(promise.into())
    }
}

fn request<'s, R: Runtime>(s: &mut R::Scope<'s>, id: NodeId) -> JsResult<Option<ImageRequest>> {
    Ok(dom::<R>(s)?.images.borrow().get(&id).cloned())
}

fn natural<'s, R: Runtime>(s: &mut R::Scope<'s>, id: NodeId) -> JsResult<Option<(u32, u32)>> {
    Ok(request::<R>(s, id)?.and_then(|r| match r.fetched {
        Fetched::Loaded(width, height) => Some((width, height)),
        _ => None,
    }))
}

/// The `width` or `height` attribute as a non-negative integer, else that natural dimension,
/// else 0.
fn dimension<'s, R: Runtime>(s: &mut R::Scope<'s>, id: NodeId, name: &str) -> JsResult<u32> {
    let written = read::<R, _>(s, |doc| {
        doc.get_attribute(id, &DomString::from(name)).and_then(|value| {
            let value = value.to_string_lossy();
            let value = value.trim_start_matches(|c: char| c.is_ascii_whitespace());
            let value = value.strip_prefix('+').unwrap_or(value);
            let digits = value.bytes().take_while(u8::is_ascii_digit).count();
            value[..digits].parse::<u32>().ok()
        })
    })?;
    if let Some(written) = written {
        return Ok(written);
    }
    Ok(natural::<R>(s, id)?.map_or(0, |(width, height)| if name == "width" { width } else { height }))
}

/// Puts `Image` on the realm. After the interfaces and `document`.
pub(crate) fn install<'s, R: Runtime>(s: &mut R::Scope<'s>, global: R::Object<'s>) -> JsResult<()> {
    shim::<R>(s, IMAGE, &[global.into()]).map(drop)
}

const IMAGE: &str = r#"(function (window) {
    'use strict';
    const document = window.document;
    const call = Function.prototype.call.bind(Function.prototype.call);
    const Proto = window.HTMLImageElement.prototype;
    const createElement = window.Document.prototype.createElement;
    const setAttribute = window.Element.prototype.setAttribute;

    // `new Image(width, height)` (HTML 4.8.3)
    const Image = function Image(width, height) {
        if (new.target === undefined) { throw new TypeError("Constructor Image requires 'new'"); }
        const img = call(createElement, document, 'img');
        if (width !== undefined) { call(setAttribute, img, 'width', String(width >>> 0)); }
        if (height !== undefined) { call(setAttribute, img, 'height', String(height >>> 0)); }
        return img;
    };
    Object.defineProperty(Image, 'prototype', { value: Proto, writable: false });
    // both arguments are optional, so the IDL gives a length of 0
    Object.defineProperty(Image, 'length', { value: 0 });
    Object.defineProperty(window, 'Image', { value: Image, writable: true, configurable: true });
})"#;
