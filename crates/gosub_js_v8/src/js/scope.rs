//! `Scope` on V8: a pinned handle scope with the realm's context entered.

use std::pin::Pin;
use std::rc::Rc;

use gosub_js::{
    Caught, Class, DomString, Ended, ErrorKind, JsResult, Namespace, NativeFn, ObjectClass, Position, PropertyFlags,
    ResolverRoot, Root, Scope as _, ScriptKind, ScriptOrigin, Thrown, Traced, ValueKind,
};
use v8::Local;

use crate::js::gc::V8RootSlot;
use crate::js::realm::{broken, RealmState};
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
    pub(crate) fn in_native<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> T {
        let state = self.state();
        state.in_callback.set(state.in_callback.get() + 1);
        // a panic does not unwind past V8's callback, it aborts
        let result = f(self);
        state.in_callback.set(state.in_callback.get() - 1);

        result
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
            let by_heap = state.heap.as_ref().is_some_and(|heap| heap.was_hit());
            return if by_heap { Ended::OutOfMemory } else { Ended::Requested };
        }
        self.0.cancel_terminate_execution();

        if state.heap.as_ref().is_some_and(|heap| heap.restore(&mut self.0)) {
            Ended::OutOfMemory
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

    /// `None` from V8 means an exception is pending.
    pub(crate) fn check<T>(&mut self, value: Option<T>) -> JsResult<T> {
        if value.is_none() && !self.0.is_execution_terminating() {
            // a call with no try-catch around it, which V8 left with the termination that
            // ended it dropped: a heap limit hit on the way says nothing about the next one
            let state = self.state();
            if state.in_callback.get() == 0 {
                if let Some(heap) = &state.heap {
                    heap.forget_hit();
                }
            }
        }
        value.ok_or_else(Thrown::pending)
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

    /// `Reflect.set(object, key, value)`, which says when the assignment failed.
    /// `Object::Set` succeeds where sloppy-mode code would, which is not what `set` promises.
    fn assign(
        &mut self,
        object: Local<'s, v8::Object>,
        key: Local<'s, v8::Value>,
        value: Local<'s, v8::Value>,
    ) -> JsResult<()> {
        let reflect_set = Local::new(&self.0, &self.state().reflect_set);
        let receiver = v8::undefined(&self.0).into();
        let done = self.check(reflect_set.call(&self.0, receiver, &[object.into(), key, value]))?;
        if done.boolean_value(&self.0) {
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
        v8::Number::new(&self.0, value).into()
    }

    fn string(&mut self, value: &str) -> JsResult<Local<'s, v8::String>> {
        match v8::String::new(&self.0, value) {
            Some(string) => Ok(string),
            None => Err(self.throw_error(ErrorKind::RangeError, "string too long")),
        }
    }

    fn dom_string(&mut self, value: &DomString) -> JsResult<Local<'s, v8::String>> {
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

    fn to_boolean(&mut self, value: Local<'s, v8::Value>) -> bool {
        value.boolean_value(&self.0)
    }

    fn to_number(&mut self, value: Local<'s, v8::Value>) -> JsResult<f64> {
        let number = value.number_value(&self.0);
        self.check(number)
    }

    fn to_string(&mut self, value: Local<'s, v8::Value>) -> JsResult<String> {
        let string = value.to_string(&self.0);
        let string = self.check(string)?;
        Ok(string.to_rust_string_lossy(&self.0))
    }

    fn to_dom_string(&mut self, value: Local<'s, v8::Value>) -> JsResult<DomString> {
        let string = value.to_string(&self.0);
        let string = self.check(string)?;
        Ok(dom_text(&self.0, string))
    }

    fn string_text(&mut self, value: Local<'s, v8::String>) -> String {
        value.to_rust_string_lossy(&self.0)
    }

    fn strict_equals(&mut self, a: Local<'s, v8::Value>, b: Local<'s, v8::Value>) -> bool {
        a.strict_equals(b)
    }

    fn global(&mut self) -> Local<'s, v8::Object> {
        let context = self.0.get_current_context();
        context.global(&self.0)
    }

    fn new_object(&mut self) -> JsResult<Local<'s, v8::Object>> {
        Ok(v8::Object::new(&self.0))
    }

    fn new_array(&mut self, values: &[Local<'s, v8::Value>]) -> JsResult<Local<'s, v8::Object>> {
        Ok(v8::Array::new_with_elements(&self.0, values).into())
    }

    fn get(&mut self, object: Local<'s, v8::Object>, key: &str) -> JsResult<Local<'s, v8::Value>> {
        let key = self.key(key)?;
        let value = object.get(&self.0, key.into());
        self.check(value)
    }

    fn set(&mut self, object: Local<'s, v8::Object>, key: &str, value: Local<'s, v8::Value>) -> JsResult<()> {
        let key = self.key(key)?;
        self.assign(object, key.into(), value)
    }

    fn get_index(&mut self, object: Local<'s, v8::Object>, index: u32) -> JsResult<Local<'s, v8::Value>> {
        let value = object.get_index(&self.0, index);
        self.check(value)
    }

    fn set_index(&mut self, object: Local<'s, v8::Object>, index: u32, value: Local<'s, v8::Value>) -> JsResult<()> {
        let key = v8::Integer::new_from_unsigned(&self.0, index);
        self.assign(object, key.into(), value)
    }

    fn keys(&mut self, object: Local<'s, v8::Object>) -> JsResult<Local<'s, v8::Object>> {
        let args = v8::GetPropertyNamesArgs {
            key_conversion: v8::KeyConversionMode::ConvertToString,
            ..Default::default()
        };
        let keys = object.get_own_property_names(&self.0, args);
        Ok(self.check(keys)?.into())
    }

    fn has(&mut self, object: Local<'s, v8::Object>, key: &str) -> JsResult<bool> {
        let key = self.key(key)?;
        let has = object.has(&self.0, key.into());
        self.check(has)
    }

    fn has_own(&mut self, object: Local<'s, v8::Object>, key: &str) -> JsResult<bool> {
        let key = self.key(key)?;
        let has = object.has_own_property(&self.0, key.into());
        self.check(has)
    }

    fn delete(&mut self, object: Local<'s, v8::Object>, key: &str) -> JsResult<bool> {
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
        let name = self.key(key)?;
        let defined = object.define_own_property(&self.0, name.into(), value, attributes(flags));
        if self.check(defined)? {
            Ok(())
        } else {
            // what `Object.defineProperty` throws
            Err(self.throw_error(ErrorKind::TypeError, &format!("Cannot redefine property: {key}")))
        }
    }

    fn new_function(&mut self, name: &str, length: u32, call: NativeFn<V8>) -> JsResult<Local<'s, v8::Function>> {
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
        let result = f.call(&self.0, this, args);
        self.check(result)
    }

    fn construct(
        &mut self,
        f: Local<'s, v8::Function>,
        args: &[Local<'s, v8::Value>],
    ) -> JsResult<Local<'s, v8::Object>> {
        let result = f.new_instance(&self.0, args);
        self.check(result)
    }

    fn evaluate(&mut self, source: &str, origin: &ScriptOrigin) -> JsResult<Local<'s, v8::Value>> {
        match origin.kind {
            ScriptKind::Classic => {}
            _ => return Err(self.throw_error(ErrorKind::TypeError, "only classic scripts can be evaluated")),
        }
        let source = self.string(source)?;
        let url = self.string(&origin.url)?;
        let line = i32::try_from(origin.line).unwrap_or(i32::MAX);
        let origin = v8::ScriptOrigin::new(&self.0, url.into(), line, 0, false, 0, None, false, false, false, None);
        let script = v8::Script::compile(&self.0, source, Some(&origin));
        let script = self.check(script)?;
        let result = script.run(&self.0);
        self.check(result)
    }

    fn throw(&mut self, value: Local<'s, v8::Value>) -> Thrown {
        self.0.throw_exception(value);
        Thrown::pending()
    }

    fn throw_error(&mut self, kind: ErrorKind, message: &str) -> Thrown {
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
        let (result, terminated, exception) = {
            v8::tc_scope!(let tc, &mut self.0);
            // The try-catch derefs to this very scope (a TryCatch is no handle scope in V8,
            // and handles made inside land in this one), so the cast changes no lifetime.
            let inner: &mut v8::PinScope<'s, 's> = tc;
            // SAFETY: the scope `self` wraps, as said above.
            let result = f(unsafe { V8Scope::from_pin(inner) });

            match result {
                Ok(value) => (Some(value), false, None),
                Err(_) if tc.has_terminated() => (None, true, None),
                Err(_) => (None, false, tc.exception().map(|value| (value, caught(&*tc)))),
            }
        };

        if terminated {
            return Err(Caught::Terminated(self.take_termination()));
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
        class::new_instance::<C>(self, data)
    }

    fn unwrap<C: Class<V8>>(&mut self, object: Local<'s, v8::Object>) -> Option<&'s C::Data> {
        class::unwrap::<C>(self, object)
    }

    fn constructor<C: Class<V8>>(&mut self) -> JsResult<Local<'s, v8::Function>> {
        class::constructor::<C>(self)
    }

    fn new_namespace<N: Namespace<V8>>(&mut self, data: N::Data) -> JsResult<Local<'s, v8::Object>> {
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

    fn enqueue_job(&mut self, f: Local<'s, v8::Function>) {
        self.0.enqueue_microtask(f);
    }

    fn run_jobs(&mut self) -> Result<(), Ended> {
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
        } else {
            Ok(())
        }
    }

    fn new_promise(&mut self) -> JsResult<Local<'s, v8::PromiseResolver>> {
        let resolver = v8::PromiseResolver::new(&self.0);
        self.check(resolver)
    }

    fn promise(&mut self, resolver: Local<'s, v8::PromiseResolver>) -> Local<'s, v8::Promise> {
        resolver.get_promise(&self.0)
    }

    fn resolve(&mut self, resolver: Local<'s, v8::PromiseResolver>, value: Local<'s, v8::Value>) -> JsResult<()> {
        let done = resolver.resolve(&self.0, value);
        self.check(done).map(|_| ())
    }

    fn reject(&mut self, resolver: Local<'s, v8::PromiseResolver>, reason: Local<'s, v8::Value>) -> JsResult<()> {
        let done = resolver.reject(&self.0, reason);
        self.check(done).map(|_| ())
    }
}

/// The message and position of what `tc` caught. Runs no JS: V8 made the message when the
/// exception was thrown.
fn caught(tc: &v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>) -> (String, Position) {
    let Some(message) = tc.message() else {
        return ("Uncaught exception".to_owned(), Position::default());
    };
    let text = message.get(tc).to_rust_string_lossy(tc);
    let url = message
        .get_script_resource_name(tc)
        .filter(|name| name.is_string())
        .map(|name| name.to_rust_string_lossy(tc));
    // an exception thrown outside any script has no line
    let line = message
        .get_line_number(tc)
        .and_then(|line| u32::try_from(line).ok())
        .filter(|&line| line > 0);
    // V8 counts columns from 0
    let column = line
        .and(u32::try_from(message.get_start_column()).ok())
        .map(|column| column.saturating_add(1));

    (text, Position { url, line, column })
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
