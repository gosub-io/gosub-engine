//! A small DOM-like hierarchy bound with `#[interface]`: its class tables, and its natives
//! called through a stub runtime and, from scripts, on V8.

// panics are how a test helper fails
#![allow(clippy::panic)]
// the test classes make `Traced` slots
#![allow(unsafe_code)]

mod console;
mod on_v8;
mod stub;

use std::cell::{Cell, RefCell};
use std::pin::Pin;

use gosub_js::{
    class_info, Class, Constant, Constructor, Embeds, ErrorKind, Intrinsic, JsResult, Member, MemberFlags, Namespace,
    NativeFn, Runtime, Scope, Traced,
};
use gosub_js_macros::{interface, namespace, Trace};

use stub::{Stub, StubScope, Val};

#[derive(Trace)]
pub struct NodeData<R: Runtime> {
    name: String,
    id: RefCell<String>,
    attributes: RefCell<Vec<(String, String)>>,
    style: Pin<Box<Traced<R>>>,
}

impl<R: Runtime> NodeData<R> {
    fn new(name: &str) -> Self {
        Self {
            name: name.to_string(),
            id: RefCell::default(),
            attributes: RefCell::default(),
            style: Traced::boxed(),
        }
    }
}

pub struct Node;
pub struct Element;

#[interface(data = NodeData<R>)]
impl Node {
    #[constant]
    pub const ELEMENT_NODE: u16 = 1;

    #[constant(name = "LEGACY")]
    pub const LEGACY_FLAG: bool = true;

    #[attribute(readonly)]
    fn node_name<R: Runtime>(this: &NodeData<R>) -> String {
        this.name.clone()
    }

    #[operation]
    fn has_attributes<R: Runtime>(this: &NodeData<R>) -> bool {
        !this.attributes.borrow().is_empty()
    }
}

/// What a `Gadget` carries; a `Widget`'s data holds it.
#[derive(Trace)]
pub struct GadgetData<R: Runtime> {
    clicks: Cell<u32>,
    /// What `keep` was last given.
    kept: Pin<Box<Traced<R>>>,
}

impl<R: Runtime> GadgetData<R> {
    fn new() -> Self {
        Self {
            clicks: Cell::new(0),
            kept: Traced::boxed(),
        }
    }
}

#[derive(Trace)]
pub struct WidgetData<R: Runtime> {
    label: String,
    gadget: GadgetData<R>,
}

impl<R: Runtime> WidgetData<R> {
    fn new(label: &str) -> Self {
        Self {
            label: label.to_string(),
            gadget: GadgetData::new(),
        }
    }
}

impl<R: Runtime> Embeds<GadgetData<R>> for WidgetData<R> {
    fn parent_data(&self) -> &GadgetData<R> {
        &self.gadget
    }
}

pub struct Gadget;
pub struct Widget;
pub struct Gizmo;
pub struct Doohickey;

#[interface(data = GadgetData<R>)]
impl Gadget {
    #[constructor]
    fn constructor<R: Runtime>() -> GadgetData<R> {
        GadgetData::new()
    }

    #[operation]
    fn click<R: Runtime>(this: &GadgetData<R>) -> u32 {
        this.clicks.set(this.clicks.get() + 1);
        this.clicks.get()
    }

    #[operation]
    fn keep<'s, R: Runtime>(this: &GadgetData<R>, s: &mut R::Scope<'s>, value: R::Value<'s>) {
        s.store(this.kept.as_ref(), Some(value));
    }

    #[attribute(readonly)]
    fn kept<'s, R: Runtime>(this: &GadgetData<R>, s: &mut R::Scope<'s>) -> R::Value<'s> {
        s.load(this.kept.as_ref()).unwrap_or_else(|| s.undefined())
    }

    /// The object it was called on, and its first argument.
    #[operation]
    fn itself<'s, R: Runtime>(_this: &GadgetData<R>, #[this] object: R::Object<'s>, _tag: u32) -> R::Object<'s> {
        object
    }
}

// interface Widget : Gadget, with data of its own that holds Gadget's
#[interface(extends = Gadget, data = WidgetData<R>)]
impl Widget {
    #[constructor]
    fn constructor<R: Runtime>(label: String) -> WidgetData<R> {
        WidgetData::new(&label)
    }

    #[attribute(readonly)]
    fn label<R: Runtime>(this: &WidgetData<R>) -> String {
        this.label.clone()
    }
}

// below Widget, with its data, once implied and once named
#[interface(extends = Widget)]
impl Gizmo {
    /// Makes its instance, to keep `kept` in it.
    #[constructor]
    fn constructor<'s, R: Runtime>(
        s: &mut R::Scope<'s>,
        label: String,
        #[optional] kept: Option<R::Value<'s>>,
    ) -> JsResult<R::Object<'s>> {
        let object = s.new_instance::<Self>(WidgetData::new(&label))?;
        if let (Some(kept), Some(data)) = (kept, s.unwrap::<Self>(object)) {
            s.store(data.gadget.kept.as_ref(), Some(kept));
        }
        Ok(object)
    }
}

#[interface(extends = Gizmo, data = WidgetData<R>)]
impl Doohickey {
    #[constructor]
    fn constructor<R: Runtime>(label: String) -> WidgetData<R> {
        WidgetData::new(&label)
    }
}

thread_local! {
    static DEFAULT_NAME: RefCell<String> = RefCell::new("div".to_string());
    static CREATED: Cell<u32> = const { Cell::new(0) };
}

#[interface(name = "Element", extends = Node, data = NodeData<R>)]
impl Element {
    #[constructor]
    fn constructor<R: Runtime>(name: String) -> NodeData<R> {
        CREATED.with(|c| c.set(c.get() + 1));
        NodeData::new(&name)
    }

    #[attribute]
    fn id<R: Runtime>(this: &NodeData<R>) -> String {
        this.id.borrow().clone()
    }

    fn set_id<R: Runtime>(this: &NodeData<R>, value: String) {
        *this.id.borrow_mut() = value;
    }

    #[attribute]
    fn r#type<R: Runtime>(this: &NodeData<R>) -> Option<String> {
        Self::get_attribute(this, "type".to_string())
    }

    fn set_type<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, value: Option<String>) -> JsResult<()> {
        match value {
            Some(value) if value.is_empty() => Err(s.throw_error(ErrorKind::TypeError, "empty type")),
            Some(value) => {
                Self::set_attribute(this, "type".to_string(), value);
                Ok(())
            }
            None => Ok(()),
        }
    }

    #[attribute(readonly)]
    #[legacy_unforgeable]
    fn tag_name<R: Runtime>(this: &NodeData<R>) -> String {
        this.name.clone()
    }

    #[attribute(readonly)]
    #[same_object(cache = style)]
    fn style<'s, R: Runtime>(_this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<R::Object<'s>> {
        s.new_object()
    }

    #[operation]
    fn set_attribute<R: Runtime>(this: &NodeData<R>, name: String, value: String) {
        let mut attributes = this.attributes.borrow_mut();
        match attributes.iter_mut().find(|(n, _)| *n == name) {
            Some((_, v)) => *v = value,
            None => attributes.push((name, value)),
        }
    }

    #[operation]
    fn get_attribute<R: Runtime>(this: &NodeData<R>, name: String) -> Option<String> {
        let attributes = this.attributes.borrow();
        attributes.iter().find(|(n, _)| *n == name).map(|(_, v)| v.clone())
    }

    #[operation]
    fn toggle_attribute<R: Runtime>(this: &NodeData<R>, name: String, #[optional] force: Option<bool>) -> bool {
        let present = Self::get_attribute(this, name.clone()).is_some();
        let want = force.unwrap_or(!present);
        if want && !present {
            Self::set_attribute(this, name, String::new());
        } else if !want {
            this.attributes.borrow_mut().retain(|(n, _)| *n != name);
        }
        want
    }

    #[operation]
    fn clone_node<R: Runtime>(this: &NodeData<R>, #[optional(default = false)] deep: bool) -> String {
        format!("{} deep={deep}", this.name)
    }

    #[operation]
    fn append<'s, R: Runtime>(_this: &NodeData<R>, #[variadic] nodes: Vec<R::Value<'s>>) -> u32 {
        nodes.len() as u32
    }

    #[operation]
    fn before<R: Runtime>(_this: &NodeData<R>, first: String, #[variadic] rest: Vec<String>) -> String {
        std::iter::once(first).chain(rest).collect::<Vec<_>>().join(",")
    }

    #[operation]
    fn add_listener<'s, R: Runtime>(_this: &NodeData<R>, listener: R::Function<'s>) -> R::Function<'s> {
        listener
    }

    #[operation]
    fn adopt<'s, R: Runtime>(_this: &NodeData<R>, node: R::Object<'s>) -> R::Object<'s> {
        node
    }

    #[operation]
    fn insert_before<'s, R: Runtime>(
        _this: &NodeData<R>,
        _node: R::Object<'s>,
        child: Option<R::Object<'s>>,
    ) -> Option<R::Object<'s>> {
        child
    }

    pub const LIMIT: u32 = 3;

    #[operation]
    fn describe<R: Runtime>(
        _this: &NodeData<R>,
        #[optional(default = "none")] label: String,
        #[optional(default = Self::LIMIT)] limit: u32,
    ) -> String {
        format!("{label} {limit}")
    }

    #[operation]
    fn join<R: Runtime>(_this: &NodeData<R>, names: Vec<String>) -> String {
        names.join(",")
    }

    #[operation]
    fn counts<R: Runtime>(_this: &NodeData<R>, first: Option<Vec<u32>>, #[optional] more: Option<Vec<u32>>) -> String {
        format!("{first:?} {more:?}")
    }

    #[operation]
    fn rows<R: Runtime>(_this: &NodeData<R>, #[variadic] rows: Vec<Vec<String>>) -> String {
        rows.iter().map(|row| row.join(",")).collect::<Vec<_>>().join(";")
    }

    #[operation(name = "closest")]
    #[legacy_unforgeable]
    fn find_ancestor<'s, R: Runtime>(_this: &NodeData<R>, s: &mut R::Scope<'s>, _selectors: String) -> JsResult<()> {
        Err(s.throw_error(ErrorKind::SyntaxError, "not a selector"))
    }

    #[static_operation]
    fn is_valid_name(name: String) -> bool {
        !name.is_empty()
    }

    #[static_attribute(readonly)]
    fn created() -> u32 {
        CREATED.with(Cell::get)
    }

    #[static_attribute]
    fn default_name() -> String {
        DEFAULT_NAME.with(|n| n.borrow().clone())
    }

    fn set_default_name(value: String) {
        DEFAULT_NAME.with(|n| *n.borrow_mut() = value);
    }
}

/// An interface that is its own data, without a parent; in a module that imports nothing
/// the expansion needs.
mod own_data {
    use std::cell::Cell;

    use gosub_js::Scope as _;

    #[derive(gosub_js_macros::Trace)]
    pub struct Counter {
        pub count: Cell<u32>,
    }

    #[gosub_js_macros::interface]
    impl Counter {
        // one that takes the scope and throws
        #[constructor]
        fn constructor<'s, R: gosub_js::Runtime>(s: &mut R::Scope<'s>, start: u32) -> gosub_js::JsResult<Self> {
            if start > 100 {
                return Err(s.throw_error(gosub_js::ErrorKind::RangeError, "start is at most 100"));
            }
            Ok(Self {
                count: Cell::new(start),
            })
        }

        #[operation]
        fn increment(&self, #[optional(default = 1)] by: u32) -> u32 {
            self.count.set(self.count.get() + by);
            self.count.get()
        }
    }
}

use own_data::Counter;

fn find<'a>(members: &'a [Member<Stub>], name: &str) -> &'a Member<Stub> {
    match members.iter().find(|m| m.name() == name) {
        Some(m) => m,
        None => panic!("no member {name}"),
    }
}

fn operation(members: &[Member<Stub>], name: &str) -> (u32, NativeFn<Stub>, MemberFlags) {
    match find(members, name) {
        Member::Operation {
            length, call, flags, ..
        } => (*length, *call, *flags),
        _ => panic!("{name} is not an operation"),
    }
}

fn attribute(members: &[Member<Stub>], name: &str) -> (NativeFn<Stub>, Option<NativeFn<Stub>>, MemberFlags) {
    match find(members, name) {
        Member::Attribute { get, set, flags, .. } => (*get, *set, *flags),
        _ => panic!("{name} is not an attribute"),
    }
}

fn names(members: &[Member<Stub>]) -> Vec<&'static str> {
    members.iter().map(Member::name).collect()
}

fn element(s: &mut StubScope, name: &str) -> Val {
    s.instance::<Element>(NodeData::new(name))
}

#[test]
fn class_tables_say_what_the_idl_says() {
    let node = class_info::<Stub, Node>();
    assert_eq!(node.name, "Node");
    assert!(node.parent.is_none());
    assert!(matches!(node.constructor, Constructor::Illegal));
    assert_eq!(
        names(node.members),
        ["nodeName", "hasAttributes", "ELEMENT_NODE", "LEGACY"]
    );
    assert!(node.statics.is_empty());
    match find(node.members, "ELEMENT_NODE") {
        Member::Constant { value, .. } => assert_eq!(*value, Constant::Number(1.0)),
        _ => panic!("ELEMENT_NODE is not a constant"),
    }
    match find(node.members, "LEGACY") {
        Member::Constant { value, .. } => assert_eq!(*value, Constant::Bool(true)),
        _ => panic!("LEGACY is not a constant"),
    }
    assert!(attribute(node.members, "nodeName").1.is_none());

    let element = class_info::<Stub, Element>();
    assert_eq!(element.name, "Element");
    assert_eq!(element.data, node.data);
    let parent = element.parent.map(|parent| parent());
    assert_eq!(parent.map(|p| p.id), Some(node.id));
    assert!(matches!(element.constructor, Constructor::Native { length: 1, .. }));
    assert_eq!(
        names(element.members),
        [
            "id",
            "type",
            "tagName",
            "style",
            "setAttribute",
            "getAttribute",
            "toggleAttribute",
            "cloneNode",
            "append",
            "before",
            "addListener",
            "adopt",
            "insertBefore",
            "describe",
            "join",
            "counts",
            "rows",
            "closest"
        ]
    );
    assert_eq!(names(element.statics), ["isValidName", "created", "defaultName"]);

    // readonly is no setter
    assert!(attribute(element.members, "id").1.is_some());
    assert!(attribute(element.members, "tagName").1.is_none());
    assert!(attribute(element.members, "style").1.is_none());
    assert!(attribute(element.statics, "created").1.is_none());
    assert!(attribute(element.statics, "defaultName").1.is_some());

    // length counts the required arguments
    let lengths: Vec<u32> = [
        "setAttribute",
        "getAttribute",
        "toggleAttribute",
        "cloneNode",
        "append",
        "before",
    ]
    .iter()
    .map(|name| operation(element.members, name).0)
    .collect();
    assert_eq!(lengths, [2, 1, 1, 0, 0, 1]);
    assert_eq!(operation(element.statics, "isValidName").0, 1);

    // [LegacyUnforgeable]
    assert!(attribute(element.members, "tagName").2.unforgeable);
    assert!(operation(element.members, "closest").2.unforgeable);
    assert!(!attribute(element.members, "id").2.unforgeable);
    assert!(!operation(element.members, "setAttribute").2.unforgeable);

    let counter = class_info::<Stub, Counter>();
    assert_eq!(counter.name, "Counter");
    assert_eq!(counter.data, std::any::TypeId::of::<Counter>());
}

#[test]
fn attributes_get_and_set() {
    let mut s = StubScope::new();
    let el = element(&mut s, "div");
    let members = <Element as Class<Stub>>::MEMBERS;

    let (get, set, _) = attribute(members, "id");
    assert_eq!(s.call_text(get, el, &[], false), "");
    let value = s.str("main");
    assert!(matches!(
        s.call_native(set.unwrap_or(get), el, &[value], false),
        Ok(Val::Undefined)
    ));
    assert_eq!(s.call_text(get, el, &[], false), "main");

    // a setter without its value sets undefined; the receiver is checked either way
    assert!(matches!(
        s.call_native(set.unwrap_or(get), el, &[], false),
        Ok(Val::Undefined)
    ));
    assert_eq!(s.call_text(get, el, &[], false), "undefined");
    let plain = s.new_object().unwrap_or(Val::Undefined);
    assert!(s.call_native(set.unwrap_or(get), plain, &[], false).is_err());
    assert_eq!(s.error_message(), Some("Illegal invocation"));
    let value = s.str("x");
    assert!(s.call_native(set.unwrap_or(get), plain, &[value], false).is_err());
    assert_eq!(s.error_message(), Some("Illegal invocation"));

    // an inherited member works on the child's instance
    let (node_name, _, _) = attribute(<Node as Class<Stub>>::MEMBERS, "nodeName");
    assert_eq!(s.call_text(node_name, el, &[], false), "div");

    // a nullable attribute; a setter that throws
    let (get, set, _) = attribute(members, "type");
    assert!(matches!(s.call_native(get, el, &[], false), Ok(Val::Null)));
    let empty = s.str("");
    assert!(s.call_native(set.unwrap_or(get), el, &[empty], false).is_err());
    assert_eq!(s.error, Some((ErrorKind::TypeError, "empty type".to_string())));
    let button = s.str("button");
    assert!(s.call_native(set.unwrap_or(get), el, &[button], false).is_ok());
    assert_eq!(s.call_text(get, el, &[], false), "button");
}

#[test]
fn a_member_on_the_wrong_receiver_throws() {
    let mut s = StubScope::new();
    let members = <Element as Class<Stub>>::MEMBERS;
    let (get, _, _) = attribute(members, "id");

    let node = s.instance::<Node>(NodeData::new("text"));
    let plain = s.new_object().unwrap_or(Val::Undefined);
    for this in [node, plain, Val::Undefined, Val::Num(1.0)] {
        assert!(s.call_native(get, this, &[], false).is_err());
        assert_eq!(s.error, Some((ErrorKind::TypeError, "Illegal invocation".to_string())));
    }
}

#[test]
fn arguments_convert_as_webidl_says() {
    let mut s = StubScope::new();
    let el = element(&mut s, "p");
    let members = <Element as Class<Stub>>::MEMBERS;

    // too few arguments: the receiver is checked first, then the count
    let (_, set_attribute, _) = operation(members, "setAttribute");
    let one = s.str("x");
    assert!(s.call_native(set_attribute, el, &[one], false).is_err());
    assert_eq!(
        s.error_message(),
        Some("Element.setAttribute: at least 2 arguments required")
    );
    assert!(s.call_native(set_attribute, Val::Null, &[one], false).is_err());
    assert_eq!(s.error_message(), Some("Illegal invocation"));

    // DOMString from a number, nullable result
    let (_, get_attribute, _) = operation(members, "getAttribute");
    assert!(s.call_native(set_attribute, el, &[one, Val::Num(4.0)], false).is_ok());
    assert_eq!(s.call_text(get_attribute, el, &[one], false), "4");
    let missing = s.str("y");
    assert!(matches!(
        s.call_native(get_attribute, el, &[missing], false),
        Ok(Val::Null)
    ));

    // optional: missing and undefined are None, anything else converts
    let (_, toggle, _) = operation(members, "toggleAttribute");
    let hidden = s.str("hidden");
    assert!(matches!(
        s.call_native(toggle, el, &[hidden], false),
        Ok(Val::Bool(true))
    ));
    assert!(matches!(
        s.call_native(toggle, el, &[hidden, Val::Undefined], false),
        Ok(Val::Bool(false))
    ));
    assert!(matches!(
        s.call_native(toggle, el, &[hidden, Val::Num(1.0)], false),
        Ok(Val::Bool(true))
    ));
    assert!(matches!(
        s.call_native(toggle, el, &[hidden, Val::Null], false),
        Ok(Val::Bool(false))
    ));

    // optional with a default
    let (_, clone, _) = operation(members, "cloneNode");
    assert_eq!(s.call_text(clone, el, &[], false), "p deep=false");
    assert_eq!(s.call_text(clone, el, &[Val::Undefined], false), "p deep=false");
    assert_eq!(s.call_text(clone, el, &[Val::Num(1.0)], false), "p deep=true");

    // variadic, of `any` and of a converted type
    let (_, append, _) = operation(members, "append");
    assert!(matches!(s.call_native(append, el, &[], false), Ok(Val::Num(0.0))));
    assert!(matches!(
        s.call_native(append, el, &[Val::Null, one, el], false),
        Ok(Val::Num(3.0))
    ));
    let (_, before, _) = operation(members, "before");
    assert_eq!(s.call_text(before, el, &[one], false), "x");
    assert_eq!(
        s.call_text(before, el, &[one, Val::Num(2.0), Val::Bool(true)], false),
        "x,2,true"
    );

    // object and callback handles are checked, not converted
    let (_, adopt, _) = operation(members, "adopt");
    assert!(matches!(s.call_native(adopt, el, &[el], false), Ok(v) if v == el));
    assert!(s.call_native(adopt, el, &[one], false).is_err());
    assert_eq!(s.error_message(), Some("Element.adopt: argument 1 is not an object"));
    let (_, add_listener, _) = operation(members, "addListener");
    assert!(s.call_native(add_listener, el, &[el], false).is_err());
    assert_eq!(
        s.error_message(),
        Some("Element.addListener: argument 1 is not a function")
    );
    // a nullable object: null and undefined are None, and None is null
    let (length, insert_before, _) = operation(members, "insertBefore");
    assert_eq!(length, 2);
    assert!(matches!(
        s.call_native(insert_before, el, &[el, Val::Null], false),
        Ok(Val::Null)
    ));
    assert!(matches!(
        s.call_native(insert_before, el, &[el, Val::Undefined], false),
        Ok(Val::Null)
    ));
    assert!(matches!(s.call_native(insert_before, el, &[el, el], false), Ok(v) if v == el));
    assert!(s.call_native(insert_before, el, &[el, one], false).is_err());
    assert_eq!(
        s.error_message(),
        Some("Element.insertBefore: argument 2 is not an object")
    );

    // a DOMString default, and one that names the interface's own const
    let (_, describe, _) = operation(members, "describe");
    assert_eq!(s.call_text(describe, el, &[], false), "none 3");
    assert_eq!(s.call_text(describe, el, &[one, Val::Num(7.0)], false), "x 7");

    // sequences: the stub has no iterable, so any value throws, but a nullable or optional
    // one is None first
    let (length, join, _) = operation(members, "join");
    assert_eq!(length, 1);
    assert!(s.call_native(join, el, &[one], false).is_err());
    assert_eq!(s.error_message(), Some("value is not a sequence"));
    assert!(s.call_native(join, el, &[el], false).is_err());
    assert_eq!(s.error_message(), Some("value is not a sequence"));
    let (length, counts, _) = operation(members, "counts");
    assert_eq!(length, 1);
    assert_eq!(s.call_text(counts, el, &[Val::Null], false), "None None");
    assert_eq!(
        s.call_text(counts, el, &[Val::Undefined, Val::Undefined], false),
        "None None"
    );
    assert!(s.call_native(counts, el, &[Val::Null, Val::Null], false).is_err());
    let (length, rows, _) = operation(members, "rows");
    assert_eq!(length, 0);
    assert_eq!(s.call_text(rows, el, &[], false), "");

    let f = s.function(add_listener);
    assert!(matches!(s.call_native(add_listener, el, &[f], false), Ok(v) if v == f));
}

#[test]
fn an_err_is_the_exception() {
    let mut s = StubScope::new();
    let el = element(&mut s, "p");
    let (_, closest, _) = operation(<Element as Class<Stub>>::MEMBERS, "closest");
    let selector = s.str(">");
    assert!(s.call_native(closest, el, &[selector], false).is_err());
    assert_eq!(s.error, Some((ErrorKind::SyntaxError, "not a selector".to_string())));
}

#[test]
fn same_object_returns_the_cached_object() {
    let mut s = StubScope::new();
    let (get, _, _) = attribute(<Element as Class<Stub>>::MEMBERS, "style");
    let a = element(&mut s, "a");
    let b = element(&mut s, "b");
    let first = s.call_native(get, a, &[], false).ok();
    assert!(matches!(first, Some(Val::Obj(_))));
    assert_eq!(s.call_native(get, a, &[], false).ok(), first);
    // per instance
    let other = s.call_native(get, b, &[], false).ok();
    assert!(other.is_some() && other != first);
}

#[test]
fn statics_need_no_receiver() {
    let mut s = StubScope::new();
    let statics = <Element as Class<Stub>>::STATICS;
    let (_, is_valid_name, _) = operation(statics, "isValidName");
    let empty = s.str("");
    assert!(matches!(
        s.call_native(is_valid_name, Val::Undefined, &[empty], false),
        Ok(Val::Bool(false))
    ));
    assert!(s.call_native(is_valid_name, Val::Undefined, &[], false).is_err());
    assert_eq!(
        s.error_message(),
        Some("Element.isValidName: at least 1 argument required")
    );

    let (get, set, _) = attribute(statics, "defaultName");
    let span = s.str("span");
    assert!(s
        .call_native(set.unwrap_or(get), Val::Undefined, &[span], false)
        .is_ok());
    assert_eq!(s.call_text(get, Val::Null, &[], false), "span");
}

#[test]
fn the_constructor_needs_new() {
    let mut s = StubScope::new();
    let Constructor::Native { call, .. } = <Element as Class<Stub>>::CONSTRUCTOR else {
        panic!("Element has a constructor");
    };
    let name = s.str("section");
    assert!(s.call_native(call, Val::Undefined, &[name], false).is_err());
    assert_eq!(s.error_message(), Some("Element constructor: 'new' is required"));
    assert!(s.call_native(call, Val::Undefined, &[], true).is_err());
    assert_eq!(
        s.error_message(),
        Some("Element constructor: at least 1 argument required")
    );

    let before = CREATED.with(Cell::get);
    let made = s.call_native(call, Val::Undefined, &[name], true);
    assert_eq!(CREATED.with(Cell::get), before + 1);
    let made = made.unwrap_or(Val::Undefined);
    let (tag_name, _, _) = attribute(<Element as Class<Stub>>::MEMBERS, "tagName");
    assert_eq!(s.call_text(tag_name, made, &[], false), "section");
}

#[test]
fn an_interface_can_be_its_own_data() {
    let mut s = StubScope::new();
    let counter = s.instance::<Counter>(Counter { count: Cell::new(0) });
    let (length, increment, _) = operation(<Counter as Class<Stub>>::MEMBERS, "increment");
    assert_eq!(length, 0);
    assert!(matches!(
        s.call_native(increment, counter, &[], false),
        Ok(Val::Num(1.0))
    ));
    assert!(matches!(
        s.call_native(increment, counter, &[Val::Num(5.0)], false),
        Ok(Val::Num(6.0))
    ));
}

#[test]
fn a_child_with_data_that_holds_the_parents() {
    let gadget = class_info::<Stub, Gadget>();
    let widget = class_info::<Stub, Widget>();
    assert!(widget.parent.is_some_and(|parent| parent().name == "Gadget"));
    assert_ne!(widget.data, gadget.data);
    assert!(widget.upcast.is_some());

    let mut s = StubScope::new();
    let w = s.instance::<Widget>(WidgetData::new("w"));
    let g = s.instance::<Gadget>(GadgetData::new());
    let d = s.instance::<Doohickey>(WidgetData::new("d"));
    let (_, click, _) = operation(<Gadget as Class<Stub>>::MEMBERS, "click");
    let (label, _, _) = attribute(<Widget as Class<Stub>>::MEMBERS, "label");

    // the parent's member works on the child, on the part of its data that is the parent's
    assert!(matches!(s.call_native(click, w, &[], false), Ok(Val::Num(1.0))));
    assert!(matches!(s.call_native(click, w, &[], false), Ok(Val::Num(2.0))));
    assert!(matches!(s.call_native(click, g, &[], false), Ok(Val::Num(1.0))));
    assert_eq!(s.call_text(label, w, &[], false), "w");
    assert!(s.unwrap::<Widget>(w).is_some_and(|data| data.gadget.clicks.get() == 2));
    assert!(matches!(s.call_native(click, d, &[], false), Ok(Val::Num(1.0))));
    assert_eq!(s.call_text(label, d, &[], false), "d");

    // a parent instance has no child's data
    assert!(s.call_native(label, g, &[], false).is_err());
    assert_eq!(s.error_message(), Some("Illegal invocation"));

    // the receiver object, which is no JS argument
    let (length, itself, _) = operation(<Gadget as Class<Stub>>::MEMBERS, "itself");
    assert_eq!(length, 1);
    assert!(matches!(
        s.call_native(itself, w, &[Val::Num(1.0)], false),
        Ok(Val::Obj(_))
    ));
    assert!(matches!(
        (s.call_native(itself, w, &[Val::Num(1.0)], false), w),
        (Ok(Val::Obj(a)), Val::Obj(b)) if a == b
    ));
    assert!(s.call_native(itself, w, &[], false).is_err());
    assert_eq!(s.error_message(), Some("Gadget.itself: at least 1 argument required"));
}

#[test]
fn a_constructor_can_take_the_scope_and_throw() {
    let mut s = StubScope::new();
    let Constructor::Native { length, call } = <Counter as Class<Stub>>::CONSTRUCTOR else {
        panic!("Counter has a constructor");
    };
    assert_eq!(length, 1);
    assert!(s.call_native(call, Val::Undefined, &[Val::Num(101.0)], true).is_err());
    assert_eq!(s.error_message(), Some("start is at most 100"));

    let counter = s.call_native(call, Val::Undefined, &[Val::Num(7.0)], true);
    let counter = counter.unwrap_or(Val::Undefined);
    let (_, increment, _) = operation(<Counter as Class<Stub>>::MEMBERS, "increment");
    assert!(matches!(
        s.call_native(increment, counter, &[], false),
        Ok(Val::Num(8.0))
    ));
}

/// Signatures and configurations the hierarchy above does not have.
mod probe {
    use std::cell::Cell;
    use std::pin::Pin;

    use gosub_js::{JsResult, Runtime, Scope, Traced};
    use gosub_js_macros::Trace;

    #[derive(Trace)]
    pub struct ProbeData<R: Runtime> {
        pub cache: Pin<Box<Traced<R>>>,
        /// A function the getter of `cached` calls, on `me`, before it makes its object.
        pub hook: Pin<Box<Traced<R>>>,
        pub me: Pin<Box<Traced<R>>>,
        /// What that call returned.
        pub seen: Pin<Box<Traced<R>>>,
        pub calls: Cell<u32>,
    }

    impl<R: Runtime> ProbeData<R> {
        pub fn new() -> Self {
            Self {
                cache: Traced::boxed(),
                hook: Traced::boxed(),
                me: Traced::boxed(),
                seen: Traced::boxed(),
                calls: Cell::new(0),
            }
        }
    }

    // a default argument sees these, not the names the expansion makes
    fn receiver() -> u32 {
        10
    }

    fn args() -> u32 {
        5
    }

    pub struct Probe;

    #[gosub_js_macros::interface(data = ProbeData<R>)]
    impl Probe {
        #[attribute(readonly)]
        #[same_object(cache = cache)]
        fn cached<'s, R: Runtime>(this: &ProbeData<R>, s: &mut R::Scope<'s>) -> JsResult<R::Object<'s>> {
            let hook = s.load(Pin::as_ref(&this.hook));
            let me = s.load(Pin::as_ref(&this.me));
            if let (Some(hook), Some(me)) = (hook, me) {
                s.store(Pin::as_ref(&this.hook), None);
                if let Some(hook) = s.as_function(hook) {
                    let seen = s.call(hook, me, &[])?;
                    s.store(Pin::as_ref(&this.seen), Some(seen));
                }
            }
            s.new_object()
        }

        #[operation]
        fn defaults<R: Runtime>(_this: &ProbeData<R>, #[optional(default = receiver() + args())] n: u32) -> u32 {
            n
        }

        /// `optional object? x`: missing, undefined, null and an object are told apart.
        #[operation]
        fn optional_nullable<'s, R: Runtime>(
            _this: &ProbeData<R>,
            #[optional] x: Option<Option<R::Object<'s>>>,
        ) -> String {
            match x {
                None => "missing".to_owned(),
                Some(None) => "null".to_owned(),
                Some(Some(_)) => "object".to_owned(),
            }
        }

        /// `object?... xs`
        #[operation]
        fn nullables<'s, R: Runtime>(_this: &ProbeData<R>, #[variadic] xs: Vec<Option<R::Object<'s>>>) -> String {
            xs.iter().map(|x| if x.is_some() { "o" } else { "-" }).collect()
        }

        // braces in a JS name are text, not part of a generated format string
        #[operation(name = "with{braces}")]
        fn with_braces<'s, R: Runtime>(_this: &ProbeData<R>, #[variadic] xs: Vec<R::Object<'s>>) -> u32 {
            xs.len() as u32
        }

        // a static and a regular operation of one name
        #[operation(name = "same")]
        fn same_regular<R: Runtime>(_this: &ProbeData<R>) -> u32 {
            1
        }

        #[static_operation(name = "same")]
        fn same_static() -> u32 {
            2
        }

        #[cfg(not(test))]
        #[operation]
        fn configured_away<R: Runtime>(_this: &ProbeData<R>) -> u32 {
            0
        }

        #[cfg(not(test))]
        #[attribute]
        fn hidden_attribute<R: Runtime>(_this: &ProbeData<R>) -> u32 {
            0
        }

        #[cfg(not(test))]
        fn set_hidden_attribute<R: Runtime>(_this: &ProbeData<R>, _value: u32) {}

        #[cfg(not(test))]
        #[constant]
        pub const HIDDEN: u32 = 0;

        #[cfg_attr(test, cfg(not(test)))]
        #[operation]
        fn configured_away_by_cfg_attr<R: Runtime>(_this: &ProbeData<R>) -> u32 {
            0
        }

        #[cfg_attr(test, cfg(not(test)))]
        #[attribute]
        fn hidden_by_cfg_attr<R: Runtime>(_this: &ProbeData<R>) -> u32 {
            0
        }

        #[cfg_attr(test, cfg(not(test)))]
        fn set_hidden_by_cfg_attr<R: Runtime>(_this: &ProbeData<R>, _value: u32) {}

        #[cfg_attr(test, cfg(not(test)))]
        #[constant]
        pub const HIDDEN_BY_CFG_ATTR: u32 = 0;

        #[cfg_attr(not(test), cfg(not(test)))]
        #[operation]
        fn kept_by_cfg_attr<R: Runtime>(_this: &ProbeData<R>) -> u32 {
            0
        }

        // one JS name, a different method in each configuration
        #[cfg(test)]
        #[operation(name = "exclusive")]
        fn exclusive_in_test<R: Runtime>(_this: &ProbeData<R>) -> u32 {
            1
        }

        #[cfg(not(test))]
        #[operation(name = "exclusive")]
        fn exclusive_outside_test<R: Runtime>(_this: &ProbeData<R>) -> u32 {
            2
        }

        // and a different constructor in each
        #[cfg(test)]
        #[constructor]
        fn constructor_in_test<R: Runtime>(_n: u32, _m: u32) -> ProbeData<R> {
            ProbeData::new()
        }

        #[cfg(not(test))]
        #[constructor]
        fn constructor_outside_test<R: Runtime>() -> ProbeData<R> {
            ProbeData::new()
        }

        #[cfg(test)]
        #[operation]
        fn configured_in<R: Runtime>(this: &ProbeData<R>) -> u32 {
            this.calls.set(this.calls.get() + 1);
            this.calls.get()
        }
    }
}

use probe::{Probe, ProbeData};

/// A class whose Rust name is the one the expansion gives the runtime, through a path.
mod named_r {
    #[derive(gosub_js_macros::Trace)]
    pub struct R;

    #[gosub_js_macros::interface(name = "R")]
    impl self::R {
        #[static_operation]
        fn answer() -> u32 {
            42
        }
    }
}

/// `DOMString` arguments, attributes and results.
pub mod texts {
    use std::cell::RefCell;

    use gosub_js::DomString;

    #[derive(gosub_js_macros::Trace)]
    pub struct Texts {
        text: RefCell<DomString>,
    }

    #[gosub_js_macros::interface]
    impl Texts {
        #[constructor]
        fn constructor(text: DomString) -> Self {
            Self {
                text: RefCell::new(text),
            }
        }

        #[attribute]
        fn text(&self) -> DomString {
            self.text.borrow().clone()
        }

        fn set_text(&self, value: DomString) {
            *self.text.borrow_mut() = value;
        }

        /// `DOMString? orNull(DOMString? text)`
        #[operation]
        fn or_null(&self, text: Option<DomString>) -> Option<DomString> {
            text
        }

        /// `DOMString? last(DOMString... texts)`
        #[operation]
        fn last(&self, #[variadic] texts: Vec<DomString>) -> Option<DomString> {
            texts.into_iter().last()
        }

        #[static_operation]
        fn echo(#[optional(default = "none")] text: DomString) -> DomString {
            text
        }
    }
}

// the default comes from `From<&str>` through the macro's `Into`; the stub has no lone
// surrogates, so this checks the types, not the code units
#[test]
fn a_domstring_argument_takes_a_string_default() {
    let mut s = StubScope::new();
    let (length, echo, _) = operation(<texts::Texts as Class<Stub>>::STATICS, "echo");
    assert_eq!(length, 0);
    assert_eq!(s.call_text(echo, Val::Undefined, &[], false), "none");
    let text = s.str("given");
    assert_eq!(s.call_text(echo, Val::Undefined, &[text], false), "given");
}

#[test]
fn a_class_named_like_the_runtime_parameter_through_a_path() {
    let info = class_info::<Stub, named_r::R>();
    assert_eq!(info.name, "R");
    assert_eq!(names(info.statics), ["answer"]);
}

#[test]
fn a_member_is_configured_as_its_rust_method_is() {
    let probe = class_info::<Stub, Probe>();
    assert_eq!(
        names(probe.members),
        [
            "cached",
            "defaults",
            "optionalNullable",
            "nullables",
            "with{braces}",
            "same",
            "keptByCfgAttr",
            "exclusive",
            "configuredIn"
        ]
    );
    assert_eq!(names(probe.statics), ["same"]);
    assert!(matches!(probe.constructor, Constructor::Native { length: 2, .. }));
}

#[test]
fn a_static_and_a_regular_operation_share_a_name() {
    let mut s = StubScope::new();
    let probe = s.instance::<Probe>(ProbeData::new());
    let (_, regular, _) = operation(<Probe as Class<Stub>>::MEMBERS, "same");
    let (_, of_class, _) = operation(<Probe as Class<Stub>>::STATICS, "same");
    assert!(matches!(s.call_native(regular, probe, &[], false), Ok(Val::Num(1.0))));
    assert!(matches!(
        s.call_native(of_class, Val::Undefined, &[], false),
        Ok(Val::Num(2.0))
    ));
}

#[test]
fn a_default_is_evaluated_where_it_was_written() {
    let mut s = StubScope::new();
    let probe = s.instance::<Probe>(ProbeData::new());
    let (_, defaults, _) = operation(<Probe as Class<Stub>>::MEMBERS, "defaults");
    assert!(matches!(s.call_native(defaults, probe, &[], false), Ok(Val::Num(15.0))));
    assert!(matches!(
        s.call_native(defaults, probe, &[Val::Num(2.0)], false),
        Ok(Val::Num(2.0))
    ));
}

#[test]
fn optional_and_variadic_nullable_handles() {
    let mut s = StubScope::new();
    let probe = s.instance::<Probe>(ProbeData::new());
    let object = s.new_object().unwrap_or(Val::Undefined);
    let members = <Probe as Class<Stub>>::MEMBERS;

    let (length, optional, _) = operation(members, "optionalNullable");
    assert_eq!(length, 0);
    assert_eq!(s.call_text(optional, probe, &[], false), "missing");
    assert_eq!(s.call_text(optional, probe, &[Val::Undefined], false), "missing");
    assert_eq!(s.call_text(optional, probe, &[Val::Null], false), "null");
    assert_eq!(s.call_text(optional, probe, &[object], false), "object");
    assert!(s.call_native(optional, probe, &[Val::Num(1.0)], false).is_err());
    assert_eq!(
        s.error_message(),
        Some("Probe.optionalNullable: argument 1 is not an object")
    );

    let (_, variadic, _) = operation(members, "nullables");
    assert_eq!(
        s.call_text(variadic, probe, &[object, Val::Null, Val::Undefined, object], false),
        "o--o"
    );
    assert!(s.call_native(variadic, probe, &[object, Val::Num(1.0)], false).is_err());
    assert_eq!(s.error_message(), Some("Probe.nullables: argument 2 is not an object"));

    let (_, braces, _) = operation(members, "with{braces}");
    assert!(s.call_native(braces, probe, &[object, Val::Num(1.0)], false).is_err());
    assert_eq!(
        s.error_message(),
        Some("Probe.with{braces}: argument 2 is not an object")
    );
}

#[test]
fn same_object_keeps_what_a_nested_read_cached() {
    let mut s = StubScope::new();
    let data = ProbeData::new();
    let probe = s.instance::<Probe>(data);
    let (get, _, _) = attribute(<Probe as Class<Stub>>::MEMBERS, "cached");

    // the getter calls back into itself once: that inner read makes and caches an object
    let Some(data) = s.unwrap::<Probe>(probe) else {
        panic!("not a Probe");
    };
    let hook = s.function(get);
    s.store(Pin::as_ref(&data.hook), Some(hook));
    s.store(Pin::as_ref(&data.me), Some(probe));

    let outer = s.call_native(get, probe, &[], false).ok();
    let inner = s.load(Pin::as_ref(&data.seen));
    assert!(matches!(inner, Some(Val::Obj(_))));
    assert_eq!(outer, inner);
    assert_eq!(s.call_native(get, probe, &[], false).ok(), inner);
}

/// An interface whose prototype inherits from `Error.prototype`, as DOMException's does.
#[derive(Trace)]
pub struct Failure {
    reason: String,
}

#[interface(prototype = Error)]
impl Failure {
    #[constructor]
    fn constructor(reason: String) -> Failure {
        Failure { reason }
    }

    #[attribute(readonly)]
    fn reason(&self) -> String {
        self.reason.clone()
    }
}

#[test]
fn an_interface_names_the_built_in_prototype_it_inherits_from() {
    assert_eq!(class_info::<Stub, Failure>().intrinsic_parent, Some(Intrinsic::Error));
    assert!(class_info::<Stub, Failure>().parent.is_none());
    assert_eq!(class_info::<Stub, Node>().intrinsic_parent, None);
    assert_eq!(class_info::<Stub, Element>().intrinsic_parent, None);
}

/// The data of the namespace `tally`, which is not the namespace type.
#[derive(Trace)]
pub struct TallyData {
    count: Cell<u32>,
}

pub struct Tally;

// namespace tally {
//   const unsigned long STEP = 2;
//   readonly attribute unsigned long count;
//   unsigned long add(optional unsigned long by = 2);
// };
#[namespace(name = "tally", data = TallyData)]
impl Tally {
    #[constant]
    pub const STEP: u32 = 2;

    #[attribute(readonly)]
    fn count(this: &TallyData) -> u32 {
        this.count.get()
    }

    #[operation]
    fn add(this: &TallyData, #[optional(default = Self::STEP)] by: u32) -> u32 {
        this.count.set(this.count.get() + by);
        this.count.get()
    }
}

pub fn tally_data() -> TallyData {
    TallyData { count: Cell::new(0) }
}

#[test]
fn namespace_tables_say_what_the_idl_says() {
    assert_eq!(<Tally as Namespace<Stub>>::NAME, "tally");
    let members = <Tally as Namespace<Stub>>::MEMBERS;
    assert_eq!(names(members), ["count", "add", "STEP"]);
    assert_eq!(operation(members, "add").0, 0);
    assert!(attribute(members, "count").1.is_none());
    match find(members, "STEP") {
        Member::Constant { value, .. } => assert_eq!(*value, Constant::Number(2.0)),
        _ => panic!("STEP is not a constant"),
    }
}

#[test]
fn namespace_members_take_the_realm_data_whatever_the_receiver() {
    let mut s = StubScope::new();
    let members = <Tally as Namespace<Stub>>::MEMBERS;
    let (_, add, _) = operation(members, "add");
    let (count, _, _) = attribute(members, "count");
    assert!(s.call_native(add, Val::Undefined, &[], false).is_err());
    assert_eq!(
        s.error_message(),
        Some("tally: the namespace is not set up in this realm")
    );

    let Ok(tally) = s.new_namespace::<Tally>(tally_data()) else {
        panic!("no tally");
    };
    let e = element(&mut s, "div");
    assert!(matches!(s.call_native(add, Val::Undefined, &[], false), Ok(Val::Num(n)) if n == 2.0));
    assert!(matches!(s.call_native(add, e, &[Val::Num(3.0)], false), Ok(Val::Num(n)) if n == 5.0));
    assert!(matches!(s.call_native(count, Val::Null, &[], false), Ok(Val::Num(n)) if n == 5.0));
    assert!(matches!(s.call_native(count, tally, &[], false), Ok(Val::Num(n)) if n == 5.0));
}

#[test]
fn the_stub_global_is_no_object_made_later() {
    let mut s = StubScope::new();
    let global = s.global();
    let first = s.new_object().unwrap_or(Val::Undefined);
    assert_ne!(first, global);
    assert_eq!(s.prototype(first), Some(global));
    assert_eq!(s.prototype(global), None);
}
