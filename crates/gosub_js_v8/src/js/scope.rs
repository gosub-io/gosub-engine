//! `Scope` on V8: a pinned handle scope with the realm's context entered.

use std::pin::Pin;
use std::rc::Rc;

use gosub_js::{
    Accessor, Caught, Class, DomString, Ended, ErrorKind, Import, JsResult, Namespace, NativeFn, ObjectClass, Position,
    PropertyFlags, ResolverRoot, Root, Scope as _, ScriptKind, ScriptOrigin, Thrown, Traced, Uncaught, ValueKind, Weak,
    WellKnownSymbol,
};
use v8::Local;

use crate::js::gc::{V8RootSlot, V8WeakSlot};
use crate::js::realm::{broken, ModuleEntry, Pending, RealmState};
use crate::js::{class, native, V8};

/// The code units of `string`.
pub(crate) fn dom_text(scope: &v8::PinScope<'_, '_>, string: Local<'_, v8::String>) -> DomString {
    let mut units = vec![0; string.length()];
    string.write_v2(scope, 0, &mut units, v8::WriteFlags::empty());
    DomString::from_utf16(&units)
}

/// A scope of a [`V8Realm`](crate::V8Realm).
///
/// V8's scopes have two lifetimes (`PinScope<'s, 'i>`); this has one. The cast from one to
/// the other (`V8Scope::from_pin`) is sound because `HandleScope<'i>` is covariant in
/// `'i` and pinned: nothing can store a shorter-lived scope through the reference.
#[repr(transparent)]
pub struct V8Scope<'s>(v8::PinScope<'s, 's>);

impl<'s> V8Scope<'s> {
    /// # Safety
    ///
    /// `scope` has a context entered whose isolate has a [`RealmState`].
    pub(crate) unsafe fn from_pin<'a, 'i>(scope: &'a mut v8::PinScope<'s, 'i>) -> &'a mut Self {
        // SAFETY: `#[repr(transparent)]`, and `'i: 's` with `HandleScope<'i>` covariant in
        // `'i`; the scope is pinned, so no `HandleScope<'s>` can be written through this.
        unsafe { &mut *(scope as *mut v8::PinScope<'s, 'i>).cast::<Self>() }
    }

    /// This scope, its handles' lifetime shortened to the borrow.
    fn shorten<'a>(&'a mut self) -> &'a mut V8Scope<'a> {
        // SAFETY: as in `from_pin`: `'s: 'a`, `HandleScope<'s>` is covariant in `'s` and
        // pinned, so no `HandleScope<'a>` can be written through this.
        unsafe { &mut *(self as *mut Self).cast::<V8Scope<'a>>() }
    }

    pub(crate) fn pin(&mut self) -> &mut v8::PinScope<'s, 's> {
        &mut self.0
    }

    pub(crate) fn state(&self) -> Rc<RealmState> {
        RealmState::of(&self.0)
    }

    /// Runs `f` as a native: a script it ends is not the outermost one
    /// ([`V8Scope::take_termination`]).
    ///
    /// A panic in `f` may not unwind into V8, which would abort the process: it stops here, and
    /// ends the script. What `f` had borrowed is released by then; what it was changing may be
    /// half done.
    pub(crate) fn in_native<T>(&mut self, f: impl FnOnce(&mut Self) -> JsResult<T>) -> JsResult<T> {
        let state = self.state();
        state.in_callback.set(state.in_callback.get() + 1);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(self)));
        state.in_callback.set(state.in_callback.get() - 1);

        result.unwrap_or_else(|_| {
            // the panic hook has printed what it was
            log::error!("a native function panicked");
            state.panicked.set(true);
            self.end_script();
            Err(Thrown::pending())
        })
    }

    /// Ends the script that called the running native: no `catch` or `finally` of it runs. For
    /// one that is being ended already, that stands.
    fn end_script(&mut self) {
        if self.0.is_execution_terminating() {
            return;
        }
        self.0.terminate_execution();
        // V8 looks at the request at a call or a loop's turn, and the script may come to neither:
        // a call made here ends, and leaves the termination pending for the script
        if let Some(source) = v8::String::new(&self.0, "(() => {})()") {
            let _ = v8::Script::compile(&self.0, source, None).and_then(|script| script.run(&self.0));
        }
    }

    /// Call when a try-catch saw the script end (`has_terminated()`). Says what ended it.
    ///
    /// Inside a native the termination stays: the script that called the native is still
    /// on the stack, and the request is for all of it. V8 keeps it by itself (a `TryCatch`
    /// rethrows a termination while JS is on the stack). The outermost try-catch clears it,
    /// so the realm can run again.
    fn take_termination(&mut self) -> Ended {
        let state = self.state();
        if state.in_callback.get() > 0 {
            return if state.heap.as_ref().is_some_and(|heap| heap.was_hit()) {
                Ended::OutOfMemory
            } else if state.panicked.get() {
                Ended::Panicked
            } else {
                Ended::Requested
            };
        }
        self.0.cancel_terminate_execution();
        state.ended.set(false);
        let panicked = state.panicked.replace(false);

        if state.heap.as_ref().is_some_and(|heap| heap.restore(&mut self.0)) {
            Ended::OutOfMemory
        } else if panicked {
            Ended::Panicked
        } else {
            Ended::Requested
        }
    }

    /// Runs a full garbage collection, young and old generation and the cppgc heap. For
    /// tests: it works only when V8 was started with `--expose-gc`, and returns false
    /// (doing nothing) otherwise.
    #[doc(hidden)]
    pub fn collect_garbage_for_testing(&mut self) -> bool {
        if !crate::V8Engine::gc_exposed() {
            return false;
        }
        self.0
            .request_garbage_collection_for_testing(v8::GarbageCollectionType::Full);
        true
    }

    /// Call when the outermost call returned to the host without being terminated. Says
    /// whether it reached the heap limit on the way: then it went past the limit in code that
    /// does not look at the request to end it (a runtime builtin, such as a fill of a
    /// dictionary-mode array), and returned a value or threw in the room `near_heap_limit` gave.
    /// The request is still pending and would end whatever runs next, so it is dropped, and
    /// the outermost try-catch reports the call as ended (`RealmState::ran_out`).
    ///
    /// The limit is put back at the host's next call into V8 (`settle`) or when `enter`
    /// ends, not now: the call's result may still be held, and a collection could not free
    /// it. Inside a native nothing is taken: the script is still on the stack, and V8 ends it
    /// at its next check.
    fn take_hit_past_limit(&mut self) -> bool {
        let state = self.state();
        let Some(heap) = &state.heap else {
            return false;
        };
        // a call V8 did end: the request was seen, and the try-catch reports it
        if state.in_callback.get() > 0 || !heap.was_hit() || state.ended.get() {
            return false;
        }
        self.0.cancel_terminate_execution();
        heap.forget_hit();
        state.ran_out.set(true);
        state.restore_due.set(true);
        true
    }

    /// The try-catch of `try_catch`. A termination it saw is taken also when the body caught
    /// it and returned a value, or the request would end the next script; the value is kept.
    fn catch<T>(&mut self, f: impl FnOnce(&mut Self) -> JsResult<T>, outermost: bool) -> Result<T, Caught<'s, V8>> {
        let (result, terminated, exception) = {
            v8::tc_scope!(let tc, &mut self.0);
            // The try-catch derefs to this very scope (a TryCatch is no handle scope in V8,
            // and handles made inside land in this one), so the cast changes no lifetime.
            let inner: &mut v8::PinScope<'s, 's> = tc;
            // SAFETY: the scope `self` wraps, as said above.
            let result = f(unsafe { V8Scope::from_pin(inner) });

            match result {
                Ok(value) => (Some(value), tc.has_terminated(), None),
                Err(_) if tc.has_terminated() => (None, true, None),
                Err(_) => (None, false, tc.exception().map(|value| (value, caught(&*tc)))),
            }
        };

        if terminated {
            let ended = self.take_termination();
            match result {
                Some(value) => return Ok(value),
                None => return Err(Caught::Terminated(ended)),
            }
        }
        // ran past the heap limit, then returned or threw: ended, whatever it threw
        if result.is_none() && outermost && self.state().ran_out.replace(false) {
            return Err(Caught::Terminated(Ended::OutOfMemory));
        }
        match (result, exception) {
            (Some(value), _) => Ok(value),
            (None, Some((value, (message, position)))) => Err(Caught::Exception {
                value,
                message,
                position,
            }),
            // a native returned `Err` with nothing pending (`Thrown::pending` is public):
            // caught as an exception whose value is `undefined`
            (None, None) => Err(Caught::Exception {
                value: v8::undefined(&self.0).into(),
                message: "Uncaught exception (none was pending)".to_owned(),
                position: Position::default(),
            }),
        }
    }

    /// Puts the heap limit back before the host calls into V8 again, after a call went past
    /// it and returned (`take_hit_past_limit`). Until then the limit is at the ceiling
    /// `near_heap_limit` raised it to, and the next time it is reached V8 aborts the process.
    /// Not done in that call: its result may still be held, and a collection could not free
    /// it. A result still held here makes V8 abort in that collection, with no room left to
    /// raise. Every entry point that can allocate or run JS calls this first; inside a
    /// native it does nothing.
    fn settle(&mut self) {
        let state = self.state();
        if state.in_callback.get() == 0 && state.restore_due.replace(false) {
            if let Some(heap) = &state.heap {
                heap.restore(&mut self.0);
            }
        }
    }

    /// `None` from V8 means an exception is pending.
    pub(crate) fn check<T>(&mut self, value: Option<T>) -> JsResult<T> {
        // not terminated: a value, an exception, or a call with no try-catch around it that V8
        // left with the termination that ended it dropped. Either way a heap limit hit on the
        // way is no longer V8's to act on
        if value.is_none() && self.0.is_execution_terminating() {
            let state = self.state();
            if state.in_callback.get() == 0 {
                state.ended.set(true);
            }
        } else if self.take_hit_past_limit() {
            return Err(Thrown::pending());
        }
        value.ok_or_else(Thrown::pending)
    }

    /// The module compiled as `key`.
    fn module(&mut self, key: &str) -> JsResult<Local<'s, v8::Module>> {
        let state = self.state();
        let module = state
            .modules
            .borrow()
            .get(key)
            .map(|entry| Local::new(&self.0, &entry.module));
        match module {
            Some(module) => Ok(module),
            None => Err(self.throw_error(ErrorKind::TypeError, &format!("no module {key}"))),
        }
    }

    /// A property name.
    pub(crate) fn key(&mut self, key: &str) -> JsResult<Local<'s, v8::String>> {
        match v8::String::new_from_utf8(&self.0, key.as_bytes(), v8::NewStringType::Internalized) {
            Some(key) => Ok(key),
            None => Err(self.throw_error(ErrorKind::RangeError, "property name too long")),
        }
    }

    /// A property name of `key`'s code units.
    pub(crate) fn dom_key(&mut self, key: &DomString) -> JsResult<Local<'s, v8::String>> {
        if let Some(key) = key.as_str() {
            return self.key(key);
        }
        match v8::String::new_from_two_byte(&self.0, &key.to_utf16(), v8::NewStringType::Internalized) {
            Some(key) => Ok(key),
            None => Err(self.throw_error(ErrorKind::RangeError, "property name too long")),
        }
    }

    /// `key` as a property key: a string or symbol as it is, anything else converted to a
    /// string.
    fn name(&mut self, key: Local<'s, v8::Value>) -> JsResult<Local<'s, v8::Name>> {
        if let Ok(key) = Local::<v8::Name>::try_from(key) {
            return Ok(key);
        }
        let key = key.to_string(&self.0);
        Ok(self.check(key)?.into())
    }

    /// The field `field` of the descriptor of `object`'s own property `key`; `None` when there
    /// is no such property or its descriptor has no such field.
    fn descriptor_field(
        &mut self,
        object: Local<'s, v8::Object>,
        key: Local<'s, v8::Value>,
        field: &str,
    ) -> JsResult<Option<Local<'s, v8::Value>>> {
        let key = self.name(key)?;
        let descriptor = object.get_own_property_descriptor(&self.0, key);
        let Ok(descriptor) = Local::<v8::Object>::try_from(self.check(descriptor)?) else {
            return Ok(None);
        };
        // a descriptor V8 makes is a plain object with the fields as own properties: what it
        // inherits (from `Object.prototype`, which a page can change) is not looked at
        let field = self.key(field)?;
        let has = descriptor.has_own_property(&self.0, field.into());
        if !self.check(has)? {
            return Ok(None);
        }
        let value = descriptor.get(&self.0, field.into());
        self.check(value).map(Some)
    }

    /// `Reflect.set(object, key, value)`, which says when the assignment failed.
    /// `Object::Set` succeeds where sloppy-mode code would, which is not what `set` promises.
    fn reflect_set(
        &mut self,
        object: Local<'s, v8::Object>,
        key: Local<'s, v8::Value>,
        value: Local<'s, v8::Value>,
    ) -> JsResult<bool> {
        let reflect_set = Local::new(&self.0, &self.state().reflect_set);
        let receiver = v8::undefined(&self.0).into();
        let done = self.check(reflect_set.call(&self.0, receiver, &[object.into(), key, value]))?;
        Ok(done.boolean_value(&self.0))
    }

    fn assign(
        &mut self,
        object: Local<'s, v8::Object>,
        key: Local<'s, v8::Value>,
        value: Local<'s, v8::Value>,
    ) -> JsResult<()> {
        if self.reflect_set(object, key, value)? {
            return Ok(());
        }
        let key = key.to_rust_string_lossy(&self.0);
        Err(self.throw_error(
            ErrorKind::TypeError,
            &format!("Cannot assign to read only property '{key}' of object"),
        ))
    }
}

impl<'s> gosub_js::Scope<'s, V8> for V8Scope<'s> {
    fn undefined(&mut self) -> Local<'s, v8::Value> {
        v8::undefined(&self.0).into()
    }

    fn null(&mut self) -> Local<'s, v8::Value> {
        v8::null(&self.0).into()
    }

    fn boolean(&mut self, value: bool) -> Local<'s, v8::Value> {
        v8::Boolean::new(&self.0, value).into()
    }

    fn number(&mut self, value: f64) -> Local<'s, v8::Value> {
        self.settle();
        v8::Number::new(&self.0, value).into()
    }

    fn string(&mut self, value: &str) -> JsResult<Local<'s, v8::String>> {
        self.settle();
        match v8::String::new(&self.0, value) {
            Some(string) => Ok(string),
            None => Err(self.throw_error(ErrorKind::RangeError, "string too long")),
        }
    }

    fn dom_string(&mut self, value: &DomString) -> JsResult<Local<'s, v8::String>> {
        self.settle();
        if let Some(text) = value.as_str() {
            return self.string(text);
        }
        match v8::String::new_from_two_byte(&self.0, &value.to_utf16(), v8::NewStringType::Normal) {
            Some(string) => Ok(string),
            None => Err(self.throw_error(ErrorKind::RangeError, "string too long")),
        }
    }

    fn kind(&mut self, value: Local<'s, v8::Value>) -> ValueKind {
        if value.is_undefined() {
            ValueKind::Undefined
        } else if value.is_null() {
            ValueKind::Null
        } else if value.is_boolean() {
            ValueKind::Boolean
        } else if value.is_number() {
            ValueKind::Number
        } else if value.is_big_int() {
            ValueKind::BigInt
        } else if value.is_string() {
            ValueKind::String
        } else if value.is_symbol() {
            ValueKind::Symbol
        } else if value.is_function() {
            ValueKind::Function
        } else {
            ValueKind::Object
        }
    }

    fn number_value(&mut self, value: Local<'s, v8::Value>) -> Option<f64> {
        Local::<v8::Number>::try_from(value).ok().map(|n| n.value())
    }

    fn boolean_value(&mut self, value: Local<'s, v8::Value>) -> Option<bool> {
        value.is_boolean().then(|| value.is_true())
    }

    fn symbol_description(&mut self, value: Local<'s, v8::Value>) -> Option<Local<'s, v8::Value>> {
        Local::<v8::Symbol>::try_from(value)
            .ok()
            .map(|symbol| symbol.description(&self.0))
    }

    fn as_object(&mut self, value: Local<'s, v8::Value>) -> Option<Local<'s, v8::Object>> {
        value.try_into().ok()
    }

    fn as_function(&mut self, value: Local<'s, v8::Value>) -> Option<Local<'s, v8::Function>> {
        value.try_into().ok()
    }

    fn as_string(&mut self, value: Local<'s, v8::Value>) -> Option<Local<'s, v8::String>> {
        value.try_into().ok()
    }

    fn class(&mut self, object: Local<'s, v8::Object>) -> ObjectClass {
        if object.is_array() {
            ObjectClass::Array
        } else if object.is_native_error() {
            ObjectClass::Error
        } else if let Ok(date) = Local::<v8::Date>::try_from(object) {
            ObjectClass::Date(date.value_of())
        } else if object.is_reg_exp() {
            ObjectClass::RegExp
        } else if object.is_number_object() {
            ObjectClass::Boxed(ValueKind::Number)
        } else if object.is_string_object() {
            ObjectClass::Boxed(ValueKind::String)
        } else if object.is_boolean_object() {
            ObjectClass::Boxed(ValueKind::Boolean)
        } else if object.is_big_int_object() {
            ObjectClass::Boxed(ValueKind::BigInt)
        } else if object.is_symbol_object() {
            ObjectClass::Boxed(ValueKind::Symbol)
        } else if let Ok(map) = Local::<v8::Map>::try_from(object) {
            ObjectClass::Map { size: map.size() }
        } else if let Ok(set) = Local::<v8::Set>::try_from(object) {
            ObjectClass::Set { size: set.size() }
        } else if object.is_promise() {
            ObjectClass::Promise
        } else if object.is_array_buffer_view()
            || object.is_array_buffer()
            || object.is_shared_array_buffer()
            || object.is_weak_map()
            || object.is_weak_set()
            || object.is_generator_object()
            || object.is_map_iterator()
            || object.is_set_iterator()
        {
            ObjectClass::Other
        } else {
            ObjectClass::Ordinary
        }
    }

    fn proxy_target(&mut self, object: Local<'s, v8::Object>) -> Option<Local<'s, v8::Value>> {
        let proxy = Local::<v8::Proxy>::try_from(object).ok()?;
        Some(proxy.get_target(&self.0))
    }

    fn boxed_primitive(&mut self, object: Local<'s, v8::Object>) -> JsResult<Option<Local<'s, v8::Value>>> {
        self.settle();
        // rusty_v8 has no `NumberObject::ValueOf` and the like; the built-in `valueOf` reads
        // the same slot, and is called directly, not looked up on the object
        let state = self.state();
        let value_of = if object.is_number_object() {
            &state.value_of.number
        } else if object.is_string_object() {
            &state.value_of.string
        } else if object.is_boolean_object() {
            &state.value_of.boolean
        } else if object.is_big_int_object() {
            &state.value_of.big_int
        } else if object.is_symbol_object() {
            &state.value_of.symbol
        } else {
            return Ok(None);
        };
        let value_of = Local::new(&self.0, value_of);
        let primitive = value_of.call(&self.0, object.into(), &[]);
        self.check(primitive).map(Some)
    }

    fn prototype(&mut self, object: Local<'s, v8::Object>) -> Option<Local<'s, v8::Object>> {
        // `GetPrototypeV2` reads the prototype slot: a proxy's is null, no trap runs
        object.get_prototype(&self.0)?.try_into().ok()
    }

    fn is_class_constructor(&mut self, function: Local<'s, v8::Function>) -> bool {
        self.settle();
        // `ToDetailString` gives a function's source as `Function.prototype.toString` does,
        // without calling anything a page can replace. It keeps only the first 111 and the last
        // 2 characters of a source over 128, so a class whose head runs past that is no class
        // here (Node reads the whole source)
        let Some(source) = function.to_detail_string(&self.0) else {
            return false;
        };
        is_class_source(&source.to_rust_string_lossy(&self.0))
    }

    fn to_boolean(&mut self, value: Local<'s, v8::Value>) -> bool {
        value.boolean_value(&self.0)
    }

    fn to_number(&mut self, value: Local<'s, v8::Value>) -> JsResult<f64> {
        self.settle();
        let number = value.number_value(&self.0);
        self.check(number)
    }

    fn to_string(&mut self, value: Local<'s, v8::Value>) -> JsResult<String> {
        self.settle();
        let string = value.to_string(&self.0);
        let string = self.check(string)?;
        Ok(string.to_rust_string_lossy(&self.0))
    }

    fn thrown_text(&mut self, value: Local<'s, v8::Value>) -> String {
        let message = v8::Exception::create_message(&self.0, value);
        message_text(&self.0, message).0
    }

    fn to_dom_string(&mut self, value: Local<'s, v8::Value>) -> JsResult<DomString> {
        self.settle();
        let string = value.to_string(&self.0);
        let string = self.check(string)?;
        Ok(dom_text(&self.0, string))
    }

    fn string_text(&mut self, value: Local<'s, v8::String>) -> String {
        self.settle();
        value.to_rust_string_lossy(&self.0)
    }

    fn strict_equals(&mut self, a: Local<'s, v8::Value>, b: Local<'s, v8::Value>) -> bool {
        a.strict_equals(b)
    }

    fn global(&mut self) -> Local<'s, v8::Object> {
        let context = self.0.get_current_context();
        context.global(&self.0)
    }

    fn symbol(&mut self, symbol: WellKnownSymbol) -> Local<'s, v8::Value> {
        match symbol {
            WellKnownSymbol::Iterator => v8::Symbol::get_iterator(&self.0).into(),
            WellKnownSymbol::ToStringTag => v8::Symbol::get_to_string_tag(&self.0).into(),
        }
    }

    fn new_object(&mut self) -> JsResult<Local<'s, v8::Object>> {
        self.settle();
        Ok(v8::Object::new(&self.0))
    }

    fn new_array(&mut self, values: &[Local<'s, v8::Value>]) -> JsResult<Local<'s, v8::Object>> {
        self.settle();
        Ok(v8::Array::new_with_elements(&self.0, values).into())
    }

    fn get(&mut self, object: Local<'s, v8::Object>, key: &str) -> JsResult<Local<'s, v8::Value>> {
        self.settle();
        let key = self.key(key)?;
        let value = object.get(&self.0, key.into());
        self.check(value)
    }

    fn set(&mut self, object: Local<'s, v8::Object>, key: &str, value: Local<'s, v8::Value>) -> JsResult<()> {
        self.settle();
        let key = self.key(key)?;
        self.assign(object, key.into(), value)
    }

    fn try_set(&mut self, object: Local<'s, v8::Object>, key: &str, value: Local<'s, v8::Value>) -> JsResult<bool> {
        self.settle();
        let key = self.key(key)?;
        self.reflect_set(object, key.into(), value)
    }

    fn get_index(&mut self, object: Local<'s, v8::Object>, index: u32) -> JsResult<Local<'s, v8::Value>> {
        self.settle();
        let value = object.get_index(&self.0, index);
        self.check(value)
    }

    fn set_index(&mut self, object: Local<'s, v8::Object>, index: u32, value: Local<'s, v8::Value>) -> JsResult<()> {
        self.settle();
        let key = v8::Integer::new_from_unsigned(&self.0, index);
        self.assign(object, key.into(), value)
    }

    fn keys(&mut self, object: Local<'s, v8::Object>) -> JsResult<Local<'s, v8::Object>> {
        self.settle();
        let args = v8::GetPropertyNamesArgs {
            key_conversion: v8::KeyConversionMode::ConvertToString,
            ..Default::default()
        };
        let keys = object.get_own_property_names(&self.0, args);
        Ok(self.check(keys)?.into())
    }

    fn symbol_keys(&mut self, object: Local<'s, v8::Object>) -> JsResult<Local<'s, v8::Object>> {
        self.settle();
        let args = v8::GetPropertyNamesArgs {
            property_filter: v8::PropertyFilter::ONLY_ENUMERABLE | v8::PropertyFilter::SKIP_STRINGS,
            ..Default::default()
        };
        let keys = object.get_own_property_names(&self.0, args);
        Ok(self.check(keys)?.into())
    }

    fn entries(
        &mut self,
        object: Local<'s, v8::Object>,
        max: usize,
    ) -> JsResult<Vec<(Local<'s, v8::Value>, Local<'s, v8::Value>)>> {
        self.settle();
        // `as_array` copies the entries out of the table without calling anything: a map's as
        // key, value, key, ..., a set's as its values. The copy is a new packed array, so
        // reading its elements runs no getter either
        let (array, pairs) = if let Ok(map) = Local::<v8::Map>::try_from(object) {
            (map.as_array(&self.0), true)
        } else if let Ok(set) = Local::<v8::Set>::try_from(object) {
            (set.as_array(&self.0), false)
        } else {
            return Ok(Vec::new());
        };
        let step = if pairs { 2 } else { 1 };
        let len = array.length() as usize / step;
        let mut entries = Vec::with_capacity(len.min(max));
        for index in 0..len.min(max) {
            let at = (index * step) as u32;
            let key = array.get_index(&self.0, at);
            let key = self.check(key)?;
            let value = if pairs {
                let value = array.get_index(&self.0, at + 1);
                self.check(value)?
            } else {
                key
            };
            entries.push((key, value));
        }
        Ok(entries)
    }

    fn get_key(&mut self, object: Local<'s, v8::Object>, key: Local<'s, v8::Value>) -> JsResult<Local<'s, v8::Value>> {
        self.settle();
        let key = self.name(key)?;
        let value = object.get(&self.0, key.into());
        self.check(value)
    }

    fn has_own_key(&mut self, object: Local<'s, v8::Object>, key: Local<'s, v8::Value>) -> JsResult<bool> {
        self.settle();
        let key = self.name(key)?;
        let has = object.has_own_property(&self.0, key);
        self.check(has)
    }

    fn own_value(
        &mut self,
        object: Local<'s, v8::Object>,
        key: Local<'s, v8::Value>,
    ) -> JsResult<Option<Local<'s, v8::Value>>> {
        self.settle();
        self.descriptor_field(object, key, "value")
    }

    fn own_accessor(&mut self, object: Local<'s, v8::Object>, key: Local<'s, v8::Value>) -> JsResult<Option<Accessor>> {
        self.settle();
        let key = self.name(key)?;
        let descriptor = object.get_own_property_descriptor(&self.0, key);
        let Ok(descriptor) = Local::<v8::Object>::try_from(self.check(descriptor)?) else {
            return Ok(None);
        };
        // own fields only, as in `descriptor_field`; an accessor's descriptor has both, an
        // absent function as undefined
        let mut has = |field: &str| -> JsResult<bool> {
            let field = self.key(field)?;
            let own = descriptor.has_own_property(&self.0, field.into());
            if !self.check(own)? {
                return Ok(false);
            }
            let value = descriptor.get(&self.0, field.into());
            Ok(!self.check(value)?.is_undefined())
        };
        Ok(match (has("get")?, has("set")?) {
            (true, true) => Some(Accessor::Both),
            (true, false) => Some(Accessor::Getter),
            (false, true) => Some(Accessor::Setter),
            (false, false) => None,
        })
    }

    fn is_own_enumerable(&mut self, object: Local<'s, v8::Object>, key: Local<'s, v8::Value>) -> JsResult<bool> {
        self.settle();
        let enumerable = self.descriptor_field(object, key, "enumerable")?;
        Ok(enumerable.is_some_and(|enumerable| enumerable.is_true()))
    }

    fn has(&mut self, object: Local<'s, v8::Object>, key: &str) -> JsResult<bool> {
        self.settle();
        let key = self.key(key)?;
        let has = object.has(&self.0, key.into());
        self.check(has)
    }

    fn has_own(&mut self, object: Local<'s, v8::Object>, key: &str) -> JsResult<bool> {
        self.settle();
        let key = self.key(key)?;
        let has = object.has_own_property(&self.0, key.into());
        self.check(has)
    }

    fn delete(&mut self, object: Local<'s, v8::Object>, key: &str) -> JsResult<bool> {
        self.settle();
        let key = self.key(key)?;
        let deleted = object.delete(&self.0, key.into());
        self.check(deleted)
    }

    fn define(
        &mut self,
        object: Local<'s, v8::Object>,
        key: &str,
        value: Local<'s, v8::Value>,
        flags: PropertyFlags,
    ) -> JsResult<()> {
        self.settle();
        let name = self.key(key)?;
        let defined = object.define_own_property(&self.0, name.into(), value, attributes(flags));
        if self.check(defined)? {
            Ok(())
        } else {
            // what `Object.defineProperty` throws
            Err(self.throw_error(ErrorKind::TypeError, &format!("Cannot redefine property: {key}")))
        }
    }

    fn set_prototype(
        &mut self,
        object: Local<'s, v8::Object>,
        prototype: Option<Local<'s, v8::Object>>,
    ) -> JsResult<bool> {
        self.settle();
        // `Object::SetPrototype` answers a refusal with nothing, as if it had thrown; the
        // realm's own `Reflect.setPrototypeOf` gives false
        let prototype = match prototype {
            Some(prototype) => prototype.into(),
            None => v8::null(&self.0).into(),
        };
        let reflect_set_prototype_of = Local::new(&self.0, &self.state().reflect_set_prototype_of);
        let receiver = v8::undefined(&self.0).into();
        let done = reflect_set_prototype_of.call(&self.0, receiver, &[object.into(), prototype]);
        let done = self.check(done)?;
        Ok(done.boolean_value(&self.0))
    }

    fn new_function(&mut self, name: &str, length: u32, call: NativeFn<V8>) -> JsResult<Local<'s, v8::Function>> {
        self.settle();
        let name = self.key(name)?;
        let data = native::data(&self.0, call);
        let function = v8::Function::builder(native::native)
            .data(data)
            .length(i32::try_from(length).unwrap_or(i32::MAX))
            .constructor_behavior(v8::ConstructorBehavior::Throw)
            .build(&self.0);
        let function = self.check(function)?;
        function.set_name(name);

        Ok(function)
    }

    fn call(
        &mut self,
        f: Local<'s, v8::Function>,
        this: Local<'s, v8::Value>,
        args: &[Local<'s, v8::Value>],
    ) -> JsResult<Local<'s, v8::Value>> {
        self.settle();
        let result = f.call(&self.0, this, args);
        self.check(result)
    }

    fn construct(
        &mut self,
        f: Local<'s, v8::Function>,
        args: &[Local<'s, v8::Value>],
    ) -> JsResult<Local<'s, v8::Object>> {
        self.settle();
        let result = f.new_instance(&self.0, args);
        self.check(result)
    }

    fn evaluate(&mut self, source: &str, origin: &ScriptOrigin) -> JsResult<Local<'s, v8::Value>> {
        self.settle();
        match origin.kind {
            ScriptKind::Classic => {}
            _ => return Err(self.throw_error(ErrorKind::TypeError, "only classic scripts can be evaluated")),
        }
        let source = self.string(source)?;
        let url = self.string(&origin.url)?;
        let line = i32::try_from(origin.line).unwrap_or(i32::MAX);
        let origin = v8::ScriptOrigin::new(
            &self.0,
            url.into(),
            line,
            0,
            false,
            0,
            None,
            origin.muted_errors,
            false,
            false,
            None,
        );
        let script = v8::Script::compile(&self.0, source, Some(&origin));
        let script = self.check(script)?;
        let result = script.run(&self.0);
        self.check(result)
    }

    fn compile_module(
        &mut self,
        key: &str,
        source: &str,
        origin: &ScriptOrigin,
        resolve: &dyn Fn(&str) -> Option<String>,
    ) -> JsResult<Vec<String>> {
        self.settle();
        let source = self.string(source)?;
        let url = self.string(&origin.url)?;
        let line = i32::try_from(origin.line).unwrap_or(i32::MAX);
        let v8_origin = v8::ScriptOrigin::new(&self.0, url.into(), line, 0, false, 0, None, false, false, true, None);
        let mut source = v8::script_compiler::Source::new(source, Some(&v8_origin));
        let module = v8::script_compiler::compile_module(&self.0, &mut source);
        let module = self.check(module)?;

        let requests = module.get_module_requests();
        let mut imports = std::collections::HashMap::new();
        let mut keys = Vec::new();
        for i in 0..requests.length() {
            let Some(request) = requests
                .get(&self.0, i)
                .and_then(|request| Local::<v8::ModuleRequest>::try_from(request).ok())
            else {
                continue;
            };
            let specifier = request.get_specifier().to_rust_string_lossy(&self.0);
            let Some(target) = resolve(&specifier) else {
                return Err(self.throw_error(
                    ErrorKind::TypeError,
                    &format!("Failed to resolve module specifier \"{specifier}\""),
                ));
            };
            if !keys.contains(&target) {
                keys.push(target.clone());
            }
            imports.insert(specifier, target);
        }
        let entry = ModuleEntry {
            module: v8::Global::new(&self.0, module),
            hash: module.get_identity_hash(),
            url: origin.url.clone(),
            imports,
        };
        self.state().modules.borrow_mut().insert(key.to_owned(), entry);

        Ok(keys)
    }

    fn evaluate_module(&mut self, key: &str) -> JsResult<Local<'s, v8::Promise>> {
        self.settle();
        let module = self.module(key)?;
        // linking again is not allowed once evaluating failed; its error stays the module's
        if module.get_status() == v8::ModuleStatus::Errored {
            let exception = module.get_exception();
            return Err(self.throw(exception));
        }
        let linked = module.instantiate_module(&self.0, resolve_import);
        self.check(linked)?;
        let evaluated = module.evaluate(&self.0);
        let evaluated = self.check(evaluated)?;
        let Ok(promise) = Local::<v8::Promise>::try_from(evaluated) else {
            return Err(self.throw_error(ErrorKind::TypeError, "a module evaluated to no promise"));
        };
        if promise.state() == v8::PromiseState::Rejected {
            // the caller reports it as the script's exception, not as a rejection nobody handled
            promise.mark_as_handled();
            self.state().uncaught.borrow_mut().retain(|pending| match pending {
                Pending::Rejection { promise: kept, .. } => Local::new(&self.0, kept) != promise,
                Pending::Exception { .. } => true,
            });
            let reason = promise.result(&self.0);
            return Err(self.throw(reason));
        }

        Ok(promise)
    }

    fn module_namespace(&mut self, key: &str) -> JsResult<Local<'s, v8::Object>> {
        self.settle();
        let module = self.module(key)?;
        // V8 aborts for the namespace of a module that is not linked
        if matches!(
            module.get_status(),
            v8::ModuleStatus::Uninstantiated | v8::ModuleStatus::Instantiating
        ) {
            return Err(self.throw_error(ErrorKind::TypeError, "the module is not linked"));
        }
        let namespace = module.get_module_namespace();
        match namespace.to_object(&self.0) {
            Some(namespace) => Ok(namespace),
            None => Err(self.throw_error(ErrorKind::TypeError, "the module has no namespace")),
        }
    }

    fn take_imports(&mut self) -> Vec<Import<V8>> {
        let state = self.state();
        let pending = std::mem::take(&mut *state.imports.borrow_mut());
        state.import_units.set(0);
        pending
            .into_iter()
            .map(|import| {
                let resolver = Local::new(&self.0, import.resolver);
                Import {
                    specifier: import.specifier,
                    referrer: import.referrer,
                    resolver: self.root_resolver(resolver),
                }
            })
            .collect()
    }

    fn throw(&mut self, value: Local<'s, v8::Value>) -> Thrown {
        self.0.throw_exception(value);
        Thrown::pending()
    }

    fn throw_error(&mut self, kind: ErrorKind, message: &str) -> Thrown {
        self.settle();
        let message = v8::String::new(&self.0, message).unwrap_or_else(|| v8::String::empty(&self.0));
        let error = match kind {
            ErrorKind::Error => v8::Exception::error(&self.0, message),
            ErrorKind::TypeError => v8::Exception::type_error(&self.0, message),
            ErrorKind::RangeError => v8::Exception::range_error(&self.0, message),
            ErrorKind::ReferenceError => v8::Exception::reference_error(&self.0, message),
            ErrorKind::SyntaxError => v8::Exception::syntax_error(&self.0, message),
            // a kind this engine does not know yet: a plain Error
            _ => v8::Exception::error(&self.0, message),
        };
        self.throw(error)
    }

    fn try_catch<T>(&mut self, f: impl FnOnce(&mut Self) -> JsResult<T>) -> Result<T, Caught<'s, V8>> {
        self.settle();
        let state = self.state();
        let outermost = state.in_callback.get() == 0;
        // each try-catch at the host's level answers for a call that ran past the limit inside
        // it; one inside another (the host catches while its own call is still open) leaves
        // the outer one's. `ended` is not kept: it goes when the termination is taken
        let outer = outermost.then(|| state.ran_out.replace(false));
        let caught = self.catch(f, outermost);
        if let Some(ran_out) = outer {
            state.ran_out.set(state.ran_out.get() || ran_out);
        }

        caught
    }

    fn nested<T>(&mut self, f: impl for<'t> FnOnce(&mut V8Scope<'t>) -> T) -> T {
        v8::scope!(let inner, &mut self.0);
        // SAFETY: a handle scope inside this one, on the same context.
        f(unsafe { V8Scope::from_pin(inner) })
    }

    fn nested_with<T, const N: usize>(
        &mut self,
        values: [Local<'s, v8::Value>; N],
        f: impl for<'t> FnOnce(&mut V8Scope<'t>, [Local<'t, v8::Value>; N]) -> T,
    ) -> T {
        v8::scope!(let inner, &mut self.0);
        // SAFETY: a handle scope inside this one, on the same context.
        // `values` stay in this scope, which outlives `inner`: `Local` is covariant.
        f(unsafe { V8Scope::from_pin(inner) }, values)
    }

    fn nested_escape<const N: usize>(
        &mut self,
        values: [Local<'s, v8::Value>; N],
        f: impl for<'t> FnOnce(&'t mut V8Scope<'t>, [Local<'t, v8::Value>; N]) -> JsResult<Local<'t, v8::Value>>,
    ) -> JsResult<Local<'s, v8::Value>> {
        v8::escapable_handle_scope!(let inner, &mut self.0);
        // Through a pointer, so the value `f` returns does not keep `inner` borrowed for the
        // escape. `child` is not used after `f`.
        let child: *mut v8::PinScope<'_, '_> = &mut **inner;
        // SAFETY: a handle scope inside this one, on the same context (an escapable scope
        // is a handle scope with a slot in its parent).
        let value = f(unsafe { V8Scope::from_pin(&mut *child) }.shorten(), values)?;
        Ok(inner.escape(value))
    }

    fn new_instance<C: Class<V8>>(&mut self, data: C::Data) -> JsResult<Local<'s, v8::Object>> {
        self.settle();
        class::new_instance::<C>(self, data)
    }

    fn unwrap<C: Class<V8>>(&mut self, object: Local<'s, v8::Object>) -> Option<&'s C::Data> {
        class::unwrap::<C>(self, object)
    }

    fn constructor<C: Class<V8>>(&mut self) -> JsResult<Local<'s, v8::Function>> {
        self.settle();
        class::constructor::<C>(self)
    }

    fn new_namespace<N: Namespace<V8>>(&mut self, data: N::Data) -> JsResult<Local<'s, v8::Object>> {
        self.settle();
        class::new_namespace::<N>(self, data)
    }

    fn namespace<N: Namespace<V8>>(&mut self) -> Option<&'s N::Data> {
        class::namespace::<N>(self)
    }

    fn store(&mut self, slot: Pin<&Traced<V8>>, value: Option<Local<'s, v8::Value>>) {
        if !slot.is_marked() {
            return;
        }
        let realm = self.state().id;
        slot.slot().set(&self.0, realm, value);
    }

    fn load(&mut self, slot: Pin<&Traced<V8>>) -> Option<Local<'s, v8::Value>> {
        let realm = self.state().id;
        slot.slot().get(&self.0, realm)
    }

    fn root(&mut self, value: Local<'s, v8::Value>) -> Root<V8> {
        Root::from_slot(V8RootSlot {
            realm: self.state().id,
            value: v8::Global::new(&self.0, value),
        })
    }

    fn rooted(&mut self, root: &Root<V8>) -> Option<Local<'s, v8::Value>> {
        let slot = root.slot();
        (slot.realm == self.state().id).then(|| Local::new(&self.0, &slot.value))
    }

    fn root_resolver(&mut self, resolver: Local<'s, v8::PromiseResolver>) -> ResolverRoot<V8> {
        let root = self.root(resolver.into());
        // SAFETY: the root holds a resolver
        unsafe { ResolverRoot::from_root(root) }
    }

    fn rooted_resolver(&mut self, root: &ResolverRoot<V8>) -> Option<Local<'s, v8::PromiseResolver>> {
        let value = self.rooted(root.root())?;
        // SAFETY: only `root_resolver` makes a `ResolverRoot`, from a resolver
        Some(unsafe { Local::cast_unchecked(value) })
    }

    fn weak(&mut self, value: Local<'s, v8::Value>, collected: Box<dyn FnOnce()>) -> Weak<V8> {
        // V8 runs the finalizer in its second pass, after the marking, on this thread: in the
        // collection when it was forced, otherwise as a task, which `enter` runs when it ends
        let value = v8::Weak::with_finalizer(&mut self.0, value, Box::new(move |_| collected()));
        Weak::from_slot(V8WeakSlot {
            realm: self.state().id,
            value,
        })
    }

    fn weak_value(&mut self, weak: &Weak<V8>) -> Option<Local<'s, v8::Value>> {
        let slot = weak.slot();
        if slot.realm != self.state().id {
            return None;
        }
        slot.value.to_local(&self.0)
    }

    fn enqueue_job(&mut self, f: Local<'s, v8::Function>) {
        self.settle();
        self.0.enqueue_microtask(f);
    }

    fn run_jobs(&mut self) -> Result<(), Ended> {
        self.settle();
        let terminated = {
            v8::tc_scope!(let tc, &mut self.0);
            // the context's own queue, not the isolate's (`Realm::drop_jobs`)
            let context = tc.get_current_context();
            let Some(jobs) = context.get_microtask_queue() else {
                // only a detached global has none, and no context of a realm is detached
                broken("a realm's context without a microtask queue");
            };
            jobs.perform_checkpoint(tc);
            tc.has_terminated()
        };
        if terminated {
            Err(self.take_termination())
        } else if self.take_hit_past_limit() {
            Err(Ended::OutOfMemory)
        } else {
            Ok(())
        }
    }

    fn take_uncaught(&mut self) -> Vec<Uncaught<'s, V8>> {
        let state = self.state();
        state.uncaught_units.set(0);
        let pending = std::mem::take(&mut *state.uncaught.borrow_mut());
        pending
            .into_iter()
            .map(|pending| match pending {
                Pending::Exception {
                    value,
                    message,
                    position,
                } => Uncaught::Exception {
                    value: Local::new(&self.0, value),
                    message,
                    position,
                },
                Pending::Rejection { promise, reason, muted } => Uncaught::Rejection {
                    promise: Local::new(&self.0, promise),
                    reason: Local::new(&self.0, reason),
                    muted,
                },
            })
            .collect()
    }

    fn new_promise(&mut self) -> JsResult<Local<'s, v8::PromiseResolver>> {
        self.settle();
        let resolver = v8::PromiseResolver::new(&self.0);
        self.check(resolver)
    }

    fn promise(&mut self, resolver: Local<'s, v8::PromiseResolver>) -> Local<'s, v8::Promise> {
        resolver.get_promise(&self.0)
    }

    fn resolve(&mut self, resolver: Local<'s, v8::PromiseResolver>, value: Local<'s, v8::Value>) -> JsResult<()> {
        self.settle();
        let done = resolver.resolve(&self.0, value);
        self.check(done).map(|_| ())
    }

    fn reject(&mut self, resolver: Local<'s, v8::PromiseResolver>, reason: Local<'s, v8::Value>) -> JsResult<()> {
        self.settle();
        let done = resolver.reject(&self.0, reason);
        self.check(done).map(|_| ())
    }
}

/// The module an import of a module being linked names: the one the host resolved its
/// specifier to when it compiled the importing module (`Scope::compile_module`). Runs no JS.
fn resolve_import<'s>(
    context: Local<'s, v8::Context>,
    specifier: Local<'s, v8::String>,
    _attributes: Local<'s, v8::FixedArray>,
    referrer: Local<'s, v8::Module>,
) -> Option<Local<'s, v8::Module>> {
    v8::callback_scope!(unsafe scope, context);
    let state = RealmState::of(scope);
    let specifier = specifier.to_rust_string_lossy(scope);
    let module = {
        let modules = state.modules.borrow();
        RealmState::module_entry(&modules, scope, referrer)
            .and_then(|entry| entry.imports.get(&specifier))
            .and_then(|key| modules.get(key))
            .map(|entry| Local::new(scope, &entry.module))
    };
    if module.is_none() {
        // V8 wants an exception for a module it does not get
        let message = format!("Cannot find module \"{specifier}\"");
        if let Some(message) = v8::String::new(scope, &message) {
            let error = v8::Exception::type_error(scope, message);
            scope.throw_exception(error);
        }
    }
    module
}

/// The message and position of what `tc` caught. Runs no JS: V8 made the message when the
/// exception was thrown.
fn caught(tc: &v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>) -> (String, Position) {
    match tc.message() {
        Some(message) => message_text(tc, message),
        None => ("Uncaught exception".to_owned(), Position::default()),
    }
}

/// The text of `message` and where it was thrown. Runs no JS.
pub(crate) fn message_text(scope: &v8::PinScope<'_, '_>, message: Local<'_, v8::Message>) -> (String, Position) {
    let text = message.get(scope).to_rust_string_lossy(scope);
    let url = message
        .get_script_resource_name(scope)
        .filter(|name| name.is_string())
        .map(|name| name.to_rust_string_lossy(scope));
    // an exception thrown outside any script has no line
    let line = message
        .get_line_number(scope)
        .and_then(|line| u32::try_from(line).ok())
        .filter(|&line| line > 0);
    // V8 counts columns from 0
    let column = line
        .and(u32::try_from(message.get_start_column()).ok())
        .map(|column| column.saturating_add(1));

    (
        text,
        Position {
            url,
            line,
            column,
            muted: message.is_opaque(),
        },
    )
}

pub(crate) fn attributes(flags: PropertyFlags) -> v8::PropertyAttribute {
    let mut attributes = v8::PropertyAttribute::NONE;
    if !flags.writable {
        attributes = attributes | v8::PropertyAttribute::READ_ONLY;
    }
    if !flags.enumerable {
        attributes = attributes | v8::PropertyAttribute::DONT_ENUM;
    }
    if !flags.configurable {
        attributes = attributes | v8::PropertyAttribute::DONT_DELETE;
    }
    attributes
}

/// Whether `source`, a function's source text, is a class: Node's test in `util.inspect`. It
/// starts with the word `class` and its head (up to the first `{`) has no `(`, or has one only
/// in a comment, as in `class /* (x) */ K {}`. Node takes any start `class` for the word, so an
/// arrow function `classy => {}` passes its test; here the keyword has to be followed by what
/// can follow it in a class: white space, a comment or the body.
fn is_class_source(source: &str) -> bool {
    let Some(body) = source.strip_prefix("class").and_then(|rest| rest.strip_suffix('}')) else {
        return false;
    };
    if !body.starts_with(|c: char| is_js_whitespace(c) || c == '{' || c == '/') {
        return false;
    }
    let Some(brace) = body.find('{') else {
        return false;
    };
    if !body[..brace].contains('(') {
        return true;
    }
    let body = without_comments(body);
    body.starts_with(is_js_whitespace) && body.find('{').is_some_and(|brace| !body[..brace].contains('('))
}

/// White space or a line end in JS: U+FEFF is one there but not in Rust.
fn is_js_whitespace(c: char) -> bool {
    c.is_whitespace() || c == '\u{feff}'
}

/// `text` without its `// ...` line and `/* ... */` block comments. Strings are not looked at,
/// as in Node's test.
fn without_comments(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("//").into_iter().chain(rest.find("/*")).min() {
        out.push_str(&rest[..start]);
        let end = if rest[start..].starts_with("//") {
            rest[start..].find('\n').map(|end| start + end + 1)
        } else {
            rest[start + 2..].find("*/").map(|end| start + 2 + end + 2)
        };
        match end {
            Some(end) => rest = &rest[end..],
            None => {
                // an unclosed comment is kept, as Node's regular expression does not match it
                out.push_str(&rest[start..]);
                return out;
            }
        }
    }
    out.push_str(rest);
    out
}
