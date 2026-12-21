//! Reads an `#[interface]` or `#[namespace]` block into the model the generator works from,
//! and strips the attributes the macro understands, so the block can be emitted again as
//! plain Rust.

use std::collections::HashMap;

use proc_macro2::{Span, TokenStream};
use syn::ext::IdentExt;
use syn::parse::Parser;
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::{
    Attribute, Error, Expr, FnArg, GenericArgument, GenericParam, Ident, ImplItem, ImplItemFn, ItemImpl, LitStr, Path,
    PathArguments, ReceiverKind, ReturnType, Token, Type, TypePath,
};

/// WebIDL extended attributes the macro knows but does not implement yet. Using one is an
/// error, so a binding never silently lacks what its IDL says.
const RESERVED_MEMBER: &[(&str, &str)] = &[
    ("ce_reactions", "CEReactions"),
    ("replaceable", "Replaceable"),
    ("put_forwards", "PutForwards"),
    ("legacy_lenient_this", "LegacyLenientThis"),
    ("legacy_lenient_setter", "LegacyLenientSetter"),
    ("lenient_setter", "LenientSetter"),
    ("new_object", "NewObject"),
    ("stringifier", "stringifier"),
];

const RESERVED_PARAM: &[(&str, &str)] = &[
    ("clamp", "Clamp"),
    ("enforce_range", "EnforceRange"),
    ("legacy_null_to_empty_string", "LegacyNullToEmptyString"),
];

/// What a block defines.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Definition {
    /// A class: members on a prototype, reached through the receiver.
    Interface,
    /// No instances: members on one object per realm, reaching the realm's data.
    Namespace,
}

impl Definition {
    fn word(self) -> &'static str {
        match self {
            Self::Interface => "interface",
            Self::Namespace => "namespace",
        }
    }

    /// The word with its article, to start a message with.
    fn noun(self) -> &'static str {
        match self {
            Self::Interface => "an interface",
            Self::Namespace => "a namespace",
        }
    }
}

/// An interface: the class, and what goes on its prototype and constructor. Or a namespace,
/// which has no parent, constructor or statics.
pub(crate) struct Interface {
    pub definition: Definition,
    /// A namespace's `empty_prototype`.
    pub empty_prototype: bool,
    /// The type the block is on: the class's marker, or its own data.
    pub ty: Path,
    pub name: String,
    pub extends: Option<Path>,
    /// `prototype = Error`: the [`gosub_js::Intrinsic`] variant the prototype inherits from.
    pub prototype: Option<Ident>,
    pub data: Option<Type>,
    /// One, or more under different `#[cfg]`s, which clash where both are configured in.
    pub constructors: Vec<Method>,
    pub members: Vec<Member>,
    /// Members of one name, or constructors, under different `#[cfg]`s, which clash only
    /// where all of those hold: the expansion fails there, not here.
    pub clashes: Vec<Clash>,
}

/// Two members of one name, or two constructors, a compile error where both are configured in.
pub(crate) struct Clash {
    /// The `#[cfg]`s of both.
    pub cfgs: Vec<Attribute>,
    pub message: String,
}

impl Interface {
    pub fn has_receiver(&self) -> bool {
        self.members.iter().any(|m| match m {
            Member::Operation { is_static, .. } | Member::Attribute { is_static, .. } => !is_static,
            Member::Constant { .. } => false,
        })
    }
}

pub(crate) enum Member {
    Operation {
        name: String,
        is_static: bool,
        unforgeable: bool,
        method: Method,
    },
    Attribute {
        name: String,
        is_static: bool,
        unforgeable: bool,
        /// `[SameObject]`: the field of the data holding the cached object.
        same_object: Option<Ident>,
        get: Method,
        set: Option<Method>,
    },
    Constant {
        name: String,
        ident: Ident,
        boolean: bool,
        cfgs: Vec<Attribute>,
    },
}

/// A Rust method a native calls.
pub(crate) struct Method {
    pub ident: Ident,
    /// The method's `#[cfg(...)]`s, which its binding gets too.
    pub cfgs: Vec<Attribute>,
    /// For the functions that give a default argument, which have the method's.
    pub generics: Box<syn::Generics>,
    /// The method's type parameter, given the runtime: `fn f<'s, R: Runtime>(...)`.
    pub runtime: Option<Ident>,
    pub receiver: Receiver,
    /// In declaration order, after the receiver.
    pub params: Vec<Param>,
    pub ret: Ret,
}

impl Method {
    pub fn js_args(&self) -> impl Iterator<Item = &JsArg> {
        self.params.iter().filter_map(|p| match p {
            Param::Js(arg) => Some(arg),
            Param::Scope | Param::This | Param::NewTarget => None,
        })
    }

    /// The function's `length`: the arguments before the first optional or variadic one.
    pub fn length(&self) -> u32 {
        self.js_args()
            .take_while(|arg| matches!(arg.mode, Mode::Required))
            .count() as u32
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Receiver {
    None,
    /// `&self`: the interface is its own data.
    SelfRef,
    /// `this: &Data`.
    Data,
}

pub(crate) enum Param {
    /// `s: &mut R::Scope<'s>`.
    Scope,
    /// `#[this] object: R::Object<'s>`: the receiver itself, whose data the member gets.
    This,
    /// `#[new_target] target: R::Object<'s>`: the constructor `new` was called on.
    NewTarget,
    Js(JsArg),
}

pub(crate) struct JsArg {
    pub mode: Mode,
    /// The Rust type, as written.
    pub ty: Box<Type>,
    /// A handle passed as it is (IDL `any`, `object`, a callback), instead of converted.
    pub handle: Option<Handle>,
    /// A required `Option` of a handle: `object?`, a nullable callback.
    pub nullable: bool,
}

pub(crate) enum Mode {
    Required,
    /// `#[optional] x: Option<T>`: `None` when missing or `undefined`.
    Optional,
    /// `#[optional(default = expr)] x: T`.
    Default(Box<Expr>),
    /// `#[variadic] xs: Vec<T>`.
    Variadic,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Handle {
    Value,
    Object,
    Function,
}

pub(crate) struct Ret {
    /// `Result<T, Thrown>` or `JsResult<T>`.
    pub fallible: bool,
    /// `()`, or nothing.
    pub unit: bool,
    /// A runtime handle, which goes to JS through `Into`, not `IntoJs`.
    pub handle: bool,
    /// `R::Object<'s>`: the only handle a constructor may give, its instance.
    pub object: bool,
    /// An `Option` of a handle; `None` is `null`.
    pub nullable: bool,
}

/// What `#[interface(...)]` or `#[namespace(...)]` says.
#[derive(Default)]
pub(crate) struct InterfaceArgs {
    name: Option<LitStr>,
    extends: Option<Path>,
    prototype: Option<Ident>,
    data: Option<Type>,
    empty_prototype: bool,
}

/// The built-in prototypes `prototype = ...` can name: the variants of `gosub_js::Intrinsic`.
const INTRINSICS: &[&str] = &["Error"];

pub(crate) fn interface_args(definition: Definition, attr: TokenStream) -> syn::Result<InterfaceArgs> {
    let mut args = InterfaceArgs::default();
    let parser = syn::meta::parser(|meta| {
        if meta.path.is_ident("name") {
            args.name = Some(meta.value()?.parse()?);
        } else if meta.path.is_ident("extends") && definition == Definition::Interface {
            args.extends = Some(meta.value()?.parse()?);
        } else if meta.path.is_ident("prototype") && definition == Definition::Interface {
            let intrinsic: Ident = meta.value()?.parse()?;
            if !INTRINSICS.iter().any(|name| intrinsic == name) {
                let expected = INTRINSICS
                    .iter()
                    .map(|name| format!("`{name}`"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let message = format!("unknown built-in prototype `{intrinsic}`; expected {expected}");
                return Err(Error::new_spanned(&intrinsic, message));
            }
            args.prototype = Some(intrinsic);
        } else if meta.path.is_ident("data") {
            args.data = Some(meta.value()?.parse()?);
        } else if meta.path.is_ident("empty_prototype") && definition == Definition::Namespace {
            args.empty_prototype = true;
        } else if definition == Definition::Namespace {
            return Err(meta.error("unknown namespace argument; expected `name`, `data` or `empty_prototype`"));
        } else {
            return Err(meta.error("unknown interface argument; expected `name`, `extends`, `prototype` or `data`"));
        }
        Ok(())
    });
    parser.parse2(attr)?;
    // WebIDL: an interface that inherits gets its parent's prototype; only one without a
    // parent names a built-in's
    if let (Some(_), Some(prototype)) = (&args.extends, &args.prototype) {
        return Err(Error::new_spanned(
            prototype,
            "`prototype` is for an interface without a parent; with `extends` the prototype inherits from the parent's",
        ));
    }
    Ok(args)
}

/// The kind a member attribute gives a method.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Operation,
    Attribute,
    Constructor,
}

/// The member attributes found on one method.
struct Marks {
    kind: Kind,
    is_static: bool,
    readonly: bool,
    name: Option<LitStr>,
    unforgeable: Option<Span>,
    same_object: Option<(Span, Ident)>,
    span: Span,
}

/// Collects errors, so one expansion reports all of them.
#[derive(Default)]
struct Errors(Option<Error>);

impl Errors {
    fn push(&mut self, error: Error) {
        match &mut self.0 {
            Some(errors) => errors.combine(error),
            None => self.0 = Some(error),
        }
    }

    fn finish(self) -> syn::Result<()> {
        match self.0 {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

/// Reads the block, and strips the macro's attributes from it.
pub(crate) fn interface(definition: Definition, args: InterfaceArgs, block: &mut ItemImpl) -> syn::Result<Interface> {
    let mut errors = Errors::default();
    let word = definition.word();
    let noun = definition.noun();

    if let Some((path, _)) = &block.trait_ {
        let error = Error::new_spanned(path, format!("#[{word}] goes on an inherent impl block"));
        strip_marks(block);
        return Err(error);
    }
    if !block.generics.params.is_empty() {
        errors.push(Error::new_spanned(
            &block.generics,
            format!("{noun} type is not generic"),
        ));
    }
    let ty = match &*block.self_ty {
        Type::Path(TypePath { qself: None, path, .. }) if path.segments.iter().all(|s| s.arguments.is_empty()) => {
            path.clone()
        }
        other => {
            let error = Error::new_spanned(other, format!("{noun} is a named type without parameters"));
            strip_marks(block);
            return Err(error);
        }
    };
    // the expansion is generic over the runtime as `R`, which a type of that name would shadow
    if ty.is_ident("R") {
        errors.push(Error::new_spanned(
            &ty,
            format!(
                "{noun} type is not named `R`, the name of the runtime parameter; use a path (`self::R`) or rename it"
            ),
        ));
    }
    let name = match &args.name {
        Some(name) => name.value(),
        None => match ty.segments.last() {
            Some(last) => last.ident.unraw().to_string(),
            None => return Err(Error::new_spanned(&ty, format!("{noun} is a named type"))),
        },
    };
    let own_data = args.data.is_none() && args.extends.is_none();

    // first pass: strip and read the marks, so the setters can be found by name
    let mut marks: Vec<Option<Marks>> = Vec::with_capacity(block.items.len());
    // methods whose marks did not read, which are not checked as plain methods
    let mut unread = Vec::new();
    let mut constants = Vec::new();
    for item in &mut block.items {
        match item {
            ImplItem::Fn(f) => match take_marks(&mut f.attrs) {
                Ok(m) => marks.push(m),
                Err(e) => {
                    errors.push(e);
                    marks.push(None);
                    unread.push(f.sig.ident.clone());
                }
            },
            ImplItem::Const(c) => {
                marks.push(None);
                match take_constant(&mut c.attrs) {
                    Ok(Some(js_name)) => match constant_kind(&c.ty) {
                        Some(boolean) => constants.push(Member::Constant {
                            name: js_name.map_or_else(|| c.ident.unraw().to_string(), |n| n.value()),
                            ident: c.ident.clone(),
                            boolean,
                            cfgs: cfgs(&c.attrs),
                        }),
                        None => errors.push(Error::new_spanned(
                            &c.ty,
                            "a WebIDL constant is a boolean or a number: bool, an integer, f32 or f64",
                        )),
                    },
                    Ok(None) => {}
                    Err(e) => errors.push(e),
                }
            }
            _ => marks.push(None),
        }
    }

    // by name, each method of it: setters of one name can sit under different #[cfg]s
    let mut fns: HashMap<String, Vec<(usize, &ImplItemFn)>> = HashMap::new();
    for (index, item) in block.items.iter().enumerate() {
        if let ImplItem::Fn(f) = item {
            // `r#set_x` is `set_x` to Rust, so it is found as one
            fns.entry(f.sig.ident.unraw().to_string()).or_default().push((index, f));
        }
    }

    let mut constructors: Vec<Method> = Vec::new();
    let mut clashes = Vec::new();
    let mut members = Vec::new();
    // the items that are a setter: one of that name under other #[cfg]s may be anything
    let mut setters_used = Vec::new();

    for (item, marks) in block.items.iter().zip(&marks) {
        let (ImplItem::Fn(f), Some(marks)) = (item, marks) else {
            continue;
        };
        let receiver = marks.kind != Kind::Constructor && !marks.is_static;
        let method = match method(f, definition, receiver, own_data) {
            Ok(m) => m,
            Err(e) => {
                errors.push(e);
                continue;
            }
        };
        if marks.kind != Kind::Constructor && method.params.iter().any(|p| matches!(p, Param::NewTarget)) {
            errors.push(Error::new(marks.span, "#[new_target] is for a constructor"));
        }
        let js_name = marks
            .name
            .as_ref()
            .map_or_else(|| camel_case(&f.sig.ident.unraw().to_string()), LitStr::value);

        if let Some(span) = marks.unforgeable {
            if marks.is_static || marks.kind == Kind::Constructor {
                errors.push(Error::new(
                    span,
                    "[LegacyUnforgeable] is for regular attributes and operations, not static members",
                ));
            }
        }
        if let Some((span, _)) = &marks.same_object {
            if marks.kind != Kind::Attribute || marks.is_static || !marks.readonly {
                errors.push(Error::new(*span, "[SameObject] is for readonly regular attributes"));
            } else if returns_primitive(&f.sig.output) {
                errors.push(Error::new_spanned(
                    &f.sig.output,
                    "[SameObject] is for attributes of an object type, not a primitive",
                ));
            } else if returns_option(&f.sig.output) {
                errors.push(Error::new_spanned(
                    &f.sig.output,
                    "[SameObject] is for attributes of an object type, not a nullable one",
                ));
            } else if returns_other_handle(&f.sig.output, method.runtime.as_ref()) {
                errors.push(Error::new_spanned(
                    &f.sig.output,
                    "[SameObject] is for attributes of an object type; of the runtime's handles, that is R::Object",
                ));
            }
        }

        if definition == Definition::Namespace {
            if let Some(message) = not_in_namespace(marks) {
                errors.push(Error::new(marks.span, message));
                continue;
            }
        }

        match marks.kind {
            Kind::Constructor if method.ret.nullable => {
                errors.push(Error::new(marks.span, "a constructor gives its instance, never null"));
            }
            Kind::Constructor if method.ret.handle && !method.ret.object => {
                errors.push(Error::new(
                    marks.span,
                    "a constructor gives its data, or its instance as `R::Object<'s>`",
                ));
            }
            Kind::Constructor => {
                let message = "constructor overloads are not supported yet";
                if constructors.iter().any(|other| same_cfgs(&method.cfgs, &other.cfgs)) {
                    errors.push(Error::new(marks.span, message));
                } else {
                    clashes.extend(constructors.iter().map(|other| Clash {
                        cfgs: method.cfgs.iter().chain(&other.cfgs).cloned().collect(),
                        message: message.to_owned(),
                    }));
                    constructors.push(method);
                }
            }
            Kind::Operation => members.push(Member::Operation {
                name: js_name,
                is_static: marks.is_static,
                unforgeable: marks.unforgeable.is_some(),
                method,
            }),
            Kind::Attribute => {
                if method.js_args().next().is_some() {
                    errors.push(Error::new_spanned(
                        &f.sig.inputs,
                        "an attribute getter takes no arguments besides the receiver and the scope",
                    ));
                }
                let set = if marks.readonly {
                    None
                } else {
                    let setter = format!("set_{}", f.sig.ident.unraw());
                    let candidates = fns.get(&setter).map_or(&[][..], Vec::as_slice);
                    let getter_cfgs = cfgs(&f.attrs);
                    let matching = candidates
                        .iter()
                        .find(|(_, set)| same_cfgs(&cfgs(&set.attrs), &getter_cfgs));
                    match (matching, candidates.first()) {
                        (None, Some((_, set))) => {
                            errors.push(Error::new_spanned(
                                &set.sig.ident,
                                "a setter is configured as its getter: give it the same #[cfg]s",
                            ));
                            None
                        }
                        (Some((index, set)), _) => match setter_method(set, receiver, own_data) {
                            Ok(m) => {
                                setters_used.push(*index);
                                Some(m)
                            }
                            Err(e) => {
                                errors.push(e);
                                None
                            }
                        },
                        (None, None) => {
                            errors.push(Error::new(
                                marks.span,
                                format!(
                                    "attribute `{js_name}` needs a setter `fn {setter}`, \
                                     or is #[attribute(readonly)]"
                                ),
                            ));
                            None
                        }
                    }
                };
                members.push(Member::Attribute {
                    name: js_name,
                    is_static: marks.is_static,
                    unforgeable: marks.unforgeable.is_some(),
                    same_object: marks.same_object.as_ref().map(|(_, field)| field.clone()),
                    get: method,
                    set,
                });
            }
        }
    }

    for (index, (item, marks)) in block.items.iter().zip(&marks).enumerate() {
        let ImplItem::Fn(f) = item else {
            continue;
        };
        let is_setter = setters_used.contains(&index);
        match marks {
            // a setter is a plain method; one that is also a member is a mistake
            Some(marks) if is_setter => errors.push(Error::new(
                marks.span,
                "an attribute's setter is a plain method, not a member",
            )),
            Some(_) => {}
            // the argument attributes are stripped from every method, so on one that is not
            // bound they would vanish without a word
            None if is_setter || unread.contains(&f.sig.ident) => {}
            None => {
                for input in &f.sig.inputs {
                    let attrs = match input {
                        FnArg::Receiver(r) => &r.attrs,
                        FnArg::Typed(t) => &t.attrs,
                    };
                    if let Some(e) = not_an_argument(attrs, "an argument of a method that is no member or setter") {
                        errors.push(e);
                    }
                }
            }
        }
    }

    members.extend(constants);
    clashes.extend(check_names(&members, &mut errors));
    errors.finish()?;

    Ok(Interface {
        definition,
        empty_prototype: args.empty_prototype,
        ty,
        name,
        extends: args.extends,
        prototype: args.prototype,
        data: args.data,
        constructors,
        members,
        clashes,
    })
}

/// What makes `marks` no member of a namespace, which has only regular operations, readonly
/// regular attributes and constants (WebIDL `NamespaceMember`), or one the macro does not
/// support there yet.
fn not_in_namespace(marks: &Marks) -> Option<&'static str> {
    if marks.kind == Kind::Constructor {
        Some("a namespace has no constructor")
    } else if marks.is_static {
        Some("a namespace has no static members: its members are regular ones")
    } else if marks.kind == Kind::Attribute && !marks.readonly {
        Some("a namespace attribute is #[attribute(readonly)]")
    } else if marks.unforgeable.is_some() {
        Some("[LegacyUnforgeable] is not supported on a namespace member (WebIDL forbids it on a namespace attribute)")
    } else if marks.same_object.is_some() {
        Some("[SameObject] is not supported on a namespace attribute yet")
    } else {
        None
    }
}

/// Takes the macro's attributes off a block that is no interface, without reading them: the
/// error that says why is the one reported, not one per attribute rustc does not know.
fn strip_marks(block: &mut ItemImpl) {
    for item in &mut block.items {
        match item {
            ImplItem::Fn(f) => {
                let _ = take_marks(&mut f.attrs);
            }
            ImplItem::Const(c) => {
                let _ = take_constant(&mut c.attrs);
            }
            _ => {}
        }
    }
}

/// Interface members have distinct names, except overloaded operations, which are not
/// supported yet, and a static operation and a regular one, which WebIDL allows.
fn check_names(members: &[Member], errors: &mut Errors) -> Vec<Clash> {
    // per name: (is an operation, is static, cfgs) of each member with it
    type Seen<'a> = (bool, bool, &'a [Attribute]);
    let mut seen: HashMap<&str, Vec<Seen<'_>>> = HashMap::new();
    let mut clashes = Vec::new();
    for m in members {
        let (name, is_operation, is_static, cfgs, span) = match m {
            Member::Operation {
                name,
                is_static,
                method,
                ..
            } => (name, true, *is_static, &method.cfgs[..], method.ident.span()),
            Member::Attribute {
                name, is_static, get, ..
            } => (name, false, *is_static, &get.cfgs[..], get.ident.span()),
            Member::Constant { name, ident, cfgs, .. } => (name, false, false, &cfgs[..], ident.span()),
        };
        let others = seen.entry(name).or_default();
        for &(operation, other_static, other_cfgs) in others.iter() {
            let message = if is_operation && operation && is_static == other_static {
                format!("`{name}`: overloads are not supported yet")
            } else if !(is_operation && operation) {
                format!("`{name}` is defined twice")
            } else {
                continue;
            };
            if same_cfgs(cfgs, other_cfgs) {
                errors.push(Error::new(span, message));
                break;
            }
            clashes.push(Clash {
                cfgs: cfgs.iter().chain(other_cfgs).cloned().collect(),
                message,
            });
        }
        others.push((is_operation, is_static, cfgs));
    }
    clashes
}

/// The `#[cfg(...)]`s among `attrs`, with a `#[cfg_attr]` that gives one as the `#[cfg]` it
/// amounts to: `cfg_attr(p, cfg(q))` is `cfg(any(not(p), q))`.
fn cfgs(attrs: &[Attribute]) -> Vec<Attribute> {
    attrs
        .iter()
        .filter_map(|attr| {
            if attr.path().is_ident("cfg") {
                return Some(attr.clone());
            }
            let condition = cfg_attr_condition(&attr.meta)?;
            Some(syn::parse_quote!(#[cfg(#condition)]))
        })
        .collect()
}

/// Where a `cfg_attr` keeps its item: `None` when it gives no `cfg`, or does not read (that
/// is left to rustc).
fn cfg_attr_condition(meta: &syn::Meta) -> Option<TokenStream> {
    let syn::Meta::List(list) = meta else {
        return None;
    };
    if !list.path.is_ident("cfg_attr") {
        return None;
    }
    let metas = list
        .parse_args_with(Punctuated::<syn::Meta, Token![,]>::parse_terminated)
        .ok()?;
    let mut metas = metas.iter();
    let predicate = metas.next()?;
    let conditions: Vec<TokenStream> = metas
        .filter_map(|meta| match meta {
            syn::Meta::List(cfg) if cfg.path.is_ident("cfg") => Some(cfg.tokens.clone()),
            _ => cfg_attr_condition(meta),
        })
        .collect();
    (!conditions.is_empty()).then(|| quote::quote! { any(not(#predicate), all(#(#conditions),*)) })
}

fn same_cfgs(a: &[Attribute], b: &[Attribute]) -> bool {
    use quote::ToTokens;
    let text = |attrs: &[Attribute]| -> Vec<String> { attrs.iter().map(|a| a.to_token_stream().to_string()).collect() };
    text(a) == text(b)
}

/// An error for the macro's parameter attributes on a parameter that is not a JS argument.
fn not_an_argument(attrs: &[Attribute], what: &str) -> Option<Error> {
    attrs
        .iter()
        .find(|attr| {
            attr.path().is_ident("optional")
                || attr.path().is_ident("variadic")
                || attr.path().is_ident("this")
                || attr.path().is_ident("new_target")
                || RESERVED_PARAM.iter().any(|(rust, _)| attr.path().is_ident(rust))
        })
        .map(|attr| Error::new_spanned(attr, format!("{what} is not a JS argument")))
}

fn reserved(attr: &Attribute, list: &[(&str, &str)]) -> Option<Error> {
    list.iter()
        .find(|(rust, _)| attr.path().is_ident(rust))
        .map(|(_, idl)| Error::new_spanned(attr, format!("[{idl}] is not supported yet")))
}

/// Takes the member attributes off a method.
fn take_marks(attrs: &mut Vec<Attribute>) -> syn::Result<Option<Marks>> {
    let mut errors = Errors::default();
    let mut marks: Option<Marks> = None;
    let mut unforgeable = None;
    let mut same_object = None;

    let mut kept = Vec::with_capacity(attrs.len());
    for attr in attrs.drain(..) {
        let path = attr.path();
        let kind = if path.is_ident("operation") {
            Some((Kind::Operation, false))
        } else if path.is_ident("static_operation") {
            Some((Kind::Operation, true))
        } else if path.is_ident("attribute") {
            Some((Kind::Attribute, false))
        } else if path.is_ident("static_attribute") {
            Some((Kind::Attribute, true))
        } else if path.is_ident("constructor") {
            Some((Kind::Constructor, false))
        } else {
            None
        };

        if let Some((kind, is_static)) = kind {
            if marks.is_some() {
                errors.push(Error::new_spanned(&attr, "a method is one member"));
                continue;
            }
            match member_args(&attr, kind) {
                Ok((readonly, name)) => {
                    marks = Some(Marks {
                        kind,
                        is_static,
                        readonly,
                        name,
                        unforgeable: None,
                        same_object: None,
                        span: attr.span(),
                    });
                }
                Err(e) => errors.push(e),
            }
        } else if path.is_ident("legacy_unforgeable") {
            match attr.meta.require_path_only() {
                Ok(_) => unforgeable = Some(attr.span()),
                Err(e) => errors.push(e),
            }
        } else if path.is_ident("same_object") {
            match same_object_cache(&attr) {
                Ok(field) => same_object = Some((attr.span(), field)),
                Err(e) => errors.push(e),
            }
        } else if path.is_ident("constant") {
            errors.push(Error::new_spanned(&attr, "#[constant] goes on an associated const"));
        } else if let Some(e) = reserved(&attr, RESERVED_MEMBER) {
            errors.push(e);
        } else {
            kept.push(attr);
        }
    }
    *attrs = kept;

    match &mut marks {
        Some(m) => {
            m.unforgeable = unforgeable;
            m.same_object = same_object;
        }
        None => {
            if let Some(span) = unforgeable.or(same_object.map(|(span, _)| span)) {
                errors.push(Error::new(
                    span,
                    "an extended attribute needs a member: #[attribute], #[operation], ...",
                ));
            }
        }
    }
    errors.finish()?;
    Ok(marks)
}

/// `readonly` and `name = "..."`, as the kind allows.
fn member_args(attr: &Attribute, kind: Kind) -> syn::Result<(bool, Option<LitStr>)> {
    let mut readonly = false;
    let mut name = None;
    if matches!(attr.meta, syn::Meta::Path(_)) {
        return Ok((readonly, name));
    }
    attr.parse_nested_meta(|meta| {
        if meta.path.is_ident("readonly") && kind == Kind::Attribute {
            readonly = true;
        } else if meta.path.is_ident("name") && kind != Kind::Constructor {
            name = Some(meta.value()?.parse()?);
        } else {
            return Err(meta.error(match kind {
                Kind::Attribute => "expected `readonly` or `name = \"...\"`",
                Kind::Operation => "expected `name = \"...\"`",
                Kind::Constructor => "a constructor takes no arguments here",
            }));
        }
        Ok(())
    })?;
    Ok((readonly, name))
}

fn same_object_cache(attr: &Attribute) -> syn::Result<Ident> {
    let mut cache = None;
    if !matches!(attr.meta, syn::Meta::Path(_)) {
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("cache") {
                cache = Some(meta.value()?.parse()?);
                Ok(())
            } else {
                Err(meta.error("expected `cache = field`"))
            }
        })?;
    }
    cache.ok_or_else(|| {
        Error::new_spanned(
            attr,
            "#[same_object(cache = field)]: the data field, a Pin<Box<Traced<R>>>, that holds the object",
        )
    })
}

/// Takes `#[constant]` off an associated const: `Some(name)` when it is one.
fn take_constant(attrs: &mut Vec<Attribute>) -> syn::Result<Option<Option<LitStr>>> {
    let mut errors = Errors::default();
    let mut found = None;
    let mut kept = Vec::with_capacity(attrs.len());
    for attr in attrs.drain(..) {
        if attr.path().is_ident("constant") {
            let mut name = None;
            if !matches!(attr.meta, syn::Meta::Path(_)) {
                if let Err(e) = attr.parse_nested_meta(|meta| {
                    if meta.path.is_ident("name") {
                        name = Some(meta.value()?.parse()?);
                        Ok(())
                    } else {
                        Err(meta.error("expected `name = \"...\"`"))
                    }
                }) {
                    errors.push(e);
                }
            }
            found = Some(name);
        } else if [
            "legacy_unforgeable",
            "same_object",
            "attribute",
            "static_attribute",
            "operation",
            "static_operation",
            "constructor",
        ]
        .iter()
        .any(|n| attr.path().is_ident(n))
        {
            errors.push(Error::new_spanned(
                &attr,
                "a constant takes no other member or extended attribute",
            ));
        } else if let Some(e) = reserved(&attr, RESERVED_MEMBER) {
            errors.push(e);
        } else {
            kept.push(attr);
        }
    }
    *attrs = kept;
    errors.finish()?;
    Ok(found)
}

/// Whether a getter returns nothing, or a primitive WebIDL type (boolean, a number, a string),
/// also through `Result` or `Option`. Anything else may convert to an object.
fn returns_primitive(output: &ReturnType) -> bool {
    let ReturnType::Type(_, ty) = output else {
        return true;
    };
    let mut ty = &**ty;
    while let Some(inner) = ["Result", "JsResult", "Option"]
        .iter()
        .find_map(|wrapper| generic_arg(ty, wrapper))
    {
        ty = inner;
    }
    if let Type::Reference(reference) = ty {
        ty = &reference.elem;
    }
    match ty {
        Type::Tuple(tuple) => tuple.elems.is_empty(),
        Type::Path(TypePath { qself: None, path, .. }) => path.get_ident().is_some_and(|ident| {
            constant_kind(ty).is_some()
                || ["String", "DomString", "str", "char", "i128", "u128", "isize", "usize"]
                    .contains(&ident.to_string().as_str())
        }),
        _ => false,
    }
}

/// Whether a getter returns an `Option`, also through `Result`: a nullable type.
fn returns_option(output: &ReturnType) -> bool {
    let ReturnType::Type(_, ty) = output else {
        return false;
    };
    let mut ty = &**ty;
    while let Some(inner) = ["Result", "JsResult"]
        .iter()
        .find_map(|wrapper| generic_arg(ty, wrapper))
    {
        ty = inner;
    }
    generic_arg(ty, "Option").is_some()
}

/// Whether a getter returns a runtime handle that need not be an object (`any`, a string, a
/// function, a promise), also through `Result`.
fn returns_other_handle(output: &ReturnType, runtime: Option<&Ident>) -> bool {
    let (ReturnType::Type(_, ty), Some(runtime)) = (output, runtime) else {
        return false;
    };
    let mut ty = &**ty;
    while let Some(inner) = ["Result", "JsResult"]
        .iter()
        .find_map(|wrapper| generic_arg(ty, wrapper))
    {
        ty = inner;
    }
    projection(ty).is_some_and(|(rt, assoc)| {
        rt == runtime && ["Value", "Function", "String", "Promise"].iter().any(|a| assoc == a)
    })
}

/// `Some(true)` for `bool`, `Some(false)` for a number type.
fn constant_kind(ty: &Type) -> Option<bool> {
    let Type::Path(TypePath { qself: None, path, .. }) = ty else {
        return None;
    };
    let ident = path.get_ident()?.to_string();
    match ident.as_str() {
        "bool" => Some(true),
        "i8" | "u8" | "i16" | "u16" | "i32" | "u32" | "i64" | "u64" | "f32" | "f64" => Some(false),
        _ => None,
    }
}

fn method(f: &ImplItemFn, definition: Definition, has_receiver: bool, own_data: bool) -> syn::Result<Method> {
    let sig = &f.sig;
    if let Some(token) = &sig.asyncness {
        return Err(Error::new_spanned(token, "a member is not async; return a promise"));
    }

    let mut runtime = None;
    for param in &sig.generics.params {
        match param {
            GenericParam::Lifetime(_) => {}
            GenericParam::Type(t) if runtime.is_none() => runtime = Some(t.ident.clone()),
            other => {
                return Err(Error::new_spanned(
                    other,
                    "a member is generic over the runtime only: fn f<'s, R: Runtime>(...)",
                ))
            }
        }
    }

    // the native passes every argument it read: one that is compiled out would leave the call
    // with one too many
    for input in &sig.inputs {
        let attrs = match input {
            FnArg::Receiver(r) => &r.attrs,
            FnArg::Typed(t) => &t.attrs,
        };
        if let Some(attr) = attrs.iter().find(|attr| configures_out(attr)) {
            return Err(Error::new_spanned(
                attr,
                "an argument of a member is not under #[cfg]; put the #[cfg] on the method",
            ));
        }
    }

    let mut inputs = sig.inputs.iter().peekable();
    let receiver = match inputs.peek() {
        Some(FnArg::Receiver(r)) => {
            inputs.next();
            if let Some(e) = not_an_argument(&r.attrs, "the receiver") {
                return Err(e);
            }
            if !has_receiver {
                return Err(Error::new_spanned(r, "a static member or constructor has no receiver"));
            }
            match &r.kind {
                ReceiverKind::Reference(_, _, None) if own_data => Receiver::SelfRef,
                ReceiverKind::Reference(_, _, None) => {
                    let message = match definition {
                        Definition::Interface => {
                            "`&self` is the receiver of an interface that is its own data; \
                             with `data` or `extends`, take `this: &Data`"
                        }
                        Definition::Namespace => {
                            "`&self` is the receiver of a namespace that is its own data; \
                             with `data`, take `this: &Data`"
                        }
                    };
                    return Err(Error::new_spanned(r, message));
                }
                _ => {
                    return Err(Error::new_spanned(
                        r,
                        "the receiver is `&self`: data is shared with JS, mutable parts are Cell or RefCell",
                    ))
                }
            }
        }
        Some(FnArg::Typed(t)) if has_receiver => match &*t.ty {
            Type::Reference(r) if r.mutability.is_none() => {
                if let Some(e) = not_an_argument(&t.attrs, "the receiver") {
                    return Err(e);
                }
                inputs.next();
                Receiver::Data
            }
            _ => {
                return Err(Error::new_spanned(
                    &t.ty,
                    "the first argument of a regular member is the receiver: `&self` or `this: &Data`",
                ))
            }
        },
        None if has_receiver => {
            return Err(Error::new_spanned(
                sig,
                "a regular member takes the receiver: `&self` or `this: &Data`",
            ))
        }
        _ => Receiver::None,
    };

    let mut params = Vec::new();
    let mut scope = false;
    let mut this_object = false;
    let mut new_target = false;
    let mut errors = Errors::default();
    let mut optional_seen = false;
    let mut variadic_seen = false;
    for input in inputs {
        let FnArg::Typed(pat) = input else {
            errors.push(Error::new_spanned(input, "unexpected receiver"));
            continue;
        };
        if let Some(r) = scope_type(&pat.ty) {
            if let Some(e) = not_an_argument(&pat.attrs, "the scope") {
                errors.push(e);
            }
            if scope {
                errors.push(Error::new_spanned(&pat.ty, "the scope is taken once"));
            } else if runtime.as_ref().is_none_or(|rt| rt != r) {
                errors.push(Error::new_spanned(
                    &pat.ty,
                    "a member that takes the scope is generic over the runtime: \
                     fn f<'s, R: Runtime>(..., s: &mut R::Scope<'s>)",
                ));
            }
            scope = true;
            params.push(Param::Scope);
            continue;
        }
        if let Some(attr) = pat.attrs.iter().find(|attr| attr.path().is_ident("new_target")) {
            if let Err(e) = attr.meta.require_path_only() {
                errors.push(e);
            }
            let others: Vec<Attribute> = pat
                .attrs
                .iter()
                .filter(|other| !other.path().is_ident("new_target"))
                .cloned()
                .collect();
            if let Some(e) = not_an_argument(&others, "new.target") {
                errors.push(e);
            }
            if new_target {
                errors.push(Error::new_spanned(attr, "new.target is taken once"));
            } else if runtime
                .as_ref()
                .is_none_or(|rt| handle_type(&pat.ty, rt) != Some(Handle::Object))
            {
                errors.push(Error::new_spanned(
                    &pat.ty,
                    "#[new_target] takes new.target as an object: `#[new_target] target: R::Object<'s>`",
                ));
            }
            new_target = true;
            params.push(Param::NewTarget);
            continue;
        }
        if let Some(attr) = pat.attrs.iter().find(|attr| attr.path().is_ident("this")) {
            if let Err(e) = attr.meta.require_path_only() {
                errors.push(e);
            }
            let others: Vec<Attribute> = pat
                .attrs
                .iter()
                .filter(|other| !other.path().is_ident("this"))
                .cloned()
                .collect();
            if let Some(e) = not_an_argument(&others, "the receiver object") {
                errors.push(e);
            }
            if matches!(definition, Definition::Namespace) {
                errors.push(Error::new_spanned(
                    attr,
                    "a namespace member has no receiver object: `this` is not looked at",
                ));
            } else if !has_receiver {
                errors.push(Error::new_spanned(
                    attr,
                    "a static member or constructor has no receiver",
                ));
            } else if this_object {
                errors.push(Error::new_spanned(attr, "the receiver object is taken once"));
            } else if runtime
                .as_ref()
                .is_none_or(|rt| handle_type(&pat.ty, rt) != Some(Handle::Object))
            {
                errors.push(Error::new_spanned(
                    &pat.ty,
                    "#[this] takes the receiver as an object: `#[this] object: R::Object<'s>`",
                ));
            }
            this_object = true;
            params.push(Param::This);
            continue;
        }

        let mode = match param_mode(&pat.attrs) {
            Ok(mode) => mode,
            Err(e) => {
                errors.push(e);
                continue;
            }
        };
        let inner = match &mode {
            Mode::Optional => match generic_arg(&pat.ty, "Option") {
                Some(inner) => inner,
                None => {
                    errors.push(Error::new_spanned(
                        &pat.ty,
                        "an #[optional] argument without a default is an Option<T>",
                    ));
                    continue;
                }
            },
            Mode::Variadic => match generic_arg(&pat.ty, "Vec") {
                Some(inner) => inner,
                None => {
                    errors.push(Error::new_spanned(&pat.ty, "a #[variadic] argument is a Vec<T>"));
                    continue;
                }
            },
            Mode::Required | Mode::Default(_) => &*pat.ty,
        };

        if variadic_seen {
            errors.push(Error::new_spanned(pat, "the variadic argument is the last one"));
        }
        match mode {
            Mode::Required if optional_seen => {
                errors.push(Error::new_spanned(
                    pat,
                    "a required argument cannot follow an optional one",
                ));
            }
            Mode::Optional | Mode::Default(_) => optional_seen = true,
            Mode::Variadic => variadic_seen = true,
            Mode::Required => {}
        }
        // `T?`, also as the T of `optional T?` or `T?...`
        let (inner, nullable) = match generic_arg(inner, "Option") {
            Some(t) => (t, true),
            None => (inner, false),
        };
        let handle = runtime.as_ref().and_then(|rt| handle_type(inner, rt));
        // `sequence<T>` converts through `FromJs`, which a handle does not have. Only the
        // standard `Vec`: another type of that name can have a `FromJs` of its own
        if let Some(element) = std_vec_arg(inner) {
            if runtime.as_ref().is_some_and(|rt| holds_handles(element, rt)) {
                errors.push(Error::new_spanned(
                    &pat.ty,
                    "a sequence of handles (sequence<any>, sequence<object>) is not supported yet",
                ));
            }
        }
        params.push(Param::Js(JsArg {
            mode,
            ty: pat.ty.clone(),
            nullable: nullable && handle.is_some(),
            handle,
        }));
    }
    errors.finish()?;

    Ok(Method {
        ident: sig.ident.clone(),
        cfgs: cfgs(&f.attrs),
        generics: Box::new(sig.generics.clone()),
        ret: ret(&sig.output, runtime.as_ref())?,
        runtime,
        receiver,
        params,
    })
}

/// Whether `attr` is a `#[cfg]`, or a `#[cfg_attr]` that may give one.
fn configures_out(attr: &Attribute) -> bool {
    if attr.path().is_ident("cfg") {
        return true;
    }
    if !attr.path().is_ident("cfg_attr") {
        return false;
    }
    // `cfg_attr(predicate, attr, ...)`; one that does not read is left to rustc
    let Ok(metas) = attr.parse_args_with(Punctuated::<syn::Meta, Token![,]>::parse_terminated) else {
        return false;
    };
    metas
        .iter()
        .skip(1)
        .any(|meta| meta.path().is_ident("cfg") || meta.path().is_ident("cfg_attr"))
}

fn setter_method(f: &ImplItemFn, has_receiver: bool, own_data: bool) -> syn::Result<Method> {
    // only an interface has setters
    let method = method(f, Definition::Interface, has_receiver, own_data)?;
    if method.params.iter().any(|p| matches!(p, Param::NewTarget)) {
        return Err(Error::new_spanned(&f.sig.inputs, "#[new_target] is for a constructor"));
    }
    let one_required = {
        let mut args = method.js_args();
        matches!(
            (args.next(), args.next()),
            (
                Some(JsArg {
                    mode: Mode::Required,
                    ..
                }),
                None
            )
        )
    };
    if !one_required {
        return Err(Error::new_spanned(
            &f.sig.inputs,
            "a setter takes the receiver, the scope if it needs it, and one required argument",
        ));
    }
    if !method.ret.unit {
        return Err(Error::new_spanned(
            &f.sig.output,
            "a setter returns nothing: `()` or `JsResult<()>`",
        ));
    }
    Ok(method)
}

/// Reads `#[optional]`, `#[optional(default = ...)]` and `#[variadic]` off a parameter. The
/// attributes stay on it here; [`strip_param_attrs`] removes them.
fn param_mode(attrs: &[Attribute]) -> syn::Result<Mode> {
    let mut mode = Mode::Required;
    for attr in attrs {
        if attr.path().is_ident("optional") {
            if !matches!(mode, Mode::Required) {
                return Err(Error::new_spanned(attr, "an argument is optional or variadic once"));
            }
            mode = Mode::Optional;
            if !matches!(attr.meta, syn::Meta::Path(_)) {
                attr.parse_nested_meta(|meta| {
                    if meta.path.is_ident("default") {
                        mode = Mode::Default(Box::new(meta.value()?.parse()?));
                        Ok(())
                    } else {
                        Err(meta.error("expected `default = expr`"))
                    }
                })?;
            }
        } else if attr.path().is_ident("variadic") {
            if !matches!(mode, Mode::Required) {
                return Err(Error::new_spanned(attr, "an argument is optional or variadic once"));
            }
            attr.meta.require_path_only()?;
            mode = Mode::Variadic;
        } else if let Some(e) = reserved(attr, RESERVED_PARAM) {
            return Err(e);
        }
    }
    Ok(mode)
}

/// Removes the parameter attributes the macro read, on every method of the block. Rust has
/// no attribute of these names, so leaving them would not compile.
pub(crate) fn strip_param_attrs(block: &mut ItemImpl) {
    for item in &mut block.items {
        if let ImplItem::Fn(f) = item {
            for input in &mut f.sig.inputs {
                let attrs = match input {
                    FnArg::Receiver(r) => &mut r.attrs,
                    FnArg::Typed(t) => &mut t.attrs,
                };
                attrs.retain(|attr| {
                    !(attr.path().is_ident("optional")
                        || attr.path().is_ident("variadic")
                        || attr.path().is_ident("this")
                        || attr.path().is_ident("new_target")
                        || RESERVED_PARAM.iter().any(|(rust, _)| attr.path().is_ident(rust)))
                });
            }
        }
    }
}

/// The runtime parameter `R` of `&mut R::Scope<'_>` or `&mut <R as Runtime>::Scope<'_>`.
fn scope_type(ty: &Type) -> Option<&Ident> {
    let Type::Reference(r) = ty else {
        return None;
    };
    r.mutability?;
    let (rt, assoc) = projection(&r.elem)?;
    (assoc == "Scope").then_some(rt)
}

/// `R::Assoc<...>` or `<R as Trait>::Assoc<...>`, as (R, Assoc).
fn projection(ty: &Type) -> Option<(&Ident, &Ident)> {
    let Type::Path(TypePath { qself, path, .. }) = ty else {
        return None;
    };
    match qself {
        None => {
            let mut segments = path.segments.iter();
            let (first, last) = (segments.next()?, segments.next()?);
            if segments.next().is_some() || !first.arguments.is_empty() {
                return None;
            }
            Some((&first.ident, &last.ident))
        }
        Some(q) => {
            let Type::Path(TypePath {
                qself: None,
                path: base,
                ..
            }) = &*q.ty
            else {
                return None;
            };
            Some((base.get_ident()?, &path.segments.last()?.ident))
        }
    }
}

fn handle_type(ty: &Type, runtime: &Ident) -> Option<Handle> {
    let (rt, assoc) = projection(ty)?;
    if rt != runtime {
        return None;
    }
    match assoc.to_string().as_str() {
        "Value" => Some(Handle::Value),
        "Object" => Some(Handle::Object),
        "Function" => Some(Handle::Function),
        _ => None,
    }
}

/// The `T` of `Name<T>`, by the last path segment.
fn generic_arg<'a>(ty: &'a Type, name: &str) -> Option<&'a Type> {
    let Type::Path(TypePath { qself: None, path, .. }) = ty else {
        return None;
    };
    let last = path.segments.last()?;
    if last.ident != name {
        return None;
    }
    let PathArguments::AngleBracketed(args) = &last.arguments else {
        return None;
    };
    args.args.iter().find_map(|arg| match arg {
        GenericArgument::Type(t) => Some(t),
        _ => None,
    })
}

/// Whether `element`, the `T` of a `sequence<T>`, is a handle, also as `T?` and inside a
/// nested sequence (`sequence<sequence<any>>`).
fn holds_handles(element: &Type, runtime: &Ident) -> bool {
    let element = std_option_arg(element).unwrap_or(element);
    match std_vec_arg(element) {
        Some(inner) => holds_handles(inner, runtime),
        None => handle_type(element, runtime).is_some(),
    }
}

/// The `T` of `Vec<T>`, `std::vec::Vec<T>` or `alloc::vec::Vec<T>`.
fn std_vec_arg(ty: &Type) -> Option<&Type> {
    std_arg(ty, &["std", "alloc"], "vec", "Vec")
}

/// The `T` of `Option<T>`, `std::option::Option<T>` or `core::option::Option<T>`.
fn std_option_arg(ty: &Type) -> Option<&Type> {
    std_arg(ty, &["std", "core"], "option", "Option")
}

/// The `T` of the standard type `name`: by its bare name, or by its path in `module` of one
/// of `crates`.
fn std_arg<'a>(ty: &'a Type, crates: &[&str], module: &str, name: &str) -> Option<&'a Type> {
    let Type::Path(TypePath { qself: None, path, .. }) = ty else {
        return None;
    };
    let names: Vec<String> = path.segments.iter().map(|segment| segment.ident.to_string()).collect();
    let standard = match names.as_slice() {
        [bare] => bare == name && path.leading_colon.is_none(),
        [krate, m, n] => crates.contains(&krate.as_str()) && m == module && n == name,
        _ => false,
    };
    standard.then(|| generic_arg(ty, name)).flatten()
}

fn is_unit(ty: &Type) -> bool {
    matches!(ty, Type::Tuple(t) if t.elems.is_empty())
}

fn ret(output: &ReturnType, runtime: Option<&Ident>) -> syn::Result<Ret> {
    let ReturnType::Type(_, ty) = output else {
        return Ok(Ret {
            fallible: false,
            unit: true,
            handle: false,
            nullable: false,
            object: false,
        });
    };
    let (fallible, inner) = match (generic_arg(ty, "Result"), generic_arg(ty, "JsResult")) {
        (Some(inner), _) => {
            if !error_is_thrown(ty) {
                return Err(Error::new_spanned(
                    ty,
                    "a member throws with Result<T, Thrown> or JsResult<T>",
                ));
            }
            (true, inner)
        }
        (None, Some(inner)) => (true, inner),
        (None, None) => (false, &**ty),
    };
    let (inner, nullable) = match generic_arg(inner, "Option") {
        Some(t) => (t, true),
        None => (inner, false),
    };
    let handle = runtime.is_some_and(|rt| {
        projection(inner).is_some_and(|(r, assoc)| {
            r == rt
                && ["Value", "Object", "Function", "String", "Promise"]
                    .iter()
                    .any(|a| assoc == a)
        })
    });
    let object = runtime.is_some_and(|rt| handle_type(inner, rt) == Some(Handle::Object));
    Ok(Ret {
        fallible,
        unit: !nullable && is_unit(inner),
        nullable: nullable && handle,
        handle,
        object,
    })
}

/// The `E` of `Result<T, E>` is `Thrown`.
fn error_is_thrown(ty: &Type) -> bool {
    let Type::Path(TypePath { qself: None, path, .. }) = ty else {
        return false;
    };
    let Some(PathArguments::AngleBracketed(args)) = path.segments.last().map(|s| &s.arguments) else {
        return false;
    };
    match args.args.iter().nth(1) {
        Some(GenericArgument::Type(Type::Path(TypePath { qself: None, path, .. }))) => {
            path.segments.last().is_some_and(|s| s.ident == "Thrown")
        }
        _ => false,
    }
}

/// `tag_name` -> `tagName`.
pub(crate) fn camel_case(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut upper = false;
    for c in name.chars() {
        if c == '_' {
            upper = !out.is_empty();
        } else if upper {
            out.extend(c.to_uppercase());
            upper = false;
        } else {
            out.push(c);
        }
    }
    out
}
