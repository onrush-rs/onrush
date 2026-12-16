//! `#[onrush::actions]`: declare a resource's typed actions on an `impl` block.
//!
//! ```ignore
//! #[onrush::actions]
//! impl Post {
//!     /// Publish a draft.
//!     #[action]
//!     fn publish(&self) -> Result<Changeset<Self>> { Ok(Changeset::new().put(Post::PUBLISHED, true)) }
//! }
//! ```
//!
//! Each `#[action]` fn is a member action over the stored record (`&self`); it returns the
//! `Changeset` the engine then applies through the resource's update path. Two shapes, told
//! apart by signature: sync `fn(&self) -> Result<Changeset<Self>>` and
//! `async fn(&self, ctx: &ActionContext) -> Result<Changeset<Self>>`.
//!
//! `#[action(many)]` (beside `args(..)` and `edges(..)`) opts a member action in to the bulk form
//! on the edges (JSON `POST {base}/{name}` with `{"ids": [..]}`, the MCP tool `{resource}_{name}_many`,
//! the derived index's checkboxes); `run_many` in Rust needs no declaration. `many` on a collection
//! action, or an action named `{name}_many` beside a `many` `{name}` (the same MCP tool name), is a
//! compile error.
//!
//! `#[action(edges(none))]` is the one spelling for "no edge": only Rust code runs the action
//! (`edges()` with no name, and `none` beside another edge or `many`, are compile errors).
//! `#[action(prepare = path)]` names an `async fn(&PrepareContext) -> Result<T>` that the engine
//! runs before it opens the transaction; the body (which must be `async`) reads the value with
//! `ctx.prepared::<T>()`. The path may carry a turbofish: `prepare = verify::<User>`.
//! `#[action(available = Self::is_open)]` names a `fn(&Self) -> bool` that the derived HTML pages
//! ask before they show the button of the action. It is cosmetic: no edge, policy or Rust caller
//! reads it. It is a compile error on a collection action (no row). `#[action(done = "text")]` is
//! the flash text of a successful run on those pages (the default is `"Done: {action}."`).
//!
//! A fn with **no receiver** is a *collection action*: it acts on the collection, not on a stored
//! row, and its return type picks what the engine does (slice 1: `Result<Changeset<Self>>` creates one
//! record through the create path). Sync takes no parameters, async takes `ctx: &ActionContext`.
//!
//! The macro leaves the impl in place (minus the `#[action]` markers) and adds:
//!
//! * one `pub const ACTION_<NAME>: ActionRef<Self>` per action (its own namespace, so it can
//!   never collide with a field's `Self::<FIELD>` handle);
//! * `impl __OnrushActions for Self`: the specs, the names, and the dispatch by name. The
//!   derive finds it through an autoref probe; it emits the `Actions` impl itself.
//!
//! Failure modes are compile errors at the author's own tokens: a non-`&self` receiver, an
//! unsupported signature, an action name that collides with a Toasty inherent method, a
//! built-in CRUD action, or a field/relation of the resource.

use proc_macro2::{Span, TokenStream as TokenStream2};
use quote::{format_ident, quote, quote_spanned};
use syn::parse::{Parse, ParseStream};
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::{Attribute, FnArg, ImplItem, ImplItemFn, ItemImpl, LitStr, Path, Token, Type};

use crate::describe;

/// One `args(..)` entry: a field handle path (`Post::TITLE`) or a field name.
enum Arg {
    Handle(Path),
    Name(LitStr),
}

impl Parse for Arg {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        if input.peek(LitStr) {
            Ok(Arg::Name(input.parse()?))
        } else {
            Ok(Arg::Handle(input.call(Path::parse_mod_style)?))
        }
    }
}

struct ActionAttr {
    args: Vec<Arg>,
    /// The `edges(..)` names; `None` = every edge.
    edges: Option<Vec<syn::Ident>>,
    /// `many`: the bulk form is exposed on the edges.
    many: Option<Span>,
    /// `edges(none)`: no edge projects the action (Rust code runs it). The span is the `none`.
    none: Option<Span>,
    /// `prepare = path`: the async fn the engine runs before it opens the transaction.
    prepare: Option<Path>,
    /// `available = path`: a cosmetic `fn(&Self) -> bool` for the derived HTML pages.
    available: Option<Path>,
    /// `done = "text"`: the flash message of a successful run on the derived pages.
    done: Option<LitStr>,
}

/// The edge names `#[action(edges(..))]` accepts, with the `Edges` const each one is.
const EDGES: &[(&str, &str)] = &[("html", "HTML"), ("json", "JSON"), ("mcp", "MCP")];

fn parse_action_attr(attr: &Attribute) -> syn::Result<ActionAttr> {
    let mut out = ActionAttr {
        args: Vec::new(),
        edges: None,
        many: None,
        none: None,
        prepare: None,
        available: None,
        done: None,
    };
    if matches!(attr.meta, syn::Meta::Path(_)) {
        return Ok(out);
    }
    attr.parse_nested_meta(|meta| {
        if meta.path.is_ident("args") {
            if !out.args.is_empty() {
                return Err(meta.error("`args(..)` is declared twice"));
            }
            let content;
            syn::parenthesized!(content in meta.input);
            let list = Punctuated::<Arg, Token![,]>::parse_terminated(&content)?;
            out.args = list.into_iter().collect();
            Ok(())
        } else if meta.path.is_ident("edges") {
            if out.edges.is_some() {
                return Err(meta.error("`edges(..)` is declared twice"));
            }
            let content;
            syn::parenthesized!(content in meta.input);
            let list = Punctuated::<syn::Ident, Token![,]>::parse_terminated(&content)?;
            let mut seen: Vec<syn::Ident> = Vec::new();
            if let Some(none) = list.iter().find(|e| *e == "none") {
                if list.len() > 1 {
                    return Err(syn::Error::new_spanned(
                        none,
                        "`none` means no edge, so it cannot be listed beside other edges; write \
                         `edges(none)` alone, or list only the edges that project the action",
                    ));
                }
                out.none = Some(none.span());
                out.edges = Some(Vec::new());
                return Ok(());
            }
            for edge in &list {
                if !EDGES.iter().any(|(n, _)| edge == n) {
                    return Err(syn::Error::new_spanned(
                        edge,
                        format!(
                            "unknown edge `{edge}`; the edges are `html`, `json` and `mcp` \
                             (`#[action(edges(json, mcp))]`; `edges(none)` projects the action \
                             onto no edge; leave `edges(..)` out to project it onto every edge)"
                        ),
                    ));
                }
                if seen.iter().any(|e| e == edge) {
                    return Err(syn::Error::new_spanned(
                        edge,
                        format!("edge `{edge}` is listed twice"),
                    ));
                }
                seen.push(edge.clone());
            }
            if list.is_empty() {
                return Err(meta.error(
                    "`edges()` names no edge; write `edges(none)` for an action that only Rust \
                     code runs, list `html`, `json` and/or `mcp`, or leave `edges(..)` out for \
                     every edge",
                ));
            }
            out.edges = Some(seen);
            Ok(())
        } else if meta.path.is_ident("prepare") {
            if out.prepare.is_some() {
                return Err(meta.error("`prepare` is declared twice"));
            }
            let value = meta.value().map_err(|e| {
                syn::Error::new(
                    e.span(),
                    "`prepare` names an async fn: `#[action(prepare = hash_password)]`",
                )
            })?;
            let path = value.parse::<Path>()?;
            // The path goes in expression position (`path(ctx)`): generic arguments need the
            // turbofish, or rustc reads `verify<User>(ctx)` as two comparisons.
            for seg in &path.segments {
                match &seg.arguments {
                    syn::PathArguments::AngleBracketed(a) if a.colon2_token.is_none() => {
                        return Err(syn::Error::new_spanned(
                            a,
                            "`prepare` names a fn in expression position: write the turbofish \
                             (`prepare = verify::<User>`)",
                        ));
                    }
                    syn::PathArguments::Parenthesized(a) => {
                        return Err(syn::Error::new_spanned(
                            a,
                            "`prepare` names an async fn: `#[action(prepare = hash_password)]`",
                        ));
                    }
                    _ => {}
                }
            }
            out.prepare = Some(path);
            Ok(())
        } else if meta.path.is_ident("available") {
            if out.available.is_some() {
                return Err(meta.error("`available` is declared twice"));
            }
            let value = meta.value().map_err(|e| {
                syn::Error::new(
                    e.span(),
                    "`available` names a fn of the row: `#[action(available = Self::is_open)]`",
                )
            })?;
            let path = value.parse::<Path>()?;
            for seg in &path.segments {
                match &seg.arguments {
                    syn::PathArguments::AngleBracketed(a) if a.colon2_token.is_none() => {
                        return Err(syn::Error::new_spanned(
                            a,
                            "`available` names a fn in expression position: write the turbofish \
                             (`available = check::<Order>`)",
                        ));
                    }
                    syn::PathArguments::Parenthesized(a) => {
                        return Err(syn::Error::new_spanned(
                            a,
                            "`available` names a fn of the row: `#[action(available = Self::is_open)]`",
                        ));
                    }
                    _ => {}
                }
            }
            out.available = Some(path);
            Ok(())
        } else if meta.path.is_ident("done") {
            if out.done.is_some() {
                return Err(meta.error("`done` is declared twice"));
            }
            let value = meta.value().map_err(|e| {
                syn::Error::new(
                    e.span(),
                    "`done` is the flash text of a successful run: `#[action(done = \"Order opened.\")]`",
                )
            })?;
            out.done = Some(value.parse::<LitStr>().map_err(|e| {
                syn::Error::new(
                    e.span(),
                    "`done` is a string literal: `#[action(done = \"Order opened.\")]`",
                )
            })?);
            Ok(())
        } else if meta.path.is_ident("many") {
            if out.many.is_some() {
                return Err(meta.error("`many` is declared twice"));
            }
            out.many = Some(meta.path.span());
            Ok(())
        } else {
            Err(meta.error(
                "unknown `#[action]` option; the options are `args(Post::FIELD, ..)` \
                 (the resource's own scalar fields), `edges(json, mcp)` or `edges(none)`, \
                 `prepare = path` (an async fn that runs before the transaction), `many` \
                 (expose the bulk form over selected ids on the edges), `available = path` \
                 (a `fn(&Self) -> bool` that shows the button on the derived pages) and \
                 `done = \"text\"` (the flash text after a successful run)",
            ))
        }
    })?;
    Ok(out)
}

/// The hidden associated fn that erases the row type of `#[action(available = ..)]`.
fn available_ident(action: &str) -> syn::Ident {
    format_ident!("__rush_available_{}", action)
}

/// Method names `toasty::Model` generates on a model (toasty-macros 0.12,
/// `model/expand/model.rs` and `filters.rs`), plus the exact names an app calls as
/// `Post::name(..)` through onrush's own traits: an inherent method of the same name would
/// shadow the trait method silently.
const RESERVED: &[&str] = &[
    "create",
    "create_many",
    "update",
    "delete",
    "all",
    "filter",
    "fields",
    "changeset",
    "resource_schema",
    "authorize",
    "permitted",
    "run",
    "run_as",
    "custom",
];
/// The per-index methods (`filters.rs`: `get_by_*`, `filter_by_*`, `update_by_*`,
/// `delete_by_*`; `upsert.rs`: `upsert_by_*` for a `#[unique]` index) and the hidden
/// `verify_pair_belongs_to_exists_for_*` of a `belongs_to` (`relation.rs`).
const RESERVED_PREFIXES: &[&str] = &[
    "get_by_",
    "filter_by_",
    "update_by_",
    "delete_by_",
    "upsert_by_",
    "verify_pair_belongs_to_exists_for_",
];
/// Names that are static path segments of the resource's own routes (`/posts/new`,
/// `/posts/{id}/edit`, `/posts/schema`, and the change streams `/posts/live` and
/// `/posts/{id}/live` of a `derived … { live; }` mount): a collection action is
/// `POST {base}/{name}`, so these would shadow or read as the existing pages. Reserved for member
/// actions too, for uniformity.
const ROUTE_SEGMENTS: &[&str] = &["new", "edit", "schema", "live"];
/// The built-in CRUD actions `Actions::run` dispatches before any declared one.
const CRUD: &[&str] = &["create", "list", "show", "update", "destroy"];

/// Which operation a `#[policy(..)]` decides.
#[derive(Clone, PartialEq, Eq)]
enum PolicyOp {
    Read,
    Create,
    Update,
    Destroy,
    Action(String),
}

impl PolicyOp {
    fn shown(&self) -> String {
        match self {
            PolicyOp::Read => "read".into(),
            PolicyOp::Create => "create".into(),
            PolicyOp::Update => "update".into(),
            PolicyOp::Destroy => "destroy".into(),
            PolicyOp::Action(name) => format!("action = {name}"),
        }
    }
}

fn parse_policy_attr(attr: &Attribute) -> syn::Result<PolicyOp> {
    const USAGE: &str = "`#[policy(..)]` names one operation: `read`, `create`, `update`, \
                         `destroy`, or `action = <declared action name>`";
    if matches!(attr.meta, syn::Meta::Path(_)) {
        return Err(syn::Error::new_spanned(attr, USAGE));
    }
    let mut op: Option<PolicyOp> = None;
    attr.parse_nested_meta(|meta| {
        if op.is_some() {
            return Err(
                meta.error("a `#[policy]` decides one operation; write one fn per operation")
            );
        }
        let path = &meta.path;
        let found = if path.is_ident("read") {
            PolicyOp::Read
        } else if path.is_ident("create") {
            PolicyOp::Create
        } else if path.is_ident("update") {
            PolicyOp::Update
        } else if path.is_ident("destroy") {
            PolicyOp::Destroy
        } else if path.is_ident("action") {
            let value = meta.value()?;
            let name: syn::Ident = value.parse()?;
            PolicyOp::Action(name.to_string())
        } else {
            let shown = path
                .get_ident()
                .map(|i| i.to_string())
                .unwrap_or_else(|| "?".into());
            return Err(meta.error(format!("unknown policy operation `{shown}`: {USAGE}")));
        };
        op = Some(found);
        Ok(())
    })?;
    op.ok_or_else(|| syn::Error::new_spanned(attr, USAGE))
}

/// One declared policy fn, checked for shape.
struct FoundPolicy {
    op: PolicyOp,
    ident: syn::Ident,
    /// `fn(&Actor) -> Filter<Self>` (true) or `fn(&Actor, &Self) -> Access` (false).
    filter: bool,
    /// The `Parent` of `fn(&Actor, &Self, &Parent) -> Access`.
    parent: Option<Type>,
    span: Span,
}

/// How a policy fn is shaped: a filter, a record rule, or a record rule that also takes the
/// parent row.
enum PolicyShape {
    Filter,
    Record,
    Parented(Box<Type>),
}

fn check_policy_shape(f: &ImplItemFn, op: &PolicyOp) -> syn::Result<PolicyShape> {
    let sig = &f.sig;
    let name = sig.ident.to_string();
    let which = op.shown();
    if sig.asyncness.is_some() {
        return Err(syn::Error::new_spanned(
            sig,
            format!(
                "policy `{name}` ({which}) cannot be `async`: a policy decides from the actor \
                 (and the record), without I/O"
            ),
        ));
    }
    if sig.inputs.iter().any(|a| matches!(a, FnArg::Receiver(_))) {
        return Err(syn::Error::new_spanned(
            &sig.inputs,
            format!(
                "policy `{name}` ({which}) takes no `self`: it is `fn(actor: &Actor) -> \
                 Filter<Self>` or `fn(actor: &Actor, record: &Self) -> Access`"
            ),
        ));
    }
    if !sig.generics.params.is_empty() {
        return Err(syn::Error::new_spanned(
            &sig.generics,
            format!("policy `{name}` cannot be generic"),
        ));
    }
    match (sig.inputs.len(), op) {
        (1, _) => Ok(PolicyShape::Filter),
        (2, PolicyOp::Read) => Err(syn::Error::new_spanned(
            &sig.inputs,
            format!(
                "the read policy `{name}` must be a filter, `fn(actor: &Actor) -> Filter<Self>`: \
                 a read scopes lists, counts and pages in SQL, which a per-record `Access` \
                 function cannot do"
            ),
        )),
        (2, _) => Ok(PolicyShape::Record),
        (3, PolicyOp::Read) => Err(syn::Error::new_spanned(
            &sig.inputs,
            format!(
                "the read policy `{name}` must be a filter, `fn(actor: &Actor) -> Filter<Self>`: \
                 a read scopes lists, counts and pages in SQL, which a function of the parent \
                 row cannot do"
            ),
        )),
        (3, _) => {
            let Some(FnArg::Typed(third)) = sig.inputs.iter().nth(2) else {
                unreachable!("the receiver was refused above")
            };
            match &*third.ty {
                Type::Reference(r) if r.mutability.is_none() => {
                    Ok(PolicyShape::Parented(r.elem.clone()))
                }
                other => Err(syn::Error::new_spanned(
                    other,
                    format!(
                        "policy `{name}` ({which}): the third parameter is the parent row, \
                         `parent: &Parent`"
                    ),
                )),
            }
        }
        _ => Err(syn::Error::new_spanned(
            sig,
            format!(
                "policy `{name}` ({which}) must be `fn(actor: &Actor) -> Filter<Self>`, \
                 `fn(actor: &Actor, record: &Self) -> Access` or, on a `#[rush(parent)]` \
                 child, `fn(actor: &Actor, record: &Self, parent: &Parent) -> Access`"
            ),
        )),
    }
}

/// One declared `#[invariant(..)]` fn.
struct FoundInvariant {
    ident: syn::Ident,
    /// The operations it binds, as the `INVARIANT_*` bits.
    ops: Vec<&'static str>,
    /// The `Parent` of `fn(&Self, &Parent) -> Result<()>`.
    parent: Option<Type>,
    /// `#[invariant(aggregate, ..)]`: an async rule judged before the commit (ADR 0060).
    aggregate: Option<AggregateSpec>,
    span: Span,
}

/// The arguments of `#[invariant(aggregate, touched_by(A, B), scope = col)]`.
struct AggregateSpec {
    touched_by: Vec<Type>,
    scope: Option<syn::Ident>,
}

fn parse_invariant_attr(
    attr: &Attribute,
) -> syn::Result<(Vec<&'static str>, Option<AggregateSpec>)> {
    const USAGE: &str = "`#[invariant(..)]` names the operations it binds: `create`, `update`, \
                         `destroy`, for example `#[invariant(create, update)]`, or is an \
                         aggregate rule: `#[invariant(aggregate, touched_by(OrderLine))]`";
    if matches!(attr.meta, syn::Meta::Path(_)) {
        return Err(syn::Error::new_spanned(attr, USAGE));
    }
    let mut ops: Vec<&'static str> = Vec::new();
    let mut aggregate = false;
    let mut touched_by: Vec<Type> = Vec::new();
    let mut scope: Option<syn::Ident> = None;
    attr.parse_nested_meta(|meta| {
        let path = &meta.path;
        if path.is_ident("aggregate") {
            aggregate = true;
            return Ok(());
        }
        if path.is_ident("touched_by") {
            let inner;
            syn::parenthesized!(inner in meta.input);
            let types = inner.parse_terminated(Type::parse, syn::Token![,])?;
            touched_by.extend(types);
            return Ok(());
        }
        if path.is_ident("scope") {
            let value = meta.value()?;
            scope = Some(value.parse::<syn::Ident>()?);
            return Ok(());
        }
        let op = if path.is_ident("create") {
            "INVARIANT_CREATE"
        } else if path.is_ident("update") {
            "INVARIANT_UPDATE"
        } else if path.is_ident("destroy") {
            "INVARIANT_DESTROY"
        } else {
            let shown = path
                .get_ident()
                .map(|i| i.to_string())
                .unwrap_or_else(|| "?".into());
            return Err(meta.error(format!("unknown invariant operation `{shown}`: {USAGE}")));
        };
        if ops.contains(&op) {
            return Err(meta.error("an operation is named once"));
        }
        ops.push(op);
        Ok(())
    })?;
    if aggregate {
        if !ops.is_empty() {
            return Err(syn::Error::new_spanned(
                attr,
                "an aggregate `#[invariant]` names no operation: it is judged when its row, or \
                 a row of a `touched_by` resource, is written",
            ));
        }
        return Ok((ops, Some(AggregateSpec { touched_by, scope })));
    }
    if !touched_by.is_empty() || scope.is_some() {
        return Err(syn::Error::new_spanned(
            attr,
            "`touched_by` and `scope` belong to `#[invariant(aggregate, ..)]`",
        ));
    }
    if ops.is_empty() {
        return Err(syn::Error::new_spanned(attr, USAGE));
    }
    Ok((ops, None))
}

fn check_aggregate_shape(f: &ImplItemFn) -> syn::Result<()> {
    let sig = &f.sig;
    let name = sig.ident.to_string();
    const SHAPE: &str = "`async fn(row: &Self, ctx: &mut InvariantCtx<'_>) -> Result<()>`";
    if sig.asyncness.is_none() {
        return Err(syn::Error::new_spanned(
            sig,
            format!("aggregate invariant `{name}` must be `async`: it reads rows, as {SHAPE}"),
        ));
    }
    if sig.inputs.iter().any(|a| matches!(a, FnArg::Receiver(_))) || sig.inputs.len() != 2 {
        return Err(syn::Error::new_spanned(
            &sig.inputs,
            format!("aggregate invariant `{name}` must be {SHAPE}"),
        ));
    }
    if !sig.generics.params.is_empty() {
        return Err(syn::Error::new_spanned(
            &sig.generics,
            format!("invariant `{name}` cannot be generic"),
        ));
    }
    Ok(())
}

fn check_invariant_shape(f: &ImplItemFn) -> syn::Result<Option<Type>> {
    let sig = &f.sig;
    let name = sig.ident.to_string();
    if sig.asyncness.is_some() {
        return Err(syn::Error::new_spanned(
            sig,
            format!("invariant `{name}` cannot be `async`: it judges the row, without I/O"),
        ));
    }
    if sig.inputs.iter().any(|a| matches!(a, FnArg::Receiver(_))) {
        return Err(syn::Error::new_spanned(
            &sig.inputs,
            format!(
                "invariant `{name}` takes no `self`: it is `fn(row: &Self) -> Result<()>` or, on \
                 a `#[rush(parent)]` child, `fn(row: &Self, parent: &Parent) -> Result<()>`"
            ),
        ));
    }
    if !sig.generics.params.is_empty() {
        return Err(syn::Error::new_spanned(
            &sig.generics,
            format!("invariant `{name}` cannot be generic"),
        ));
    }
    match sig.inputs.len() {
        1 => Ok(None),
        2 => {
            let Some(FnArg::Typed(second)) = sig.inputs.iter().nth(1) else {
                unreachable!("the receiver was refused above")
            };
            match &*second.ty {
                Type::Reference(r) if r.mutability.is_none() => Ok(Some((*r.elem).clone())),
                other => Err(syn::Error::new_spanned(
                    other,
                    format!(
                        "invariant `{name}`: the second parameter is the parent row, \
                         `parent: &Parent`"
                    ),
                )),
            }
        }
        _ => Err(syn::Error::new_spanned(
            sig,
            format!(
                "invariant `{name}` must be `fn(row: &Self) -> Result<()>` or, on a \
                 `#[rush(parent)]` child, `fn(row: &Self, parent: &Parent) -> Result<()>`"
            ),
        )),
    }
}

fn invariant_tokens(
    self_ty: &Type,
    orm: &TokenStream2,
    invariants: &[FoundInvariant],
    checks: &mut Vec<TokenStream2>,
) -> TokenStream2 {
    let aggregates = aggregate_tokens(self_ty, orm, invariants, checks);
    let invariants: Vec<&FoundInvariant> = invariants
        .iter()
        .filter(|i| i.aggregate.is_none())
        .collect();
    if invariants.is_empty() {
        return aggregates;
    }
    let mut consts: Vec<TokenStream2> = Vec::new();
    let mut rules: Vec<TokenStream2> = Vec::new();
    for (i, inv) in invariants.iter().enumerate() {
        let (ident, span) = (&inv.ident, inv.span);
        let konst = format_ident!("__INVARIANT_{}", i);
        let bits = inv.ops.iter().map(|op| {
            let op = format_ident!("{}", op);
            quote!(#orm::#op)
        });
        let ops = quote!(0 #(| #bits)*);
        if let Some(parent) = &inv.parent {
            checks.push(quote_spanned! { span =>
                const _: () = {
                    fn __rush_invariant_names_the_parent<C: #orm::__ChildOf<P>, P>() {}
                    fn __rush_invariant_check() {
                        __rush_invariant_names_the_parent::<#self_ty, #parent>()
                    }
                };
            });
            consts.push(quote_spanned! { span =>
                const #konst: fn(&#self_ty, &#parent) -> #orm::Result<()> = <#self_ty>::#ident;
            });
            rules.push(quote!(#orm::InvariantRule::parented::<#parent>(
                #ops,
                |row, parent| #konst(
                    row,
                    parent.downcast_ref::<#parent>().expect(
                        "a parent-aware invariant is called with the model of its parent",
                    ),
                ),
            )));
        } else {
            consts.push(quote_spanned! { span =>
                const #konst: fn(&#self_ty) -> #orm::Result<()> = <#self_ty>::#ident;
            });
            rules.push(quote!(#orm::InvariantRule::row(#ops, #konst)));
        }
    }
    quote! {
        impl #orm::__OnrushInvariants for #self_ty {
            fn invariant_set() -> &'static #orm::InvariantSet<#self_ty> {
                #(#consts)*
                const __SET: #orm::InvariantSet<#self_ty> = #orm::InvariantSet {
                    rules: &[#(#rules),*],
                };
                &__SET
            }
        }
        #aggregates
    }
}

/// The aggregate rules (ADR 0060): a body type, and one `inventory` entry for each rule.
fn aggregate_tokens(
    self_ty: &Type,
    orm: &TokenStream2,
    invariants: &[FoundInvariant],
    checks: &mut Vec<TokenStream2>,
) -> TokenStream2 {
    let mut out: Vec<TokenStream2> = Vec::new();
    for (i, inv) in invariants.iter().enumerate() {
        let Some(agg) = &inv.aggregate else { continue };
        let (ident, span) = (&inv.ident, inv.span);
        let body = format_ident!("__AggregateBody{}", i);
        let name = format!(
            "{}::{}",
            quote!(#self_ty).to_string().replace(' ', ""),
            ident
        );
        let touchers: Vec<TokenStream2> = agg
            .touched_by
            .iter()
            .map(|t| {
                checks.push(quote_spanned! { span =>
                    const _: () = {
                        fn __rush_aggregate_toucher_is_a_child<C: #orm::__ChildOf<P>, P>() {}
                        fn __rush_aggregate_check() {
                            __rush_aggregate_toucher_is_a_child::<#t, #self_ty>()
                        }
                    };
                });
                quote!(::std::any::TypeId::of::<#t>)
            })
            .collect();
        let scope = match &agg.scope {
            Some(col) => {
                let handle = format_ident!("{}", col.to_string().to_uppercase(), span = col.span());
                checks.push(quote_spanned! { col.span() =>
                    const _: () = {
                        fn __rush_aggregate_scope_is_a_column() {
                            let _ = <#self_ty>::#handle;
                        }
                    };
                });
                let col = col.to_string();
                quote!(::std::option::Option::Some(#col))
            }
            None => quote!(::std::option::Option::None),
        };
        out.push(quote_spanned! { span =>
            const _: () = {
                struct #body;
                impl #orm::AggregateBody<#self_ty> for #body {
                    fn judge<'a, 'b>(
                        row: &'a #self_ty,
                        ctx: &'a mut #orm::InvariantCtx<'b>,
                    ) -> #orm::RuleFuture<'a, ()> {
                        ::std::boxed::Box::pin(<#self_ty>::#ident(row, ctx))
                    }
                }
                #orm::inventory::submit! {
                    #orm::AggregateRule::new::<#self_ty, #body>(
                        #name,
                        &[#(#touchers),*],
                        #scope,
                    )
                }
            };
        });
    }
    quote!(#(#out)*)
}

pub fn expand(
    args: TokenStream2,
    item: TokenStream2,
    orm: TokenStream2,
) -> syn::Result<TokenStream2> {
    if !args.is_empty() {
        return Err(syn::Error::new_spanned(
            args,
            "#[onrush::actions] takes no arguments",
        ));
    }
    let mut imp: ItemImpl = syn::parse2(item).map_err(|e| {
        syn::Error::new(
            e.span(),
            "#[onrush::actions] goes on an `impl Post { .. }` block",
        )
    })?;
    if let Some((path, _)) = &imp.trait_ {
        return Err(syn::Error::new_spanned(
            path,
            "#[onrush::actions] goes on an inherent `impl Post { .. }`, not a trait impl",
        ));
    }
    if !imp.generics.params.is_empty() || imp.generics.where_clause.is_some() {
        return Err(syn::Error::new_spanned(
            &imp.generics,
            "#[onrush::actions] needs a concrete resource type, not a generic impl",
        ));
    }
    let self_ty: Type = (*imp.self_ty).clone();
    if !matches!(self_ty, Type::Path(_)) {
        return Err(syn::Error::new_spanned(
            &self_ty,
            "#[onrush::actions] goes on an `impl` of the resource type",
        ));
    }

    struct Found {
        name: String,
        ident: syn::Ident,
        is_async: bool,
        ret_span: Span,
        args: Vec<TokenStream2>,
        edges: TokenStream2,
        description: Option<String>,
        /// No receiver: a collection action. Holds the `T` of its `Result<T>`.
        outcome: Option<Type>,
        /// The `T` of the `input: &T` parameter (`#[derive(ActionInput)]`).
        input: Option<Type>,
        /// `#[action(many)]`.
        many: bool,
        /// `#[action(prepare = path)]`.
        prepare: Option<Path>,
        /// `#[action(available = path)]`.
        available: Option<Path>,
        /// `#[action(done = "..")]`.
        done: Option<LitStr>,
    }
    let mut found: Vec<Found> = Vec::new();
    let mut checks: Vec<TokenStream2> = Vec::new();
    let mut policies: Vec<FoundPolicy> = Vec::new();
    let mut invariants: Vec<FoundInvariant> = Vec::new();

    for item in &mut imp.items {
        let ImplItem::Fn(f) = item else { continue };
        if let Some(pos) = f.attrs.iter().position(|a| a.path().is_ident("invariant")) {
            let attr = f.attrs.remove(pos);
            if let Some(a) = f
                .attrs
                .iter()
                .find(|a| a.path().is_ident("action") || a.path().is_ident("policy"))
            {
                return Err(syn::Error::new_spanned(
                    a,
                    "a fn is an `#[action]`, a `#[policy]` or an `#[invariant]`, not several",
                ));
            }
            let (ops, aggregate) = parse_invariant_attr(&attr)?;
            let parent = if aggregate.is_some() {
                check_aggregate_shape(f)?;
                None
            } else {
                check_invariant_shape(f)?
            };
            invariants.push(FoundInvariant {
                ident: f.sig.ident.clone(),
                ops,
                parent,
                aggregate,
                span: f.sig.span(),
            });
            continue;
        }
        if let Some(pos) = f.attrs.iter().position(|a| a.path().is_ident("policy")) {
            let attr = f.attrs.remove(pos);
            if let Some(dup) = f.attrs.iter().find(|a| a.path().is_ident("policy")) {
                return Err(syn::Error::new_spanned(
                    dup,
                    "a fn carries one `#[policy]`; a policy decides one operation",
                ));
            }
            if let Some(a) = f.attrs.iter().find(|a| a.path().is_ident("action")) {
                return Err(syn::Error::new_spanned(
                    a,
                    "a fn is either an `#[action]` or a `#[policy]`, not both",
                ));
            }
            let op = parse_policy_attr(&attr)?;
            let (filter, parent) = match check_policy_shape(f, &op)? {
                PolicyShape::Filter => (true, None),
                PolicyShape::Record => (false, None),
                PolicyShape::Parented(p) => (false, Some(*p)),
            };
            if let Some(prev) = policies.iter().find(|p| p.op == op) {
                return Err(syn::Error::new_spanned(
                    &f.sig.ident,
                    format!(
                        "the `{}` policy is declared twice (already by `{}`): a declared \
                         policy replaces the default for its operation, so there can be only one",
                        op.shown(),
                        prev.ident
                    ),
                ));
            }
            policies.push(FoundPolicy {
                op,
                ident: f.sig.ident.clone(),
                filter,
                parent,
                span: f.sig.span(),
            });
            continue;
        }
        let Some(pos) = f.attrs.iter().position(|a| a.path().is_ident("action")) else {
            continue;
        };
        let attr = f.attrs.remove(pos);
        if let Some(dup) = f.attrs.iter().find(|a| a.path().is_ident("action")) {
            return Err(syn::Error::new_spanned(dup, "`#[action]` is written twice"));
        }
        let parsed = parse_action_attr(&attr)?;
        let ident = f.sig.ident.clone();
        let name = ident.to_string();
        let Shape {
            outcome,
            input: shape_input,
        } = check_shape(f)?;
        if let (Some(span), Some(_)) = (parsed.many, &outcome) {
            return Err(syn::Error::new(
                span,
                format!(
                    "`many` is for a member action (one with `&self`): `{name}` is a collection \
                     action, which creates one record and takes no ids, so there is nothing to \
                     run over a set of them"
                ),
            ));
        }
        if let (Some(_), Some(many)) = (parsed.none, parsed.many) {
            return Err(syn::Error::new(
                many,
                format!(
                    "`many` projects the bulk form of `{name}` onto the edges, and `edges(none)` \
                     projects it onto none; use `run_many` from Rust, or drop `edges(none)`"
                ),
            ));
        }
        if let (Some(path), Some(_)) = (&parsed.available, &outcome) {
            return Err(syn::Error::new_spanned(
                path,
                format!(
                    "`available` is for a member action (one with `&self`): `{name}` is a \
                     collection action, which has no row to test"
                ),
            ));
        }
        if let Some(path) = &parsed.prepare
            && f.sig.asyncness.is_none()
        {
            return Err(syn::Error::new_spanned(
                path,
                format!(
                    "`prepare` needs an `async fn`: `{name}` is sync, so its body could not read \
                     the prepared value with `ctx.prepared::<T>()` (make `{name}` `async fn` with \
                     `ctx: &ActionContext`, or drop `prepare`)"
                ),
            ));
        }
        check_name(&name, &ident)?;
        elide_context_lifetimes(f);

        let upper = name.to_uppercase();
        let const_name = format!("ACTION_{upper}");
        checks.push(quote_spanned! { ident.span() =>
            const _: () = assert!(
                !#orm::has_action(<#self_ty>::__RUSH_FIELD_CONSTS, #const_name),
                concat!(
                    "action `", #name, "` would define `", #const_name, "`, which is also the ",
                    "handle of a field of this resource; rename the action or the field"
                ),
            );
            const _: () = assert!(
                !#orm::has_action(<#self_ty>::__RUSH_RELATION_NAMES, #name),
                concat!(
                    "action `", #name, "` has the name of a relation of this resource, whose ",
                    "accessor method it would shadow; rename the action"
                ),
            );
        });

        // The input struct: it must derive `ActionInput`; none of its fields may name a column of
        // this resource; and a secret input stays off the `mcp` edge.
        if let Some(input_ty) = &shape_input {
            let edges_expr = match &parsed.edges {
                None => quote!(#orm::Edges::ALL),
                Some(list) => {
                    let consts = list.iter().map(|e| {
                        let konst = EDGES
                            .iter()
                            .find(|(n, _)| e == n)
                            .map(|(_, c)| format_ident!("{}", c))
                            .expect("edge names were validated");
                        quote!(#orm::Edges::#konst)
                    });
                    quote!(#orm::Edges::NONE #(.union(#consts))*)
                }
            };
            let span = input_ty.span();
            checks.push(quote_spanned! { span =>
                const _: () = {
                    let clash = #orm::input::input_name_clash(
                        &<#input_ty as #orm::ActionInput>::SCHEMA,
                        <#self_ty>::__RUSH_FIELD_CONSTS,
                        <#self_ty>::__RUSH_RELATION_NAMES,
                        #name,
                    );
                    assert!(!clash.is_clash(), "{}", clash.as_str());
                };
                const _: () = assert!(
                    !(<#input_ty as #orm::ActionInput>::SCHEMA.has_secret
                        && #edges_expr.contains(#orm::Edges::MCP)),
                    concat!(
                        "action `", #name, "` reads a `Secret`, so it cannot be on the `mcp` edge (a model ",
                        "would see the secret and the tool call): add `edges(html, json)` to the ",
                        "action, or `edges(none)` when only Rust runs it"
                    ),
                );
            });
        }

        let mut arg_names = Vec::new();
        for arg in &parsed.args {
            let (span, handle, shown) = match arg {
                Arg::Handle(path) => (path.span(), quote!(#path), quote!(#path).to_string()),
                Arg::Name(lit) => {
                    let konst = format_ident!("{}", lit.value().to_uppercase(), span = lit.span());
                    (
                        lit.span(),
                        quote_spanned!(lit.span() => <#self_ty>::#konst),
                        lit.value(),
                    )
                }
            };
            // A handle of this resource's own fields only (`FieldRef<Self, _>`): another
            // resource's `Comment::BODY` or a relation handle is a type error here.
            let arg_expr = quote_spanned! { span =>
                #orm::typed::arg_name::<#self_ty, _, _>(#handle)
            };
            let shown = shown.replace(' ', "");
            checks.push(quote_spanned! { span =>
                const _: () = assert!(
                    #orm::has_action(<#self_ty>::__RUSH_WRITABLE, #arg_expr),
                    concat!(
                        "argument `", #shown, "` of action `", #name, "` is not a writable ",
                        "field of this resource (an actor, private, readonly, managed or key ",
                        "field cannot be an argument); set it in the action with `put`"
                    ),
                );
            });
            arg_names.push(arg_expr);
        }
        // `ctx.arg(Comment::BODY)` in the body: the handle must be one of this resource's
        // declared arguments. A handle of another model is a type error at the handle, and an
        // undeclared one (which would always read `None`) a named assert. A handle that is not
        // a plain path (a variable) keeps the runtime check of `ActionContext::arg`.
        for (path, method) in ctx_arg_handles(f) {
            let span = path.span();
            let shown = quote!(#path).to_string().replace(' ', "");
            let handle = self_to_type(&path, &self_ty);
            let outcome = if method == "arg" {
                "always `None`"
            } else {
                "always a `500`"
            };
            checks.push(quote_spanned! { span =>
                const _: () = assert!(
                    #orm::has_action(
                        &[#(#arg_names),*],
                        #orm::typed::arg_name::<#self_ty, _, _>(#handle),
                    ),
                    concat!(
                        "`ctx.", #method, "(", #shown, ")` in action `", #name, "` reads an argument that ",
                        "the action does not declare, so it is ", #outcome, ": add it to ",
                        "`#[action(args(..))]`"
                    ),
                );
            });
        }
        let ret_span = match &f.sig.output {
            syn::ReturnType::Type(_, ty) => ty.span(),
            syn::ReturnType::Default => f.sig.span(),
        };
        found.push(Found {
            name,
            ident,
            is_async: f.sig.asyncness.is_some(),
            ret_span,
            args: arg_names,
            edges: match &parsed.edges {
                None => quote!(#orm::Edges::ALL),
                Some(list) => {
                    let consts = list.iter().map(|e| {
                        let konst = EDGES
                            .iter()
                            .find(|(n, _)| e == n)
                            .map(|(_, c)| format_ident!("{}", c))
                            .expect("edge names were validated");
                        quote!(#orm::Edges::#konst)
                    });
                    quote!(#orm::Edges::NONE #(.union(#consts))*)
                }
            },
            description: describe::doc_text(&f.attrs),
            outcome,
            input: shape_input,
            many: parsed.many.is_some(),
            prepare: parsed.prepare.clone(),
            available: parsed.available.clone(),
            done: parsed.done.clone(),
        });
    }
    // The bulk MCP tool of a `many` action `x` is `{resource}_x_many`: another action named
    // `x_many` would be the same tool name.
    for a in found.iter().filter(|a| a.many) {
        let tool = format!("{}_many", a.name);
        if let Some(other) = found.iter().find(|o| o.name == tool) {
            return Err(syn::Error::new_spanned(
                &other.ident,
                format!(
                    "action `{tool}` collides with the bulk form of `{}` (`#[action(many)]`): the \
                     MCP tool for it is `{{resource}}_{tool}`, which is also this action's tool; \
                     rename one of them",
                    a.name
                ),
            ));
        }
    }
    if found.is_empty() && policies.is_empty() && invariants.is_empty() {
        return Err(syn::Error::new_spanned(
            &imp.self_ty,
            "no `#[action]` fn in this impl; mark each action fn with `#[action]` \
             (or declare a `#[policy(..)]` or an `#[invariant(..)]`)",
        ));
    }
    let collection_names: Vec<String> = found
        .iter()
        .filter(|a| a.outcome.is_some())
        .map(|a| a.name.clone())
        .collect();
    let policy_impl = policy_tokens(&self_ty, &orm, &policies, &collection_names, &mut checks)?;
    let invariant_impl = invariant_tokens(&self_ty, &orm, &invariants, &mut checks);
    let policy_impl = quote!(#policy_impl #invariant_impl);

    let consts = found.iter().map(|a| {
        let const_ident = format_ident!("ACTION_{}", a.name.to_uppercase(), span = a.ident.span());
        let name = &a.name;
        let edges = &a.edges;
        if let Some(out) = &a.outcome {
            let doc = format!(
                "Typed handle for the `{name}` collection action: \
                 `repo.as_actor(actor).run_collection(..)`."
            );
            let input_ty = a.input.as_ref().map_or_else(|| quote!(()), |t| quote!(#t));
            let with_input = a.input.as_ref().map(|t| quote!(.with_input::<#t>()));
            let ret = quote_spanned! { a.ret_span =>
                #orm::CollectionActionRef<#self_ty, <#out as #orm::CollectionOutcome<#self_ty>>::Output, #input_ty>
            };
            return quote! {
                #[doc = #doc]
                pub const #const_ident: #ret =
                    #orm::CollectionActionRef::with_edges(#name, #edges) #with_input;
            };
        }
        let doc = format!("Typed handle for the `{name}` action: `repo.as_actor(actor).run(..)`.");
        let many = a.many;
        let input_ty = a.input.as_ref().map_or_else(|| quote!(()), |t| quote!(#t));
        let with_input = a.input.as_ref().map(|t| quote!(.with_input::<#t>()));
        quote! {
            #[doc = #doc]
            pub const #const_ident: #orm::ActionRef<#self_ty, #input_ty> =
                #orm::ActionRef::with_edges(#name, #edges) #with_input .with_many(#many);
        }
    });
    let names = found.iter().map(|a| &a.name);
    let specs = found.iter().map(|a| {
        let name = &a.name;
        let args = &a.args;
        let edges = &a.edges;
        let desc = a
            .description
            .as_ref()
            .map(|d| quote!(.with_description(#d)));
        let member = a.outcome.is_none();
        let many = a.many.then(|| quote!(.many()));
        let many = if a.prepare.is_some() {
            quote!(#many.with_prepare())
        } else {
            many.unwrap_or_default()
        };
        let input = a.input.as_ref().map(|t| {
            let span = t.span();
            quote_spanned!(span => .with_input(&<#t as #orm::ActionInput>::SCHEMA))
        });
        let available = a.available.as_ref().map(|_| {
            let f = available_ident(&a.name);
            quote!(.with_available(<#self_ty>::#f))
        });
        let done = a.done.as_ref().map(|d| quote!(.with_done(#d)));
        quote! {
            #orm::ActionSpec::new(
                #name,
                #orm::ActionKind::Custom,
                &[#(#args),*],
                #member,
                #orm::Returns::Record,
                true,
            ).typed(#edges)#many #desc #input #available #done
        }
    });
    // The `available` predicates: one hidden associated fn per action, erasing the row type.
    let available_fns = found.iter().filter_map(|a| {
        let path = a.available.as_ref()?;
        let f = available_ident(&a.name);
        let call = quote_spanned!(path.span() => #path(__row));
        Some(quote! {
            #[doc(hidden)]
            #[allow(non_snake_case)]
            pub fn #f(__any: &dyn ::std::any::Any) -> bool {
                match __any.downcast_ref::<#self_ty>() {
                    ::std::option::Option::Some(__row) => #call,
                    ::std::option::Option::None => true,
                }
            }
        })
    });
    let available_fns: Vec<TokenStream2> = available_fns.collect();
    let arms = found.iter().filter(|a| a.outcome.is_none()).map(|a| {
        let name = &a.name;
        let ident = &a.ident;
        let ret = quote_spanned! { a.ret_span => #orm::Result<#orm::Changeset<#self_ty>> };
        // The input struct, read from the cast arguments: the same value `ctx.input::<T>()` gives.
        let input = a.input.as_ref().map(|t| {
            let span = t.span();
            quote_spanned!(span => ctx.input::<#t>()?)
        });
        let args = match (&input, a.is_async) {
            (None, true) => quote!(self, ctx),
            (None, false) => quote!(self),
            (Some(i), true) => quote!(self, #i, ctx),
            (Some(i), false) => quote!(self, #i),
        };
        // Spanned at the return type: a changeset of another model (`Result<Changeset<Other>>`)
        // is a mismatch that points at the signature, not at the attribute. The method name
        // keeps its own span, so a name clash still points at the name.
        let call = if a.is_async {
            quote_spanned!(a.ret_span => <#self_ty>::#ident(#args).await)
        } else {
            quote_spanned!(a.ret_span => <#self_ty>::#ident(#args))
        };
        quote! {
            #name => {
                let __out: #ret = #call;
                __out.map(#orm::Changeset::into_raw)
            }
        }
    });

    let collection_arms = found.iter().filter_map(|a| {
        let out = a.outcome.as_ref()?;
        let name = &a.name;
        let ident = &a.ident;
        let ret = quote_spanned! { a.ret_span => #orm::Result<#out> };
        let into = quote_spanned! { a.ret_span =>
            <#out as #orm::CollectionOutcome<#self_ty>>::into_raw
        };
        let input = a.input.as_ref().map(|t| {
            let span = t.span();
            quote_spanned!(span => ctx.input::<#t>()?)
        });
        let call = match (&input, a.is_async) {
            (None, true) => quote!(<#self_ty>::#ident(ctx).await),
            (None, false) => quote!(<#self_ty>::#ident()),
            (Some(i), true) => quote!(<#self_ty>::#ident(#i, ctx).await),
            (Some(i), false) => quote!(<#self_ty>::#ident(#i)),
        };
        Some(quote! {
            #name => {
                let __out: #ret = #call;
                __out.map(#into)
            }
        })
    });
    let collection_arms: Vec<TokenStream2> = collection_arms.collect();
    // `prepare`: the async fn runs before the transaction. Its return value (any `Send + Sync`
    // type) is boxed for `ctx.prepared::<T>()`.
    let prepare_arms: Vec<TokenStream2> = found
        .iter()
        .filter_map(|a| {
            let path = a.prepare.as_ref()?;
            let name = &a.name;
            let call = quote_spanned! { path.span() =>
                #orm::typed::prepared(#path(ctx).await)
            };
            Some(quote!(#name => #call,))
        })
        .collect();
    let prepare_fn = if prepare_arms.is_empty() {
        quote!()
    } else {
        quote! {
            #[allow(clippy::manual_async_fn)]
            fn prepare(
                name: &str,
                ctx: &#orm::PrepareContext<'_>,
            ) -> impl ::std::future::Future<Output = #orm::Result<::std::option::Option<#orm::Prepared>>> + ::std::marker::Send {
                async move {
                    match name {
                        #(#prepare_arms)*
                        _ => ::std::result::Result::Ok(::std::option::Option::None),
                    }
                }
            }
        }
    };
    let build_collection = if collection_arms.is_empty() {
        quote!()
    } else {
        quote! {
            #[allow(clippy::manual_async_fn)]
            fn build_collection(
                name: &str,
                ctx: &#orm::ActionContext<'_, '_>,
            ) -> impl ::std::future::Future<Output = #orm::Result<#orm::RawChangeset>> + ::std::marker::Send {
                async move {
                    let _ = &ctx;
                    match name {
                        #(#collection_arms)*
                        other => ::std::result::Result::Err(#orm::Error::internal(
                            ::std::format!("collection action `{other}` is not declared on this resource"),
                        )),
                    }
                }
            }
        }
    };

    if found.is_empty() {
        return Ok(quote! {
            #imp

            #(#checks)*

            #policy_impl
        });
    }
    Ok(quote! {
        #imp

        impl #self_ty {
            #(#consts)*
            #(#available_fns)*
        }

        #(#checks)*

        #policy_impl

        impl #orm::__OnrushActions for #self_ty {
            const NAMES: &'static [&'static str] = &[#(#names),*];

            fn specs() -> &'static [#orm::ActionSpec] {
                const __SPECS: &[#orm::ActionSpec] = &[#(#specs),*];
                __SPECS
            }

            #[allow(clippy::manual_async_fn)]
            fn build(
                &self,
                name: &str,
                ctx: &#orm::ActionContext<'_, '_>,
            ) -> impl ::std::future::Future<Output = #orm::Result<#orm::RawChangeset>> + ::std::marker::Send {
                async move {
                    let _ = &ctx;
                    match name {
                        #(#arms)*
                        other => ::std::result::Result::Err(#orm::Error::internal(
                            ::std::format!("action `{other}` is not declared on this resource"),
                        )),
                    }
                }
            }

            #build_collection

            #prepare_fn
        }
    })
}

/// The `impl __OnrushPolicies` of the declared policies (empty when there are none), plus the
/// compile-time checks: each fn's signature coerces to its shape, and an `action = x` policy
/// names a declared action of the resource.
fn policy_tokens(
    self_ty: &Type,
    orm: &TokenStream2,
    policies: &[FoundPolicy],
    collection_names: &[String],
    checks: &mut Vec<TokenStream2>,
) -> syn::Result<TokenStream2> {
    if policies.is_empty() {
        return Ok(quote!());
    }
    // One const per policy, annotated with its shape: a wrong parameter or return type is a
    // "mismatched types: expected fn pointer .., found fn item .." error on the policy fn itself.
    let mut consts: Vec<TokenStream2> = Vec::new();
    let mut read = quote!(::std::option::Option::None);
    let mut create = quote!(::std::option::Option::None);
    let mut update = quote!(::std::option::Option::None);
    let mut destroy = quote!(::std::option::Option::None);
    let mut actions: Vec<TokenStream2> = Vec::new();
    let mut collection: Vec<TokenStream2> = Vec::new();
    for (i, p) in policies.iter().enumerate() {
        let (ident, span) = (&p.ident, p.span);
        let konst = format_ident!("__POLICY_{}", i);
        if let PolicyOp::Action(name) = &p.op
            && collection_names.contains(name)
        {
            // A collection action creates: with no row, a `Filter` has nothing to test before
            // the insert and a record policy has no record. It decides from the actor alone,
            // and the inserted row is judged by `#[policy(create)]`.
            if !p.filter {
                return Err(syn::Error::new(
                    span,
                    format!(
                        "`{name}` is a collection action (it has no `&self`): its policy decides \
                         from the actor alone, `fn(actor: &Actor) -> Access`; the inserted row is \
                         judged by `#[policy(create)]`"
                    ),
                ));
            }
            consts.push(quote_spanned! { span =>
                const #konst: fn(&#orm::Actor) -> #orm::Access = <#self_ty>::#ident;
            });
            collection.push(quote!((#name, #konst)));
            continue;
        }
        let (def, rule) = if let Some(parent) = &p.parent {
            // A collection action has no row and no parent row: it was handled above. A read
            // policy cannot take one: `check_policy_shape` refused it.
            checks.push(quote_spanned! { span =>
                const _: () = {
                    fn __rush_parent_policy_names_the_parent<
                        C: #orm::__ChildOf<P>,
                        P,
                    >() {
                    }
                    fn __rush_parent_policy_check() {
                        __rush_parent_policy_names_the_parent::<#self_ty, #parent>()
                    }
                };
            });
            (
                quote_spanned! { span =>
                    const #konst: fn(&#orm::Actor, &#self_ty, &#parent) -> #orm::Access =
                        <#self_ty>::#ident;
                },
                quote!(#orm::WriteRule::Parented(#orm::ParentedRule::new::<#parent>(
                    |actor, record, parent| #konst(
                        actor,
                        record,
                        parent.downcast_ref::<#parent>().expect(
                            "a parent-aware policy is called with the model of its parent",
                        ),
                    ),
                ))),
            )
        } else if p.filter {
            (
                quote_spanned! { span =>
                    const #konst: fn(&#orm::Actor) -> #orm::Filter<#self_ty> = <#self_ty>::#ident;
                },
                quote!(#orm::WriteRule::Filter(#konst)),
            )
        } else {
            (
                quote_spanned! { span =>
                    const #konst: fn(&#orm::Actor, &#self_ty) -> #orm::Access = <#self_ty>::#ident;
                },
                quote!(#orm::WriteRule::Access(#konst)),
            )
        };
        consts.push(def);
        match &p.op {
            PolicyOp::Read => read = quote!(::std::option::Option::Some(#konst)),
            PolicyOp::Create => create = quote!(::std::option::Option::Some(#rule)),
            PolicyOp::Update => update = quote!(::std::option::Option::Some(#rule)),
            PolicyOp::Destroy => destroy = quote!(::std::option::Option::Some(#rule)),
            PolicyOp::Action(name) => {
                checks.push(quote_spanned! { span =>
                    const _: () = assert!(
                        #orm::has_action(<#self_ty as #orm::__OnrushActions>::NAMES, #name),
                        concat!(
                            "`#[policy(action = ", #name, ")]` names no declared action of this ",
                            "resource; declare it with `#[action] fn ", #name, "(&self)` in an ",
                            "`#[onrush::actions]` impl, or fix the name"
                        ),
                    );
                });
                actions.push(quote!((#name, #rule)));
            }
        }
    }
    Ok(quote! {
        impl #orm::__OnrushPolicies for #self_ty {
            fn policy_set() -> &'static #orm::PolicySet<#self_ty> {
                #(#consts)*
                const __SET: #orm::PolicySet<#self_ty> = #orm::PolicySet {
                    read: #read,
                    create: #create,
                    update: #update,
                    destroy: #destroy,
                    actions: &[#(#actions),*],
                    collection: &[#(#collection),*],
                };
                &__SET
            }
        }
    })
}

/// What an action fn's signature says: whether it is a collection action (no receiver) with the
/// `T` of its `Result<T>`, and the type of its input struct (`input: &T`), if it takes one.
struct Shape {
    outcome: Option<Type>,
    input: Option<Type>,
}

/// Whether `ty` is `&ActionContext` (the spelling of the context parameter).
fn is_context_param(ty: &Type) -> bool {
    let Type::Reference(r) = ty else { return false };
    let Type::Path(p) = &*r.elem else {
        return false;
    };
    p.path
        .segments
        .last()
        .is_some_and(|s| s.ident == "ActionContext")
}

/// The `T` of an `input: &T` parameter.
fn input_type(name: &str, param: &syn::PatType) -> syn::Result<Type> {
    let Type::Reference(r) = &*param.ty else {
        return Err(syn::Error::new_spanned(
            &param.ty,
            format!(
                "the input of action `{name}` is taken by reference, `input: &MyInput`: `run_many` runs \
                 the body once for each id with one cast value, and a `Secret` must not be copied"
            ),
        ));
    };
    if let Some(m) = r.mutability {
        return Err(syn::Error::new_spanned(
            m,
            format!("the input of action `{name}` is read-only, `input: &MyInput`, not `&mut`"),
        ));
    }
    if !matches!(&*r.elem, Type::Path(_)) {
        return Err(syn::Error::new_spanned(
            &r.elem,
            format!(
                "the input of action `{name}` is a struct with `#[derive(onrush::ActionInput)]`, \
                 written as a path: `input: &MyInput`"
            ),
        ));
    }
    Ok((*r.elem).clone())
}

/// Validate an action fn's signature. The shapes (ADR 0004, section 3.2):
///
/// | kind | without input | with input |
/// |---|---|---|
/// | member, sync | `fn x(&self)` | `fn x(&self, input: &T)` |
/// | member, async | `async fn x(&self, ctx: &ActionContext)` | `async fn x(&self, input: &T, ctx: &ActionContext)` |
/// | collection, sync | `fn x()` | `fn x(input: &T)` |
/// | collection, async | `async fn x(ctx: &ActionContext)` | `async fn x(input: &T, ctx: &ActionContext)` |
fn check_shape(f: &ImplItemFn) -> syn::Result<Shape> {
    let sig = &f.sig;
    let name = sig.ident.to_string();
    if !sig.generics.params.is_empty() {
        return Err(syn::Error::new_spanned(
            &sig.generics,
            format!("action `{name}` cannot be generic"),
        ));
    }
    let member = matches!(sig.inputs.first(), Some(FnArg::Receiver(_)));
    if let Some(FnArg::Receiver(r)) = sig.inputs.first() {
        match &r.kind {
            syn::ReceiverKind::Reference(_, _, None) => {}
            syn::ReceiverKind::Reference(_, _, Some(_)) => {
                return Err(syn::Error::new_spanned(
                    r,
                    format!(
                        "action `{name}` takes `&mut self`, but an action does not mutate the \
                         record: it returns the `Changeset` to apply (`Ok(Changeset::new().put(..))`); \
                         take `&self`"
                    ),
                ));
            }
            _ => {
                return Err(syn::Error::new_spanned(
                    r,
                    format!("action `{name}` must take `&self` (the stored record), not `self`"),
                ));
            }
        }
    }
    let typed: Vec<&syn::PatType> = sig
        .inputs
        .iter()
        .filter_map(|a| match a {
            FnArg::Typed(p) => Some(p),
            FnArg::Receiver(_) => None,
        })
        .collect();
    let is_async = sig.asyncness.is_some();
    // An async fn ends in the context, so one parameter is the context and two are the input
    // and the context. A sync fn has no context: its one parameter is the input.
    let input: Option<&syn::PatType> = match (is_async, typed.len()) {
        (false, 0) | (true, 1) => None,
        (true, 2) => {
            if is_context_param(&typed[0].ty) {
                return Err(context_before_input(&name, member, sig));
            }
            Some(typed[0])
        }
        (false, 1) => {
            if is_context_param(&typed[0].ty) {
                return Err(sync_with_context(&name, member, sig));
            }
            Some(typed[0])
        }
        _ => return Err(wrong_arity(&name, member, is_async, sig)),
    };
    let input = input.map(|p| input_type(&name, p)).transpose()?;
    if member {
        if matches!(sig.output, syn::ReturnType::Default) {
            return Err(syn::Error::new_spanned(
                sig,
                format!("action `{name}` must return `Result<Changeset<Self>>`"),
            ));
        }
        refuse_bare_changeset(sig, &name)?;
        return Ok(Shape {
            outcome: None,
            input,
        });
    }
    refuse_bare_changeset(sig, &name)?;
    Ok(Shape {
        outcome: Some(result_outcome(sig, &name)?),
        input,
    })
}

/// The error for a changeset written with no model (`Result<Changeset<Self>>`): the changeset is
/// typed since 0.28, and an action returns the changeset of its own resource.
fn refuse_bare_changeset(sig: &syn::Signature, name: &str) -> syn::Result<()> {
    let syn::ReturnType::Type(_, ty) = &sig.output else {
        return Ok(());
    };
    if let Type::Path(p) = &**ty
        && let Some(last) = p.path.segments.last()
        && last.ident == "Result"
        && let syn::PathArguments::AngleBracketed(args) = &last.arguments
        && let Some(syn::GenericArgument::Type(Type::Path(inner))) = args.args.first()
        && let Some(seg) = inner.path.segments.last()
        && seg.ident == "Changeset"
        && seg.arguments.is_none()
    {
        return Err(syn::Error::new_spanned(
            inner,
            format!(
                "action `{name}` must return `Result<Changeset<Self>>`: an action returns the changeset of its own resource"
            ),
        ));
    }
    Ok(())
}

fn sync_with_context(name: &str, member: bool, sig: &syn::Signature) -> syn::Error {
    if member {
        syn::Error::new_spanned(
            &sig.inputs,
            format!(
                "sync action `{name}` takes only `&self`; make it `async fn {name}(&self, ctx: \
                 &ActionContext)` to read other rows or the arguments"
            ),
        )
    } else {
        syn::Error::new_spanned(
            &sig.inputs,
            format!(
                "sync collection action `{name}` takes no parameters (it has no `&self`); \
                 make it `async fn {name}(ctx: &ActionContext)` to read the arguments or \
                 other rows"
            ),
        )
    }
}

/// The context comes last: the order is `(&self, input, ctx)`. Without this error, the wrong order
/// reads as "`ActionContext` is not an action input" and an E0726 on the context type.
fn context_before_input(name: &str, member: bool, sig: &syn::Signature) -> syn::Error {
    let recv = if member { "&self, " } else { "" };
    syn::Error::new_spanned(
        &sig.inputs,
        format!(
            "action `{name}` takes the context last: the order is `({recv}input: &MyInput, \
             ctx: &ActionContext)`, input before context"
        ),
    )
}

fn wrong_arity(name: &str, member: bool, is_async: bool, sig: &syn::Signature) -> syn::Error {
    let recv = if member { "&self, " } else { "" };
    let inputs = &sig.inputs;
    match (member, is_async) {
        (true, true) if sig.inputs.len() == 1 => syn::Error::new_spanned(
            inputs,
            format!(
                "async action `{name}` must be `async fn {name}(&self, ctx: &ActionContext) \
                 -> Result<Changeset<Self>>`; a sync action is `fn {name}(&self) -> Result<Changeset<Self>>`"
            ),
        ),
        (false, true) if sig.inputs.is_empty() => syn::Error::new_spanned(
            sig,
            format!(
                "async collection action `{name}` must be `async fn {name}(ctx: \
                 &ActionContext) -> Result<Changeset<Self>>`"
            ),
        ),
        (_, true) => syn::Error::new_spanned(
            inputs,
            format!(
                "async action `{name}` must be `async fn {name}({recv}ctx: &ActionContext)`, or \
                 `async fn {name}({recv}input: &MyInput, ctx: &ActionContext)` with an input struct \
                 (`#[derive(onrush::ActionInput)]`), and return `Result<Changeset<Self>>`"
            ),
        ),
        (_, false) => syn::Error::new_spanned(
            inputs,
            format!(
                "sync action `{name}` takes {recv}and at most one input, \
                 `fn {name}({recv}input: &MyInput)` with an input struct \
                 (`#[derive(onrush::ActionInput)]`); make it `async fn` with `ctx: &ActionContext` \
                 to read other rows"
            ),
        ),
    }
}

/// The `T` of a collection action's `-> Result<T>`.
fn result_outcome(sig: &syn::Signature, name: &str) -> syn::Result<Type> {
    let syn::ReturnType::Type(_, ty) = &sig.output else {
        return Err(syn::Error::new_spanned(
            sig,
            format!("collection action `{name}` must return `Result<Changeset<Self>>`"),
        ));
    };
    if let Type::Path(p) = &**ty
        && let Some(last) = p.path.segments.last()
        && last.ident == "Result"
        && let syn::PathArguments::AngleBracketed(args) = &last.arguments
        && let Some(syn::GenericArgument::Type(t)) = args.args.first()
    {
        return Ok(t.clone());
    }
    Err(syn::Error::new_spanned(
        ty,
        format!(
            "collection action `{name}` must return `Result<T>` written out (`Result<Changeset<Self>>`), \
             so the macro can read what it produces"
        ),
    ))
}

fn check_name(name: &str, ident: &syn::Ident) -> syn::Result<()> {
    if ROUTE_SEGMENTS.contains(&name) {
        return Err(syn::Error::new_spanned(
            ident,
            format!(
                "`{name}` is reserved: it is a path segment of the resource's own routes \
                 (`new`, `edit`, `schema`, `live`), which an action's route would shadow; rename the \
                 action (e.g. `{name}_now`, or a more specific verb)"
            ),
        ));
    }
    if CRUD.contains(&name) {
        return Err(syn::Error::new_spanned(
            ident,
            format!(
                "`{name}` is a built-in CRUD action name and would be shadowed by it; rename the \
                 action (e.g. `{name}_now`)"
            ),
        ));
    }
    if RESERVED.contains(&name) || RESERVED_PREFIXES.iter().any(|p| name.starts_with(p)) {
        let hint = match name {
            "delete" => "discard` or `remove_post",
            "update" => "revise",
            "create" => "build",
            "all" | "filter" => "select",
            _ => "a more specific verb",
        };
        return Err(syn::Error::new_spanned(
            ident,
            format!(
                "action `{name}` collides with `Post::{name}`, which `toasty::Model` generates on \
                 the model (a duplicate definition) or onrush's own traits provide (which the \
                 action would silently shadow); rename it (for example `{hint}`)"
            ),
        ));
    }
    Ok(())
}

/// The handles that the body passes to `<ctx>.arg(..)` or `<ctx>.required_arg(..)` (with the
/// method name), where `<ctx>` is the name of the
/// `&ActionContext` parameter. Only a plain path (`Post::VIEWS`, `Self::VIEWS`) counts.
fn ctx_arg_handles(f: &ImplItemFn) -> Vec<(Path, String)> {
    use proc_macro2::{Delimiter, TokenTree};
    use quote::ToTokens;
    fn scan(stream: TokenStream2, ctx: &str, out: &mut Vec<(Path, String)>) {
        let tts: Vec<TokenTree> = stream.into_iter().collect();
        for (i, tt) in tts.iter().enumerate() {
            if let TokenTree::Group(g) = tt {
                scan(g.stream(), ctx, out);
            }
            if let (
                TokenTree::Ident(recv),
                Some(TokenTree::Punct(dot)),
                Some(TokenTree::Ident(method)),
                Some(TokenTree::Group(args)),
            ) = (tt, tts.get(i + 1), tts.get(i + 2), tts.get(i + 3))
                && recv == ctx
                && dot.as_char() == '.'
                && (method == "arg" || method == "required_arg")
                && args.delimiter() == Delimiter::Parenthesis
                && let Ok(path) = syn::parse2::<Path>(args.stream())
                && path.segments.len() >= 2
            {
                out.push((path, method.to_string()));
            }
        }
    }
    let ctx = f.sig.inputs.iter().find_map(|arg| {
        let FnArg::Typed(pat) = arg else { return None };
        let syn::Pat::Ident(id) = &*pat.pat else {
            return None;
        };
        is_context_param(&pat.ty).then(|| id.ident.to_string())
    });
    let mut out = Vec::new();
    if let Some(ctx) = ctx {
        scan(f.block.to_token_stream(), &ctx, &mut out);
    }
    out
}

/// `Self::VIEWS` names the resource inside the `impl`, but the checks live outside it: spell
/// `Self` as the type.
fn self_to_type(path: &Path, self_ty: &Type) -> TokenStream2 {
    let mut segments = path.segments.iter();
    match segments.next() {
        Some(first) if first.ident == "Self" && path.leading_colon.is_none() => {
            let rest: Vec<_> = segments.map(|s| &s.ident).collect();
            quote_spanned!(path.span() => <#self_ty> #(:: #rest)*)
        }
        _ => quote!(#path),
    }
}

/// `ctx: &ActionContext` is the spelling authors write, but an `async fn` may not elide the
/// lifetimes of a path type (E0726), and `ActionContext` carries two. Write them out.
fn elide_context_lifetimes(f: &mut ImplItemFn) {
    // The context is the last typed parameter (an input struct may come before it).
    for arg in f.sig.inputs.iter_mut() {
        let FnArg::Typed(pat) = arg else { continue };
        let Type::Reference(reference) = &mut *pat.ty else {
            continue;
        };
        let Type::Path(path) = &mut *reference.elem else {
            continue;
        };
        if let Some(last) = path.path.segments.last_mut()
            && last.ident == "ActionContext"
            && last.arguments.is_none()
        {
            last.arguments = syn::PathArguments::AngleBracketed(syn::parse_quote!(<'_, '_>));
        }
    }
}
