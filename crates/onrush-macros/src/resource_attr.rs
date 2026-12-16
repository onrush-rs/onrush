//! `#[onrush::resource]`: a thin forwarder to `#[derive(Clone, toasty::Model, Resource)]`.
//!
//! ```ignore
//! #[onrush::resource]                 // key: `#[key] #[auto] id: Uuid`, inserted for you
//! struct Post {
//!     #[rush(required, max_length = 140)] title: String,
//! }
//! ```
//!
//! The attribute also expands each many-to-many field into a Toasty path through
//! a direct has_many on the join. It reuses that field when already declared.
//! It then prepares the model for both derives.
//!
//! 1. adds `#[derive(Clone, toasty::Model, Resource)]` (paths resolved through whichever
//!    onrush crate the app depends on, so `toasty::` never has to be written), plus a
//!    glob import of `toasty` for Toasty's derive, which names the bare `toasty` at the
//!    model's scope: nothing has to be in scope (a glob repeats harmlessly per model and
//!    yields to any `toasty` the module already names). The glob does bring the name
//!    `toasty` into the module that holds the model, so `toasty::Deferred<..>` and
//!    friends resolve there without an import of your own;
//! 2. inserts `#[key] #[auto] id: Uuid` as the first field when the struct declares no key
//!    of its own, with the struct's own visibility (`pub struct` gets `pub id`).
//!    `#[onrush::resource(id = i64)]` inserts the legacy integer key instead.
//!
//! It refuses, at the user's own token: a second derive of `Model`/`Resource`, or of
//! `Debug`/`Serialize` (which `Resource` provides); an `id` field without `#[key]`
//! (it would collide with the inserted one). It sees only the attributes written below
//! it: a `#[derive]` written above it expands first and cannot be seen by it, so put
//! derives below it. Inert attributes such as `///` above it are fine.
//!
//! Every other attribute and field is passed through untouched (the derive reads them), so
//! all diagnostics keep pointing at the user's own tokens.
//!
//! Why `Uuid` by default: it is what `rush gen resource` generates, it needs no database
//! sequence, and it does not leak a row count. Integer keys stay one argument away
//! (`id = i64`); an explicit `#[key]` field always wins.

use proc_macro2::{Span, TokenStream as TokenStream2};
use quote::quote;
use syn::spanned::Spanned;
use syn::{Attribute, Data, DeriveInput, Fields, Ident, Token, parse_quote};

/// The kind of key to insert when the struct declares none.
#[derive(Clone, Copy, PartialEq)]
enum IdKind {
    Uuid,
    I64,
}

/// `id = uuid` (or `Uuid`) | `id = i64` (`id` only for now, at most once).
fn parse_args(args: TokenStream2) -> syn::Result<Option<(IdKind, Span)>> {
    if args.is_empty() {
        return Ok(None);
    }
    let mut kind = None;
    let parser = syn::meta::parser(|meta| {
        if meta.path.is_ident("id") {
            if kind.is_some() {
                return Err(meta.error("`id` is given twice: keep one `id = uuid` or `id = i64`"));
            }
            let value: Ident = meta.value()?.parse()?;
            kind = Some((
                match value.to_string().as_str() {
                    "uuid" | "Uuid" => IdKind::Uuid,
                    "i64" => IdKind::I64,
                    _ => {
                        return Err(syn::Error::new(
                            value.span(),
                            "`id` must be `uuid` (or `Uuid`) or `i64`: `#[onrush::resource(id = uuid)]` \
                             (the default) or `#[onrush::resource(id = i64)]`",
                        ));
                    }
                },
                meta.path.span(),
            ));
            Ok(())
        } else if let Some(name) = ["validate", "describe", "operations", "sign_in_required"]
            .into_iter()
            .find(|n| meta.path.is_ident(n))
        {
            Err(meta.error(format!(
                "`{name}` is a `#[rush(..)]` option, not an argument of `#[onrush::resource]`: \
                 write `#[rush({name} = ..)]` on the struct, below `#[onrush::resource]` \
                 (`#[onrush::resource]` accepts only `id = uuid` or `id = i64`)"
            )))
        } else {
            Err(meta.error(
                "unknown argument: `#[onrush::resource]` accepts only `id = uuid` or `id = i64`",
            ))
        }
    });
    syn::parse::Parser::parse2(parser, args)?;
    Ok(kind)
}

/// Whether `attrs` already derive something whose last path segment is `name`.
fn derives(attrs: &[Attribute], name: &str) -> Option<Span> {
    for attr in attrs {
        if !attr.path().is_ident("derive") {
            continue;
        }
        let Ok(paths) = attr
            .parse_args_with(syn::punctuated::Punctuated::<syn::Path, Token![,]>::parse_terminated)
        else {
            continue;
        };
        for p in paths {
            if let Some(last) = p.segments.last()
                && last.ident == name
            {
                return Some(last.ident.span());
            }
        }
    }
    None
}

/// Whether any `#[key]`/`#[key(..)]` is declared, on the struct or one of its fields.
fn declares_key(input: &DeriveInput) -> bool {
    let is_key = |a: &Attribute| a.path().is_ident("key");
    if input.attrs.iter().any(is_key) {
        return true;
    }
    match &input.data {
        Data::Struct(s) => s.fields.iter().any(|f| f.attrs.iter().any(is_key)),
        _ => false,
    }
}

/// The struct's own field named `id` (raw `r#id` included), if any.
fn field_named_id(input: &DeriveInput) -> Option<&Ident> {
    let Data::Struct(s) = &input.data else {
        return None;
    };
    s.fields
        .iter()
        .filter_map(|f| f.ident.as_ref())
        .find(|i| i.to_string().trim_start_matches("r#") == "id")
}

// Toasty follows two fields: the direct collection of links and the
// belongs_to on each link. Reuse an existing collection when available.
fn expand_many(fields: &mut Fields, orm: &TokenStream2) -> syn::Result<()> {
    let Fields::Named(fields) = fields else {
        return Ok(());
    };
    let mut links = std::collections::BTreeMap::new();
    for field in &fields.named {
        if field.attrs.iter().any(|a| a.path().is_ident("has_many"))
            && let Some(target) = super::relation_target(&field.ty)
        {
            links.insert(target, field.ident.clone().unwrap());
        }
    }
    let mut extra = Vec::new();
    for field in &mut fields.named {
        let Some(i) = field
            .attrs
            .iter()
            .position(|a| a.path().is_ident("many_to_many"))
        else {
            continue;
        };
        let attr = field.attrs.remove(i);
        let mut through = None;
        let mut editable = false;
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("through") && through.is_none() {
                through = Some(meta.value()?.parse::<syn::Path>()?);
            } else if meta.path.is_ident("editable") && !editable {
                editable = true;
            } else {
                return Err(meta.error("expected #[many_to_many(through = PostTag)] or #[many_to_many(through = PostTag, editable)]"));
            }
            Ok(())
        })?;
        let join = through.ok_or_else(|| {
            syn::Error::new_spanned(
                &attr,
                "name the join resource, for example #[many_to_many(through = PostTag)]",
            )
        })?;
        if !matches!(&field.ty, syn::Type::Path(p) if p.path.segments.last().is_some_and(|s| s.ident == "ManyToMany"))
        {
            return Err(syn::Error::new_spanned(
                &field.ty,
                "write `ManyToMany<Target>` for this relation, for example `tags: ManyToMany<Tag>`",
            ));
        }
        let target = super::relation_target(&field.ty)
            .ok_or_else(|| syn::Error::new_spanned(&field.ty, "missing target"))?;
        let to = Ident::new(&super::input_enum::snake_case(&target), field.span());
        let name = field.ident.as_ref().unwrap();
        let link = links
            .entry(join.segments.last().unwrap().ident.to_string())
            .or_insert_with(|| {
                let link = quote::format_ident!("{}_links", name);
                let vis = &field.vis;
                extra.push(quote!(#[has_many] #vis #link: #orm::HasMany<#join>));
                link
            });
        field.attrs.push(parse_quote!(#[has_many(via = #link.#to)]));
        field
            .attrs
            .push(parse_quote!(#[onrush_join(#join, #editable)]));
    }
    for field in extra {
        fields
            .named
            .push(syn::parse::Parser::parse2(syn::Field::parse_named, field)?);
    }
    Ok(())
}

pub fn expand(
    args: TokenStream2,
    item: TokenStream2,
    orm: TokenStream2,
) -> syn::Result<TokenStream2> {
    let requested = parse_args(args)?;
    let mut input: DeriveInput = syn::parse2(item)?;

    let Data::Struct(data) = &mut input.data else {
        return Err(syn::Error::new(
            input.ident.span(),
            "#[onrush::resource] can only be applied to a struct with named fields",
        ));
    };
    let Fields::Named(_) = &data.fields else {
        return Err(syn::Error::new(
            input.ident.span(),
            "#[onrush::resource] requires a struct with named fields",
        ));
    };
    expand_many(&mut data.fields, &orm)?;
    // Keep existing SQLite and PostgreSQL text columns usable without a migration.
    for field in &mut data.fields {
        if super::is_document(&field.ty) && !field.attrs.iter().any(|a| a.path().is_ident("column"))
        {
            field.attrs.push(parse_quote!(#[column(type = text)]));
        }
    }
    for forbidden in ["Model", "Resource"] {
        if let Some(span) = derives(&input.attrs, forbidden) {
            return Err(syn::Error::new(
                span,
                format!(
                    "`#[onrush::resource]` already derives `{forbidden}`: remove it from this \
                     `#[derive(..)]` (or drop `#[onrush::resource]` and keep the long form)"
                ),
            ));
        }
    }

    // `Resource` owns these two (private fields are redacted structurally), so a second
    // derive is a conflicting impl; say so at the user's own token, not as a bare E0119.
    for owned in ["Debug", "Serialize"] {
        if let Some(span) = derives(&input.attrs, owned) {
            return Err(syn::Error::new(
                span,
                format!(
                    "`#[onrush::resource]` already provides `{owned}` (it redacts \
                     `#[rush(private)]` fields): remove it from this `#[derive(..)]`"
                ),
            ));
        }
    }

    // The key: leave an explicit one alone, otherwise insert the conventional `id`.
    if declares_key(&input) {
        if let Some((_, span)) = requested {
            return Err(syn::Error::new(
                span,
                "this struct declares its own `#[key]`, so `id = ..` has nothing to insert: \
                 remove the argument",
            ));
        }
    } else if let Some(existing) = field_named_id(&input) {
        // Inserting a second `id` would be E0124 plus a cascade of Toasty type errors.
        return Err(syn::Error::new(
            existing.span(),
            "this `id` field has no `#[key]`, and `#[onrush::resource]` would insert one \
             named `id`: mark it `#[key] #[auto]` (the key must be named `id`), or remove \
             it to get the inserted key",
        ));
    } else {
        let span = input.ident.span();
        let ty: syn::Type = match requested.map(|(k, _)| k).unwrap_or(IdKind::Uuid) {
            IdKind::Uuid => parse_quote!(#orm::uuid::Uuid),
            IdKind::I64 => parse_quote!(i64),
        };
        let vis = input.vis.clone();
        let id_ident = Ident::new("id", span);
        let field: syn::Field = syn::parse::Parser::parse2(
            syn::Field::parse_named,
            quote!(#[key] #[auto] #vis #id_ident: #ty),
        )?;
        if let Data::Struct(data) = &mut input.data
            && let Fields::Named(named) = &mut data.fields
        {
            // Inserted first; `named.named` is a Punctuated list, so rebuild it.
            let mut fields = syn::punctuated::Punctuated::<syn::Field, Token![,]>::new();
            fields.push(field);
            fields.extend(std::mem::take(&mut named.named));
            named.named = fields;
        }
    }

    // `Clone` is the one derive users also write by hand; don't double it. The derive goes
    // in as the struct's first attribute and the whole item is emitted as parsed, so every
    // other token (a `where` clause, visibility, attributes, field order) survives verbatim.
    let clone = derives(&input.attrs, "Clone")
        .is_none()
        .then(|| quote!(Clone,));
    input.attrs.insert(
        0,
        parse_quote!(#[derive(#clone #orm::toasty::Model, #orm::Resource)]),
    );
    Ok(quote! {
        #[allow(unused_imports)]
        use #orm::__toasty_in_scope::*;
        #input
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expand_str(args: &str, item: &str) -> String {
        expand(
            args.parse().unwrap(),
            item.parse().unwrap(),
            quote!(::onrush_orm),
        )
        .unwrap()
        .to_string()
    }

    // The scope import can't be pinned by a trybuild pass case: every crate in this
    // workspace has `toasty` in its extern prelude, which hides its absence. A user
    // crate depending only on `onrush` has not.
    #[test]
    fn the_expansion_brings_toasty_into_scope_itself() {
        let out = expand_str("", "struct Post { title: String }");
        assert!(
            out.contains("use :: onrush_orm :: __toasty_in_scope :: * ;"),
            "{out}"
        );
    }

    #[test]
    fn a_keyless_struct_gets_an_inserted_id_first() {
        let out = expand_str("", "pub struct Post { title: String }");
        assert!(
            out.contains("{ # [key] # [auto] pub id : :: onrush_orm :: uuid :: Uuid , title"),
            "{out}"
        );
        let out = expand_str("id = i64", "struct Post { title: String }");
        assert!(out.contains("{ # [key] # [auto] id : i64 , title"), "{out}");
        let out = expand_str("", "struct Post { #[key] #[auto] id: i64, title: String }");
        assert_eq!(out.matches("id :").count(), 1, "{out}");
    }

    #[test]
    fn id_accepts_uuid_spelled_either_way_and_refuses_a_duplicate() {
        let out = expand_str("id = Uuid", "struct Post { title: String }");
        assert!(out.contains("uuid :: Uuid"), "{out}");
        let err = expand(
            "id = uuid, id = i64".parse().unwrap(),
            "struct Post { title: String }".parse().unwrap(),
            quote!(::onrush_orm),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("given twice"), "{err}");
    }

    #[test]
    fn the_item_is_emitted_as_parsed_so_a_where_clause_survives() {
        let out = expand_str("", "struct Post where u8: Copy { title: String }");
        assert!(out.contains("where u8 : Copy"), "{out}");
        // The derive is the first attribute of the item.
        assert!(
            out.contains("# [derive (Clone , :: onrush_orm :: toasty :: Model , :: onrush_orm :: Resource)] struct Post"),
            "{out}"
        );
    }
}
