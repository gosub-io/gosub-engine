//! Native classes: a function template per class and realm, instances wrapping a cppgc
//! object that holds the Rust data.

use std::any::{Any, TypeId};
use std::ffi::{c_void, CStr};
use std::rc::Rc;

use gosub_js::{
    class_info, Class, ClassInfo, Constant, Constructor, ErrorKind, IndexedProps, Intrinsic, JsResult, Member,
    NamedProps, Namespace, Scope, Trace, Upcast,
};
use v8::cppgc::{GarbageCollected, Visitor};
use v8::{Local, PropertyAttribute};

use crate::js::gc::{Pass, V8Tracer};
use crate::js::realm::broken;
use crate::js::scope::V8Scope;
use crate::js::{native, props, V8};

/// The tag every wrapper of this crate is made with.
const TAG: u16 = 1;

/// Deeper than any class chain should be: a `PARENT` that loops ends here.
const MAX_DEPTH: usize = 64;

/// A class as set up in one realm.
pub(crate) struct ClassEntry {
    template: v8::Global<v8::FunctionTemplate>,
    /// The class and its ancestors, root first: the class is at its depth.
    chain: Box<[Link]>,
    /// The data of its interceptors. Read by them for as long as the realm lives.
    props: Box<Props>,
    /// The data of its native constructor, if it has one: read through the function's data,
    /// so it is only kept here.
    _constructor: Option<Box<native::NativeConstructor>>,
}

/// The indexed and named properties of a class, its own or inherited.
pub(crate) struct Props {
    pub(crate) indexed: Option<IndexedProps<V8>>,
    pub(crate) named: Option<NamedProps<V8>>,
    /// The names of the unforgeable members of the class and its ancestors.
    pub(crate) unforgeable: Box<[&'static str]>,
}

/// One class of a chain.
#[derive(Clone, Copy)]
struct Link {
    class: TypeId,
    /// From this class's data to its parent's, where the two differ.
    upcast: Option<Upcast>,
    /// How many classes from the root down to this one carry other data than their parent.
    changes: u32,
}

/// What every wrapped object holds first, whatever its data: `unwrap` reads it before it
/// knows the data's type.
#[repr(C)]
struct Head {
    /// The chain of the object's class, in its [`ClassEntry`]. The entry lives as long as
    /// the realm, and so as long as any object made in it can be reached.
    chain: *const [Link],
    data: TypeId,
    /// The data, as `dyn Any`: for `unwrap` to start an upcast from.
    data_of: unsafe fn(*const Gc<()>) -> *const dyn Any,
}

/// [`Head::data_of`] for data of type `T`.
///
/// # Safety
///
/// `gc` points to a live `Gc<T>`.
unsafe fn data_of<T: 'static>(gc: *const Gc<()>) -> *const dyn Any {
    // SAFETY: the caller's
    unsafe { &raw const (*gc.cast::<Gc<T>>()).data }
}

/// The cppgc object behind an instance. Aligned to 16, cppgc's largest alignment, so the
/// head is at the same offset in every `Gc<T>`: rusty_v8 puts the value after a header
/// and aligns it for its type.
#[repr(C, align(16))]
struct Gc<T> {
    head: Head,
    data: T,
}

// SAFETY: `trace` reports every traced slot the data holds, as `Trace` requires of it.
unsafe impl<T: Trace<V8>> GarbageCollected for Gc<T> {
    fn trace(&self, visitor: &mut Visitor) {
        self.data.trace(&mut V8Tracer(Pass::Collect(visitor)));
    }

    fn get_name(&self) -> &'static CStr {
        c"gosub_js native data"
    }
}

/// The class `info` in this realm, set up (with its ancestors) on first use.
fn entry(s: &mut V8Scope<'_>, info: &ClassInfo<V8>, depth: usize) -> JsResult<Rc<ClassEntry>> {
    let state = s.state();
    if let Some(entry) = state.classes.borrow().get(&info.id) {
        return Ok(Rc::clone(entry));
    }
    if depth > MAX_DEPTH {
        return Err(s.throw_error(ErrorKind::TypeError, &format!("class {}: its parents loop", info.name)));
    }

    let mut upcast = None;
    let parent = match info.parent {
        Some(parent) => {
            let parent = parent();
            // `unwrap` hands out the data of a subclass instance as the class's own, or the
            // part of it the class's `UPCAST` reaches
            if parent.data != info.data {
                let Some(info_upcast) = info.upcast else {
                    let message = format!("class {} carries other data than its parent {}", info.name, parent.name);
                    return Err(s.throw_error(ErrorKind::TypeError, &message));
                };
                upcast = Some(info_upcast);
            }
            Some(entry(s, &parent, depth + 1)?)
        }
        None => None,
    };

    let entry = Rc::new(build(s, info, upcast, parent.as_deref())?);
    state.classes.borrow_mut().insert(info.id, Rc::clone(&entry));

    Ok(entry)
}

fn build(
    s: &mut V8Scope<'_>,
    info: &ClassInfo<V8>,
    upcast: Option<Upcast>,
    parent: Option<&ClassEntry>,
) -> JsResult<ClassEntry> {
    let name = s.key(info.name)?;
    let mut constructor = None;
    let template = match info.constructor {
        Constructor::Illegal => v8::FunctionTemplate::builder(native::illegal_constructor).build(s.pin()),
        Constructor::Native { length, call } => {
            let native = constructor.insert(Box::new(native::NativeConstructor { call, class: info.id }));
            let data = native::constructor_data(s.pin(), native);
            v8::FunctionTemplate::builder(native::constructor)
                .data(data)
                .length(length_of(length))
                .build(s.pin())
        }
    };
    template.set_class_name(name);
    // WebIDL: the interface object's `prototype` is neither writable nor configurable
    template.read_only_prototype();
    if let Some(parent) = parent {
        template.inherit(Local::new(s.pin(), &parent.template));
    }

    let prototype = template.prototype_template(s.pin());
    // WebIDL: what `Object.prototype.toString` shows; not writable, not enumerable
    let tag = v8::Symbol::get_to_string_tag(s.pin());
    prototype.set_with_attr(
        tag.into(),
        name.into(),
        PropertyAttribute::READ_ONLY | PropertyAttribute::DONT_ENUM,
    );
    let instance = template.instance_template(s.pin());
    for member in info.members {
        define(
            s,
            member,
            Target::Object(prototype),
            Target::Object(instance),
            Some(template),
        )?;
    }
    // WebIDL: an instance has the unforgeable members of every interface it inherits from.
    // V8's `inherit` links the prototypes but does not copy instance templates.
    let mut ancestor = info.parent;
    while let Some(next) = ancestor {
        let next = next();
        for member in next.members.iter().filter(|member| unforgeable(member)) {
            define(s, member, Target::Object(instance), Target::Object(instance), None)?;
        }
        ancestor = next.parent;
    }
    for member in info.statics {
        define(s, member, Target::Function(template), Target::Function(template), None)?;
    }

    // V8 does not carry interceptors over to a subclass's instances: each class has them
    let props = Box::new(Props {
        indexed: info.indexed.or_else(|| parent.and_then(|parent| parent.props.indexed)),
        named: info.named.or_else(|| parent.and_then(|parent| parent.props.named)),
        unforgeable: parent
            .map(|parent| &parent.props.unforgeable[..])
            .unwrap_or_default()
            .iter()
            .copied()
            .chain(info.members.iter().filter(|member| unforgeable(member)).map(name_of))
            .collect(),
    });
    let data: Local<v8::Value> = v8::External::new(s.pin(), &*props as *const Props as *mut c_void).into();
    // an indexed handler for named properties too: V8 gives array indices only to that
    if props.indexed.is_some() || props.named.is_some() {
        instance.set_indexed_property_handler(props::indexed(data));
    }
    if props.named.is_some() {
        instance.set_named_property_handler(props::named(data));
    }

    if let Some(parent) = parent {
        // WebIDL: the interface object's [[Prototype]] is its parent's interface object, so
        // statics are inherited. `inherit` links only the prototypes.
        let function = template.get_function(s.pin());
        let function = s.check(function)?;
        let parent = Local::new(s.pin(), &parent.template).get_function(s.pin());
        let parent = s.check(parent)?;
        let set = function.set_prototype(s.pin(), parent.into());
        s.check(set)?;
    }
    if let (None, Some(intrinsic)) = (parent, info.intrinsic_parent) {
        // WebIDL "create an interface prototype object": a built-in's prototype, as the
        // realm started with it. `prototype` is an own data property of the function
        // `get_function` makes, so reading it runs no JS.
        let state = s.state();
        let inherited = match intrinsic {
            Intrinsic::Error => Local::new(s.pin(), &state.error_prototype),
        };
        let function = template.get_function(s.pin());
        let function = s.check(function)?;
        let key = s.key("prototype")?;
        let prototype = function.get(s.pin(), key.into());
        let prototype = s.check(prototype)?;
        let Ok(prototype) = Local::<v8::Object>::try_from(prototype) else {
            return Err(s.throw_error(ErrorKind::TypeError, &format!("class {}: no prototype", info.name)));
        };
        let set = prototype.set_prototype(s.pin(), inherited);
        s.check(set)?;
    }

    let mut chain = parent.map(|parent| parent.chain.to_vec()).unwrap_or_default();
    let changes = chain.last().map_or(0, |parent| parent.changes) + u32::from(upcast.is_some());
    chain.push(Link {
        class: info.id,
        upcast,
        changes,
    });

    Ok(ClassEntry {
        template: v8::Global::new(s.pin(), template),
        chain: chain.into_boxed_slice(),
        props,
        _constructor: constructor,
    })
}

/// Where a member goes: a prototype or instance template, or a constructor's template.
#[derive(Clone, Copy)]
enum Target<'s> {
    Object(Local<'s, v8::ObjectTemplate>),
    Function(Local<'s, v8::FunctionTemplate>),
}

impl Target<'_> {
    fn data(self, key: Local<v8::Name>, value: Local<v8::Data>, attributes: PropertyAttribute) {
        match self {
            Self::Object(template) => template.set_with_attr(key, value, attributes),
            Self::Function(template) => template.set_with_attr(key, value, attributes),
        }
    }

    fn accessor(
        self,
        key: Local<v8::Name>,
        get: Local<v8::FunctionTemplate>,
        set: Option<Local<v8::FunctionTemplate>>,
        attributes: PropertyAttribute,
    ) {
        match self {
            Self::Object(template) => template.set_accessor_property(key, Some(get), set, attributes),
            Self::Function(template) => template.set_accessor_property(key, Some(get), set, attributes),
        }
    }
}

/// Defines `member` on `target`, or on `unforgeable` (the instance template) for a
/// `[LegacyUnforgeable]` one. A constant also goes on `constructor`, when given.
fn define<'s>(
    s: &mut V8Scope<'s>,
    member: &Member<V8>,
    target: Target<'s>,
    unforgeable: Target<'s>,
    constructor: Option<Local<'s, v8::FunctionTemplate>>,
) -> JsResult<()> {
    let key: Local<v8::Name> = s.key(member.name())?.into();
    match member {
        Member::Operation {
            name,
            length,
            call,
            flags,
            ..
        } => {
            let function = function(s, name, *length, *call)?;
            let mut attributes = hidden(flags.hidden);
            let target = if flags.unforgeable {
                attributes = attributes | PropertyAttribute::READ_ONLY | PropertyAttribute::DONT_DELETE;
                unforgeable
            } else {
                target
            };
            target.data(key, function.into(), attributes);
        }
        Member::Attribute {
            name, get, set, flags, ..
        } => {
            let getter = function(s, &format!("get {name}"), 0, *get)?;
            let setter = match set {
                Some(set) => Some(function(s, &format!("set {name}"), 1, *set)?),
                None => None,
            };
            let mut attributes = hidden(flags.hidden);
            let target = if flags.unforgeable {
                attributes = attributes | PropertyAttribute::DONT_DELETE;
                unforgeable
            } else {
                target
            };
            target.accessor(key, getter, setter, attributes);
        }
        Member::Constant { value, .. } => {
            let value: Local<v8::Data> = match *value {
                Constant::Bool(value) => v8::Boolean::new(s.pin(), value).into(),
                Constant::Number(value) => v8::Number::new(s.pin(), value).into(),
            };
            // WebIDL: enumerable, neither writable nor configurable
            let constant = || PropertyAttribute::READ_ONLY | PropertyAttribute::DONT_DELETE;
            target.data(key, value, constant());
            if let Some(constructor) = constructor {
                Target::Function(constructor).data(key, value, constant());
            }
        }
    }

    Ok(())
}

fn unforgeable(member: &Member<V8>) -> bool {
    match member {
        Member::Operation { flags, .. } | Member::Attribute { flags, .. } => flags.unforgeable,
        Member::Constant { .. } => false,
    }
}

fn name_of(member: &Member<V8>) -> &'static str {
    match member {
        Member::Operation { name, .. } | Member::Attribute { name, .. } | Member::Constant { name, .. } => name,
    }
}

fn hidden(hidden: bool) -> PropertyAttribute {
    if hidden {
        PropertyAttribute::DONT_ENUM
    } else {
        PropertyAttribute::NONE
    }
}

/// The template of a method or accessor function: not a constructor, as WebIDL's are not.
fn function<'s>(
    s: &mut V8Scope<'s>,
    name: &str,
    length: u32,
    call: gosub_js::NativeFn<V8>,
) -> JsResult<Local<'s, v8::FunctionTemplate>> {
    let name = s.key(name)?;
    let data = native::data(s.pin(), call);
    let template = v8::FunctionTemplate::builder(native::native)
        .data(data)
        .length(length_of(length))
        .constructor_behavior(v8::ConstructorBehavior::Throw)
        .build(s.pin());
    template.set_class_name(name);

    Ok(template)
}

fn length_of(length: u32) -> i32 {
    i32::try_from(length).unwrap_or(i32::MAX)
}

pub(crate) fn new_instance<'s, C: Class<V8>>(s: &mut V8Scope<'s>, data: C::Data) -> JsResult<Local<'s, v8::Object>> {
    // the head is where `unwrap` looks for it only while `Gc<C::Data>` stays aligned to 16
    const {
        assert!(
            std::mem::align_of::<C::Data>() <= 16,
            "native data aligned to more than 16"
        )
    };
    let entry = entry(s, &class_info::<V8, C>(), 0)?;
    let template = Local::new(s.pin(), &entry.template);
    // made from the instance template: the constructor (which may be illegal) does not run
    let object = template.instance_template(s.pin()).new_instance(s.pin());
    let object = s.check(object)?;
    wrap(s, object, &*entry.chain, data);

    take_new_target_prototype(s, object, entry.chain.last().map(|link| link.class))?;
    Ok(object)
}

/// Puts `data` in the realm's cppgc heap and wraps it into `object`. `chain` lives as long
/// as the realm.
fn wrap<T: Trace<V8> + 'static>(s: &mut V8Scope<'_>, object: Local<'_, v8::Object>, chain: *const [Link], data: T) {
    // nothing fails from here on, so every slot marked goes into the object
    data.trace(&mut V8Tracer(Pass::Mark(s.state().id)));
    let gc = Gc {
        head: Head {
            chain,
            data: TypeId::of::<T>(),
            data_of: data_of::<T>,
        },
        data,
    };
    let Some(heap) = s.pin().get_cpp_heap() else {
        broken("a realm without a cppgc heap");
    };
    // SAFETY: wrapped into `object` before anything else can allocate, and from then on
    // reached through it
    let member = unsafe { v8::cppgc::make_garbage_collected(heap, gc) };
    // SAFETY: `TAG` is this crate's, and nothing else in the realm's heap wraps
    unsafe { v8::Object::wrap::<TAG, Gc<T>>(s.pin(), object, &member) };
}

/// Made by the class's own constructor native for a JS subclass (`class B extends A`,
/// `Reflect.construct`), the first instance gets new.target's prototype, as WebIDL's
/// "internally create a new object implementing the interface" does, or keeps the class's
/// when new.target's is not an object. One made by a native the constructor calls through
/// JS keeps the class's. The prototype was taken when the constructor was entered
/// (`new_target_prototype`), so no JS runs here.
fn take_new_target_prototype(
    s: &mut V8Scope<'_>,
    object: Local<'_, v8::Object>,
    class: Option<TypeId>,
) -> JsResult<()> {
    let state = s.state();
    let pending = {
        let mut constructing = state.constructing.borrow_mut();
        match constructing.last_mut() {
            Some(running) if Some(running.class) == class && running.depth == state.in_callback.get() => {
                running.pending.take()
            }
            _ => None,
        }
    };
    let Some(prototype) = pending else {
        return Ok(());
    };
    let prototype = Local::new(s.pin(), &prototype);
    if !object
        .get_prototype(s.pin())
        .is_some_and(|current| current.strict_equals(prototype))
    {
        let set = object.set_prototype(s.pin(), prototype);
        s.check(set)?;
    }
    Ok(())
}

/// The prototype the first instance of a constructor call takes: new.target's, or `None`
/// when that is not an object. Asked when the constructor is entered, before any JS runs.
///
/// V8 read new.target's prototype before the call, for the receiver, so it is taken from
/// there. Except when the receiver has `Object.prototype`: V8 also falls back to that when
/// new.target's prototype is not an object. The `prototype` is then looked up again to tell
/// the two apart, through own data properties along new.target's prototype chain, which runs
/// no JS: a constructor function has its own, a bound function usually finds none. A proxy
/// or an accessor on the way would run JS a second time, so there `Object.prototype` is
/// kept: wrong when it gave something that is not an object, where WebIDL wants the class's.
pub(crate) fn new_target_prototype<'s>(
    s: &mut V8Scope<'s>,
    receiver: Local<'s, v8::Object>,
    new_target: Local<'s, v8::Value>,
) -> JsResult<Option<Local<'s, v8::Value>>> {
    let Some(prototype) = receiver.get_prototype(s.pin()) else {
        return Ok(None);
    };
    let state = s.state();
    let object_prototype = Local::new(s.pin(), &state.object_prototype);
    if !prototype.strict_equals(object_prototype) {
        return Ok(Some(prototype));
    }
    let key = s.key("prototype")?;
    let value_key = s.key("value")?;
    let mut object = Local::<v8::Object>::try_from(new_target).ok();
    while let Some(current) = object {
        if current.is_proxy() {
            return Ok(Some(prototype));
        }
        let desc = current.get_own_property_descriptor(s.pin(), key.into());
        let desc = s.check(desc)?;
        if let Ok(desc) = Local::<v8::Object>::try_from(desc) {
            let data = desc.has_own_property(s.pin(), value_key.into());
            if !s.check(data)? {
                return Ok(Some(prototype));
            }
            let value = desc.get(s.pin(), value_key.into());
            let value = s.check(value)?;
            return Ok(value.is_object().then_some(value));
        }
        object = current
            .get_prototype(s.pin())
            .and_then(|next| Local::<v8::Object>::try_from(next).ok());
    }
    Ok(None)
}

/// The cppgc object of a wrapper of this crate, read only as far as its head.
fn gc_of(s: &mut V8Scope<'_>, object: Local<'_, v8::Object>) -> Option<*const Gc<()>> {
    // `Object::unwrap` reads any object as a wrapper
    if !object.is_api_wrapper() {
        return None;
    }
    // SAFETY: an API wrapper; one that holds no cppgc object under `TAG` gives `None`. The
    // pointer is used by the caller while `object` keeps it alive.
    let gc = unsafe { v8::Object::unwrap::<TAG, Gc<()>>(s.pin(), object) }?;
    // SAFETY: every object wrapped under `TAG` holds a `Gc<_>` (`wrap`), whose head
    // is at the same offset whatever its data
    Some(unsafe { gc.as_ref() })
}

pub(crate) fn unwrap<'s, C: Class<V8>>(s: &mut V8Scope<'s>, object: Local<'s, v8::Object>) -> Option<&'s C::Data> {
    // no instance of a class that was never set up in this realm
    let depth = s.state().classes.borrow().get(&TypeId::of::<C>())?.chain.len() - 1;

    let gc = gc_of(s, object)?;
    // SAFETY: a `Gc<_>` alive while `object` is; only the head is read
    let head = unsafe { &(*gc).head };
    // SAFETY: the chain is in the realm's class entry, which outlives the object
    let chain = unsafe { &*head.chain };
    if chain.get(depth).map(|link| link.class) != Some(TypeId::of::<C>()) {
        return None;
    }

    // no class below `C` carries other data: the object's data is `C`'s
    let own = chain.last()?;
    if own.changes == chain[depth].changes {
        if head.data != TypeId::of::<C::Data>() {
            return None;
        }
        // SAFETY: the head says `C::Data`. The object is held by a handle of `'s`, and
        // cppgc does not move what it allocated, so the data stays where it is for `'s`.
        return Some(unsafe { &(*gc.cast::<Gc<C::Data>>()).data });
    }
    // SAFETY: `data_of` is the one `wrap` made for the type it wrapped; the data stays
    // where it is for `'s`, as above
    let mut data: &'s dyn Any = unsafe { &*(head.data_of)(gc) };
    // up from the object's own class to `C`, through the classes whose data holds their
    // parent's
    for upcast in chain[depth + 1..].iter().rev().filter_map(|link| link.upcast) {
        data = upcast(data)?;
    }
    data.downcast_ref::<C::Data>()
}

pub(crate) fn constructor<'s, C: Class<V8>>(s: &mut V8Scope<'s>) -> JsResult<Local<'s, v8::Function>> {
    let entry = entry(s, &class_info::<V8, C>(), 0)?;
    let template = Local::new(s.pin(), &entry.template);
    let function = template.get_function(s.pin());
    s.check(function)
}

/// The chain of a namespace object: it is an instance of no class, so `unwrap` never
/// matches it.
const NO_CLASS: &[Link] = &[];

/// WebIDL's "create a namespace object": an ordinary object with the members as own
/// properties and the namespace's name as its tag, wrapping `data`. The realm keeps it.
pub(crate) fn new_namespace<'s, N: Namespace<V8>>(
    s: &mut V8Scope<'s>,
    data: N::Data,
) -> JsResult<Local<'s, v8::Object>> {
    // as for an instance: the head is where `namespace` looks for it
    const {
        assert!(
            std::mem::align_of::<N::Data>() <= 16,
            "native data aligned to more than 16"
        )
    };
    let state = s.state();
    if state.namespaces.borrow().contains_key(&TypeId::of::<N>()) {
        let message = format!("namespace {} is already set up in this realm", N::NAME);
        return Err(s.throw_error(ErrorKind::TypeError, &message));
    }

    // an instance template's objects are API wrappers, which a plain `ObjectTemplate`'s are not
    let template = v8::FunctionTemplate::builder(native::illegal_constructor)
        .build(s.pin())
        .instance_template(s.pin());
    let name = s.key(N::NAME)?;
    // WebIDL: the class string of a namespace object is its identifier
    let tag = v8::Symbol::get_to_string_tag(s.pin());
    template.set_with_attr(
        tag.into(),
        name.into(),
        PropertyAttribute::READ_ONLY | PropertyAttribute::DONT_ENUM,
    );
    for member in N::MEMBERS {
        let refused = match member {
            Member::Operation { flags, .. } => flags.unforgeable,
            Member::Attribute { set, flags, .. } => set.is_some() || flags.unforgeable,
            Member::Constant { .. } => false,
        };
        if refused {
            let message = format!(
                "namespace {}: {} is unforgeable or has a setter, which a namespace does not support",
                N::NAME,
                member.name()
            );
            return Err(s.throw_error(ErrorKind::TypeError, &message));
        }
        define(s, member, Target::Object(template), Target::Object(template), None)?;
    }

    let object = template.new_instance(s.pin());
    let object = s.check(object)?;
    // WebIDL: the namespace object's prototype is %Object.prototype%, not the template's
    let object_prototype = Local::new(s.pin(), &state.object_prototype);
    let prototype = if N::EMPTY_PROTOTYPE {
        // made from the realm's own `Object`, so its prototype is %Object.prototype%
        v8::Object::new(s.pin()).into()
    } else {
        object_prototype
    };
    let set = object.set_prototype(s.pin(), prototype);
    s.check(set)?;
    wrap(s, object, NO_CLASS, data);
    let global = v8::Global::new(s.pin(), object);
    state.namespaces.borrow_mut().insert(TypeId::of::<N>(), global);

    Ok(object)
}

pub(crate) fn namespace<'s, N: Namespace<V8>>(s: &mut V8Scope<'s>) -> Option<&'s N::Data> {
    let state = s.state();
    let object = {
        let namespaces = state.namespaces.borrow();
        Local::new(s.pin(), namespaces.get(&TypeId::of::<N>())?)
    };
    let gc = gc_of(s, object)?;
    // SAFETY: a `Gc<_>` alive while `object` is; only the head is read
    if unsafe { (*gc).head.data } != TypeId::of::<N::Data>() {
        return None;
    }
    // SAFETY: the head says `N::Data`. The realm holds the object until it is dropped, and
    // cppgc does not move what it allocated, so the data stays where it is for `'s`.
    Some(unsafe { &(*gc.cast::<Gc<N::Data>>()).data })
}
