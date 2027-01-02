//! The `Class` impl, or the `Namespace` impl, and the natives of an [`Interface`].
//!
//! Everything generated sits in a `const _: () = { ... };` next to the block: the natives
//! are private to it, and no name of the user's module is shadowed. Paths into `gosub_js`
//! are absolute. The one exception is a default argument: its expression is the user's,
//! so it is evaluated in a hidden function on the interface type, outside that block, where
//! it sees what the impl block sees and none of the generated names.

use proc_macro2::{Literal, TokenStream};
use quote::{format_ident, quote, quote_spanned, ToTokens};
use syn::ext::IdentExt;
use syn::spanned::Spanned;
use syn::{Attribute, Ident};

use crate::parse::{Definition, Handle, Interface, JsArg, Member, Method, Mode, Param, Receiver};

pub(crate) fn generate(interface: &Interface) -> TokenStream {
    let ty = &interface.ty;
    let name = &interface.name;

    let data = match (&interface.data, &interface.extends) {
        (Some(data), _) => data.to_token_stream(),
        (None, Some(parent)) => quote! { <#parent as ::gosub_js::Class<R>>::Data },
        (None, None) => quote! { Self },
    };
    // the data holds the parent's, or is it (`Embeds` for every type to itself): a compile
    // error otherwise, at the `data` argument where there is one
    let parent = interface.extends.as_ref().map(|parent| {
        let span = interface
            .data
            .as_ref()
            .map_or_else(|| parent.span(), |data| data.span());
        let upcast = quote_spanned! {span=>
            ::core::option::Option::Some(::gosub_js::upcast::<R, Self, #parent>)
        };
        quote! {
            const PARENT: ::core::option::Option<fn() -> ::gosub_js::ClassInfo<R>> =
                ::core::option::Option::Some(::gosub_js::class_info::<R, #parent>);
            const UPCAST: ::core::option::Option<::gosub_js::Upcast> = #upcast;
        }
    });
    let intrinsic_parent = interface.prototype.as_ref().map(|intrinsic| {
        quote! {
            const INTRINSIC_PARENT: ::core::option::Option<::gosub_js::Intrinsic> =
                ::core::option::Option::Some(::gosub_js::Intrinsic::#intrinsic);
        }
    });

    let mut natives = Vec::new();
    let mut defaults = Vec::new();
    let mut members = Vec::new();
    let mut statics = Vec::new();

    // more than one only under different #[cfg]s; where two are configured in, a clash
    // fails the build
    let constructors: Vec<TokenStream> = interface
        .constructors
        .iter()
        .map(|method| {
            let label = format!("{name} constructor");
            natives.push(native(
                &format_ident!("construct"),
                interface,
                method,
                Role::Constructor,
                &label,
                &method.cfgs,
                &mut defaults,
            ));
            let length = Literal::u32_unsuffixed(method.length());
            let cfgs = &method.cfgs;
            quote! {
                #(#cfgs)*
                const CONSTRUCTOR: ::gosub_js::Constructor<R> =
                    ::gosub_js::Constructor::Native { length: #length, call: construct::<R> };
            }
        })
        .collect();

    for member in &interface.members {
        let (entry, is_static) = match member {
            Member::Operation {
                name: js_name,
                is_static,
                unforgeable,
                method,
            } => {
                let f = format_ident!("op_{}", method.ident.unraw());
                let label = format!("{name}.{js_name}");
                natives.push(native(
                    &f,
                    interface,
                    method,
                    Role::Operation,
                    &label,
                    &method.cfgs,
                    &mut defaults,
                ));
                let length = Literal::u32_unsuffixed(method.length());
                let entry = if *unforgeable {
                    quote! {
                        ::gosub_js::Member::Operation {
                            name: #js_name,
                            length: #length,
                            call: #f::<R>,
                            flags: UNFORGEABLE,
                            fast: ::core::option::Option::None,
                        }
                    }
                } else {
                    quote! { ::gosub_js::Member::operation(#js_name, #length, #f::<R>) }
                };
                (with_cfgs(&method.cfgs, entry), *is_static)
            }
            Member::Attribute {
                name: js_name,
                is_static,
                unforgeable,
                same_object,
                get,
                set,
            } => {
                let getter = format_ident!("get_{}", get.ident.unraw());
                let label = format!("{name}.{js_name}");
                natives.push(native(
                    &getter,
                    interface,
                    get,
                    Role::Getter(same_object.as_ref()),
                    &label,
                    &get.cfgs,
                    &mut defaults,
                ));
                let setter = set.as_ref().map(|set| {
                    let f = format_ident!("{}", set.ident.unraw());
                    natives.push(native(
                        &f,
                        interface,
                        set,
                        Role::Setter,
                        &format!("{label} setter"),
                        &get.cfgs,
                        &mut defaults,
                    ));
                    f
                });
                let entry = match (setter, *unforgeable) {
                    (Some(setter), false) => {
                        quote! { ::gosub_js::Member::attribute(#js_name, #getter::<R>, #setter::<R>) }
                    }
                    (None, false) => quote! { ::gosub_js::Member::readonly_attribute(#js_name, #getter::<R>) },
                    (setter, true) => {
                        let set = match setter {
                            Some(f) => quote! { ::core::option::Option::Some(#f::<R>) },
                            None => quote! { ::core::option::Option::None },
                        };
                        quote! {
                            ::gosub_js::Member::Attribute {
                                name: #js_name,
                                get: #getter::<R>,
                                set: #set,
                                flags: UNFORGEABLE,
                                fast: ::core::option::Option::None,
                            }
                        }
                    }
                };
                (with_cfgs(&get.cfgs, entry), *is_static)
            }
            Member::Constant {
                name: js_name,
                ident,
                boolean,
                cfgs,
            } => {
                let value = if *boolean {
                    quote! { ::gosub_js::Constant::Bool(#ty::#ident) }
                } else {
                    quote! { ::gosub_js::Constant::Number(#ty::#ident as f64) }
                };
                let entry = quote! { ::gosub_js::Member::constant(#js_name, #value) };
                (with_cfgs(cfgs, entry), false)
            }
        };
        if is_static {
            statics.push(entry);
        } else {
            members.push(entry);
        }
    }

    let members = (!members.is_empty()).then(|| {
        quote! { const MEMBERS: &'static [::gosub_js::Member<R>] = &[#(#members),*]; }
    });
    let statics = (!statics.is_empty()).then(|| {
        quote! { const STATICS: &'static [::gosub_js::Member<R>] = &[#(#statics),*]; }
    });
    let unforgeable = interface
        .members
        .iter()
        .any(|m| {
            matches!(
                m,
                Member::Operation { unforgeable: true, .. } | Member::Attribute { unforgeable: true, .. }
            )
        })
        .then(|| {
            quote! {
                // dead where the members that use it are configured out
                #[allow(dead_code)]
                const UNFORGEABLE: ::gosub_js::MemberFlags =
                    ::gosub_js::MemberFlags { unforgeable: true, ..::gosub_js::MemberFlags::NONE };
            }
        });
    let receiver = interface.has_receiver().then(|| match interface.definition {
        // a namespace's members have no receiver: their data is the realm's
        Definition::Namespace => {
            let message = format!("{name}: the namespace is not set up in this realm");
            quote! {
                // dead where the members are configured out
                #[allow(dead_code)]
                fn receiver<'s, R: ::gosub_js::Runtime>(
                    s: &mut R::Scope<'s>,
                    _args: &::gosub_js::Args<'s, R>,
                ) -> ::gosub_js::JsResult<&'s <#ty as ::gosub_js::Namespace<R>>::Data> {
                    match s.namespace::<#ty>() {
                        ::core::option::Option::Some(data) => ::core::result::Result::Ok(data),
                        ::core::option::Option::None => ::core::result::Result::Err(
                            s.throw_error(::gosub_js::ErrorKind::TypeError, #message),
                        ),
                    }
                }
            }
        }
        Definition::Interface => quote! {
            // dead where the regular members are configured out
            #[allow(dead_code)]
            fn receiver<'s, R: ::gosub_js::Runtime>(
                s: &mut R::Scope<'s>,
                args: &::gosub_js::Args<'s, R>,
            ) -> ::gosub_js::JsResult<&'s <#ty as ::gosub_js::Class<R>>::Data> {
                let this = args.this();
                match s.as_object(this).and_then(|object| s.unwrap::<#ty>(object)) {
                    ::core::option::Option::Some(data) => ::core::result::Result::Ok(data),
                    ::core::option::Option::None => ::core::result::Result::Err(
                        s.throw_error(::gosub_js::ErrorKind::TypeError, "Illegal invocation"),
                    ),
                }
            }
        },
    });

    let defaults = (!defaults.is_empty()).then(|| {
        quote! {
            impl #ty {
                #(#defaults)*
            }
        }
    });

    let clashes = interface.clashes.iter().map(|clash| {
        let predicates = clash.cfgs.iter().filter_map(|cfg| cfg.parse_args::<TokenStream>().ok());
        let message = &clash.message;
        quote! {
            #[cfg(all(#(#predicates),*))]
            ::std::compile_error!(#message);
        }
    });

    // parse leaves a namespace no parent, constructor or statics
    let definition = match interface.definition {
        Definition::Interface => quote! {
            impl<R: ::gosub_js::Runtime> ::gosub_js::Class<R> for #ty {
                type Data = #data;
                const NAME: &'static str = #name;
                #parent
                #intrinsic_parent
                #(#constructors)*
                #members
                #statics
            }
        },
        Definition::Namespace => {
            let empty_prototype = interface
                .empty_prototype
                .then(|| quote! { const EMPTY_PROTOTYPE: bool = true; });
            quote! {
                impl<R: ::gosub_js::Runtime> ::gosub_js::Namespace<R> for #ty {
                    type Data = #data;
                    const NAME: &'static str = #name;
                    #members
                    #empty_prototype
                }
            }
        }
    };

    quote! {
        #defaults
        #(#clashes)*

        const _: () = {
            // unused by a class with no natives, constants only
            #[allow(unused_imports)]
            use ::gosub_js::Scope as _;

            #definition

            #unforgeable
            #receiver
            #(#natives)*
        };
    }
}

#[derive(Clone, Copy)]
enum Role<'a> {
    Constructor,
    Operation,
    /// With the `[SameObject]` cache field.
    Getter(Option<&'a Ident>),
    Setter,
}

/// A native: `fn f<'s, R>(s, args) -> JsResult<R::Value<'s>>` that checks the receiver and
/// the argument count, converts the arguments, calls `method` and converts what it returns.
/// The functions its default arguments need go to `defaults`.
fn native(
    f: &Ident,
    interface: &Interface,
    method: &Method,
    role: Role<'_>,
    label: &str,
    cfgs: &[Attribute],
    defaults: &mut Vec<TokenStream>,
) -> TokenStream {
    let ty = &interface.ty;
    let mut body = Vec::new();

    if let Role::Constructor = role {
        let message = format!("{label}: 'new' is required");
        body.push(quote! {
            if args.new_target().is_none() {
                return ::core::result::Result::Err(s.throw_error(::gosub_js::ErrorKind::TypeError, #message));
            }
        });
    }
    let this = (method.receiver != Receiver::None).then(|| quote! { let this = receiver::<R>(s, args)?; });
    // a setter has no count check: WebIDL's attribute setter steps take undefined for a
    // missing value, after the receiver check
    let required = match role {
        Role::Setter => 0,
        _ => method.length(),
    };
    let count = (required > 0).then(|| {
        let plural = if required == 1 { "" } else { "s" };
        let message = format!("{label}: at least {required} argument{plural} required");
        let required = Literal::u32_unsuffixed(required);
        quote! {
            if args.len() < #required {
                return ::core::result::Result::Err(s.throw_error(::gosub_js::ErrorKind::TypeError, #message));
            }
        }
    });
    body.extend(this.into_iter().chain(count));
    if let Role::Getter(Some(field)) = role {
        body.push(quote! {
            let cache = ::core::pin::Pin::as_ref(&this.#field);
            if let ::core::option::Option::Some(value) = s.load(cache) {
                return ::core::result::Result::Ok(value);
            }
        });
    }

    let mut call_args = Vec::new();
    if method.receiver != Receiver::None {
        call_args.push(quote! { this });
    }
    let mut index = 0usize;
    for param in &method.params {
        match param {
            Param::Scope => call_args.push(quote! { s }),
            // the receiver check above passed, so it is an object
            Param::This => {
                body.push(quote! {
                    let ::core::option::Option::Some(this_object) = s.as_object(args.this()) else {
                        return ::core::result::Result::Err(
                            s.throw_error(::gosub_js::ErrorKind::TypeError, "Illegal invocation"),
                        );
                    };
                });
                call_args.push(quote! { this_object });
            }
            // only a constructor takes it, and its native checked `new` above
            Param::NewTarget => {
                body.push(quote! {
                    let ::core::option::Option::Some(new_target) = args.new_target() else {
                        return ::core::result::Result::Err(
                            s.throw_error(::gosub_js::ErrorKind::TypeError, "Illegal constructor: use 'new'"),
                        );
                    };
                });
                call_args.push(quote! { new_target });
            }
            Param::Js(arg) => {
                let local = format_ident!("a{}", index);
                let default = default_fn(f, index, interface, method, arg, cfgs, defaults);
                let value = convert_arg(arg, index, label, default);
                body.push(quote! { let #local = #value; });
                call_args.push(quote! { #local });
                index += 1;
            }
        }
    }

    let ident = &method.ident;
    let turbofish = method.runtime.as_ref().map(|_| quote! { ::<R> });
    let call = quote_spanned! {ident.span()=> #ty::#ident #turbofish(#(#call_args),*) };
    // parse goes by the name `Thrown`; `?` alone would take any error that converts into it
    let call = if method.ret.fallible {
        quote_spanned! {ident.span()=> ::core::convert::identity::<::gosub_js::JsResult<_>>(#call)? }
    } else {
        call
    };

    let end = match role {
        // the instance itself, made by the constructor to store JS values in its slots
        Role::Constructor if method.ret.handle => quote! {
            let object = #call;
            ::core::result::Result::Ok(object.into())
        },
        Role::Constructor => quote! {
            let data = #call;
            let object = s.new_instance::<#ty>(data)?;
            ::core::result::Result::Ok(object.into())
        },
        Role::Setter => quote! {
            #call;
            ::core::result::Result::Ok(s.undefined())
        },
        // never nullable: parse rejects an `Option` for [SameObject]
        Role::Getter(Some(_)) => {
            let value = if method.ret.handle {
                quote! { ret.into() }
            } else {
                quote! { <_ as ::gosub_js::IntoJs<'s, R>>::into_js(ret, s)? }
            };
            quote! {
                let ret = #call;
                let value: R::Value<'s> = #value;
                // the getter may have run script that read this attribute: what that read
                // cached is the object
                if let ::core::option::Option::Some(cached) = s.load(cache) {
                    return ::core::result::Result::Ok(cached);
                }
                s.store(cache, ::core::option::Option::Some(value));
                ::core::result::Result::Ok(value)
            }
        }
        Role::Operation | Role::Getter(None) if method.ret.unit => quote! {
            #call;
            ::core::result::Result::Ok(s.undefined())
        },
        Role::Operation | Role::Getter(None) => {
            let value = to_value(method, quote! { ret });
            quote! {
                let ret = #call;
                #value
            }
        }
    };

    quote! {
        #(#cfgs)*
        fn #f<'s, R: ::gosub_js::Runtime>(
            s: &mut R::Scope<'s>,
            args: &::gosub_js::Args<'s, R>,
        ) -> ::gosub_js::JsResult<R::Value<'s>> {
            #(#body)*
            #end
        }
    }
}

/// `ret` as a `JsResult` of a JS value: a handle through `Into`, anything else through
/// `IntoJs`.
fn to_value(method: &Method, ret: TokenStream) -> TokenStream {
    if method.ret.nullable {
        quote! {
            match #ret {
                ::core::option::Option::Some(handle) => ::core::result::Result::Ok(handle.into()),
                ::core::option::Option::None => ::core::result::Result::Ok(s.null()),
            }
        }
    } else if method.ret.handle {
        quote! { ::core::result::Result::Ok(#ret.into()) }
    } else {
        quote! { <_ as ::gosub_js::IntoJs<'s, R>>::into_js(#ret, s) }
    }
}

/// `entry`, configured as its member is.
fn with_cfgs(cfgs: &[Attribute], entry: TokenStream) -> TokenStream {
    quote! { #(#cfgs)* #entry }
}

/// For a default argument: the hidden function on the interface type that evaluates its
/// expression, pushed to `defaults`, and the call of it.
fn default_fn(
    native: &Ident,
    index: usize,
    interface: &Interface,
    method: &Method,
    arg: &JsArg,
    cfgs: &[Attribute],
    defaults: &mut Vec<TokenStream>,
) -> Option<TokenStream> {
    let Mode::Default(expr) = &arg.mode else {
        return None;
    };
    let ty = &interface.ty;
    let f = format_ident!("__gosub_js_default_{}_{}", native, index);
    let rust_ty = &arg.ty;
    let (generics, _, where_clause) = method.generics.split_for_impl();
    // a string literal is a DOMString default, `optional DOMString x = "..."`
    let body = match &**expr {
        syn::Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Str(_), ..
        }) => quote! { ::core::convert::Into::into(#expr) },
        other => other.to_token_stream(),
    };
    // the name holds the method's, which need not be snake case; the generics are the
    // method's, which the expression need not use
    defaults.push(quote_spanned! {expr.span()=>
        #(#cfgs)*
        #[doc(hidden)]
        #[allow(non_snake_case, clippy::extra_unused_lifetimes, clippy::extra_unused_type_parameters)]
        fn #f #generics () -> #rust_ty #where_clause {
            #body
        }
    });
    let turbofish = method.runtime.as_ref().map(|_| quote! { ::<R> });
    Some(quote! { #ty::#f #turbofish () })
}

/// The expression that gives JS argument `index` as the Rust argument. `default` is the
/// value of a default argument.
fn convert_arg(arg: &JsArg, index: usize, label: &str, default: Option<TokenStream>) -> TokenStream {
    let position = index + 1;
    let first = index == 0;
    let index = Literal::usize_unsuffixed(index);
    let capacity = match first {
        true => quote! { args.len() },
        false => quote! { args.len().saturating_sub(#index) },
    };
    // the argument's position; of a variadic one, the position of the element
    let not_a = |what: &str| -> TokenStream {
        match arg.mode {
            // the label is a value, not part of the format string: a JS name may hold braces
            Mode::Variadic => {
                let format = format!("{{}}: argument {{}} is not {what}");
                quote! { &::std::format!(#format, #label, index + 1) }
            }
            _ => {
                let message = format!("{label}: argument {position} is not {what}");
                quote! { #message }
            }
        }
    };
    let convert = |value: TokenStream| -> TokenStream {
        match arg.handle {
            None => quote! { <_ as ::gosub_js::FromJs<'s, R>>::from_js(s, #value)? },
            Some(Handle::Value) => value,
            Some(Handle::Object) => {
                let message = not_a("an object");
                quote! {
                    match s.as_object(#value) {
                        ::core::option::Option::Some(object) => object,
                        ::core::option::Option::None => return ::core::result::Result::Err(
                            s.throw_error(::gosub_js::ErrorKind::TypeError, #message),
                        ),
                    }
                }
            }
            Some(Handle::Function) => {
                let message = not_a("a function");
                quote! {
                    match s.as_function(#value) {
                        ::core::option::Option::Some(function) => function,
                        ::core::option::Option::None => return ::core::result::Result::Err(
                            s.throw_error(::gosub_js::ErrorKind::TypeError, #message),
                        ),
                    }
                }
            }
        }
    };
    // `T?` of a handle: null and undefined are `None`
    let one = |value: TokenStream| -> TokenStream {
        if !arg.nullable {
            return convert(value);
        }
        let converted = convert(quote! { value });
        quote! {{
            let value = #value;
            match s.kind(value) {
                ::gosub_js::ValueKind::Null | ::gosub_js::ValueKind::Undefined => ::core::option::Option::None,
                _ => ::core::option::Option::Some(#converted),
            }
        }}
    };

    match &arg.mode {
        Mode::Required => one(quote! { args.get(#index) }),
        Mode::Optional => {
            let value = one(quote! { value });
            quote! {{
                let value = args.get(#index);
                if s.kind(value) == ::gosub_js::ValueKind::Undefined {
                    ::core::option::Option::None
                } else {
                    ::core::option::Option::Some(#value)
                }
            }}
        }
        Mode::Default(_) => {
            let value = one(quote! { value });
            quote! {{
                let value = args.get(#index);
                if s.kind(value) == ::gosub_js::ValueKind::Undefined {
                    #default
                } else {
                    #value
                }
            }}
        }
        Mode::Variadic => {
            let value = one(quote! { args.get(index) });
            quote! {{
                let mut values = ::std::vec::Vec::with_capacity(#capacity);
                for index in #index..args.len() {
                    values.push(#value);
                }
                values
            }}
        }
    }
}
