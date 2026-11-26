//! Indexed and named properties, as V8 interceptors that follow WebIDL's legacy platform
//! object rules: [[GetOwnProperty]] (`query`, `descriptor`, `getter`), [[Set]] (`setter`),
//! [[DefineOwnProperty]] (`definer`), [[Delete]] (`deleter`) and [[OwnPropertyKeys]]
//! (`enumerator`).
//!
//! An interceptor that refuses an operation returns `Intercepted::kYes` with `false`, and
//! throws where the operation would (strict-mode code, `Object.defineProperty`).

use gosub_js::{Args, ErrorKind, IndexedProps, JsResult, NamedProps, Scope};
use v8::{Intercepted, Local, PropertyAttribute, PropertyCallbackArguments, ReturnValue};

use crate::js::class::Props;
use crate::js::native::V8NativeArgs;
use crate::js::scope::V8Scope;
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

pub(crate) fn named(data: Local<'_, v8::Value>, override_builtins: bool) -> v8::NamedPropertyHandlerConfiguration<'_> {
    // Not masking: an own property or one on the prototype chain wins over a named one, as
    // WebIDL's named property visibility algorithm says, unless [LegacyOverrideBuiltIns].
    let flags = if override_builtins {
        v8::PropertyHandlerFlags::ONLY_INTERCEPT_STRINGS
    } else {
        v8::PropertyHandlerFlags::ONLY_INTERCEPT_STRINGS | v8::PropertyHandlerFlags::NON_MASKING
    };
    v8::NamedPropertyHandlerConfiguration::new()
        .getter(named_getter)
        .setter(named_setter)
        .query(named_query)
        .deleter(named_deleter)
        .enumerator(named_enumerator)
        .definer(named_definer)
        .descriptor(named_descriptor)
        .data(data)
        .flags(flags)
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

// ---------------------------------------------------------------- indexed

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

fn indexed_getter<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    index: u32,
    info: v8::PropertyCallbackArguments<'s>,
    mut rv: ReturnValue<v8::Value>,
) -> Intercepted {
    let Some(props) = indexed_props(&info) else {
        return Intercepted::kNo;
    };
    match run(scope, &info, None, |s, args| indexed_value(s, args, props, index)) {
        Ok(Some(value)) => {
            rv.set(value);
            Intercepted::kYes
        }
        Ok(None) => Intercepted::kNo,
        Err(_) => Intercepted::kYes,
    }
}

fn indexed_descriptor<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    index: u32,
    info: v8::PropertyCallbackArguments<'s>,
    mut rv: ReturnValue<v8::Value>,
) -> Intercepted {
    let Some(props) = indexed_props(&info) else {
        return Intercepted::kNo;
    };
    match run(scope, &info, None, |s, args| indexed_value(s, args, props, index)) {
        Ok(Some(value)) => {
            if let Some(desc) = descriptor(scope, value, props.set.is_some(), true) {
                rv.set(desc.into());
            }
            Intercepted::kYes
        }
        Ok(None) => Intercepted::kNo,
        Err(_) => Intercepted::kYes,
    }
}

fn indexed_query<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    index: u32,
    info: v8::PropertyCallbackArguments<'s>,
    mut rv: ReturnValue<v8::Integer>,
) -> Intercepted {
    let Some(props) = indexed_props(&info) else {
        return Intercepted::kNo;
    };
    match run(scope, &info, None, |s, args| Ok(index < (props.len)(s, args)?)) {
        Ok(true) => {
            let attributes = if props.set.is_some() {
                PropertyAttribute::NONE
            } else {
                PropertyAttribute::READ_ONLY
            };
            rv.set_int32(attributes.as_u32() as i32);
            Intercepted::kYes
        }
        Ok(false) => Intercepted::kNo,
        Err(_) => Intercepted::kYes,
    }
}

fn indexed_setter<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    index: u32,
    value: Local<'s, v8::Value>,
    info: v8::PropertyCallbackArguments<'s>,
    rv: ReturnValue<v8::Boolean>,
) -> Intercepted {
    let Some(props) = indexed_props(&info) else {
        return Intercepted::kNo;
    };
    match props.set {
        Some(set) => {
            let _ = run(scope, &info, Some(value), |s, args| set(s, args, index));
            Intercepted::kYes
        }
        // read-only at a supported index; elsewhere [[DefineOwnProperty]] refuses
        None => refuse(scope, &info, rv, "Indexed property setter is not supported"),
    }
}

fn indexed_definer<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    index: u32,
    desc: &v8::PropertyDescriptor,
    info: v8::PropertyCallbackArguments<'s>,
    rv: ReturnValue<v8::Boolean>,
) -> Intercepted {
    let Some(props) = indexed_props(&info) else {
        return Intercepted::kNo;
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
    let Some(props) = indexed_props(&info) else {
        return Intercepted::kNo;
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

// ---------------------------------------------------------------- named

fn named_props<'a>(info: &PropertyCallbackArguments<'_>) -> Option<&'a NamedProps<V8>> {
    props_of(info)?.named.as_ref()
}

fn name_of(scope: &v8::PinScope<'_, '_>, key: Local<'_, v8::Name>) -> String {
    key.to_rust_string_lossy(scope)
}

fn supported<'s>(s: &mut V8Scope<'s>, args: &Args<'s, V8>, props: &NamedProps<V8>, name: &str) -> JsResult<bool> {
    Ok((props.names)(s, args)?.iter().any(|supported| supported == name))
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
    let name = name_of(scope, key);
    match run(scope, &info, None, |s, args| (props.get)(s, args, &name)) {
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
    let name = name_of(scope, key);
    match run(scope, &info, None, |s, args| (props.get)(s, args, &name)) {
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
    let name = name_of(scope, key);
    match run(scope, &info, None, |s, args| supported(s, args, props, &name)) {
        Ok(true) => {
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
        Ok(false) => Intercepted::kNo,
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
    let name = name_of(scope, key);
    if let Some(set) = props.set {
        let _ = run(scope, &info, Some(value), |s, args| set(s, args, &name));
        return Intercepted::kYes;
    }
    // without a setter a supported name is read-only, and any other an expando
    match run(scope, &info, None, |s, args| supported(s, args, props, &name)) {
        Ok(true) => refuse(scope, &info, rv, "Named property setter is not supported"),
        Ok(false) => Intercepted::kNo,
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
    let Some(props) = named_props(&info) else {
        return Intercepted::kNo;
    };
    let name = name_of(scope, key);
    if let Some(set) = props.set {
        let Some(value) = data_value(scope, desc) else {
            return refuse(scope, &info, rv, "Cannot define a named property");
        };
        let _ = run(scope, &info, Some(value), |s, args| set(s, args, &name));
        return Intercepted::kYes;
    }
    // without a setter only a name that is not supported can be defined: an expando
    match run(scope, &info, None, |s, args| supported(s, args, props, &name)) {
        Ok(true) => refuse(scope, &info, rv, "Cannot define a named property"),
        Ok(false) => Intercepted::kNo,
        Err(_) => Intercepted::kYes,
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
    let name = name_of(scope, key);
    let deleted = run(scope, &info, None, |s, args| {
        if !supported(s, args, props, &name)? {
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

fn named_enumerator<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    info: v8::PropertyCallbackArguments<'s>,
    mut rv: ReturnValue<v8::Array>,
) {
    let Some(props) = named_props(&info) else {
        return;
    };
    if let Ok(names) = run(scope, &info, None, |s, args| (props.names)(s, args)) {
        let names: Vec<Local<v8::Value>> = names
            .iter()
            .filter_map(|name| v8::String::new(scope, name))
            .map(Into::into)
            .collect();
        rv.set(v8::Array::new_with_elements(scope, &names));
    }
}
