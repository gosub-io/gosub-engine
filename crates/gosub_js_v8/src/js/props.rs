//! Indexed and named properties, as V8 interceptors that follow WebIDL's legacy platform
//! object rules: [[GetOwnProperty]] (`query`, `descriptor`, `getter`), [[Set]] (`setter`),
//! [[DefineOwnProperty]] (`definer`), [[Delete]] (`deleter`) and [[OwnPropertyKeys]]
//! (`enumerator`).
//!
//! Except for the order of [[OwnPropertyKeys]]: V8 collects the own keys before it asks the
//! named enumerator, so own string keys come before the supported names, where WebIDL wants
//! the names first.
//!
//! An interceptor that refuses an operation returns `Intercepted::kYes` with `false`, and
//! throws where the operation would (strict-mode code, `Object.defineProperty`).

use gosub_js::{Args, DomString, ErrorKind, IndexedProps, JsResult, NamedProps, Scope};
use v8::{Intercepted, Local, PropertyAttribute, PropertyCallbackArguments, ReturnValue};

use crate::js::class::Props;
use crate::js::native::V8NativeArgs;
use crate::js::scope::{dom_text, V8Scope};
use crate::js::V8;

pub(crate) fn indexed(data: Local<'_, v8::Value>) -> v8::IndexedPropertyHandlerConfiguration<'_> {
    v8::IndexedPropertyHandlerConfiguration::new()
        .getter(indexed_getter)
        .setter(indexed_setter)
        .query(indexed_query)
        .deleter(indexed_deleter)
        .enumerator(indexed_enumerator)
        .definer(indexed_definer)
        .descriptor(indexed_descriptor)
        .data(data)
}

pub(crate) fn named(data: Local<'_, v8::Value>) -> v8::NamedPropertyHandlerConfiguration<'_> {
    // Masking: V8 asks these before the holder's own properties and its prototype chain.
    // WebIDL's named property visibility is done here (`visible`), as [[Set]] calls the
    // named setter whatever the prototype chain has, which a non-masking one cannot do.
    v8::NamedPropertyHandlerConfiguration::new()
        .getter(named_getter)
        .setter(named_setter)
        .query(named_query)
        .deleter(named_deleter)
        .enumerator(named_enumerator)
        .definer(named_definer)
        .descriptor(named_descriptor)
        .data(data)
        .flags(v8::PropertyHandlerFlags::ONLY_INTERCEPT_STRINGS)
}

fn props_of<'a>(info: &PropertyCallbackArguments<'_>) -> Option<&'a Props> {
    let external = Local::<v8::External>::try_from(info.data()).ok()?;
    // SAFETY: the data of these interceptors is the `Props` of a class entry, which lives
    // as long as the realm whose objects have them
    Some(unsafe { &*(external.value() as *const Props) })
}

/// Runs `f` as a native, with the holder as receiver and `value` as argument 0.
fn run<'s, T>(
    scope: &mut v8::PinScope<'s, '_>,
    info: &PropertyCallbackArguments<'s>,
    value: Option<Local<'s, v8::Value>>,
    f: impl FnOnce(&mut V8Scope<'s>, &Args<'s, V8>) -> JsResult<T>,
) -> JsResult<T> {
    let args = Args::new(V8NativeArgs::property(scope, info.holder(), value));
    // SAFETY: the interceptor's own scope, collapsed to one lifetime as everywhere
    let s = unsafe { V8Scope::from_pin(scope) };
    s.in_native(|s| f(s, &args))
}

/// Refuses the operation: `false`, and a `TypeError` where it should throw.
fn refuse(
    scope: &mut v8::PinScope<'_, '_>,
    info: &PropertyCallbackArguments<'_>,
    mut rv: ReturnValue<'_, v8::Boolean>,
    message: &str,
) -> Intercepted {
    if info.should_throw_on_error() {
        // SAFETY: as in `run`
        let s = unsafe { V8Scope::from_pin(scope) };
        let _ = s.throw_error(ErrorKind::TypeError, message);
    } else {
        rv.set_bool(false);
    }
    Intercepted::kYes
}

/// `{ value, writable, enumerable, configurable: true }`, what [[GetOwnProperty]] returns.
fn descriptor<'s>(
    scope: &v8::PinScope<'s, '_>,
    value: Local<'s, v8::Value>,
    writable: bool,
    enumerable: bool,
) -> Option<Local<'s, v8::Object>> {
    let object = v8::Object::new(scope);
    let fields: [(&str, Local<v8::Value>); 4] = [
        ("value", value),
        ("writable", v8::Boolean::new(scope, writable).into()),
        ("enumerable", v8::Boolean::new(scope, enumerable).into()),
        ("configurable", v8::Boolean::new(scope, true).into()),
    ];
    for (key, value) in fields {
        let key = v8::String::new(scope, key)?;
        object.create_data_property(scope, key.into(), value)?;
    }
    Some(object)
}

/// A data descriptor's value: `None` for an accessor or generic descriptor, which WebIDL
/// refuses for indexed and named properties.
fn data_value<'s>(scope: &v8::PinScope<'s, '_>, desc: &v8::PropertyDescriptor) -> Option<Local<'s, v8::Value>> {
    if desc.has_value() {
        Some(Local::new(scope, desc.value()))
    } else if desc.has_writable() {
        Some(v8::undefined(scope).into())
    } else {
        None
    }
}

fn indexed_props<'a>(info: &PropertyCallbackArguments<'_>) -> Option<&'a IndexedProps<V8>> {
    props_of(info)?.indexed.as_ref()
}

/// The value at a supported index, `None` for an index that is not.
fn indexed_value<'s>(
    s: &mut V8Scope<'s>,
    args: &Args<'s, V8>,
    props: &IndexedProps<V8>,
    index: u32,
) -> JsResult<Option<Local<'s, v8::Value>>> {
    if index >= (props.len)(s, args)? {
        return Ok(None);
    }
    (props.get)(s, args, index)
}

/// An array index as the string key named properties see. V8 hands array indices to the
/// indexed interceptor only; WebIDL hands them to the named properties when the object has
/// no indexed properties, and to the named setter in [[Set]] when it has no indexed setter.
fn index_key<'s>(scope: &v8::PinScope<'s, '_>, index: u32) -> Option<Local<'s, v8::Name>> {
    v8::String::new(scope, &index.to_string()).map(Into::into)
}

fn indexed_getter<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    index: u32,
    info: v8::PropertyCallbackArguments<'s>,
    mut rv: ReturnValue<v8::Value>,
) -> Intercepted {
    let Some(all) = props_of(&info) else {
        return Intercepted::kNo;
    };
    if let Some(props) = &all.indexed {
        match run(scope, &info, None, |s, args| indexed_value(s, args, props, index)) {
            Ok(Some(value)) => {
                rv.set(value);
                return Intercepted::kYes;
            }
            // with indexed properties no array index is a named one
            // (LegacyPlatformObjectGetOwnProperty, step 1.3)
            Ok(None) => return Intercepted::kNo,
            Err(_) => return Intercepted::kYes,
        }
    }
    match (all.named.is_some(), index_key(scope, index)) {
        (true, Some(key)) => named_getter(scope, key, info, rv),
        _ => Intercepted::kNo,
    }
}

fn indexed_descriptor<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    index: u32,
    info: v8::PropertyCallbackArguments<'s>,
    mut rv: ReturnValue<v8::Value>,
) -> Intercepted {
    let Some(all) = props_of(&info) else {
        return Intercepted::kNo;
    };
    if let Some(props) = &all.indexed {
        match run(scope, &info, None, |s, args| indexed_value(s, args, props, index)) {
            Ok(Some(value)) => {
                if let Some(desc) = descriptor(scope, value, props.set.is_some(), true) {
                    rv.set(desc.into());
                }
                return Intercepted::kYes;
            }
            Ok(None) => return Intercepted::kNo,
            Err(_) => return Intercepted::kYes,
        }
    }
    match (all.named.is_some(), index_key(scope, index)) {
        (true, Some(key)) => named_descriptor(scope, key, info, rv),
        _ => Intercepted::kNo,
    }
}

fn indexed_query<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    index: u32,
    info: v8::PropertyCallbackArguments<'s>,
    mut rv: ReturnValue<v8::Integer>,
) -> Intercepted {
    let Some(all) = props_of(&info) else {
        return Intercepted::kNo;
    };
    if let Some(props) = &all.indexed {
        match run(scope, &info, None, |s, args| Ok(index < (props.len)(s, args)?)) {
            Ok(true) => {
                let attributes = if props.set.is_some() {
                    PropertyAttribute::NONE
                } else {
                    PropertyAttribute::READ_ONLY
                };
                rv.set_int32(attributes.as_u32() as i32);
                return Intercepted::kYes;
            }
            Ok(false) => return Intercepted::kNo,
            Err(_) => return Intercepted::kYes,
        }
    }
    match (all.named.is_some(), index_key(scope, index)) {
        (true, Some(key)) => named_query(scope, key, info, rv),
        _ => Intercepted::kNo,
    }
}

fn indexed_setter<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    index: u32,
    value: Local<'s, v8::Value>,
    info: v8::PropertyCallbackArguments<'s>,
    rv: ReturnValue<v8::Boolean>,
) -> Intercepted {
    let Some(all) = props_of(&info) else {
        return Intercepted::kNo;
    };
    if let Some(set) = all.indexed.as_ref().and_then(|props| props.set) {
        let _ = run(scope, &info, Some(value), |s, args| set(s, args, index));
        return Intercepted::kYes;
    }
    // [[Set]]: without an indexed setter a named one takes any string
    let named_setter_given = all.named.as_ref().is_some_and(|named| named.set.is_some());
    if all.indexed.is_none() || named_setter_given {
        return match (all.named.is_some(), index_key(scope, index)) {
            (true, Some(key)) => named_setter(scope, key, value, info, rv),
            _ => Intercepted::kNo,
        };
    }
    // read-only at a supported index; elsewhere ordinary, where only a setter on the
    // prototype chain gets the value, as [[DefineOwnProperty]] refuses an expando
    let Some(props) = &all.indexed else {
        return Intercepted::kNo;
    };
    let holder = info.holder();
    let ordinary = run(scope, &info, None, |s, args| {
        if index < (props.len)(s, args)? {
            return Ok(false);
        }
        let key = index_key(s.pin(), index);
        let key = s.check(key)?;
        inherited_setter(s, holder, key)
    });
    match ordinary {
        Ok(true) => Intercepted::kNo,
        Ok(false) => refuse(scope, &info, rv, "Indexed property setter is not supported"),
        Err(_) => Intercepted::kYes,
    }
}

/// Whether OrdinarySet on the prototype chain of `holder` would end in something other than
/// defining `key` on `holder`: an accessor, or a proxy, whose [[Set]] V8 calls.
fn inherited_setter<'s>(
    s: &mut V8Scope<'s>,
    holder: Local<'s, v8::Object>,
    key: Local<'s, v8::Name>,
) -> JsResult<bool> {
    let mut prototype = holder.get_prototype(s.pin());
    while let Some(object) = prototype.and_then(|prototype| Local::<v8::Object>::try_from(prototype).ok()) {
        if object.is_proxy() {
            return Ok(true);
        }
        let desc = object.get_own_property_descriptor(s.pin(), key);
        let desc = s.check(desc)?;
        if let Ok(desc) = Local::<v8::Object>::try_from(desc) {
            let get = s.key("get")?;
            let accessor = desc.has_own_property(s.pin(), get.into());
            return s.check(accessor);
        }
        prototype = object.get_prototype(s.pin());
    }
    Ok(false)
}

fn indexed_definer<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    index: u32,
    desc: &v8::PropertyDescriptor,
    info: v8::PropertyCallbackArguments<'s>,
    rv: ReturnValue<v8::Boolean>,
) -> Intercepted {
    let Some(all) = props_of(&info) else {
        return Intercepted::kNo;
    };
    let Some(props) = &all.indexed else {
        return match (all.named.is_some(), index_key(scope, index)) {
            (true, Some(key)) => named_definer(scope, key, desc, info, rv),
            _ => Intercepted::kNo,
        };
    };
    match (props.set, data_value(scope, desc)) {
        (Some(set), Some(value)) => {
            let _ = run(scope, &info, Some(value), |s, args| set(s, args, index));
            Intercepted::kYes
        }
        _ => refuse(scope, &info, rv, "Cannot define an indexed property"),
    }
}

fn indexed_deleter<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    index: u32,
    info: v8::PropertyCallbackArguments<'s>,
    rv: ReturnValue<v8::Boolean>,
) -> Intercepted {
    let Some(all) = props_of(&info) else {
        return Intercepted::kNo;
    };
    let Some(props) = &all.indexed else {
        return match (all.named.is_some(), index_key(scope, index)) {
            (true, Some(key)) => named_deleter(scope, key, info, rv),
            _ => Intercepted::kNo,
        };
    };
    match run(scope, &info, None, |s, args| Ok(index < (props.len)(s, args)?)) {
        Ok(true) => refuse(scope, &info, rv, "Cannot delete an indexed property"),
        // nothing to delete: not supported, and not definable either
        Ok(false) => Intercepted::kNo,
        Err(_) => Intercepted::kYes,
    }
}

fn indexed_enumerator<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    info: v8::PropertyCallbackArguments<'s>,
    mut rv: ReturnValue<v8::Array>,
) {
    let Some(props) = indexed_props(&info) else {
        return;
    };
    if let Ok(len) = run(scope, &info, None, |s, args| (props.len)(s, args)) {
        let indices: Vec<Local<v8::Value>> = (0..len)
            .map(|index| v8::Integer::new_from_unsigned(scope, index).into())
            .collect();
        rv.set(v8::Array::new_with_elements(scope, &indices));
    }
}

fn named_props<'a>(info: &PropertyCallbackArguments<'_>) -> Option<&'a NamedProps<V8>> {
    props_of(info)?.named.as_ref()
}

/// The key as a name, code units kept; `None` for a symbol.
fn name_of(scope: &v8::PinScope<'_, '_>, key: Local<'_, v8::Name>) -> Option<DomString> {
    let key = Local::<v8::String>::try_from(key).ok()?;
    Some(dom_text(scope, key))
}

/// Whether the holder, or (`masked`) its prototype chain, has a property `key` that is not
/// a named one: WebIDL's named property visibility, less "is supported".
fn shadowed<'s>(
    s: &mut V8Scope<'s>,
    holder: Local<'s, v8::Object>,
    key: Local<'s, v8::Name>,
    masked: bool,
) -> JsResult<bool> {
    let own = holder.has_real_named_property(s.pin(), key);
    if s.check(own)? {
        return Ok(true);
    }
    if !masked {
        return Ok(false);
    }
    // own properties only, as a proxy's `has` is not asked
    let mut prototype = holder.get_prototype(s.pin());
    while let Some(object) = prototype.and_then(|prototype| Local::<v8::Object>::try_from(prototype).ok()) {
        let own = object.has_own_property(s.pin(), key);
        if s.check(own)? {
            return Ok(true);
        }
        prototype = object.get_prototype(s.pin());
    }
    Ok(false)
}

/// The value of a visible named property, `None` for a name that is not supported or is
/// shadowed. Support is checked first, as WebIDL does, when the class has `supports`;
/// without it "supported" is `get` giving a value, after the prototype chain. Asking
/// `names` for every key would make `Object.keys` quadratic.
fn visible<'s>(
    s: &mut V8Scope<'s>,
    args: &Args<'s, V8>,
    props: &NamedProps<V8>,
    holder: Local<'s, v8::Object>,
    key: Local<'s, v8::Name>,
) -> JsResult<Option<Local<'s, v8::Value>>> {
    let Some(name) = name_of(s.pin(), key) else {
        return Ok(None);
    };
    if let Some(supports) = props.supports {
        if !supports(s, args, &name)? {
            return Ok(None);
        }
    }
    if shadowed(s, holder, key, !props.override_builtins)? {
        return Ok(None);
    }
    (props.get)(s, args, &name)
}

fn named_getter<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    key: Local<'s, v8::Name>,
    info: v8::PropertyCallbackArguments<'s>,
    mut rv: ReturnValue<v8::Value>,
) -> Intercepted {
    let Some(props) = named_props(&info) else {
        return Intercepted::kNo;
    };
    let holder = info.holder();
    match run(scope, &info, None, |s, args| visible(s, args, props, holder, key)) {
        Ok(Some(value)) => {
            rv.set(value);
            Intercepted::kYes
        }
        Ok(None) => Intercepted::kNo,
        Err(_) => Intercepted::kYes,
    }
}

fn named_descriptor<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    key: Local<'s, v8::Name>,
    info: v8::PropertyCallbackArguments<'s>,
    mut rv: ReturnValue<v8::Value>,
) -> Intercepted {
    let Some(props) = named_props(&info) else {
        return Intercepted::kNo;
    };
    let holder = info.holder();
    match run(scope, &info, None, |s, args| visible(s, args, props, holder, key)) {
        Ok(Some(value)) => {
            if let Some(desc) = descriptor(scope, value, props.set.is_some(), !props.unenumerable) {
                rv.set(desc.into());
            }
            Intercepted::kYes
        }
        Ok(None) => Intercepted::kNo,
        Err(_) => Intercepted::kYes,
    }
}

fn named_query<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    key: Local<'s, v8::Name>,
    info: v8::PropertyCallbackArguments<'s>,
    mut rv: ReturnValue<v8::Integer>,
) -> Intercepted {
    let Some(props) = named_props(&info) else {
        return Intercepted::kNo;
    };
    let holder = info.holder();
    match run(scope, &info, None, |s, args| visible(s, args, props, holder, key)) {
        Ok(Some(_)) => {
            let mut attributes = PropertyAttribute::NONE;
            if props.set.is_none() {
                attributes = attributes | PropertyAttribute::READ_ONLY;
            }
            if props.unenumerable {
                attributes = attributes | PropertyAttribute::DONT_ENUM;
            }
            rv.set_int32(attributes.as_u32() as i32);
            Intercepted::kYes
        }
        Ok(None) => Intercepted::kNo,
        Err(_) => Intercepted::kYes,
    }
}

fn named_setter<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    key: Local<'s, v8::Name>,
    value: Local<'s, v8::Value>,
    info: v8::PropertyCallbackArguments<'s>,
    rv: ReturnValue<v8::Boolean>,
) -> Intercepted {
    let Some(props) = named_props(&info) else {
        return Intercepted::kNo;
    };
    // [[Set]] with the holder as receiver (V8 asks only then): the setter takes any name
    if let Some(set) = props.set {
        let Some(name) = name_of(scope, key) else {
            return Intercepted::kNo;
        };
        let _ = run(scope, &info, Some(value), |s, args| set(s, args, &name));
        return Intercepted::kYes;
    }
    // without a setter a visible name is read-only, and any other is ordinary
    let holder = info.holder();
    match run(scope, &info, None, |s, args| visible(s, args, props, holder, key)) {
        Ok(Some(_)) => refuse(scope, &info, rv, "Named property setter is not supported"),
        Ok(None) => Intercepted::kNo,
        Err(_) => Intercepted::kYes,
    }
}

fn named_definer<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    key: Local<'s, v8::Name>,
    desc: &v8::PropertyDescriptor,
    info: v8::PropertyCallbackArguments<'s>,
    rv: ReturnValue<v8::Boolean>,
) -> Intercepted {
    let Some(all) = props_of(&info) else {
        return Intercepted::kNo;
    };
    let Some(props) = &all.named else {
        return Intercepted::kNo;
    };
    let holder = info.holder();
    let Some(name) = name_of(scope, key) else {
        return Intercepted::kNo;
    };
    // [[DefineOwnProperty]]: an unforgeable name is defined as usual, and so is an own
    // property, unless [LegacyOverrideBuiltIns]; a name that is not supported, without a
    // setter, too
    if name.as_str().is_some_and(|name| all.unforgeable.contains(&name)) {
        return Intercepted::kNo;
    }
    let ordinary = run(scope, &info, None, |s, args| {
        if !props.override_builtins && shadowed(s, holder, key, false)? {
            return Ok(true);
        }
        if props.set.is_some() {
            return Ok(false);
        }
        match props.supports {
            Some(supports) => Ok(!supports(s, args, &name)?),
            None => Ok((props.get)(s, args, &name)?.is_none()),
        }
    });
    match ordinary {
        Ok(true) => return Intercepted::kNo,
        Ok(false) => {}
        Err(_) => return Intercepted::kYes,
    }
    match (props.set, data_value(scope, desc)) {
        (Some(set), Some(value)) => {
            let _ = run(scope, &info, Some(value), |s, args| set(s, args, &name));
            Intercepted::kYes
        }
        _ => refuse(scope, &info, rv, "Cannot define a named property"),
    }
}

fn named_deleter<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    key: Local<'s, v8::Name>,
    info: v8::PropertyCallbackArguments<'s>,
    mut rv: ReturnValue<v8::Boolean>,
) -> Intercepted {
    let Some(props) = named_props(&info) else {
        return Intercepted::kNo;
    };
    let holder = info.holder();
    let Some(name) = name_of(scope, key) else {
        return Intercepted::kNo;
    };
    let deleted = run(scope, &info, None, |s, args| {
        if visible(s, args, props, holder, key)?.is_none() {
            return Ok(None);
        }
        match props.delete {
            Some(delete) => delete(s, args, &name).map(Some),
            None => Ok(Some(false)),
        }
    });
    match deleted {
        Ok(Some(true)) => {
            rv.set_bool(true);
            Intercepted::kYes
        }
        Ok(Some(false)) => refuse(scope, &info, rv, "Cannot delete a named property"),
        Ok(None) => Intercepted::kNo,
        Err(_) => Intercepted::kYes,
    }
}

/// The name as an array index: canonical digits below 2^32 - 1, as `ToString` gives them.
fn array_index(name: &DomString) -> Option<u32> {
    let text = name.as_str()?;
    let index: u32 = text.parse().ok()?;
    (index != u32::MAX && index.to_string() == text).then_some(index)
}

fn named_enumerator<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    info: v8::PropertyCallbackArguments<'s>,
    mut rv: ReturnValue<v8::Array>,
) {
    let Some(all) = props_of(&info) else {
        return;
    };
    let Some(props) = &all.named else {
        return;
    };
    let holder = info.holder();
    // [[OwnPropertyKeys]]: the visible names. A name that is a supported index is the indexed
    // property's own key, so it is not visible (named property visibility, step 2) and is
    // listed once, among the indices.
    let names = run(scope, &info, None, |s, args| {
        let len = match &all.indexed {
            Some(indexed) => (indexed.len)(s, args)?,
            None => 0,
        };
        let mut keys = Vec::new();
        for name in (props.names)(s, args)? {
            if array_index(&name).is_some_and(|index| index < len) {
                continue;
            }
            let key = s.dom_key(&name)?;
            if !shadowed(s, holder, key.into(), !props.override_builtins)? {
                keys.push(key.into());
            }
        }
        Ok(keys)
    });
    if let Ok(names) = names {
        rv.set(v8::Array::new_with_elements(scope, &names));
    }
}
