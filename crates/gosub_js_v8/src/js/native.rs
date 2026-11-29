//! Native functions: the one callback V8 calls for all of them.

use std::any::TypeId;
use std::ffi::c_void;

use gosub_js::{Args, ErrorKind, NativeFn, RawArgs, Scope};

use crate::js::class;
use crate::js::scope::V8Scope;
use crate::js::V8;

/// The arguments of a native call: a function call's, or those of an interceptor, whose
/// receiver is the object with the property and whose argument 0 is the value set.
pub struct V8NativeArgs<'s>(Raw<'s>);

enum Raw<'s> {
    Call(v8::FunctionCallbackArguments<'s>),
    Property {
        this: v8::Local<'s, v8::Value>,
        value: Option<v8::Local<'s, v8::Value>>,
        undefined: v8::Local<'s, v8::Value>,
    },
}

impl<'s> V8NativeArgs<'s> {
    pub(crate) fn call(args: v8::FunctionCallbackArguments<'s>) -> Self {
        Self(Raw::Call(args))
    }

    pub(crate) fn property(
        scope: &v8::PinScope<'s, '_>,
        holder: v8::Local<'s, v8::Object>,
        value: Option<v8::Local<'s, v8::Value>>,
    ) -> Self {
        Self(Raw::Property {
            this: holder.into(),
            value,
            undefined: v8::undefined(scope).into(),
        })
    }
}

impl<'s> RawArgs<'s, V8> for V8NativeArgs<'s> {
    fn this(&self) -> v8::Local<'s, v8::Value> {
        match &self.0 {
            Raw::Call(args) => args.this().into(),
            Raw::Property { this, .. } => *this,
        }
    }

    fn count(&self) -> usize {
        match &self.0 {
            Raw::Call(args) => usize::try_from(args.length()).unwrap_or(0),
            Raw::Property { value, .. } => usize::from(value.is_some()),
        }
    }

    fn get(&self, index: usize) -> v8::Local<'s, v8::Value> {
        match &self.0 {
            // V8 gives `undefined` past the end
            Raw::Call(args) => args.get(i32::try_from(index).unwrap_or(i32::MAX)),
            Raw::Property { value, undefined, .. } => match (index, value) {
                (0, Some(value)) => *value,
                _ => *undefined,
            },
        }
    }

    fn new_target(&self) -> Option<v8::Local<'s, v8::Object>> {
        match &self.0 {
            Raw::Call(args) if args.is_construct_call() => args.new_target().try_into().ok(),
            _ => None,
        }
    }
}

/// The data of a native's function: the `NativeFn` it calls.
pub(crate) fn data<'s>(scope: &v8::PinScope<'s, '_>, call: NativeFn<V8>) -> v8::Local<'s, v8::Value> {
    v8::External::new(scope, call as *mut c_void).into()
}

fn native_of(data: v8::Local<'_, v8::Value>) -> Option<NativeFn<V8>> {
    let external = v8::Local::<v8::External>::try_from(data).ok()?;
    // SAFETY: every function with this callback was made with `data`, from a `NativeFn<V8>`.
    Some(unsafe { std::mem::transmute::<*mut c_void, NativeFn<V8>>(external.value()) })
}

/// The callback of every native function, method and accessor.
pub(crate) fn native<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: v8::FunctionCallbackArguments<'s>,
    mut rv: v8::ReturnValue<'s, v8::Value>,
) {
    let Some(call) = native_of(args.data()) else {
        return;
    };
    // SAFETY: the callback's own scope, collapsed to one lifetime as everywhere.
    let s = unsafe { V8Scope::from_pin(scope) };
    let args = Args::new(V8NativeArgs::call(args));
    if let Ok(value) = s.in_native(|s| call(s, &args)) {
        rv.set(value);
    }
    // on `Err` an exception or a termination is pending, and V8 passes it on
}

/// The data of a native constructor's function: what it calls, and the class it makes.
pub(crate) struct NativeConstructor {
    pub(crate) call: NativeFn<V8>,
    pub(crate) class: TypeId,
}

/// As [`data`], for a native constructor. `constructor` lives in its class entry, which
/// outlives the function.
pub(crate) fn constructor_data<'s>(
    scope: &v8::PinScope<'s, '_>,
    constructor: &NativeConstructor,
) -> v8::Local<'s, v8::Value> {
    v8::External::new(scope, constructor as *const NativeConstructor as *mut c_void).into()
}

fn constructor_of<'a>(data: v8::Local<'_, v8::Value>) -> Option<&'a NativeConstructor> {
    let external = v8::Local::<v8::External>::try_from(data).ok()?;
    // SAFETY: every function with the `constructor` callback was made with
    // `constructor_data`, from a `NativeConstructor` in a class entry of the realm
    Some(unsafe { &*(external.value() as *const NativeConstructor) })
}

/// The callback of a class whose constructor is native: as [`native`], for `new` only.
pub(crate) fn constructor<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: v8::FunctionCallbackArguments<'s>,
    mut rv: v8::ReturnValue<'s, v8::Value>,
) {
    // SAFETY: as in `native`.
    let s = unsafe { V8Scope::from_pin(scope) };
    if !args.is_construct_call() {
        let _ = s.throw_error(ErrorKind::TypeError, "Illegal constructor: use 'new'");
        return;
    }
    let Some(constructor) = constructor_of(args.data()) else {
        return;
    };
    let new_target = args.new_target();
    let args = Args::new(V8NativeArgs::call(args));
    let first = s.state().instances.get();
    let Ok(value) = s.in_native(|s| (constructor.call)(s, &args)) else {
        return;
    };
    // The instance was made with the class's prototype. Made for a JS subclass
    // (`class B extends A`, `Reflect.construct`), it gets new.target's, as WebIDL's
    // "internally create a new object implementing the interface" does. Anything else the
    // constructor returns (an argument, an older instance) is left as it is.
    if let (Ok(object), Ok(new_target)) = (
        v8::Local::<v8::Object>::try_from(value),
        v8::Local::<v8::Object>::try_from(new_target),
    ) {
        if !class::made_since(s, object, constructor.class, first) {
            rv.set(value);
            return;
        }
        let Some(key) = v8::String::new(s.pin(), "prototype") else {
            return;
        };
        let Some(prototype) = new_target.get(s.pin(), key.into()) else {
            return;
        };
        if prototype.is_object()
            && !object
                .get_prototype(s.pin())
                .is_some_and(|current| current.strict_equals(prototype))
            && object.set_prototype(s.pin(), prototype).is_none()
        {
            return;
        }
    }
    rv.set(value);
}

/// The callback of a class without a constructor (WebIDL: no constructor operation).
pub(crate) fn illegal_constructor<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    _args: v8::FunctionCallbackArguments<'s>,
    _rv: v8::ReturnValue<'s, v8::Value>,
) {
    // SAFETY: as in `native`.
    let s = unsafe { V8Scope::from_pin(scope) };
    let _ = s.throw_error(ErrorKind::TypeError, "Illegal constructor");
}
