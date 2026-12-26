//! Procedural macros for [`rspc`].
//!
//! Provides `#[derive(Tag)]`, enforcing enum-only compile-time checked hierarchical
//! freshness tags (forbidding raw strings and arbitrary structs).
#![forbid(unsafe_code)]

use proc_macro::TokenStream;
use quote::{format_ident, quote};
use syn::{
    Data, DeriveInput, Error, Fields, LitStr, Path, Result, parse_macro_input, spanned::Spanned,
};

/// Derive `rspc::Tag` and `rspc::freshness::TagSegment` for an **enum**.
///
/// Strings and structs are rejected at compile time. Every variant field must implement
/// `rspc::freshness::TagSegment`, which you can implement for your own ID types.
///
/// # Attributes
/// - `#[tag(name = "...")]` on the enum or a variant overrides its encoded segment name.
/// - `#[tag(all)]` on a unit variant marks it as the wildcard root for this enum (emits zero extra
///   segments, matching every other variant of this enum via hierarchical prefix matching).
/// - `#[tag(crate = path::to::rspc)]` overrides the path to the `rspc` crate.
#[proc_macro_derive(Tag, attributes(tag))]
pub fn derive_tag(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    match expand_tag(input) {
        Ok(tokens) => tokens.into(),
        Err(err) => err.to_compile_error().into(),
    }
}

#[derive(Default)]
struct TagAttrs {
    all: bool,
    name: Option<LitStr>,
    krate: Option<Path>,
}

fn parse_tag_attrs(attrs: &[syn::Attribute], container: bool) -> Result<TagAttrs> {
    let mut parsed = TagAttrs::default();
    for attr in attrs.iter().filter(|a| a.path().is_ident("tag")) {
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("name") {
                let value: LitStr = meta.value()?.parse()?;
                if value.value().is_empty() {
                    return Err(Error::new(value.span(), "tag name cannot be empty"));
                }
                parsed.name = Some(value);
            } else if container && meta.path.is_ident("crate") {
                parsed.krate = Some(meta.value()?.parse()?);
            } else if !container && meta.path.is_ident("all") {
                parsed.all = true;
            } else {
                let expected = if container {
                    "expected `name = \"...\"` or `crate = ...`"
                } else {
                    "expected `all` or `name = \"...\"`"
                };
                return Err(meta.error(expected));
            }
            Ok(())
        })?;
    }
    Ok(parsed)
}

fn expand_tag(input: DeriveInput) -> Result<proc_macro2::TokenStream> {
    let Data::Enum(enum_data) = &input.data else {
        return Err(Error::new(
            input.ident.span(),
            "`#[derive(Tag)]` can only be derived on an enum (strings and structs are forbidden)",
        ));
    };
    if enum_data.variants.is_empty() {
        return Err(Error::new(
            input.ident.span(),
            "`#[derive(Tag)]` requires an enum with at least one variant",
        ));
    }

    let container = parse_tag_attrs(&input.attrs, true)?;
    let krate = container.krate.unwrap_or_else(|| syn::parse_quote!(::rspc));
    let ident = &input.ident;
    let root_name = container
        .name
        .map_or_else(|| ident.to_string(), |s| s.value());

    let mut arms = Vec::with_capacity(enum_data.variants.len());
    let mut has_all = false;

    for variant in &enum_data.variants {
        let v_attrs = parse_tag_attrs(&variant.attrs, false)?;
        let v_ident = &variant.ident;

        if v_attrs.all {
            if has_all {
                return Err(Error::new(
                    v_ident.span(),
                    "only one `#[tag(all)]` variant is permitted per enum",
                ));
            }
            if !matches!(variant.fields, Fields::Unit) {
                return Err(Error::new(
                    variant.span(),
                    "`#[tag(all)]` is only allowed on unit variants",
                ));
            }
            if v_attrs.name.is_some() {
                return Err(Error::new(
                    v_ident.span(),
                    "`#[tag(all)]` cannot be combined with `name = \"...\"`",
                ));
            }
            has_all = true;
            arms.push(quote! { Self::#v_ident => {} });
            continue;
        }

        let seg_name = v_attrs
            .name
            .map_or_else(|| v_ident.to_string(), |s| s.value());
        let (pattern, bindings): (proc_macro2::TokenStream, Vec<syn::Ident>) = match &variant.fields
        {
            Fields::Unit => (quote! { Self::#v_ident }, Vec::new()),
            Fields::Unnamed(fields) => {
                let ids: Vec<_> = (0..fields.unnamed.len())
                    .map(|i| format_ident!("__f{i}"))
                    .collect();
                (quote! { Self::#v_ident(#(#ids),*) }, ids)
            }
            Fields::Named(fields) => {
                let ids: Vec<_> = fields
                    .named
                    .iter()
                    .filter_map(|f| f.ident.clone())
                    .collect();
                (quote! { Self::#v_ident { #(#ids),* } }, ids)
            }
        };
        arms.push(quote! {
            #pattern => {
                __out.push_segment(#seg_name);
                #(#krate::__private::TagSegment::write_segment(#bindings, __out);)*
            }
        });
    }

    let mut generics = input.generics.clone();
    {
        let where_clause = generics.make_where_clause();
        for ty_param in input.generics.type_params() {
            let ty_ident = &ty_param.ident;
            where_clause
                .predicates
                .push(syn::parse_quote!(#ty_ident: #krate::__private::TagSegment));
        }
    }
    let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();

    Ok(quote! {
        impl #impl_generics #krate::__private::SealedTag for #ident #ty_generics #where_clause {}

        impl #impl_generics #krate::__private::Tag for #ident #ty_generics #where_clause {
            const ROOT_NAME: &'static str = #root_name;

            fn write_tag(&self, __out: &mut #krate::__private::TagPath) {
                __out.push_segment(Self::ROOT_NAME);
                match self {
                    #(#arms)*
                }
            }
        }

        impl #impl_generics #krate::__private::TagSegment for #ident #ty_generics #where_clause {
            fn write_segment(&self, __out: &mut #krate::__private::TagPath) {
                match self {
                    #(#arms)*
                }
            }
        }
    })
}
