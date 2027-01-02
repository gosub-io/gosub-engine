//! `#[derive(Trace)]`: a `Trace` impl that reports every field.

use proc_macro2::{Span, TokenStream, TokenTree};
use quote::{format_ident, quote};
use syn::{
    Data, DeriveInput, Error, Fields, GenericParam, Ident, Member, Type, TypeParamBound, WhereClause, WherePredicate,
};

pub(crate) fn derive(input: DeriveInput) -> syn::Result<TokenStream> {
    let no_slots = no_slots(&input.attrs)?;
    let runtime = runtime_param(&input)?;
    let r = runtime.clone().unwrap_or_else(|| unused_param(&input));

    let mut arms = Vec::new();
    let mut traced_types = Vec::new();
    match &input.data {
        Data::Struct(data) => arms.push(arm(&r, quote! { Self }, &data.fields, &mut traced_types)?),
        Data::Enum(data) => {
            for variant in &data.variants {
                not_here(&variant.attrs)?;
                let name = &variant.ident;
                arms.push(arm(&r, quote! { Self::#name }, &variant.fields, &mut traced_types)?);
            }
        }
        Data::Union(data) => {
            return Err(Error::new_spanned(
                data.union_token,
                "Trace cannot be derived for a union: which field to report is not known",
            ))
        }
    }

    // a type parameter that a reported field uses must be `Trace` itself; one only in a
    // skipped field gets no bound
    let mut bounds: Vec<WherePredicate> = Vec::new();
    for param in input.generics.type_params() {
        if Some(&param.ident) == runtime.as_ref() {
            continue;
        }
        let ident = &param.ident;
        if traced_types.iter().any(|ty| mentions(ty, ident)) {
            bounds.push(syn::parse_quote! { #ident: ::gosub_js::Trace<#r> });
        }
    }

    let mut generics = input.generics.clone();
    if runtime.is_none() {
        generics.params.push(syn::parse_quote! { #r: ::gosub_js::Runtime });
    }
    let (impl_generics, _, _) = generics.split_for_impl();
    let (_, ty_generics, _) = input.generics.split_for_impl();
    let mut where_clause = input.generics.where_clause.clone().unwrap_or_else(|| WhereClause {
        where_token: Default::default(),
        predicates: Default::default(),
    });
    where_clause.predicates.extend(bounds);

    let name = &input.ident;
    let tracer = if traced_types.is_empty() {
        quote! { _tracer }
    } else {
        quote! { tracer }
    };

    // `#[trace(no_slots)]` says `SLOTS` instead of computing it, for a type that contains
    // itself: the computed one would depend on itself. The claim is checked per field in
    // `trace`, which reads the fields' `SLOTS`, not the type's own.
    let (slots, checks) = if no_slots {
        let checks = traced_types.iter().map(|ty| {
            quote! {
                const {
                    ::core::assert!(
                        !<#ty as ::gosub_js::Trace<#r>>::SLOTS,
                        "#[trace(no_slots)] on a type with a field that can hold a Traced slot"
                    )
                };
            }
        });
        (quote! { false }, quote! { #(#checks)* })
    } else {
        (
            quote! { false #(|| <#traced_types as ::gosub_js::Trace<#r>>::SLOTS)* },
            TokenStream::new(),
        )
    };

    // the pin-project guard: a second impl of this trait for the type, so a `Drop` impl of
    // the type makes them conflict. `drop(&mut self)` could move a slot out of the data.
    let (own_impl_generics, _, own_where_clause) = input.generics.split_for_impl();
    let no_drop = quote! {
        const _: () = {
            trait MustNotImplDrop {}
            #[allow(drop_bounds)]
            impl<T: ::core::ops::Drop> MustNotImplDrop for T {}
            impl #own_impl_generics MustNotImplDrop for #name #ty_generics #own_where_clause {}
        };
    };

    Ok(quote! {
        // SAFETY: reports every field but those marked `#[trace(skip)]`, whose slots are
        // never marked and so never hold a value; no `Drop` impl moves a slot out (above)
        #[automatically_derived]
        unsafe impl #impl_generics ::gosub_js::Trace<#r> for #name #ty_generics #where_clause {
            const SLOTS: bool = #slots;

            fn trace(&self, #tracer: &mut <#r as ::gosub_js::Runtime>::Tracer<'_>) {
                #checks
                match *self {
                    #(#arms)*
                }
            }
        }

        #no_drop
    })
}

/// The type parameter bounded by `Runtime`, if the type has one: the slots in it are
/// `Traced<R>` of that one, so the impl is for it alone.
fn runtime_param(input: &DeriveInput) -> syn::Result<Option<Ident>> {
    let mut found: Vec<&Ident> = Vec::new();
    for param in &input.generics.params {
        if let GenericParam::Type(param) = param {
            if param.bounds.iter().any(is_runtime) && !found.contains(&&param.ident) {
                found.push(&param.ident);
            }
        }
    }
    if let Some(where_clause) = &input.generics.where_clause {
        for predicate in &where_clause.predicates {
            let WherePredicate::Type(predicate) = predicate else {
                continue;
            };
            let Type::Path(ty) = &predicate.bounded_ty else {
                continue;
            };
            let Some(ident) = ty.path.get_ident() else {
                continue;
            };
            let is_param = input.generics.type_params().any(|param| &param.ident == ident);
            if is_param && predicate.bounds.iter().any(is_runtime) && !found.contains(&ident) {
                found.push(ident);
            }
        }
    }
    match found.as_slice() {
        [] => Ok(None),
        [one] => Ok(Some((*one).clone())),
        [_, second, ..] => Err(Error::new_spanned(
            second,
            "Trace is derived for one runtime: this type has two parameters bounded by Runtime",
        )),
    }
}

/// A name for the runtime parameter the impl adds: `__R`, or `__R1`, `__R2`... when the type
/// already has a parameter of that name.
fn unused_param(input: &DeriveInput) -> Ident {
    let taken: Vec<&Ident> = input
        .generics
        .params
        .iter()
        .filter_map(|param| match param {
            GenericParam::Type(param) => Some(&param.ident),
            GenericParam::Const(param) => Some(&param.ident),
            GenericParam::Lifetime(_) => None,
        })
        .collect();
    let mut ident = Ident::new("__R", Span::call_site());
    let mut n = 0u32;
    while taken.contains(&&ident) {
        n += 1;
        ident = format_ident!("__R{}", n);
    }
    ident
}

fn is_runtime(bound: &TypeParamBound) -> bool {
    match bound {
        TypeParamBound::Trait(bound) => bound
            .path
            .segments
            .last()
            .is_some_and(|segment| segment.ident == "Runtime"),
        _ => false,
    }
}

/// The match arm of a struct or a variant: binds the reported fields and traces them.
fn arm(r: &Ident, path: TokenStream, fields: &Fields, traced_types: &mut Vec<Type>) -> syn::Result<TokenStream> {
    let mut bindings = Vec::new();
    let mut calls = Vec::new();
    for (index, field) in fields.iter().enumerate() {
        if skipped(&field.attrs)? {
            continue;
        }
        let member = match &field.ident {
            Some(ident) => Member::Named(ident.clone()),
            None => Member::Unnamed(index.into()),
        };
        let binding = format_ident!("__field{}", index);
        bindings.push(quote! { #member: ref #binding });
        calls.push(quote! { ::gosub_js::Trace::<#r>::trace(#binding, tracer); });
        traced_types.push(field.ty.clone());
    }
    Ok(quote! {
        #path { #(#bindings,)* .. } => { #(#calls)* }
    })
}

/// Whether the field carries `#[trace(skip)]`. Any other `#[trace(...)]` is an error.
fn skipped(attrs: &[syn::Attribute]) -> syn::Result<bool> {
    let mut skip = false;
    for attr in attrs.iter().filter(|attr| attr.path().is_ident("trace")) {
        let mut empty = true;
        attr.parse_nested_meta(|meta| {
            empty = false;
            if meta.path.is_ident("skip") {
                skip = true;
                Ok(())
            } else {
                Err(meta.error("unknown trace attribute: only #[trace(skip)] exists"))
            }
        })?;
        if empty {
            return Err(Error::new_spanned(
                attr,
                "an empty #[trace()]: only #[trace(skip)] exists",
            ));
        }
    }
    Ok(skip)
}

/// Whether the type carries `#[trace(no_slots)]`. Anything else in a `#[trace(...)]` on the
/// type is an error, as on a variant.
fn no_slots(attrs: &[syn::Attribute]) -> syn::Result<bool> {
    let mut no_slots = false;
    for attr in attrs.iter().filter(|attr| attr.path().is_ident("trace")) {
        let mut empty = true;
        attr.parse_nested_meta(|meta| {
            empty = false;
            if meta.path.is_ident("no_slots") {
                no_slots = true;
                Ok(())
            } else {
                Err(Error::new_spanned(
                    attr,
                    "#[trace(...)] goes on a field; on the type only #[trace(no_slots)] exists",
                ))
            }
        })?;
        if empty {
            return Err(Error::new_spanned(
                attr,
                "an empty #[trace()]: on the type only #[trace(no_slots)] exists",
            ));
        }
    }
    Ok(no_slots)
}

/// `#[trace(...)]` on a variant, where it would do nothing: an error, so that a
/// `#[trace(skip)]` meant for a variant's fields is not taken as done.
fn not_here(attrs: &[syn::Attribute]) -> syn::Result<()> {
    match attrs.iter().find(|attr| attr.path().is_ident("trace")) {
        Some(attr) => Err(Error::new_spanned(attr, "#[trace(...)] goes on a field")),
        None => Ok(()),
    }
}

/// Whether `ident` occurs anywhere in `ty`.
fn mentions(ty: &Type, ident: &Ident) -> bool {
    fn walk(tokens: TokenStream, ident: &Ident) -> bool {
        tokens.into_iter().any(|token| match token {
            TokenTree::Ident(found) => &found == ident,
            TokenTree::Group(group) => walk(group.stream(), ident),
            _ => false,
        })
    }
    walk(quote! { #ty }, ident)
}
