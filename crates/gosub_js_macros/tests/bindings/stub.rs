//! A runtime without an engine, for calling generated natives: values are an enum, objects
//! a list, and an instance's data is leaked so `unwrap` can hand out a reference. Only what
//! the tests call does something; scripts, jobs and promises fail or do nothing.

use std::any::{Any, TypeId};
use std::cell::Cell;
use std::collections::HashMap;
use std::pin::Pin;

use gosub_js::{
    class_info, Accessor, Args, Caught, Class, ClassInfo, DomString, Ended, ErrorKind, InitError, JsResult, Namespace,
    NativeFn, ObjectClass, Position, ProcessOptions, PropertyFlags, RawArgs, Realm, RealmOptions, ResolverRoot, Root,
    Runtime, Scope, ScriptOrigin, Terminator, Thrown, Trace, Traced, Tracer, ValueKind, Weak, WellKnownSymbol,
};

pub struct Stub;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Val {
    Undefined,
    Null,
    Bool(bool),
    Num(f64),
    Str(usize),
    Obj(usize),
}

#[derive(Default)]
struct Object {
    class: Option<fn() -> ClassInfo<Stub>>,
    data: Option<&'static dyn Any>,
    function: Option<NativeFn<Stub>>,
    /// Its ToString throws, as for `{ toString() { throw ... } }`.
    unstringable: bool,
}

pub struct StubScope {
    strings: Vec<String>,
    objects: Vec<Object>,
    /// The data of each namespace made with `new_namespace`, leaked as an instance's is.
    namespaces: HashMap<TypeId, &'static dyn Any>,
    /// The kind and message of the last exception thrown with `throw_error`.
    pub error: Option<(ErrorKind, String)>,
}

impl Default for StubScope {
    fn default() -> Self {
        Self {
            strings: Vec::new(),
            // the global is `Obj(0)`, so no object made later is taken for it
            objects: vec![Object::default()],
            namespaces: HashMap::new(),
            error: None,
        }
    }
}

pub struct StubArgs {
    this: Val,
    args: Vec<Val>,
    new_target: Option<Val>,
}

impl RawArgs<'_, Stub> for StubArgs {
    fn this(&self) -> Val {
        self.this
    }

    fn count(&self) -> usize {
        self.args.len()
    }

    fn get(&self, index: usize) -> Val {
        self.args.get(index).copied().unwrap_or(Val::Undefined)
    }

    fn new_target(&self) -> Option<Val> {
        self.new_target
    }
}

pub struct StubRealm {
    scope: StubScope,
}

#[derive(Clone)]
pub struct StubTerminator;

impl Terminator for StubTerminator {
    fn terminate(&self) -> bool {
        false
    }
}

pub struct StubTracer;

/// The stub has no collector: the tracer only marks, in `new_instance` and `new_namespace`.
impl Tracer<Stub> for StubTracer {
    fn trace(&mut self, slot: &Traced<Stub>) {
        // SAFETY: only `instance` and `new_namespace` trace, the data they leak for the rest of
        // the process
        unsafe { slot.mark() };
    }
}

impl Runtime for Stub {
    type Value<'s> = Val;
    type Object<'s> = Val;
    type Function<'s> = Val;
    type String<'s> = Val;
    type Promise<'s> = Val;
    type Resolver<'s> = Val;
    type Args<'s> = StubArgs;
    type Scope<'s> = StubScope;
    type Realm = StubRealm;
    type Terminator = StubTerminator;
    type Slot = Cell<Option<Val>>;
    type RootSlot = Val;
    /// Nothing is ever collected here, so a weak value holds on.
    type WeakSlot = Val;
    type Tracer<'t> = StubTracer;

    fn init(_options: &ProcessOptions) -> bool {
        true
    }

    fn process_options() -> Option<ProcessOptions> {
        None
    }
}

impl Realm<Stub> for StubRealm {
    fn new(_options: &RealmOptions) -> Result<Self, InitError> {
        Ok(Self {
            scope: StubScope::default(),
        })
    }

    fn enter<T>(&mut self, f: impl for<'s> FnOnce(&mut <Stub as Runtime>::Scope<'s>) -> T) -> T {
        f(&mut self.scope)
    }

    fn terminator(&self) -> StubTerminator {
        StubTerminator
    }

    fn forget_termination(&mut self) {}

    fn drop_jobs(&mut self) {}
}

impl StubScope {
    pub fn new() -> Self {
        Self::default()
    }

    fn push(&mut self, object: Object) -> Val {
        self.objects.push(object);
        Val::Obj(self.objects.len() - 1)
    }

    pub fn str(&mut self, text: &str) -> Val {
        self.strings.push(text.to_string());
        Val::Str(self.strings.len() - 1)
    }

    pub fn text(&self, value: Val) -> Option<&str> {
        match value {
            Val::Str(i) => self.strings.get(i).map(String::as_str),
            _ => None,
        }
    }

    /// Calls `call` as JS would: on `this`, with `args`, `new_target` set for a construct
    /// call. The exception, if it threw, is in `self.error`.
    pub fn call_native(&mut self, call: NativeFn<Stub>, this: Val, args: &[Val], construct: bool) -> JsResult<Val> {
        self.error = None;
        let raw = StubArgs {
            this,
            args: args.to_vec(),
            new_target: construct.then_some(Val::Undefined),
        };
        call(self, &Args::new(raw))
    }

    /// What `call_native` returned, as text; what it threw, if it threw.
    pub fn call_text(&mut self, call: NativeFn<Stub>, this: Val, args: &[Val], construct: bool) -> String {
        match self.call_native(call, this, args, construct) {
            Ok(value) => self.text(value).unwrap_or("<not a string>").to_string(),
            Err(_) => format!("threw {:?}", self.error),
        }
    }

    /// A function object.
    pub fn function(&mut self, call: NativeFn<Stub>) -> Val {
        self.push(Object {
            function: Some(call),
            ..Object::default()
        })
    }

    /// An object whose ToString throws.
    pub fn unstringable(&mut self) -> Val {
        self.push(Object {
            unstringable: true,
            ..Object::default()
        })
    }

    /// An instance of `C`, as `new_instance` makes it.
    pub fn instance<C: Class<Stub>>(&mut self, data: C::Data) -> Val {
        data.trace(&mut StubTracer);
        let data: &'static C::Data = Box::leak(Box::new(data));
        self.push(Object {
            class: Some(class_info::<Stub, C>),
            data: Some(data),
            ..Object::default()
        })
    }

    pub fn error_message(&self) -> Option<&str> {
        self.error.as_ref().map(|(_, message)| message.as_str())
    }
}

impl<'s> Scope<'s, Stub> for StubScope {
    fn undefined(&mut self) -> Val {
        Val::Undefined
    }

    fn null(&mut self) -> Val {
        Val::Null
    }

    fn boolean(&mut self, value: bool) -> Val {
        Val::Bool(value)
    }

    fn number(&mut self, value: f64) -> Val {
        Val::Num(value)
    }

    fn string(&mut self, value: &str) -> JsResult<Val> {
        Ok(self.str(value))
    }

    // stub strings are Rust text: a lone surrogate becomes U+FFFD here
    fn dom_string(&mut self, value: &DomString) -> JsResult<Val> {
        Ok(self.str(&value.to_string_lossy()))
    }

    fn kind(&mut self, value: Val) -> ValueKind {
        match value {
            Val::Undefined => ValueKind::Undefined,
            Val::Null => ValueKind::Null,
            Val::Bool(_) => ValueKind::Boolean,
            Val::Num(_) => ValueKind::Number,
            Val::Str(_) => ValueKind::String,
            Val::Obj(i) => match self.objects.get(i) {
                Some(Object { function: Some(_), .. }) => ValueKind::Function,
                _ => ValueKind::Object,
            },
        }
    }

    fn number_value(&mut self, value: Val) -> Option<f64> {
        match value {
            Val::Num(n) => Some(n),
            _ => None,
        }
    }

    fn boolean_value(&mut self, value: Val) -> Option<bool> {
        match value {
            Val::Bool(b) => Some(b),
            _ => None,
        }
    }

    // a stub value is never a symbol
    fn symbol_description(&mut self, _value: Val) -> Option<Val> {
        None
    }

    fn as_object(&mut self, value: Val) -> Option<Val> {
        matches!(value, Val::Obj(_)).then_some(value)
    }

    fn as_function(&mut self, value: Val) -> Option<Val> {
        (self.kind(value) == ValueKind::Function).then_some(value)
    }

    fn as_string(&mut self, value: Val) -> Option<Val> {
        matches!(value, Val::Str(_)).then_some(value)
    }

    fn class(&mut self, _object: Val) -> ObjectClass {
        ObjectClass::Ordinary
    }

    fn proxy_target(&mut self, _object: Val) -> Option<Val> {
        None
    }

    fn boxed_primitive(&mut self, _object: Val) -> JsResult<Option<Val>> {
        Ok(None)
    }

    fn prototype(&mut self, object: Val) -> Option<Val> {
        // every object inherits from the global, which has no prototype
        (object != self.global()).then(|| self.global())
    }

    fn is_class_constructor(&mut self, _function: Val) -> bool {
        false
    }

    fn to_boolean(&mut self, value: Val) -> bool {
        match value {
            Val::Undefined | Val::Null => false,
            Val::Bool(b) => b,
            Val::Num(n) => n != 0.0 && !n.is_nan(),
            Val::Str(i) => self.strings.get(i).is_some_and(|s| !s.is_empty()),
            Val::Obj(_) => true,
        }
    }

    fn to_number(&mut self, value: Val) -> JsResult<f64> {
        Ok(match value {
            Val::Undefined | Val::Obj(_) => f64::NAN,
            Val::Null => 0.0,
            Val::Bool(b) => f64::from(u8::from(b)),
            Val::Num(n) => n,
            Val::Str(i) => self
                .strings
                .get(i)
                .and_then(|s| s.trim().parse().ok())
                .unwrap_or(f64::NAN),
        })
    }

    fn to_string(&mut self, value: Val) -> JsResult<String> {
        if let Val::Obj(i) = value {
            if self.objects.get(i).is_some_and(|o| o.unstringable) {
                return Err(self.throw_error(ErrorKind::Error, "toString threw"));
            }
        }
        Ok(match value {
            Val::Undefined => "undefined".to_string(),
            Val::Null => "null".to_string(),
            Val::Bool(b) => b.to_string(),
            Val::Num(n) => n.to_string(),
            Val::Str(i) => self.strings.get(i).cloned().unwrap_or_default(),
            Val::Obj(_) => "[object Object]".to_string(),
        })
    }

    fn thrown_text(&mut self, _: Val) -> String {
        String::new()
    }

    fn to_dom_string(&mut self, value: Val) -> JsResult<DomString> {
        self.to_string(value).map(DomString::from)
    }

    fn string_text(&mut self, value: Val) -> String {
        self.text(value).unwrap_or_default().to_string()
    }

    fn strict_equals(&mut self, a: Val, b: Val) -> bool {
        match (a, b) {
            (Val::Str(x), Val::Str(y)) => self.strings.get(x) == self.strings.get(y),
            _ => a == b,
        }
    }

    fn global(&mut self) -> Val {
        Val::Obj(0)
    }

    fn symbol(&mut self, _symbol: WellKnownSymbol) -> Val {
        Val::Undefined
    }

    fn new_object(&mut self) -> JsResult<Val> {
        Ok(self.push(Object::default()))
    }

    fn new_array(&mut self, _values: &[Val]) -> JsResult<Val> {
        self.new_object()
    }

    fn get(&mut self, _object: Val, _key: &str) -> JsResult<Val> {
        Ok(Val::Undefined)
    }

    fn set(&mut self, _object: Val, _key: &str, _value: Val) -> JsResult<()> {
        Ok(())
    }

    fn try_set(&mut self, _object: Val, _key: &str, _value: Val) -> JsResult<bool> {
        Ok(true)
    }

    fn get_index(&mut self, _object: Val, _index: u32) -> JsResult<Val> {
        Ok(Val::Undefined)
    }

    fn set_index(&mut self, _object: Val, _index: u32, _value: Val) -> JsResult<()> {
        Ok(())
    }

    fn keys(&mut self, _object: Val) -> JsResult<Val> {
        self.new_array(&[])
    }

    fn symbol_keys(&mut self, _object: Val) -> JsResult<Val> {
        self.new_array(&[])
    }

    fn entries(&mut self, _object: Val, _max: usize) -> JsResult<Vec<(Val, Val)>> {
        // no object here is a map or set
        Ok(Vec::new())
    }

    fn get_key(&mut self, _object: Val, _key: Val) -> JsResult<Val> {
        Ok(Val::Undefined)
    }

    fn has_own_key(&mut self, _object: Val, _key: Val) -> JsResult<bool> {
        Ok(false)
    }

    fn own_value(&mut self, _object: Val, _key: Val) -> JsResult<Option<Val>> {
        Ok(None)
    }

    fn own_accessor(&mut self, _object: Val, _key: Val) -> JsResult<Option<Accessor>> {
        Ok(None)
    }

    fn is_own_enumerable(&mut self, _object: Val, _key: Val) -> JsResult<bool> {
        Ok(false)
    }

    fn has(&mut self, _object: Val, _key: &str) -> JsResult<bool> {
        Ok(false)
    }

    fn has_own(&mut self, _object: Val, _key: &str) -> JsResult<bool> {
        Ok(false)
    }

    fn delete(&mut self, _object: Val, _key: &str) -> JsResult<bool> {
        Ok(true)
    }

    fn define(&mut self, _object: Val, _key: &str, _value: Val, _flags: PropertyFlags) -> JsResult<()> {
        Ok(())
    }

    fn set_prototype(&mut self, _object: Val, _prototype: Option<Val>) -> JsResult<bool> {
        Ok(true)
    }

    fn new_function(&mut self, _name: &str, _length: u32, call: NativeFn<Stub>) -> JsResult<Val> {
        Ok(self.push(Object {
            function: Some(call),
            ..Object::default()
        }))
    }

    fn call(&mut self, f: Val, this: Val, args: &[Val]) -> JsResult<Val> {
        let call = match f {
            Val::Obj(i) => self.objects.get(i).and_then(|o| o.function),
            _ => None,
        };
        match call {
            Some(call) => self.call_native(call, this, args, false),
            None => Err(self.throw_error(ErrorKind::TypeError, "not a function")),
        }
    }

    fn construct(&mut self, _f: Val, _args: &[Val]) -> JsResult<Val> {
        Err(self.throw_error(ErrorKind::TypeError, "not a constructor"))
    }

    fn evaluate(&mut self, _source: &str, _origin: &ScriptOrigin) -> JsResult<Val> {
        Err(self.throw_error(ErrorKind::Error, "the stub runs no scripts"))
    }

    fn throw(&mut self, _value: Val) -> Thrown {
        self.error = Some((ErrorKind::Error, "thrown".to_string()));
        Thrown::pending()
    }

    fn throw_error(&mut self, kind: ErrorKind, message: &str) -> Thrown {
        self.error = Some((kind, message.to_string()));
        Thrown::pending()
    }

    fn try_catch<T>(&mut self, f: impl FnOnce(&mut Self) -> JsResult<T>) -> Result<T, Caught<'s, Stub>> {
        f(self).map_err(|_| {
            let message = self.error.take().map(|(_, message)| message).unwrap_or_default();
            Caught::Exception {
                value: Val::Undefined,
                message,
                position: Position::default(),
            }
        })
    }

    fn nested<T>(&mut self, f: impl for<'t> FnOnce(&mut <Stub as Runtime>::Scope<'t>) -> T) -> T {
        f(self)
    }

    fn nested_with<T, const N: usize>(
        &mut self,
        values: [Val; N],
        f: impl for<'t> FnOnce(&mut <Stub as Runtime>::Scope<'t>, [Val; N]) -> T,
    ) -> T {
        f(self, values)
    }

    fn nested_escape<const N: usize>(
        &mut self,
        values: [Val; N],
        f: impl for<'t> FnOnce(&'t mut <Stub as Runtime>::Scope<'t>, [Val; N]) -> JsResult<Val>,
    ) -> JsResult<Val> {
        f(self, values)
    }

    fn new_instance<C: Class<Stub>>(&mut self, data: C::Data) -> JsResult<Val> {
        Ok(self.instance::<C>(data))
    }

    fn unwrap<C: Class<Stub>>(&mut self, object: Val) -> Option<&'s C::Data> {
        let Val::Obj(i) = object else {
            return None;
        };
        let object = self.objects.get(i)?;
        let mut data: &'static dyn Any = object.data?;
        let mut class = object.class;
        while let Some(info) = class.map(|f| f()) {
            if info.id == TypeId::of::<C>() {
                return data.downcast_ref::<C::Data>();
            }
            // up to the parent's part of the data, where it differs
            let parent_data = info.parent.map(|parent| parent().data);
            if let Some(upcast) = info
                .upcast
                .filter(|_| parent_data.is_some_and(|parent| parent != info.data))
            {
                data = upcast(data)?;
            }
            class = info.parent;
        }
        None
    }

    fn constructor<C: Class<Stub>>(&mut self) -> JsResult<Val> {
        Err(self.throw_error(ErrorKind::TypeError, "the stub has no constructors"))
    }

    fn new_namespace<N: Namespace<Stub>>(&mut self, data: N::Data) -> JsResult<Val> {
        if self.namespaces.contains_key(&TypeId::of::<N>()) {
            return Err(self.throw_error(ErrorKind::TypeError, "namespace already set up"));
        }
        data.trace(&mut StubTracer);
        let data: &'static N::Data = Box::leak(Box::new(data));
        self.namespaces.insert(TypeId::of::<N>(), data);
        Ok(self.push(Object::default()))
    }

    fn namespace<N: Namespace<Stub>>(&mut self) -> Option<&'s N::Data> {
        self.namespaces.get(&TypeId::of::<N>())?.downcast_ref::<N::Data>()
    }

    fn store(&mut self, slot: Pin<&Traced<Stub>>, value: Option<Val>) {
        if !slot.is_marked() {
            return;
        }
        slot.get_ref().slot().set(value);
    }

    fn load(&mut self, slot: Pin<&Traced<Stub>>) -> Option<Val> {
        slot.get_ref().slot().get()
    }

    fn root(&mut self, value: Val) -> Root<Stub> {
        Root::from_slot(value)
    }

    fn rooted(&mut self, root: &Root<Stub>) -> Option<Val> {
        Some(*root.slot())
    }

    fn root_resolver(&mut self, resolver: Val) -> ResolverRoot<Stub> {
        // SAFETY: the root holds a resolver
        unsafe { ResolverRoot::from_root(self.root(resolver)) }
    }

    fn rooted_resolver(&mut self, root: &ResolverRoot<Stub>) -> Option<Val> {
        self.rooted(root.root())
    }

    fn weak(&mut self, value: Val, _collected: Box<dyn FnOnce()>) -> Weak<Stub> {
        Weak::from_slot(value)
    }

    fn weak_value(&mut self, weak: &Weak<Stub>) -> Option<Val> {
        Some(*weak.slot())
    }

    fn enqueue_job(&mut self, _f: Val) {}

    fn run_jobs(&mut self) -> Result<(), Ended> {
        Ok(())
    }

    fn new_promise(&mut self) -> JsResult<Val> {
        self.new_object()
    }

    fn promise(&mut self, resolver: Val) -> Val {
        resolver
    }

    fn resolve(&mut self, _resolver: Val, _value: Val) -> JsResult<()> {
        Ok(())
    }

    fn reject(&mut self, _resolver: Val, _reason: Val) -> JsResult<()> {
        Ok(())
    }
}
