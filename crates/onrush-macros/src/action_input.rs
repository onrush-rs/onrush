//! `#[derive(ActionInput)]`: a struct of action arguments (ADR 0004).
//!
//! ```ignore
//! /// Why a post is archived.
//! #[derive(onrush::ActionInput)]
//! pub struct ArchiveInput {
//!     /// Shown in the audit log.
//!     #[rush(max_length = 500)]
//!     reason: String,
//!     /// Tell the author by mail.
//!     notify: bool,
//!     /// Bring the post back on this date.
//!     #[rush(datetime)]
//!     until: Option<i64>,
//! }
//! ```
//!
//! The derive emits `impl ActionInput`: one const `InputSchema` (plain data), a reader from the
//! changeset that the engine validated, and the by-name read of the `Secret` fields. The cast and
//! the per-field rules run in the engine, from the schema data, through the same `Changeset`
//! methods that `#[derive(Resource)]` uses.
//!
//! Every refusal is a compile error at the author's own tokens.

use proc_macro2::{Span, TokenStream as TokenStream2};
use quote::{quote, quote_spanned};
use syn::spanned::Spanned;
use syn::{Data, DeriveInput, Fields, LitInt, Type};

use crate::describe;

/// The valid `#[rush(..)]` attributes of an input field.
const FIELD_ATTRS: &[&str] = &[
    "min_length",
    "max_length",
    "min",
    "max",
    "email",
    "url",
    "one_of",
    "textarea",
    "scale",
    "datetime",
    "decimal",
    "references",
    "title",
    "choices",
];

/// Column attributes: valid on a resource, refused here with the reason.
const COLUMN_ATTRS: &[&str] = &[
    "readonly",
    "private",
    "actor",
    "skip",
    "parent",
    "created_at",
    "updated_at",
    "soft_delete",
    "attachment",
];

/// Toasty attributes: an input is not a model.
const TOASTY_ATTRS: &[&str] = &[
    "key",
    "auto",
    "unique",
    "index",
    "column",
    "belongs_to",
    "has_many",
    "has_one",
    "serialize",
    "default",
    "update",
];

#[derive(Default)]
struct InField {
    min_len: Option<(usize, Span)>,
    max_len: Option<(usize, Span)>,
    min: Option<(i64, Span)>,
    max: Option<(i64, Span)>,
    /// The bounds of a `Decimal` field, as exact decimal text.
    min_dec: Option<(String, Span)>,
    max_dec: Option<(String, Span)>,
    email: Option<Span>,
    url: Option<Span>,
    one_of: Option<(Vec<String>, Span)>,
    textarea: Option<Span>,
    /// `scale = N` on a `Decimal` input: exactly `N` decimal places.
    scale: Option<(u32, Span)>,
    datetime: Option<Span>,
    decimal: Option<Span>,
    /// `references = Product`: the resource this input names (ADR 0011).
    references: Option<(syn::Path, Span)>,
    /// `title = "Quantity"`: the display name of the input (ADR 0028).
    title: Option<(String, Span)>,
    /// `choices = path::fn`: `fn(&Actor) -> Filter<Target>`, the rows of the `<select>` of a
    /// `references` input (ADR 0028).
    choices: Option<(syn::Path, Span)>,
}

/// How the type is spelled: what the derive can decide without the trait system.
struct Spelled {
    /// `Option<..>`.
    nullable: bool,
    /// The inner type of an `Option`, else the type itself.
    inner: Type,
    /// `Secret`.
    secret: bool,
}

/// The hint for `#[rush(decimal)]` on a `Decimal` field.
const DECIMAL_ON_DECIMAL: &str = "#[rush(decimal)] marks an `i64` column of minor units (cents). \
     A `Decimal` field is already exact and needs no marker: drop `#[rush(decimal)]`, or declare \
     the field as `i64` to keep cents";

fn spell(ty: &Type) -> Spelled {
    if let Type::Path(tp) = ty
        && let Some(seg) = tp.path.segments.last()
        && seg.ident == "Option"
        && let syn::PathArguments::AngleBracketed(args) = &seg.arguments
        && let Some(syn::GenericArgument::Type(inner)) = args.args.first()
    {
        let secret = last_ident(inner).is_some_and(|i| i == "Secret");
        return Spelled {
            nullable: true,
            inner: inner.clone(),
            secret,
        };
    }
    Spelled {
        nullable: false,
        inner: ty.clone(),
        secret: last_ident(ty).is_some_and(|i| i == "Secret"),
    }
}

/// The scalar types that the derive knows by name. Any other type is read through the trait
/// bound, which is how a `#[derive(InputEnum)]` type joins.
fn is_known_scalar(ty: &Type) -> bool {
    last_ident(ty).is_some_and(|n| {
        matches!(
            n.as_str(),
            "String" | "i64" | "f64" | "bool" | "Uuid" | "Secret"
        )
    })
}

fn last_ident(ty: &Type) -> Option<String> {
    let Type::Path(tp) = ty else { return None };
    tp.path.segments.last().map(|s| s.ident.to_string())
}

/// A targeted refusal for a type that the design leaves out, or `None` to let the trait bound
/// decide.
fn refused_type(ty: &Type) -> Option<String> {
    match ty {
        Type::Tuple(_) | Type::Array(_) | Type::Slice(_) => Some(
            "an input field is a scalar: `String`, `i64`, `f64`, `bool`, `Decimal`, `Uuid`, `Secret` or a unit \
             enum with `#[derive(InputEnum)]`, or an `Option` of one of them; a list or a tuple \
             is not supported"
                .into(),
        ),
        Type::Reference(_) => Some(
            "an input field owns its value: write `String`, not `&str` (the struct is built by the engine, \
             and it has no lifetime)"
                .into(),
        ),
        _ => {
            let name = last_ident(ty)?;
            match name.as_str() {
                "Vec" | "VecDeque" | "HashSet" | "BTreeSet" => Some(format!(
                    "`{name}` is not supported: a list needs a second wire format and a form control \
                     that the edges do not have (ADR 0004, G6). Send the list as one `String` and \
                     split it in the action body"
                )),
                "HashMap" | "BTreeMap" | "Value" => Some(format!(
                    "`{name}` is not supported: a nested object or free JSON has no schema and no \
                     form (ADR 0004, U11 and U13). Declare each value as its own scalar field"
                )),
                "i8" | "i16" | "i32" | "i128" | "isize" | "u8" | "u16" | "u32" | "u64" | "u128"
                | "usize" => Some(format!(
                    "`{name}` is not supported: an integer field is `i64`, as on a resource (ADR 0004, \
                     G7). Use `i64` with `#[rush(min = .., max = ..)]` for a range"
                )),
                "f32" => Some(
                    "`f32` is not supported: a float field is `f64`, as on a resource".into(),
                ),
                _ => None,
            }
        }
    }
}

pub fn expand(input: DeriveInput, orm: TokenStream2) -> syn::Result<TokenStream2> {
    let name = &input.ident;
    if !input.generics.params.is_empty() || input.generics.where_clause.is_some() {
        return Err(syn::Error::new_spanned(
            &input.generics,
            "an action input is a concrete `'static` struct: it cannot have generics or lifetimes",
        ));
    }
    let data = match &input.data {
        Data::Struct(s) => s,
        Data::Enum(e) => {
            return Err(syn::Error::new_spanned(
                e.enum_token,
                "an action input is a struct with named fields, not an enum; for a closed choice derive \
                 `InputEnum` on the enum and use it as a field type (ADR 0004, G5), or write a \
                 `String` field with `#[rush(one_of = [\"a\", \"b\"])]`",
            ));
        }
        Data::Union(u) => {
            return Err(syn::Error::new_spanned(
                u.union_token,
                "an action input is a struct with named fields",
            ));
        }
    };
    let named = match &data.fields {
        Fields::Named(n) => &n.named,
        other => {
            return Err(syn::Error::new_spanned(
                other,
                "an action input is a struct with named fields: each field is one argument, \
                 named on the wire",
            ));
        }
    };
    if named.is_empty() {
        return Err(syn::Error::new_spanned(
            name,
            "an action input needs at least one field; an action with no arguments takes no input",
        ));
    }

    // Struct attributes.
    let mut validate: Option<syn::Path> = None;
    let mut describe_off = false;
    for attr in input.attrs.iter().filter(|a| a.path().is_ident("rush")) {
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("validate") {
                if validate.is_some() {
                    return Err(
                        meta.error("duplicate `validate`: an input has one validation hook")
                    );
                }
                validate = Some(meta.value()?.call(syn::Path::parse_mod_style)?);
            } else if meta.path.is_ident("describe") {
                let lit: syn::LitBool = meta.value()?.parse()?;
                if lit.value {
                    return Err(syn::Error::new(
                        lit.span(),
                        "`describe` only takes `false` (descriptions are on by default)",
                    ));
                }
                describe_off = true;
            } else {
                return Err(meta.error(
                    "unknown #[rush(..)] attribute on an action input struct; the options are \
                     `validate = path::to::fn` (a `fn(Changeset<Model>) -> Changeset<Model>` hook for \
                     cross-field rules) and `describe = false`",
                ));
            }
            Ok(())
        })?;
    }
    let struct_doc = if describe_off {
        None
    } else {
        describe::doc_text(&input.attrs)
    };

    let mut field_specs: Vec<TokenStream2> = Vec::new();
    let mut readers: Vec<TokenStream2> = Vec::new();
    let mut secret_arms: Vec<TokenStream2> = Vec::new();
    let mut param_writes: Vec<TokenStream2> = Vec::new();
    let mut secret_names: Vec<String> = Vec::new();
    let mut asserts: Vec<TokenStream2> = Vec::new();
    let mut names_seen: Vec<String> = Vec::new();
    let mut handles: Vec<TokenStream2> = Vec::new();

    for field in named {
        let ident = field.ident.clone().expect("named fields");
        let fname = ident.to_string();
        let fname = fname.strip_prefix("r#").unwrap_or(&fname).to_string();
        if fname == "id" || fname == "ids" || fname.starts_with('_') {
            return Err(syn::Error::new_spanned(
                &ident,
                format!(
                    "`{fname}` is a reserved input name: `id` and `ids` name the records of a call, \
                     and a name that starts with `_` (`_method`, the CSRF field) belongs to the form \
                     machinery; rename the field"
                ),
            ));
        }
        if names_seen.contains(&fname) {
            return Err(syn::Error::new_spanned(&ident, "duplicate field name"));
        }
        names_seen.push(fname.clone());
        let ty = &field.ty;
        // One typed handle for each field (`NewPassword::PASSWORD`), for the typed changeset of
        // the struct hook: `cs.validate_confirmation(NewPassword::PASSWORD, ..)`.
        {
            let const_ident = syn::Ident::new(&fname.to_uppercase(), ident.span());
            let doc = format!("Typed `FieldRef` handle for the `{fname}` input field.");
            handles.push(quote! {
                #[doc = #doc]
                #[allow(dead_code)]
                pub const #const_ident: #orm::FieldRef<#name, #ty> = #orm::FieldRef::new(#fname);
            });
        }
        if let Some(msg) = refused_type(ty) {
            return Err(syn::Error::new_spanned(ty, msg));
        }
        let spelled = spell(ty);
        if let Some(msg) = refused_type(&spelled.inner) {
            return Err(syn::Error::new_spanned(ty, msg));
        }

        // Attributes.
        let mut f = InField::default();
        for attr in &field.attrs {
            let path = attr.path();
            if path.is_ident("rush") {
                parse_field_attr(attr, &mut f, &spelled)?;
            } else if let Some(id) = path.get_ident()
                && TOASTY_ATTRS.iter().any(|t| id == t)
            {
                return Err(syn::Error::new_spanned(
                    attr,
                    format!(
                        "`#[{id}]` is a model attribute: an input field is not a column, so it has no \
                         key, index or relation"
                    ),
                ));
            }
        }
        check_field(&f, &spelled, &fname, ty)?;

        // Schema field.
        let mut cons: Vec<TokenStream2> = Vec::new();
        if !spelled.nullable {
            cons.push(quote!(#orm::Constraint::Required));
        }
        if let Some((n, _)) = f.min_len {
            cons.push(quote!(#orm::Constraint::MinLen(#n)));
        }
        if let Some((n, _)) = f.max_len {
            cons.push(quote!(#orm::Constraint::MaxLen(#n)));
        }
        if let Some((n, _)) = f.min {
            cons.push(quote!(#orm::Constraint::Min(#n)));
        }
        if let Some((n, _)) = f.max {
            cons.push(quote!(#orm::Constraint::Max(#n)));
        }
        if let Some((t, _)) = &f.min_dec {
            cons.push(quote!(#orm::Constraint::MinNumeric(#t)));
        }
        if let Some((t, _)) = &f.max_dec {
            cons.push(quote!(#orm::Constraint::MaxNumeric(#t)));
        }
        if f.email.is_some() {
            cons.push(quote!(#orm::Constraint::Email));
        }
        if f.url.is_some() {
            cons.push(quote!(#orm::Constraint::Url));
        }
        if let Some((vals, _)) = &f.one_of {
            cons.push(quote!(#orm::Constraint::OneOf(&[#(#vals),*])));
        }
        if f.textarea.is_some() {
            cons.push(quote!(#orm::Constraint::Textarea));
        }
        if let Some((path, span)) = &f.references {
            let target = path
                .segments
                .last()
                .map(|s| s.ident.to_string())
                .unwrap_or_default();
            if !last_ident(&spelled.inner).is_some_and(|n| n == "Uuid" || n == "i64") {
                return Err(syn::Error::new(
                    *span,
                    "`references` needs a `Uuid` or `i64` input (the key of the resource): the \
                     form offers a `<select>` of its rows",
                ));
            }
            cons.push(quote!(#orm::Constraint::References(#target)));
            asserts.push(quote_spanned! { path.span() =>
                const _: () = {
                    #[allow(dead_code)]
                    fn __rush_assert_references_a_resource() {
                        let _: fn() -> &'static #orm::ResourceSchema =
                            <#path as #orm::Resource>::resource_schema;
                    }
                };
            });
        }
        if let Some((places, _)) = f.scale {
            let places = places as u8;
            cons.push(quote!(#orm::Constraint::Scale(#places)));
        }
        let field_type = if f.datetime.is_some() {
            quote!(#orm::FieldType::DateTime)
        } else if f.decimal.is_some() {
            quote!(#orm::FieldType::Decimal)
        } else {
            quote!(<#ty as #orm::input::InputType>::FIELD_TYPE)
        };
        let doc = if describe_off {
            None
        } else {
            describe::doc_text(&field.attrs)
        };
        let spec = if is_known_scalar(&spelled.inner) {
            describe::field_spec(&orm, &fname, field_type, &cons, doc.as_deref(), None, None)
        } else {
            // Any other type is an enum (or an error from the trait bound). Its choices join the
            // other rules as `one_of` when the type has some, so every edge reads them as it
            // reads a `String` with `one_of`.
            let inner = &spelled.inner;
            let desc = describe::with_description(doc.as_deref());
            quote! {{
                const __CHOICES: &[&str] = <#inner as #orm::input::InputType>::CHOICES;
                const __RULES: &[#orm::Constraint] = if __CHOICES.is_empty() {
                    &[#(#cons),*]
                } else {
                    &[#(#cons,)* #orm::Constraint::OneOf(__CHOICES)]
                };
                #orm::FieldSpec::new(#fname, #field_type, __RULES) #desc
            }}
        };
        let spec = match &f.title {
            Some((t, _)) => quote!(#spec .with_title(#t)),
            None => spec,
        };
        let spec = match (&f.choices, &f.references) {
            (Some((path, _)), Some((target, _))) => quote_spanned! { path.span() =>
                #spec .with_choices({
                    fn __rush_choices(__actor: &#orm::Actor) -> #orm::FilterNode {
                        let __filter = #path(__actor);
                        let _: #orm::Filter<#target> = __filter;
                        #orm::choices::erase_filter(__filter)
                    }
                    __rush_choices
                })
            },
            (Some((_, span)), None) => {
                return Err(syn::Error::new(
                    *span,
                    "`choices` narrows the rows of the `<select>` of a `references = Target` \
                     input: add `references`, or drop `choices`",
                ));
            }
            _ => spec,
        };
        let (nullable, secret) = (spelled.nullable, spelled.secret);
        // `references = T`: the engine checks that an actor can read the row (ADR 0015).
        let reference = f.references.as_ref().map(|(path, _)| {
            let target = path
                .segments
                .last()
                .map(|s| s.ident.to_string())
                .unwrap_or_default();
            quote!(.with_reference(#target, #orm::readable_by::<#path>))
        });
        field_specs.push(quote!(#orm::InputFieldSpec::new(#spec, #nullable, #secret) #reference));
        readers.push(quote!(#ident: <#ty as #orm::input::InputType>::read(__cs, #fname)));
        let minor = f
            .decimal
            .is_some()
            .then(|| quote!(.map(|t| #orm::input::minor_units_param(&t))));
        param_writes.push(quote! {
            if let ::std::option::Option::Some(__text) =
                <#ty as #orm::input::InputType>::to_param(&self.#ident) #minor
            {
                __params.insert(#fname.to_string(), __text);
            }
        });

        // The spelling and the trait agree (an alias of `Option` or `Secret` would not).
        asserts.push(quote_spanned! { ty.span() =>
            const _: () = {
                assert!(
                    <#ty as #orm::input::InputType>::NULLABLE == #nullable
                        && <#ty as #orm::input::InputType>::SECRET == #secret,
                    "write `Option<..>` and `Secret` out, not through a type alias, so the derive \
                     can read them",
                );
            };
        });
        // The same compatibility checks as a resource column, keyed on the real type.
        if !secret {
            let numeric = f
                .min
                .map(|(_, s)| s)
                .or(f.max.map(|(_, s)| s))
                .or(f.min_dec.as_ref().map(|(_, s)| *s))
                .or(f.max_dec.as_ref().map(|(_, s)| *s));
            if let Some(span) = numeric {
                let inner = &spelled.inner;
                asserts.push(quote_spanned! { span =>
                    const _: () = {
                        fn __rush_assert_numeric_constraint<T: #orm::NumericConstraint>() {}
                        fn __rush_check() { __rush_assert_numeric_constraint::<#inner>(); }
                    };
                });
            }
            for span in [
                f.min_len.map(|(_, s)| s),
                f.max_len.map(|(_, s)| s),
                f.email,
                f.url,
                f.textarea,
                f.one_of.as_ref().map(|(_, s)| *s),
            ]
            .into_iter()
            .flatten()
            {
                let inner = &spelled.inner;
                asserts.push(quote_spanned! { span =>
                    const _: () = {
                        fn __rush_assert_text_constraint<T: #orm::TextConstraint>() {}
                        fn __rush_check() { __rush_assert_text_constraint::<#inner>(); }
                    };
                });
            }
        }
        if secret {
            secret_names.push(fname.clone());
            secret_arms.push(if spelled.nullable {
                quote!(#fname => self.#ident.as_ref(),)
            } else {
                quote!(#fname => ::std::option::Option::Some(&self.#ident),)
            });
        }
    }

    let description = struct_doc.map(|d| quote!(.with_description(#d)));
    let secrets_tok = if secret_names.is_empty() {
        quote!()
    } else {
        quote!(.with_secret_names(&[#(#secret_names),*]))
    };
    let hook = validate.as_ref().map(|path| {
        // Spanned at the path so a wrong signature points at it.
        quote_spanned! { path.span() =>
            .with_validate({
                const __HOOK: fn(#orm::Changeset<#name>) -> #orm::Changeset<#name> = #path;
                fn __shim(__cs: #orm::RawChangeset) -> #orm::RawChangeset {
                    __HOOK(#orm::Changeset::from_raw(__cs)).into_raw()
                }
                __shim
            })
        }
    });
    let name_str = name.to_string();

    Ok(quote! {
        #(#asserts)*

        impl #name {
            #(#handles)*
        }

        impl #orm::ActionInput for #name {
            const SCHEMA: #orm::InputSchema = {
                const __FIELDS: &[#orm::InputFieldSpec] = &[#(#field_specs),*];
                fn __build(
                    __cs: &#orm::RawChangeset,
                ) -> ::std::sync::Arc<dyn #orm::input::ErasedInput> {
                    ::std::sync::Arc::new(<#name as #orm::ActionInput>::from_changeset(__cs))
                }
                #orm::InputSchema::new(#name_str, __FIELDS, __build)
                    #description
                    #secrets_tok
                    #hook
            };

            fn from_changeset(__cs: &#orm::RawChangeset) -> Self {
                Self { #(#readers),* }
            }

            fn secret(&self, name: &str) -> ::std::option::Option<&#orm::Secret> {
                match name {
                    #(#secret_arms)*
                    _ => ::std::option::Option::None,
                }
            }

            fn to_params(&self) -> ::std::collections::BTreeMap<::std::string::String, ::std::string::String> {
                let mut __params = ::std::collections::BTreeMap::new();
                #(#param_writes)*
                __params
            }
        }
    })
}

fn parse_field_attr(attr: &syn::Attribute, f: &mut InField, spelled: &Spelled) -> syn::Result<()> {
    let secret = spelled.secret;
    attr.parse_nested_meta(|meta| {
        let span = meta.path.span();
        let key = crate::key_name(&meta.path);
        if secret && !matches!(key.as_str(), "min_length" | "max_length") {
            return Err(syn::Error::new(
                span,
                format!(
                    "a `Secret` field takes `min_length` and `max_length` only: `{key}` is not a rule \
                     for a password or a token (the value is never shown, so a format hint would only \
                     help a guesser)"
                ),
            ));
        }
        macro_rules! flag {
            ($slot:ident, $name:literal) => {{
                if f.$slot.is_some() {
                    return Err(crate::duplicate_attr(span, $name, crate::DUP_FLAG));
                }
                f.$slot = Some(span);
            }};
        }
        macro_rules! valued {
            ($slot:ident, $name:literal) => {{
                if f.$slot.is_some() {
                    return Err(crate::duplicate_attr(span, $name, crate::DUP_VALUED));
                }
                f.$slot = Some((meta.value()?.parse::<LitInt>()?.base10_parse()?, span));
            }};
        }
        match key.as_str() {
            "min_length" => valued!(min_len, "min_length"),
            "max_length" => valued!(max_len, "max_length"),
            "min" | "max" => {
                let is_min = key == "min";
                let taken = if is_min {
                    f.min.is_some() || f.min_dec.is_some()
                } else {
                    f.max.is_some() || f.max_dec.is_some()
                };
                if taken {
                    return Err(crate::duplicate_attr(span, &key, crate::DUP_VALUED));
                }
                let decimal = last_ident(&spelled.inner).as_deref() == Some("Decimal");
                match (crate::bound::parse(meta.value()?, decimal)?, is_min) {
                    (crate::bound::Bound::Whole(n), true) => f.min = Some((n, span)),
                    (crate::bound::Bound::Whole(n), false) => f.max = Some((n, span)),
                    (crate::bound::Bound::Decimal(t), true) => f.min_dec = Some((t, span)),
                    (crate::bound::Bound::Decimal(t), false) => f.max_dec = Some((t, span)),
                }
            }
            "email" => flag!(email, "email"),
            "url" => flag!(url, "url"),
            "textarea" => flag!(textarea, "textarea"),
            "scale" => {
                if f.scale.is_some() {
                    return Err(crate::duplicate_attr(span, "scale", crate::DUP_VALUED));
                }
                let lit = meta.value()?.parse::<LitInt>()?;
                let places: u32 = lit.base10_parse()?;
                if places > 28 {
                    return Err(syn::Error::new(
                        lit.span(),
                        "#[rush(scale = N)] takes 0 to 28: a `Decimal` has at most 28 decimal places",
                    ));
                }
                f.scale = Some((places, span));
            }
            "datetime" => flag!(datetime, "datetime"),
            "decimal" => flag!(decimal, "decimal"),
            "references" => {
                if f.references.is_some() {
                    return Err(crate::duplicate_attr(span, "references", crate::DUP_VALUED));
                }
                f.references = Some((meta.value()?.parse::<syn::Path>()?, span));
            }
            "title" => {
                if f.title.is_some() {
                    return Err(crate::duplicate_attr(span, "title", crate::DUP_VALUED));
                }
                let lit: syn::LitStr = meta.value()?.parse().map_err(|e| {
                    syn::Error::new(
                        e.span(),
                        "`title` takes a string literal: `#[rush(title = \"Quantity\")]`",
                    )
                })?;
                if lit.value().trim().is_empty() {
                    return Err(syn::Error::new(lit.span(), "`title` is empty: name the input"));
                }
                f.title = Some((lit.value(), span));
            }
            "choices" => {
                if f.choices.is_some() {
                    return Err(crate::duplicate_attr(span, "choices", crate::DUP_VALUED));
                }
                f.choices = Some((meta.value()?.parse::<syn::Path>()?, span));
            }
            "one_of" => {
                if f.one_of.is_some() {
                    return Err(crate::duplicate_attr(span, "one_of", crate::DUP_VALUED));
                }
                let list: syn::ExprArray = meta.value()?.parse()?;
                let mut vals = Vec::new();
                for el in &list.elems {
                    match el {
                        syn::Expr::Lit(syn::ExprLit {
                            lit: syn::Lit::Str(lit),
                            ..
                        }) => vals.push(lit.value()),
                        other => {
                            return Err(syn::Error::new(
                                other.span(),
                                "`one_of` takes string literals: `one_of = [\"draft\", \"live\"]`",
                            ));
                        }
                    }
                }
                if vals.is_empty() {
                    return Err(syn::Error::new(
                        list.span(),
                        "`one_of` needs at least one value; an empty list would reject every input",
                    ));
                }
                f.one_of = Some((vals, span));
            }
            "required" => {
                return Err(syn::Error::new(
                    span,
                    "`required` is not an input attribute: the type decides. A field that is not an \
                     `Option` is required, and `Option<T>` makes it optional",
                ));
            }
            k if COLUMN_ATTRS.contains(&k) => {
                return Err(syn::Error::new(
                    span,
                    format!(
                        "`{k}` is a column attribute: an input field is not a column (the engine never \
                         writes it to the row). Put server-set values in the `Changeset` that the action \
                         returns, with `put`"
                    ),
                ));
            }
            _ => {
                return Err(meta.error(crate::unknown_attr_message(
                    "input field",
                    &meta.path,
                    FIELD_ATTRS,
                )));
            }
        }
        Ok(())
    })
}

/// The checks that need every attribute of one field together.
fn check_field(f: &InField, spelled: &Spelled, name: &str, ty: &Type) -> syn::Result<()> {
    if let (Some((min, span)), Some((max, _))) = (&f.min_dec, &f.max_dec)
        && crate::bound::compare(min, max).is_gt()
    {
        return Err(syn::Error::new(
            *span,
            format!(
                "#[rush(min = {min}, max = {max})] is contradictory: min must be <= max, or no \
                 value could ever pass validation"
            ),
        ));
    }
    if let (Some((min, span)), Some((max, _))) = (f.min, f.max)
        && min > max
    {
        return Err(syn::Error::new(
            span,
            format!(
                "#[rush(min = {min}, max = {max})] is contradictory: min must be <= max, or no \
                 value could ever pass validation"
            ),
        ));
    }
    if let (Some((min, span)), Some((max, _))) = (f.min_len, f.max_len)
        && min > max
    {
        return Err(syn::Error::new(
            span,
            format!(
                "#[rush(min_length = {min}, max_length = {max})] is contradictory: min_length must be \
                 <= max_length, or no value could ever pass validation"
            ),
        ));
    }
    if let Some((places, span)) = f.scale {
        if last_ident(&spelled.inner).as_deref() != Some("Decimal") {
            return Err(syn::Error::new(
                span,
                format!(
                    "#[rush(scale = N)] fixes the decimal places of a `Decimal` input, but \
                     `{name}` is not a `Decimal` or an `Option<Decimal>`"
                ),
            ));
        }
        for (bound, what) in [(&f.min_dec, "min"), (&f.max_dec, "max")] {
            let Some((text, bspan)) = bound else { continue };
            let used = text
                .split_once('.')
                .map_or(0, |(_, frac)| frac.trim_end_matches('0').len());
            if used as u32 > places {
                return Err(syn::Error::new(
                    *bspan,
                    format!(
                        "`{what} = {text}` has more decimal places than `scale = {places}`: no \
                         value of this input can equal it"
                    ),
                ));
            }
        }
    }
    let typed = [("datetime", f.datetime), ("decimal", f.decimal)];
    for (what, span) in typed {
        let Some(span) = span else { continue };
        if last_ident(&spelled.inner).as_deref() == Some("Decimal") && what == "decimal" {
            return Err(syn::Error::new(span, DECIMAL_ON_DECIMAL));
        }
        if last_ident(&spelled.inner).as_deref() != Some("i64") {
            return Err(syn::Error::new(
                span,
                format!(
                    "#[rush({what})] marks an `i64` field (epoch seconds for `datetime`, minor units \
                     for `decimal`), but `{name}` is not an `i64` or an `Option<i64>`"
                ),
            ));
        }
    }
    if let (Some(_), Some(span)) = (f.datetime, f.decimal) {
        return Err(syn::Error::new(
            span,
            "#[rush(datetime)] and #[rush(decimal)] cannot be combined",
        ));
    }
    let _ = ty;
    Ok(())
}
