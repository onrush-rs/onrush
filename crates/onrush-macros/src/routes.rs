//! `routes!` — the declarative route table Deliverable 2 of "verified paths" builds
//! everything else on top of.
//!
//! Phoenix can verify `~p"/orders/#{id}"` at compile time because its router is
//! itself a compile-time macro. onrush's router is imperative `axum` calls, so
//! `routes!` makes the route table declarative instead: one item-position macro
//! invocation — near the **top** of the app crate root (`main.rs`/`lib.rs`),
//! above every `mod` declaration whose code calls `path!` (see the generated
//! `path!`'s own doc, below, for exactly why: it's a textual-scope restriction,
//! not the `$crate`-reaches-anywhere behavior an ordinary `#[macro_export]`
//! has) — that expands to four things, all generated together from the same
//! declaration so they can never drift apart:
//!
//! 1. `#[macro_export] macro_rules! path { ... }` — one arm **triple** per unique
//!    normalized pattern **and** one per unique declared (named) pattern (a
//!    plain-args arm, a with-query arm, and a wrong-arity/shape arm that names
//!    the pattern and its expected arg count; a declared spelling with
//!    placeholders adds `name = value` arms ahead of them), emitted directly, not
//!    forwarded, so `my_app::path!(..)` works from another crate and an app's own
//!    `macro_rules! path` can never capture a `path!` call, plus a final catch-all that forwards to [`crate::__onrush_no_route`] for a
//!    "did you mean" diagnostic. Because the arms are matched on the *literal
//!    token* the caller writes, an undeclared or misspelled pattern simply
//!    matches no arm but the catch-all — this is the whole compile-time
//!    verification story.
//! 2. `pub const ROUTE_PATTERNS: &[(&str, &str)]` — every declared `(method,
//!    pattern)`, in declared (not normalized) form, sorted by pattern then
//!    method. `declare`d entries carry the method `"*"`.
//! 3. `pub fn routes() -> AppRouter` (name overridable via `fn <name>;`) — the
//!    real axum wiring for every non-`declare`d entry (`resources` delegates to
//!    [`onrush_web::router::RouterExt::resources`]; everything else becomes
//!    `.route(pattern, get(h)…)`), plus [`onrush_view::path::set_table`] and
//!    [`onrush_web::routes::register`] calls so the template `path()` helper,
//!    the linter, and `rush routes` all see what was declared here.
//!
//! # The DSL
//!
//! ```ignore
//! onrush::routes! {
//!     fn app_routes;                              // optional: override the fn name (default `routes`)
//!     get  "/"                       => home;
//!     get  "/about"                  => about;
//!     resources "/posts"             => PostsController;
//!     post "/posts/{id}/comments"    => create_comment;
//!     get,post "/subscribe"          => subscribe;  // several verbs, one handler
//!     get  "/uploads/{*key}"         => serve_upload;
//!     declare "/login", "/logout";                  // wired by a merged router elsewhere
//! }
//! ```
//!
//! `resources "/posts" => derived Post;` mounts the same seven routes with the framework's
//! default pages (see `onrush_web::crud`); `derived Post with PostPages` names a
//! `ResourcePages<Post>` override, and `derived Post { actions publish, archive; }` also mounts
//! `POST /posts/{id}/publish` and `/archive`, each checked against `Post::ACTION_PUBLISH`
//! (a misspelled action, or one whose `#[action(edges(..))]` leaves out `html`, is a compile
//! error). An action with `#[action(many)]` is listed as `many publish`: that also declares its bulk route
//! `POST /posts/publish`, and the compiler checks the marker against the action, as it does for
//! `collection`. `derived Post { live; }` mounts two change streams: `GET /posts/live` and
//! `GET /posts/{id}/live`. It also makes the built-in pages refresh themselves. It works beside
//! `actions …;`, `with` and a nested block. A nested derived child takes `live;` too (`resources
//! "/comments" => derived Comment { live; };`): it mounts `GET /posts/{post_id}/comments/live` and
//! `…/{id}/live`. Each mount opts in on its own. `live;` on a controller mount is a
//! compile error. A derived resource can be the parent of a nested block, and a resource that marks its
//! foreign key `#[rush(parent)]` can be a derived child: `resources "/posts" => derived Post {
//! resources "/comments" => derived Comment; }` (one level; the child takes the same `with` and
//! `actions`). A child without the attribute, a child whose `belongs_to` names another model than
//! the derived parent, and a *flat* derived mount of a `#[rush(parent)]` resource are compile
//! errors.
//!
//! `{name}` and `{*name}` (axum 0.8 syntax) are the only placeholder forms; a
//! pattern must start with `/` and not end with `/` (except the bare `"/"`); a
//! `{*name}` wildcard must be the pattern's last segment. Each is checked at
//! expansion time with a `compile_error!` naming the offending literal, not left
//! to fail later inside axum's own router.
//!
//! `path!`'s call-site literal is written in either spelling — the declared,
//! named form (`path!("/posts/{id}/edit", id)`, preferred: it reads like the
//! route table and like the template `path()` helper) or the normalized
//! `{}`/`{*}` form (`path!("/posts/{}/edit", id)`) — because the arms are
//! matched on literal tokens, one set per spelling. A named spelling must use
//! the declared names exactly: `path!("/posts/{post}/edit", id)` against a
//! declared `{id}` is a compile error naming the declared spelling. Query
//! params are `?key = value` pairs after the positional arguments:
//! `path!("/posts", ?page = 2, ?q = q)`. A declared spelling also accepts
//! `name = value` arguments, in declared order, which is the taught form once
//! a pattern has more than one placeholder:
//! `path!("/posts/{post_id}/comments/{id}", post_id = p.id, id = c.id)` —
//! a wrong name or order is a compile error listing the declared names.
//! Positional stays accepted. A value can be a bare `Display` value (always present) or an
//! `Option<T>` (skipped on `None`) — both are wrapped in
//! `onrush_view::path::QueryArg` and resolved by an inherent-method-vs-
//! trait-method fallback, **not** a blanket-trait pair (which looks like it
//! should work but doesn't compile — see `QueryArg`'s doc for exactly why) —
//! see `build_p_arms`.
//!
//! # Hygiene: one resolved path, fully qualified
//!
//! Everything the expansion references — `path::build`, `path::Wildcard`,
//! `router::AppRouter`, `router::RouterExt`, `routes::register`,
//! `axum::routing::{get,post,…}`, and the `__onrush_no_route!` diagnostic helper
//! — is reachable from **one place**: `onrush_web`. So there is exactly one
//! hygiene decision here ([`resolve_web_crate`]), resolved once per `routes!`
//! expansion and spliced everywhere as an absolute path (`::onrush_web::…` or,
//! for an app that depends only on the umbrella, `::onrush::web::…` —
//! `onrush::web` *is* a `pub use onrush_web as web;` re-export, so every item
//! this module needs is reachable through it automatically). This is
//! deliberately **not** `$crate`-based: a `macro_rules!` item generated by a
//! proc macro is defined wherever that proc macro's *caller* is (the app crate),
//! so `$crate` inside it would mean "the app crate", not onrush-web — an
//! absolute, pre-resolved path sidesteps that entirely and is explicitly
//! sanctioned by the spec ("`$crate`-qualified or fully-qualified"). Proven end
//! to end for both dependency shapes: `tests/ui/pass/routes_basic.rs` (a direct
//! `onrush-web` dependency) and `examples/blog/tests/routes_umbrella.rs`
//! (`onrush = { path = "../onrush" }`, the umbrella-only shape every real app
//! uses — see that file's doc comment).

use std::collections::{HashMap, HashSet};

use proc_macro_crate::{FoundCrate, crate_name};
use proc_macro2::{Span, TokenStream as TokenStream2};
use quote::{format_ident, quote, quote_spanned};
use syn::parse::{Parse, ParseStream};
use syn::punctuated::Punctuated;
use syn::{Ident, Lit, LitStr, Token};

// =============================================================================
// Parsing
// =============================================================================

/// One HTTP verb the DSL understands. Deliberately a closed set (not "any
/// identifier") so a typo (`get` misspelled `gett`) is a targeted parse error
/// naming the valid verbs, rather than being silently treated as some other
/// kind of statement.
#[derive(Clone, Copy)]
enum Verb {
    Get,
    Post,
    Put,
    Patch,
    Delete,
}

impl Verb {
    fn parse_ident(id: &Ident) -> syn::Result<Self> {
        match id.to_string().as_str() {
            "get" => Ok(Verb::Get),
            "post" => Ok(Verb::Post),
            "put" => Ok(Verb::Put),
            "patch" => Ok(Verb::Patch),
            "delete" => Ok(Verb::Delete),
            other => Err(syn::Error::new(
                id.span(),
                format!(
                    "routes!: unknown verb `{other}` — expected `get`, `post`, `put`, \
                     `patch`, `delete`, `resources`, or `declare`"
                ),
            )),
        }
    }

    /// The `(method, pattern)` table's method spelling for this verb.
    fn as_str(self) -> &'static str {
        match self {
            Verb::Get => "GET",
            Verb::Post => "POST",
            Verb::Put => "PUT",
            Verb::Patch => "PATCH",
            Verb::Delete => "DELETE",
        }
    }

    /// The `axum::routing::<verb>` free function this verb calls.
    fn fn_ident(self) -> Ident {
        let name = match self {
            Verb::Get => "get",
            Verb::Post => "post",
            Verb::Put => "put",
            Verb::Patch => "patch",
            Verb::Delete => "delete",
        };
        Ident::new(name, Span::call_site())
    }
}

/// One statement inside `routes! { ... }`. The leading token(s) disambiguate
/// which arm applies — `resources`/`declare` are reserved words in this DSL
/// (not Rust keywords, just leading identifiers this parser recognizes);
/// anything else is parsed as a verb list.
enum RouteStmt {
    /// `<verb>[,<verb>...] "<pattern>" => <handler path>;` — one or more verbs
    /// sharing one handler.
    Route {
        verbs: Vec<Verb>,
        pattern: LitStr,
        handler: syn::Path,
    },
    /// `resources "<pattern>" => <ControllerType>;`, optionally `as <param>` (the name the
    /// nested children's parent placeholder takes) and a `{ resources "<pattern>" =>
    /// <ControllerType>; … }` block of nested resources (one level only).
    ///
    /// `resources "<pattern>" => derived <Resource> [with <Pages>] [{ actions a, b; … }];` is the
    /// derived-HTML form: `controller` then holds the **resource** type and `derived` the rest.
    Resources {
        pattern: LitStr,
        controller: syn::Path,
        derived: Option<DerivedMount>,
        param: Option<Ident>,
        nested: Vec<NestedResources>,
    },
    /// `declare "<pattern>"[, "<pattern>"...];` — declared for `path!`/`ROUTE_PATTERNS`
    /// and the template linter, but not wired into the generated router (some
    /// other, merged router owns it).
    Declare(Vec<LitStr>),
}

/// One name in a derived mount's `actions a, collection b, many c;` list: a member action
/// (`POST {base}/{id}/{name}`), written `collection name` a collection action
/// (`POST {base}/{name}`), or written `many name` a member action marked `#[action(many)]`
/// (its bulk route `POST {base}/{name}` joins the table). The marker is checked against the
/// declaration at compile time, in both directions.
struct ActionItem {
    name: Ident,
    collection: bool,
    many: bool,
}

impl Parse for ActionItem {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        // `collection draft` marks a collection action and `many publish` a bulk member
        // action; a lone `collection` or `many` is an action so named.
        let mut marker = None;
        if input.peek(Ident) && input.peek2(Ident) {
            let word = input.fork().parse::<Ident>()?;
            if word == "collection" || word == "many" {
                input.parse::<Ident>()?;
                marker = Some(word.to_string());
                // `many collection draft` / `collection many publish`: one marker per action.
                if input.peek(Ident) && input.peek2(Ident) {
                    let next = input.fork().parse::<Ident>()?;
                    if next == "collection" || next == "many" {
                        return Err(syn::Error::new(
                            next.span(),
                            "routes!: `many` and `collection` do not combine: `many` marks a \
                             member action (it takes `&self`) with `#[action(many)]`, \
                             `collection` an action with no `&self`; write one marker",
                        ));
                    }
                }
            }
        }
        Ok(ActionItem {
            name: input.parse()?,
            collection: marker.as_deref() == Some("collection"),
            many: marker.as_deref() == Some("many"),
        })
    }
}

/// Parse the `a, collection b, many c` list of an `actions` statement into `actions`, refusing
/// a name listed twice.
fn parse_action_list(body: ParseStream, actions: &mut Vec<ActionItem>) -> syn::Result<()> {
    let items = Punctuated::<ActionItem, Token![,]>::parse_separated_nonempty(body)?;
    body.parse::<Token![;]>()?;
    for item in items {
        if actions.iter().any(|a| a.name == item.name) {
            return Err(syn::Error::new(
                item.name.span(),
                format!("routes!: action `{}` is listed twice", item.name),
            ));
        }
        actions.push(item);
    }
    Ok(())
}

/// The derived-HTML half of `resources "<pattern>" => derived <Resource> …`.
struct DerivedMount {
    /// The `with <Pages>` override type (`DefaultPages` when absent).
    pages: Option<syn::Path>,
    /// The typed actions: member ones mounted as `POST {base}/{id}/{name}`, collection ones
    /// (`collection name`) as `POST {base}/{name}`.
    actions: Vec<ActionItem>,
    /// `live;` in the mount's `{ }` block: the index and show pages refresh themselves.
    live: bool,
}

/// Whether the next tokens are the `derived` keyword of `resources … => derived <Resource>`
/// (and not a path that merely starts with a module called `derived`).
fn peek_derived(input: ParseStream) -> bool {
    let fork = input.fork();
    matches!(fork.parse::<Ident>(), Ok(id) if id == "derived") && !fork.peek(Token![::])
}

/// One `resources "<pattern>" => <ControllerType>;` (or `=> derived <Resource> …;`) inside a
/// parent's `{ … }` block. For the derived form `controller` holds the **resource** type.
struct NestedResources {
    pattern: LitStr,
    controller: syn::Path,
    derived: Option<DerivedMount>,
}

/// The whole `routes! { ... }` invocation: an optional `fn <name>;` override
/// (may appear anywhere, at most once) plus the statements.
struct RoutesInput {
    fn_name: Option<Ident>,
    stmts: Vec<RouteStmt>,
}

impl Parse for RoutesInput {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let mut fn_name = None;
        let mut stmts = Vec::new();
        while !input.is_empty() {
            if input.peek(Token![fn]) {
                input.parse::<Token![fn]>()?;
                let name: Ident = input.parse()?;
                input.parse::<Token![;]>()?;
                if fn_name.is_some() {
                    return Err(syn::Error::new(
                        name.span(),
                        "routes!: `fn <name>;` may appear at most once",
                    ));
                }
                fn_name = Some(name);
                continue;
            }
            stmts.push(parse_stmt(input)?);
        }
        Ok(RoutesInput { fn_name, stmts })
    }
}

const STMT_HELP: &str = "routes!: expected a statement — `fn <name>;`, \
     `<verb>[,<verb>] \"<pattern>\" => <handler>;`, `resources \"<pattern>\" => \
     <Controller>;`, or `declare \"<pattern>\", ...;`";

fn parse_stmt(input: ParseStream) -> syn::Result<RouteStmt> {
    // Look ahead at the leading identifier (without consuming it from `input`)
    // to decide which statement shape this is — `resources`/`declare` are
    // reserved leading words, everything else is a verb list.
    let head: Ident = input
        .fork()
        .parse()
        .map_err(|_| syn::Error::new(input.span(), STMT_HELP))?;

    match head.to_string().as_str() {
        "resources" => {
            input.parse::<Ident>()?; // consume "resources"
            let pattern: LitStr = input.parse()?;
            input.parse::<Token![=>]>()?;
            let is_derived = peek_derived(input);
            let mut pages = None;
            if is_derived {
                input.parse::<Ident>()?; // consume "derived"
            }
            let controller: syn::Path = input.parse()?;
            if is_derived && input.peek(Ident) && input.fork().parse::<Ident>()? == "with" {
                input.parse::<Ident>()?;
                pages = Some(input.parse::<syn::Path>()?);
            }
            let param = if input.peek(Token![as]) {
                input.parse::<Token![as]>()?;
                Some(input.parse::<Ident>()?)
            } else {
                None
            };
            let mut nested = Vec::new();
            let mut actions: Vec<ActionItem> = Vec::new();
            let mut live = false;
            if input.peek(syn::token::Brace) {
                let body;
                let brace = syn::braced!(body in input);
                while !body.is_empty() {
                    if body.peek(Ident) && body.fork().parse::<Ident>()? == "live" {
                        let word: Ident = body.parse()?;
                        if !is_derived {
                            return Err(syn::Error::new(
                                word.span(),
                                "routes!: `live;` is only available on a derived mount \
                                 (`resources \"/posts\" => derived Post { live; }`): a controller \
                                 renders its own pages, so there is nothing for the framework to \
                                 keep live. Make the page a live view (`live_container`), or \
                                 derive the resource's pages",
                            ));
                        }
                        body.parse::<Token![;]>()?;
                        if live {
                            return Err(syn::Error::new(
                                word.span(),
                                "routes!: `live;` is listed twice",
                            ));
                        }
                        live = true;
                        continue;
                    }
                    if is_derived && body.peek(Ident) && body.fork().parse::<Ident>()? == "actions"
                    {
                        body.parse::<Ident>()?; // consume "actions"
                        parse_action_list(&body, &mut actions)?;
                        continue;
                    }
                    nested.push(parse_nested(&body)?);
                }
                if nested.is_empty() && actions.is_empty() && !live {
                    return Err(syn::Error::new(
                        brace.span.join(),
                        "routes!: an empty `{ }` block after a `resources` controller — list the \
                         nested `resources \"/children\" => ChildController;` lines inside, or end \
                         the statement with `;`",
                    ));
                }
                // A block ends the statement like an item's; a stray `;` after it is fine.
                if input.peek(Token![;]) {
                    input.parse::<Token![;]>()?;
                }
            } else {
                input.parse::<Token![;]>()?;
                if param.is_some() {
                    return Err(syn::Error::new_spanned(
                        pattern,
                        "routes!: `as <name>` renames the placeholder nested resources get, so it \
                         only makes sense with a `{ resources … }` block",
                    ));
                }
            }
            Ok(RouteStmt::Resources {
                pattern,
                controller,
                derived: is_derived.then_some(DerivedMount {
                    pages,
                    actions,
                    live,
                }),
                param,
                nested,
            })
        }
        "declare" => {
            input.parse::<Ident>()?; // consume "declare"
            let patterns = Punctuated::<LitStr, Token![,]>::parse_separated_nonempty(input)?;
            input.parse::<Token![;]>()?;
            Ok(RouteStmt::Declare(patterns.into_iter().collect()))
        }
        _ => {
            let verb_idents = Punctuated::<Ident, Token![,]>::parse_separated_nonempty(input)?;
            let verbs = verb_idents
                .iter()
                .map(Verb::parse_ident)
                .collect::<syn::Result<Vec<_>>>()?;
            let pattern: LitStr = input.parse()?;
            input.parse::<Token![=>]>()?;
            let handler: syn::Path = input.parse()?;
            input.parse::<Token![;]>()?;
            Ok(RouteStmt::Route {
                verbs,
                pattern,
                handler,
            })
        }
    }
}

/// One statement inside a parent's `{ … }` block: only `resources "<pattern>" => <Controller>;`,
/// and not itself nested (one level deep is the whole feature).
fn parse_nested(input: ParseStream) -> syn::Result<NestedResources> {
    let head: Ident = input.parse().map_err(|e| {
        syn::Error::new(
            e.span(),
            "routes!: inside a `resources … { }` block only `resources \"/children\" => \
             ChildController;` is allowed",
        )
    })?;
    if head != "resources" {
        return Err(syn::Error::new(
            head.span(),
            format!(
                "routes!: inside a `resources … {{ }}` block only `resources \"/children\" => \
                 ChildController;` is allowed (got `{head}`); declare other routes outside the block"
            ),
        ));
    }
    let pattern: LitStr = input.parse()?;
    input.parse::<Token![=>]>()?;
    let is_derived = peek_derived(input);
    if is_derived {
        input.parse::<Ident>()?; // consume "derived"
    }
    let controller: syn::Path = input.parse()?;
    let mut derived = None;
    if is_derived {
        let mut pages = None;
        if input.peek(Ident) && input.fork().parse::<Ident>()? == "with" {
            input.parse::<Ident>()?;
            pages = Some(input.parse::<syn::Path>()?);
        }
        let mut actions: Vec<ActionItem> = Vec::new();
        let mut live = false;
        if input.peek(syn::token::Brace) {
            let body;
            syn::braced!(body in input);
            while !body.is_empty() {
                let head: Ident = body.parse()?;
                if head == "live" {
                    body.parse::<Token![;]>()?;
                    if live {
                        return Err(syn::Error::new(
                            head.span(),
                            "routes!: `live;` is listed twice",
                        ));
                    }
                    live = true;
                    continue;
                }
                if head != "actions" {
                    return Err(syn::Error::new(
                        head.span(),
                        "routes!: a nested derived resource's `{ }` block takes only `live;` and \
                         `actions a, b;` (one level deep: a nested resource has no children of \
                         its own)",
                    ));
                }
                parse_action_list(&body, &mut actions)?;
            }
            if input.peek(Token![;]) {
                input.parse::<Token![;]>()?;
            }
            return Ok(NestedResources {
                pattern,
                controller,
                derived: Some(DerivedMount {
                    pages,
                    actions,
                    live,
                }),
            });
        }
        derived = Some(DerivedMount {
            pages,
            actions,
            live,
        });
    } else if input.peek(Token![as]) || input.peek(syn::token::Brace) {
        return Err(syn::Error::new(
            input.span(),
            "routes!: nested resources go one level deep: a nested resource cannot have its own \
             `{ … }` block or `as`. Deeper URLs such as \
             `/posts/{post_id}/comments/{comment_id}/likes` are a design smell (the Rails \
             guidance): give the grandchild its own top-level `resources` that reads its parent \
             from a query parameter or a foreign key, or nest it under the nearest parent only",
        ));
    }
    input.parse::<Token![;]>()?;
    Ok(NestedResources {
        pattern,
        controller,
        derived,
    })
}

/// The singular of a plural path segment, for the parent placeholder name (`posts` → `post`,
/// `categories` → `category`, `addresses` → `address`). Deliberately small: a segment it
/// cannot singularise with confidence returns `None` and the author names the placeholder
/// with `as person_id`, instead of the macro guessing a misleading name.
fn singularize(word: &str) -> Option<String> {
    if let Some(stem) = word.strip_suffix("ies").filter(|s| !s.is_empty()) {
        return Some(format!("{stem}y"));
    }
    for suffix in ["sses", "shes", "ches", "xes", "zes", "uses"] {
        if word.ends_with(suffix) {
            return Some(word[..word.len() - 2].to_string());
        }
    }
    if let Some(stem) = word.strip_suffix('s')
        && !stem.is_empty()
        && !stem.ends_with('s')
    {
        return Some(stem.to_string());
    }
    None
}

/// `post_id` for a path ending in `Post`, `blog_post_id` for `BlogPost`: the model's name in
/// snake case plus `_id`.
fn snake_id_of(ty: &syn::Path) -> String {
    let name = ty
        .segments
        .last()
        .map(|s| s.ident.to_string())
        .unwrap_or_default();
    let mut out = String::new();
    for (i, c) in name.chars().enumerate() {
        if c.is_uppercase() {
            if i != 0 {
                out.push('_');
            }
            out.extend(c.to_lowercase());
        } else {
            out.push(c);
        }
    }
    out.push_str("_id");
    out
}

/// The name of the placeholder a parent's nested children use for its id: the parent path's
/// last segment, singularised, plus `_id` (`/posts` → `post_id`, `/admin/blog-posts` →
/// `blog_post_id`), or the author's `as` name.
fn parent_param(pattern: &LitStr, as_name: Option<&Ident>) -> syn::Result<String> {
    if let Some(name) = as_name {
        // The child's member routes already use `{id}`: a parent named `id` would put two
        // `{id}` segments in one route, and the router keeps the last, so the parent read
        // would silently get the child's id.
        if name == "id" {
            return Err(syn::Error::new_spanned(
                name,
                "routes!: `as id` would name the parent's placeholder like the nested child's own \
                 `{id}` (`/posts/{id}/comments/{id}`); pick another name, e.g. `as post_id`",
            ));
        }
        return Ok(name.to_string());
    }
    let raw = pattern.value();
    let last = raw.rsplit('/').next().unwrap_or("").replace('-', "_");
    match singularize(&last) {
        Some(singular) => {
            let valid = singular
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && singular
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_');
            if valid {
                Ok(format!("{singular}_id"))
            } else {
                Err(syn::Error::new_spanned(
                    pattern,
                    format!(
                        "routes!: cannot name a placeholder from `{raw}`; write `resources \
                         {raw:?} => … as <name>_id {{ … }}`"
                    ),
                ))
            }
        }
        None => Err(syn::Error::new_spanned(
            pattern,
            format!(
                "routes!: cannot derive the parent placeholder from `{raw}` (it does not look like \
                 a regular plural); name it: `resources {raw:?} => … as <name>_id {{ … }}` — and \
                 read the parent with `conn.record_at::<Parent>(\"<name>_id\")`"
            ),
        )),
    }
}

/// The shared half of a derived mount (flat or nested): registers one
/// `POST {prefix}/{id}/{action}` entry per listed member action (`POST {prefix}/{action}` for a
/// collection action, and both for a `many` action) and returns the compile-time asserts
/// that each action exists on the resource and projects to the HTML edge, the typed action
/// handles, and the pages type.
#[allow(clippy::type_complexity)]
fn derived_actions(
    web: &TokenStream2,
    controller: &syn::Path,
    d: &DerivedMount,
    prefix: &str,
    entries: &mut Vec<DeclEntry>,
    seen: &mut HashSet<(String, String)>,
    wired_seen: &mut HashMap<String, String>,
) -> syn::Result<(TokenStream2, Vec<TokenStream2>, TokenStream2)> {
    for a in &d.actions {
        let path = if a.collection {
            format!("{prefix}/{}", a.name)
        } else {
            format!("{prefix}/{{id}}/{}", a.name)
        };
        let lit = LitStr::new(&path, a.name.span());
        let normalized = push_entry(entries, seen, "POST", &lit)?;
        check_wired_shape_conflict(wired_seen, &lit, &normalized)?;
        if a.many {
            // The bulk route of a `#[action(many)]` action: `POST {base}/{name}`.
            let lit = LitStr::new(&format!("{prefix}/{}", a.name), a.name.span());
            let normalized = push_entry(entries, seen, "POST", &lit)?;
            check_wired_shape_conflict(wired_seen, &lit, &normalized)?;
        }
    }
    let handle =
        |a: &Ident| format_ident!("ACTION_{}", a.to_string().to_uppercase(), span = a.span());
    let handles = d
        .actions
        .iter()
        .map(|a| {
            let konst = handle(&a.name);
            quote_spanned!(a.name.span() => #web::crud::AnyActionRef::from(<#controller>::#konst))
        })
        .collect();
    let asserts = d.actions.iter().map(|a| {
        let konst = handle(&a.name);
        let name = a.name.to_string();
        let collection = a.collection;
        // Say which way round it is: the marker is known here, the handle's kind at const eval.
        let many = a.many;
        let many_message = if many {
            format!(
                "routes!: action `{name}` is not marked `#[action(many)]`: list it as \
                 `actions {name}`, without `many`"
            )
        } else {
            format!(
                "routes!: action `{name}` is marked `#[action(many)]`: list it as \
                 `actions many {name}`, which also declares its bulk route `POST <base>/{name}`"
            )
        };
        let kind_message = if collection {
            format!(
                "routes!: action `{name}` is a member action (it takes `&self`): list it as \
                 `actions {name}`, without `collection` (that marks an action with no `&self`, \
                 mounted at `POST <base>/{name}`)"
            )
        } else {
            format!(
                "routes!: action `{name}` is a collection action (it has no `&self`): list it as \
                 `actions collection {name}`, which mounts `POST <base>/{name}`"
            )
        };
        quote_spanned! { a.name.span() =>
            const _: () = assert!(
                #web::crud::edges_project_html(<#controller>::#konst.edges()),
                concat!(
                    "routes!: action `", #name, "` of `", stringify!(#controller),
                    "` is not projected to the HTML edge: its \
                     `#[action(edges(..))]` leaves out `html`; add `html` or drop \
                     it from `actions`"
                ),
            );
            const _: () = assert!(
                <#controller>::#konst.is_collection() == #collection,
                #kind_message,
            );
            const _: () = assert!(
                <#controller>::#konst.is_many() == #many,
                #many_message,
            );
        }
    });
    let pages = match &d.pages {
        Some(p) => quote!(#p),
        None => quote!(#web::crud::DefaultPages),
    };
    Ok((quote!(#(#asserts)*), handles, pages))
}

/// A controller declared both nested (`resources "/posts" => P { resources "/comments" => C; }`)
/// and flat (`resources "/comments" => C;`) is refused: the nested controller is written
/// around `conn.parent()` (every flat request would be a `500`), and a flat mount of a child
/// is the one route that never checks the parent the child's visibility depends on.
fn reject_flat_and_nested_controller(stmts: &[RouteStmt]) -> syn::Result<()> {
    let key = |p: &syn::Path| quote!(#p).to_string();
    let nested: Vec<String> = stmts
        .iter()
        .flat_map(|s| match s {
            RouteStmt::Resources { nested, .. } => {
                nested.iter().map(|n| key(&n.controller)).collect()
            }
            _ => Vec::new(),
        })
        .collect();
    for stmt in stmts {
        if let RouteStmt::Resources {
            controller,
            derived: None,
            ..
        } = stmt
            && nested.contains(&key(controller))
        {
            return Err(syn::Error::new_spanned(
                controller,
                format!(
                    "routes!: `{}` is also declared nested inside a parent's `{{ }}` block; a \
                     nested controller reads its parent with `conn.parent()`, so a flat mount \
                     would bypass the parent check (and fail on every request). Mount it in one \
                     place only, or give the flat route its own controller",
                    key(controller)
                ),
            ));
        }
    }
    Ok(())
}

// =============================================================================
// Pattern validation + normalization
// =============================================================================

/// The kind of placeholder found at one position in a declared pattern —
/// determines both the normalized token (`{}` vs `{*}`) and, at codegen time,
/// whether the `path!` argument gets wrapped in [`onrush_view::path::Wildcard`]
/// (so its `/`s survive) or encoded like an ordinary segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Placeholder {
    Named,
    Wildcard,
}

/// Validate a declared route pattern and split it into the pieces the rest of
/// this module needs: the normalized form (`{name}` -> `{}`, `{*name}` ->
/// `{*}` — the literal text `path!`'s arms are matched on), the literal fragments
/// around its placeholders (`literals.len() == placeholders.len() + 1`, the
/// exact shape [`onrush_view::path::build`] wants), and each placeholder's kind
/// in order.
///
/// This is a hand-rolled duplicate of (the validating half of)
/// `onrush_view::path::normalize_pattern` rather than a dependency on
/// `onrush-view` from this proc-macro crate — see the module doc's "Hygiene"
/// section for why this crate keeps to one resolved runtime path (`onrush_web`)
/// instead of also linking `onrush-view` directly. It's a couple dozen lines;
/// the two are kept in sync by `tests/ui/pass/routes_basic.rs`, which exercises
/// both ends (`routes!`'s validation and `path::build`'s rendering) against the
/// same declared patterns.
fn validate_and_split(pattern: &LitStr) -> syn::Result<(String, Vec<String>, Vec<Placeholder>)> {
    let raw = pattern.value();
    if !raw.starts_with('/') {
        return Err(syn::Error::new_spanned(
            pattern,
            format!("routes!: pattern {raw:?} must start with `/`"),
        ));
    }
    if raw.len() > 1 && raw.ends_with('/') {
        return Err(syn::Error::new_spanned(
            pattern,
            format!("routes!: pattern {raw:?} must not end with `/` (except the bare \"/\")"),
        ));
    }
    if raw.contains("//") {
        // An empty segment here means `build`'s leading-`//` open-redirect
        // guard (see `onrush_view::path::build`'s doc) rewrites it away when
        // the placeholder that lands there renders empty, and the same
        // rewrite applies to a literal `//` baked into the pattern itself:
        // `path!("//x")` would render `/%2Fx`, which is not the string axum
        // registered (`//x`) and so can never actually match. Reject it here
        // instead of letting it compile into a route `path!` can build a link
        // for but the real router can't serve.
        return Err(syn::Error::new_spanned(
            pattern,
            format!("routes!: pattern {raw:?} must not contain an empty segment (`//`)"),
        ));
    }

    let chars: Vec<char> = raw.chars().collect();
    let mut normalized = String::with_capacity(raw.len());
    let mut literals = vec![String::new()];
    let mut placeholders: Vec<Placeholder> = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '}' => {
                return Err(syn::Error::new_spanned(
                    pattern,
                    format!("routes!: pattern {raw:?} has an unmatched `}}`"),
                ));
            }
            '{' => {
                let mut j = i + 1;
                let wildcard = chars.get(j) == Some(&'*');
                if wildcard {
                    j += 1;
                }
                let name_start = j;
                while j < chars.len() && chars[j] != '}' && chars[j] != '{' {
                    j += 1;
                }
                if j >= chars.len() || chars[j] != '}' {
                    return Err(syn::Error::new_spanned(
                        pattern,
                        format!("routes!: pattern {raw:?} has an unterminated `{{`"),
                    ));
                }
                let name: String = chars[name_start..j].iter().collect();
                if name.is_empty() {
                    return Err(syn::Error::new_spanned(
                        pattern,
                        format!("routes!: pattern {raw:?} has an empty `{{}}` placeholder"),
                    ));
                }
                let first = name.chars().next().unwrap();
                let valid_name = (first.is_ascii_alphabetic() || first == '_')
                    && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
                if !valid_name {
                    return Err(syn::Error::new_spanned(
                        pattern,
                        format!(
                            "routes!: pattern {raw:?}: placeholder name {name:?} must be an \
                             identifier — axum 0.8 syntax is `{{name}}` / `{{*name}}`, not \
                             `{{:name}}`"
                        ),
                    ));
                }
                if wildcard && j + 1 != chars.len() {
                    return Err(syn::Error::new_spanned(
                        pattern,
                        format!(
                            "routes!: pattern {raw:?}: a `{{*{name}}}` wildcard must be the \
                             last segment of the pattern"
                        ),
                    ));
                }
                normalized.push('{');
                if wildcard {
                    normalized.push('*');
                }
                normalized.push('}');
                placeholders.push(if wildcard {
                    Placeholder::Wildcard
                } else {
                    Placeholder::Named
                });
                literals.push(String::new());
                i = j + 1;
            }
            c => {
                // Reject characters that can never legitimately appear in an
                // axum route *pattern* (as opposed to a value being routed —
                // those go through `path::build`'s percent-encoder instead):
                // control characters (including newlines — a pattern is
                // always a single-line literal) and the syntax characters
                // that mean something else entirely in a URL (` ` is not a
                // valid path byte, `?` starts a query string, `#` starts a
                // fragment). Left unchecked, a pattern like `"/x?y=1"` would
                // be accepted here, get a `path!` arm, and land in
                // `ROUTE_PATTERNS`, but axum can never match it against a
                // real request — a dead route that *looks* verified.
                if c.is_control() || c == ' ' || c == '?' || c == '#' {
                    return Err(syn::Error::new_spanned(
                        pattern,
                        format!(
                            "routes!: pattern {raw:?} contains {c:?}, which can't appear in a \
                             route pattern (control characters, spaces, `?`, and `#` are not \
                             valid path bytes)"
                        ),
                    ));
                }
                normalized.push(c);
                literals.last_mut().unwrap().push(c);
                i += 1;
            }
        }
    }
    Ok((normalized, literals, placeholders))
}

// =============================================================================
// Declared-entry bookkeeping (feeds ROUTE_PATTERNS, the router body, and the
// register()/set_table() calls)
// =============================================================================

/// One `(method, pattern)` the macro has validated and is about to declare —
/// one per verb-route statement, four per `resources` statement (matching
/// exactly what [`onrush_web::router::RouterExt::resources`] wires), one per
/// `declare`d literal.
#[derive(Clone)]
struct DeclEntry {
    method: String,
    pattern: String,
    normalized: String,
    literals: Vec<String>,
    placeholders: Vec<Placeholder>,
}

/// Validate+normalize `pattern`, then push a [`DeclEntry`] for `(method,
/// pattern)` — erroring at `pattern`'s span if that exact pair was already
/// declared (the spec's "duplicate `(method, pattern)` is a `compile_error!`").
/// Returns the pattern's normalized form (callers that wire a real
/// `router.route(...)` call feed this straight into
/// [`check_wired_shape_conflict`] without recomputing it).
fn push_entry(
    entries: &mut Vec<DeclEntry>,
    seen: &mut HashSet<(String, String)>,
    method: &str,
    pattern: &LitStr,
) -> syn::Result<String> {
    let (normalized, literals, placeholders) = validate_and_split(pattern)?;
    let raw = pattern.value();
    if !seen.insert((method.to_string(), raw.clone())) {
        return Err(syn::Error::new_spanned(
            pattern,
            format!("routes!: duplicate route — `{method} {raw}` is declared more than once"),
        ));
    }
    entries.push(DeclEntry {
        method: method.to_string(),
        pattern: raw,
        normalized: normalized.clone(),
        literals,
        placeholders,
    });
    Ok(normalized)
}

/// Reject two *differently-spelled* patterns that collide once
/// `{name}`/`{*name}` placeholders are erased down to their `{}`/`{*}` shape
/// (`"/orders/{id}"` and `"/orders/{oid}"` both normalize to
/// `"/orders/{}"`)  — axum's router matches on path *shape*, not placeholder
/// spelling, so registering both panics at boot with "Insertion failed due to
/// conflict with previously registered route", regardless of which HTTP
/// method(s) either statement declares (matchit's structural conflict check
/// runs before method dispatch). `push_entry`'s own `seen` set only catches
/// the exact-spelling case (`"/orders/{id}"` declared twice); this closes the
/// gap so the shape collision is a `compile_error!`, spanned at the second
/// pattern, instead of a runtime panic — the whole point of `routes!`
/// pre-validating what the real router will accept.
///
/// Only called for entries that actually reach a `router.route(...)` call
/// (`RouteStmt::Route`/`RouteStmt::Resources` — see `expand_routes`) — a
/// `declare`d entry (Deliverable 2) is never wired into the router itself, so
/// two of *those* sharing a shape can't produce this panic and are left to
/// `push_entry`'s ordinary exact-duplicate check.
///
/// Two entries sharing the *exact same* raw pattern (typically the same path
/// declared once per verb, e.g. separate `get`/`post` statements for
/// `"/orders/{id}"`) are not a conflict — axum merges method routers
/// registered against one identical path string — so this only fires when the
/// raw spellings actually differ.
fn check_wired_shape_conflict(
    wired_seen: &mut HashMap<String, String>,
    pattern: &LitStr,
    normalized: &str,
) -> syn::Result<()> {
    let raw = pattern.value();
    match wired_seen.get(normalized) {
        Some(first_raw) if first_raw != &raw => Err(syn::Error::new_spanned(
            pattern,
            format!(
                "routes!: `{raw}` conflicts with `{first_raw}` — same shape after \
                 `{{}}`-normalization (both normalize to `{normalized}`); axum would reject \
                 this at startup (\"Insertion failed due to conflict with previously \
                 registered route\"). Use the same placeholder name in both, or give one a \
                 genuinely different path."
            ),
        )),
        _ => {
            wired_seen.entry(normalized.to_string()).or_insert(raw);
            Ok(())
        }
    }
}

// =============================================================================
// `routes!` expansion
// =============================================================================

/// Resolve the path to `onrush-web` — see the module doc's "Hygiene" section.
/// A direct `onrush-web` dependency resolves to `::onrush_web`; otherwise, a
/// direct `onrush` dependency (the umbrella — the documented way apps depend on
/// rush) resolves to `::onrush::web`, which *is* onrush-web (`pub use
/// onrush_web as web;`), so every item this module needs is reachable either
/// way. Same shape as this crate's `web_path()` (used by `#[memoize]`), kept as
/// its own copy — like `orm_path()`/`mcp_path()`/`web_path()` already are for
/// each other — so the error message names the right macro.
fn resolve_web_crate() -> syn::Result<TokenStream2> {
    if let Ok(found) = crate_name("onrush-web") {
        return Ok(match found {
            FoundCrate::Itself => quote!(::onrush_web),
            FoundCrate::Name(name) => {
                let id = Ident::new(&name, Span::call_site());
                quote!(::#id)
            }
        });
    }
    match crate_name("onrush") {
        Ok(FoundCrate::Itself) => Ok(quote!(crate::web)),
        Ok(FoundCrate::Name(name)) => {
            let id = Ident::new(&name, Span::call_site());
            Ok(quote!(::#id::web))
        }
        Err(_) => Err(syn::Error::new(
            Span::call_site(),
            "routes!: needs `onrush-web` (or the `onrush` umbrella crate) as a direct \
             dependency of this crate — neither could be resolved. Add one to Cargo.toml.",
        )),
    }
}

/// The last segment of a handler path, used only as a human-readable `note` for
/// [`onrush_web::routes::register`] (e.g. `create_comment` for
/// `super::create_comment`) — not load-bearing, just what shows up in `rush
/// routes`' DESCRIPTION column.
fn handler_note(handler: &syn::Path) -> String {
    handler
        .segments
        .last()
        .map(|s| s.ident.to_string())
        .unwrap_or_default()
}

pub(crate) fn expand_routes(input: TokenStream2) -> syn::Result<TokenStream2> {
    let parsed: RoutesInput = syn::parse2(input)?;
    let web = resolve_web_crate()?;
    let fn_name = parsed
        .fn_name
        .unwrap_or_else(|| Ident::new("routes", Span::call_site()));

    let mut entries: Vec<DeclEntry> = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    // Normalized-shape conflicts among entries that actually reach a
    // `router.route(...)` call — see `check_wired_shape_conflict`'s doc for
    // why `declare`d entries are excluded.
    let mut wired_seen: HashMap<String, String> = HashMap::new();
    let mut router_stmts: Vec<TokenStream2> = Vec::new();
    let mut register_stmts: Vec<TokenStream2> = Vec::new();

    reject_flat_and_nested_controller(&parsed.stmts)?;
    for stmt in &parsed.stmts {
        match stmt {
            RouteStmt::Route {
                verbs,
                pattern,
                handler,
            } => {
                let method = verbs
                    .iter()
                    .map(|v| v.as_str())
                    .collect::<Vec<_>>()
                    .join(",");
                let normalized = push_entry(&mut entries, &mut seen, &method, pattern)?;
                check_wired_shape_conflict(&mut wired_seen, pattern, &normalized)?;

                // One `.route(pattern, get(h).post(h)…)` call — every verb in
                // this statement shares the one handler, chained onto a single
                // `MethodRouter` the same way `RouterExt::resources` chains its
                // member actions.
                let mut method_router: Option<TokenStream2> = None;
                for v in verbs {
                    let vfn = v.fn_ident();
                    method_router = Some(match method_router {
                        None => quote!(#web::axum::routing::#vfn(#handler)),
                        Some(prev) => quote!(#prev.#vfn(#handler)),
                    });
                }
                let pat_str = pattern.value();
                router_stmts.push(quote! {
                    router = router.route(#pat_str, #method_router);
                });

                // Fills the gap `onrush_web::routes`' doc names: a hand-written
                // `.route(...)` is invisible to axum's own table, so `routes!`
                // registers it itself (source "declared").
                let note = handler_note(handler);
                register_stmts.push(quote! {
                    #web::routes::register(#method, #pat_str, "declared", #note);
                });
            }
            RouteStmt::Resources {
                pattern,
                controller,
                derived: derived_mount,
                param,
                nested,
            } => {
                let (base_normalized, _lits, base_placeholders) = validate_and_split(pattern)?;
                if !base_placeholders.is_empty() {
                    return Err(syn::Error::new_spanned(
                        pattern,
                        format!(
                            "routes!: `resources {:?}` — the base path must not contain \
                             placeholders (got `{base_normalized}`)",
                            pattern.value()
                        ),
                    ));
                }
                let base = pattern.value();
                // Exactly the four routes `RouterExt::resources` wires
                // (`crates/onrush-web/src/router.rs`) — kept in lockstep by
                // `tests/ui/pass/routes_basic.rs`, which builds a real router
                // from a `resources` entry and drives it.
                let derived: [(&str, String); 4] = [
                    ("GET,POST", base.clone()),
                    ("GET", format!("{base}/new")),
                    ("GET,PUT,PATCH,DELETE", format!("{base}/{{id}}")),
                    ("GET", format!("{base}/{{id}}/edit")),
                ];
                for (method, derived_pattern) in derived {
                    let lit = LitStr::new(&derived_pattern, pattern.span());
                    let normalized = push_entry(&mut entries, &mut seen, method, &lit)?;
                    check_wired_shape_conflict(&mut wired_seen, &lit, &normalized)?;
                }
                // `resources`'s four derived patterns above are computed from
                // the DSL literal `base`, but the router wiring below calls
                // `router.resources::<#controller>()`, which wires against
                // `#controller::base_path()` instead — a second, independent
                // source of truth. Nothing before this point ties the two
                // together, so a mismatch (e.g. `resources "/postz" =>
                // WidgetsController;` where `WidgetsController::base_path()`
                // returns `"/widgets"`) would compile clean: `path!` and
                // `ROUTE_PATTERNS` would "verify" `/postz/...` paths that the
                // real router 404s on, and `/widgets/...` would be live but
                // undeclared. This assert catches that at router-build time
                // (once, at boot — not per-request) instead of as a silent
                // 404 in production.
                if derived_mount.is_none() {
                    router_stmts.push(quote! {
                    assert_eq!(
                        <#controller as #web::Controller>::base_path(),
                        #base,
                        "routes!: `resources {:?} => {}` disagrees with its Controller::base_path() ({:?}) \
                         — routes! and the real router would wire different paths",
                        #base,
                        stringify!(#controller),
                        <#controller as #web::Controller>::base_path(),
                    );
                    router = router.resources::<#controller>();
                });
                }
                if let Some(d) = derived_mount {
                    // Derived HTML: the same four routes, one `POST {base}/{id}/{action}` per
                    // listed action, and the typed handles that make a misspelled action (or one
                    // that leaves out the `html` edge) a compile error.
                    let (asserts, handles, pages) = derived_actions(
                        &web,
                        controller,
                        d,
                        &base,
                        &mut entries,
                        &mut seen,
                        &mut wired_seen,
                    )?;
                    let mount_fn = if d.live {
                        // The two change streams, declared like any other route.
                        for tail in ["/live", "/{id}/live"] {
                            let lit = LitStr::new(&format!("{base}{tail}"), pattern.span());
                            let normalized = push_entry(&mut entries, &mut seen, "GET", &lit)?;
                            check_wired_shape_conflict(&mut wired_seen, &lit, &normalized)?;
                        }
                        quote!(derived_resources_live_any)
                    } else {
                        quote!(derived_resources_any)
                    };
                    router_stmts.push(quote! {
                        #asserts
                        // A resource with a `#[rush(parent)]` column is mounted nested, never
                        // flat: a flat mount would leave its parent key unscoped.
                        const _: () = assert!(
                            !#web::crud::is_parent_scoped::<#controller>(),
                            concat!(
                                "routes!: `", stringify!(#controller), "` has a #[rush(parent)] \
                                 column, so it cannot be mounted flat: nest it inside its parent's \
                                 block (`resources \"/parents\" => derived Parent {{ resources \
                                 \"/children\" => derived ", stringify!(#controller), "; }}`)"
                            ),
                        );
                        router = router.#mount_fn::<#controller, #pages>(
                            #base,
                            &[#(#handles),*],
                        );
                    });
                }
                // No register() call here: `RouterExt::resources` already
                // registers its four routes itself (source "controller") —
                // registering again under "declared" would just duplicate the
                // row in `rush routes`.

                // Nested resources: `/posts/{post_id}/comments…`. A separate path from the
                // base-placeholder rejection above on purpose: the parent's own base stays
                // placeholder-free, and the nested routes are the parent's base plus the
                // derived placeholder plus the child's own literal.
                if !nested.is_empty() {
                    let param_name = match (derived_mount.is_some(), param) {
                        // A derived parent names its placeholder from the model, as
                        // `conn.parent::<P>()` does (`Post` -> `post_id`, no singularisation).
                        (true, None) => snake_id_of(controller),
                        _ => parent_param(pattern, param.as_ref())?,
                    };
                    for child in nested {
                        let (child_norm, _l, child_ph) = validate_and_split(&child.pattern)?;
                        if !child_ph.is_empty() {
                            return Err(syn::Error::new_spanned(
                                &child.pattern,
                                format!(
                                    "routes!: nested `resources {:?}` — a nested base must not \
                                     contain placeholders (got `{child_norm}`); the parent's \
                                     `{{{param_name}}}` is added for you",
                                    child.pattern.value()
                                ),
                            ));
                        }
                        let child_base = child.pattern.value();
                        let prefix = format!("{base}/{{{param_name}}}{child_base}");
                        let derived: [(&str, String); 4] = [
                            ("GET,POST", prefix.clone()),
                            ("GET", format!("{prefix}/new")),
                            ("GET,PUT,PATCH,DELETE", format!("{prefix}/{{id}}")),
                            ("GET", format!("{prefix}/{{id}}/edit")),
                        ];
                        for (method, derived_pattern) in derived {
                            let lit = LitStr::new(&derived_pattern, child.pattern.span());
                            let normalized = push_entry(&mut entries, &mut seen, method, &lit)?;
                            check_wired_shape_conflict(&mut wired_seen, &lit, &normalized)?;
                        }
                        let child_controller = &child.controller;
                        if let Some(d) = &child.derived {
                            // A derived child: its pages come from the engine, its parent key
                            // from `#[rush(parent)]`. Compile-time checks: the attribute is
                            // there, and (under a derived parent) it names that parent.
                            let (asserts, handles, pages) = derived_actions(
                                &web,
                                child_controller,
                                d,
                                &prefix,
                                &mut entries,
                                &mut seen,
                                &mut wired_seen,
                            )?;
                            let child_mount_fn = if d.live {
                                // The child's two change streams, declared like any other route.
                                for tail in ["/live", "/{id}/live"] {
                                    let lit = LitStr::new(
                                        &format!("{prefix}{tail}"),
                                        child.pattern.span(),
                                    );
                                    let normalized =
                                        push_entry(&mut entries, &mut seen, "GET", &lit)?;
                                    check_wired_shape_conflict(&mut wired_seen, &lit, &normalized)?;
                                }
                                quote!(derived_nested_resources_live_any)
                            } else {
                                quote!(derived_nested_resources_any)
                            };
                            let parent_check = match (derived_mount.is_some(), controller) {
                                (true, parent_ty) => {
                                    let parent_name = parent_ty
                                        .segments
                                        .last()
                                        .map(|s| s.ident.to_string())
                                        .unwrap_or_default();
                                    quote! {
                                        const _: () = assert!(
                                            !#web::crud::is_parent_scoped::<#child_controller>()
                                                || #web::crud::parent_named::<#child_controller>(#parent_name),
                                            concat!(
                                                "routes!: `", stringify!(#child_controller),
                                                "` is nested under `", #parent_name, "`, but its \
                                                 #[rush(parent)] relation names a different \
                                                 model: point its `BelongsTo<..>` at `",
                                                #parent_name, "`, or nest it under its own parent"
                                            ),
                                        );
                                    }
                                }
                                (false, _) => quote! {},
                            };
                            router_stmts.push(quote! {
                                #asserts
                                const _: () = assert!(
                                    #web::crud::is_parent_scoped::<#child_controller>(),
                                    concat!(
                                        "routes!: `", stringify!(#child_controller), "` is a \
                                         derived nested resource but declares no \
                                         #[rush(parent)] column: mark its foreign key to the \
                                         parent `#[rush(parent)] post_id: Uuid` (next to the \
                                         `#[belongs_to(key = post_id, references = id)]` \
                                         relation) so the engine can stamp and scope it"
                                    ),
                                );
                                #parent_check
                                router = router.#child_mount_fn::<#child_controller, #pages>(
                                    #base,
                                    #param_name,
                                    #child_base,
                                    &[#(#handles),*],
                                );
                            });
                            continue;
                        }
                        router_stmts.push(quote! {
                            assert_eq!(
                                <#child_controller as #web::Controller>::base_path(),
                                #child_base,
                                "routes!: nested `resources {:?} => {}` disagrees with its Controller::base_path() ({:?}) \
                                 — a nested controller's base_path() is its own segment, relative to the parent",
                                #child_base,
                                stringify!(#child_controller),
                                <#child_controller as #web::Controller>::base_path(),
                            );
                            router = router.nested_resources::<#child_controller>(#base, #param_name);
                        });
                    }
                }
            }
            RouteStmt::Declare(patterns) => {
                for pattern in patterns {
                    push_entry(&mut entries, &mut seen, "*", pattern)?;
                    let pat_str = pattern.value();
                    register_stmts.push(quote! {
                        #web::routes::register("*", #pat_str, "declared", "declared");
                    });
                }
            }
        }
    }

    // `ROUTE_PATTERNS`: declared (not normalized) form, sorted by pattern then
    // method for a deterministic, diffable const.
    let mut sorted_entries = entries.clone();
    sorted_entries.sort_by(|a, b| a.pattern.cmp(&b.pattern).then(a.method.cmp(&b.method)));
    let route_pattern_tuples = sorted_entries.iter().map(|e| {
        let method = &e.method;
        let pattern = &e.pattern;
        quote!((#method, #pattern))
    });

    // `path!`'s arms: one triple per *unique normalized pattern* — several
    // declared entries (different verbs, or `resources`' four routes) can
    // share a normalized pattern, and they collapse to one arm triple here.
    //
    // `path!` accepts BOTH spellings, so each entry contributes up to two
    // triples: one keyed on its normalized form (`/posts/{}`) and one on its
    // declared, named form (`/posts/{id}`) — skipped when the two coincide
    // (no placeholders).
    let mut arm_seen: HashSet<String> = HashSet::new();
    let mut known_normalized: Vec<String> = Vec::new();
    let mut known_declared: Vec<String> = Vec::new();
    let mut p_arms: Vec<TokenStream2> = Vec::new();
    for e in &entries {
        if arm_seen.insert(e.normalized.clone()) {
            known_normalized.push(e.normalized.clone());
            p_arms.push(build_p_arms(
                &web,
                &e.normalized,
                false,
                &e.literals,
                &e.placeholders,
            ));
        }
        if e.pattern != e.normalized && arm_seen.insert(e.pattern.clone()) {
            known_declared.push(e.pattern.clone());
            p_arms.push(build_p_arms(
                &web,
                &e.pattern,
                true,
                &e.literals,
                &e.placeholders,
            ));
        }
    }

    // NOTE: `$($__rest:tt)*`, not `$(, $__rest:tt)*` — the latter requires a
    // literal comma before *every single* trailing token tree, so it can't
    // absorb a query-arg call's `? key = value` shape (those tokens aren't
    // comma-separated one-per-tt: `?`, `page`, `=`, `2` arrive as four bare
    // tts after the one separating comma). A call this arm was supposed to
    // catch — e.g. an undeclared `path!("/widgetz", ?page = 2)` — would then
    // match *no* arm at all and surface a raw "no rules expected `page`"
    // token error instead of this arm's "did you mean" diagnostic. Matching
    // one bare `tt` at a time (which happily matches a lone `,` too, since a
    // comma is itself a valid single token tree) absorbs any trailing token
    // shape.
    let catch_all = quote! {
        ($__lit:literal $($__rest:tt)*) => {
            #web::__onrush_no_route!($__lit, [#(#known_normalized),*], [#(#known_declared),*])
        };
    };

    let router_decl = if router_stmts.is_empty() {
        quote!(let router = #web::router::AppRouter::new();)
    } else {
        quote!(let mut router = #web::router::AppRouter::new();)
    };

    // `quote!` never interpolates `#var` inside a `///` doc comment (it's
    // plain text to the tokenizer, not a token tree with a `#` splice site) —
    // so the two doc blocks below that need to name the resolved `#web` path
    // are built as `String`s here and spliced in as `#[doc = ...]` attributes
    // instead, which *are* ordinary tokens. Whitespace-stripped because `web`
    // is itself a `TokenStream2` (`::onrush_web`, `crate::web`, …) whose
    // `Display` inserts a space around `::` (`":: onrush_web"`) — none of the
    // identifiers `resolve_web_crate` can produce contain a space, so this is
    // a safe, total way to get back the normal `::`-joined spelling for an
    // intra-doc link.
    let web_str = web.to_string().replace(' ', "");
    let route_patterns_doc = format!(
        "Every route this `routes!` invocation declared: `(method, pattern)`, \
         declared (not `{{}}`-normalized) form, sorted by pattern then method. \
         `declare`d entries carry the method `\"*\"`. Feeds \
         [`{web_str}::path::set_table`] — so `path!`, the template `path()` global, \
         and the template linter all resolve against exactly this table."
    );
    let fn_doc = format!(
        "Build this app's router from the `routes!` declaration above. \
         `resources` entries delegate to \
         [`{web_str}::router::RouterExt::resources`] (unchanged `_method` \
         dispatch + its own \"controller\"-sourced registration); every other \
         non-`declare`d entry becomes a plain `.route(...)` call, registered \
         here (source `\"declared\"`) so `rush routes` sees it too — the gap \
         `onrush_web::routes`' doc names. Also seeds the declared-route table \
         ([`{web_str}::path::set_table`]) the verified-path template helper and \
         linter resolve against. Call once, before mounting anything else \
         that reads that table."
    );

    Ok(quote! {
        // The arms are emitted directly, not through a hidden forwarder macro: a
        // forwarder's inner macro name resolves at the *call site*, which breaks
        // `my_app::path!(..)` from another crate (the hidden name is not in scope
        // there). It also keeps the anti-hijack property: nothing here names
        // another macro by a bare identifier, so an app's own `macro_rules! path`
        // can never capture a `path!` call.
        /// Build a verified path from this crate's `routes!` table (see `routes!`).
        #[macro_export]
        macro_rules! path {
            #(#p_arms)*
            #catch_all
        }

        #[doc = #route_patterns_doc]
        pub const ROUTE_PATTERNS: &[(&str, &str)] = &[
            #(#route_pattern_tuples),*
        ];

        #[doc = #fn_doc]
        pub fn #fn_name() -> #web::router::AppRouter {
            use #web::router::RouterExt as _;
            #web::path::set_table(ROUTE_PATTERNS);
            #router_decl
            #(#router_stmts)*
            #(#register_stmts)*
            router
        }
    })
}

/// Build one `path!` arm triple (no-query / with-query / wrong-arity) for a
/// single normalized pattern. `literals`/`placeholders` come straight out of
/// [`validate_and_split`] — `literals.len() == placeholders.len() + 1`.
///
/// The positional argument metavariables (`$__a0`, `$__a1`, …) are built via
/// `quote!{ $ #ident }` — a literal `$` token typed directly in this file's own
/// `quote!` calls, immediately followed by an interpolated ident. `quote!` only
/// treats `#` specially, so a bare `$` passes through unchanged; two adjacent
/// tokens (not their on-screen spacing) are what rustc's macro-by-example
/// parser looks for, so this reliably produces real `$name` metavariables in
/// the *generated* `macro_rules!` — a standard technique for a proc macro that
/// emits a `macro_rules!`.
///
/// A `{*name}` wildcard argument is wrapped in `#web::path::Wildcard(..)`
/// before being handed to `path::build`, so its `/`s survive encoding — an
/// ordinary `{name}` argument is passed as-is (and `path::build` percent-encodes
/// it, including any `/`, which is the whole security property).
///
/// Query values go through `onrush_view::path::QueryArg` — wrap `$v` in it and
/// call `.query_value()`. Two things that *look* like they'd solve "a bare
/// value or an already-`Option` value, same syntax" more simply were tried and
/// don't work; `QueryArg`'s own doc has the detail, briefly:
/// `impl<T: PathSegment> Foo for T` + `impl<T: PathSegment> Foo for
/// Option<T>` doesn't compile (E0119 — `Option` isn't `#[fundamental]`, so
/// rustc can't rule out a downstream `impl Display for Option<TheirType>` and
/// rejects the two blanket impls as conflicting), and
/// `::std::option::Option::from($v)` compiles but is ambiguous at the actual
/// call site (`Option<T>` has both a `Some`-wrapping blanket *and* a
/// reflexive identity blanket, so for an already-`Option<T>` argument
/// inference can't pick one without a type annotation `path!`'s generated code
/// doesn't have). `QueryArg` sidesteps both: an *inherent* method for
/// `QueryArg<Option<T>>` plus a blanket *trait* method (imported only inside
/// this arm's own block) for everything else — inherent-vs-trait preference
/// is unconditional, so there's no coherence check to fail and no ambiguity
/// to resolve.
fn build_p_arms(
    web: &TokenStream2,
    normalized: &str,
    declared: bool,
    literals: &[String],
    placeholders: &[Placeholder],
) -> TokenStream2 {
    let lit_pat = LitStr::new(normalized, Span::call_site());
    let literal_tokens: Vec<LitStr> = literals
        .iter()
        .map(|l| LitStr::new(l, Span::call_site()))
        .collect();

    let arg_pats: Vec<TokenStream2> = (0..placeholders.len())
        .map(|i| {
            let name = format_ident!("__a{i}");
            quote!( $ #name:expr )
        })
        .collect();
    let arg_refs: Vec<TokenStream2> = placeholders
        .iter()
        .enumerate()
        .map(|(i, kind)| {
            let name = format_ident!("__a{i}");
            match kind {
                Placeholder::Named => quote!( &$ #name ),
                Placeholder::Wildcard => quote!( &#web::path::Wildcard($ #name) ),
            }
        })
        .collect();
    let args_pattern = quote!( #(#arg_pats),* );
    let args_values = quote!( #(#arg_refs),* );
    let has_args = !placeholders.is_empty();

    let no_query = if has_args {
        quote! {
            (#lit_pat, #args_pattern $(,)?) => {
                #web::path::build(&[#(#literal_tokens),*], &[#args_values], &[])
            };
        }
    } else {
        quote! {
            (#lit_pat $(,)?) => {
                #web::path::build(&[#(#literal_tokens),*], &[], &[])
            };
        }
    };

    // Each `?key = value` goes through `QueryArg` — see its doc for why this
    // (an inherent method for `QueryArg<Option<T>>` plus a blanket *trait*
    // fallback for everything else) rather than the more obvious-looking
    // blanket-trait pair or `Option::from`, both of which look right and
    // aren't. `FallbackQueryValue` has to be brought into scope for the
    // fallback (bare-value) arm of that resolution to be reachable at all —
    // scoped to this block, not the caller's surrounding code.
    let query_pairs = quote! {
        &[$((
            stringify!($__k),
            #web::path::QueryArg($__v).query_value(),
        )),+]
    };
    // `#[allow(unused_imports)]`: for a `QueryArg<Option<T>>` argument the
    // *inherent* `query_value` always wins over the trait method (that's the
    // whole point of the inherent-vs-trait resolution `QueryArg`'s doc
    // explains above), which makes this `use` genuinely unused for an
    // all-`Option` query list — e.g. `path!("/x", ?q = some_option)`. Without the
    // `allow`, every such call site emits an `unused_imports` warning
    // attributed to the *`routes!` invocation*, not the `path!` call, which is a
    // hard error under `-D warnings` and a nonsensical diagnostic even without
    // it. The `use` still earns its keep for the bare-`Display` case, so it
    // can't just be dropped.
    let with_query = if has_args {
        quote! {
            (#lit_pat, #args_pattern, $(? $__k:ident = $__v:expr),+ $(,)?) => {
                {
                    #[allow(unused_imports)]
                    use #web::path::FallbackQueryValue as _;
                    #web::path::build(&[#(#literal_tokens),*], &[#args_values], #query_pairs)
                }
            };
        }
    } else {
        quote! {
            (#lit_pat, $(? $__k:ident = $__v:expr),+ $(,)?) => {
                {
                    #[allow(unused_imports)]
                    use #web::path::FallbackQueryValue as _;
                    #web::path::build(&[#(#literal_tokens),*], &[], #query_pairs)
                }
            };
        }
    };

    // Placed right after the two correct-arity arms (so a call with the RIGHT
    // literal but the WRONG shape hits this before it ever reaches the global
    // catch-all — which would otherwise "helpfully" suggest this exact pattern
    // right back at the caller).
    // Same `$($__rest:tt)*` reasoning as the catch-all arm above: a required
    // leading comma per trailing tt can't absorb a malformed `?key = value`
    // query shape (e.g. `path!("/widgets", ?page 2)`, missing the `=`), which
    // would otherwise fall through this arm with a raw token error instead of
    // this "wrong number or shape of arguments" message.
    let n = placeholders.len().to_string();
    let names = placeholder_names(normalized);
    let names_list = names.join(", ");
    let arity_note = if declared && has_args {
        format!(
            " (declared names, in order: {names_list}; write them positionally or as \
             `name = value` in that order)"
        )
    } else {
        String::new()
    };
    let arity_error = quote! {
        (#lit_pat $($__rest:tt)*) => {
            compile_error!(concat!(
                "path!(\"", #normalized, "\") takes ", #n,
                " path argument(s)", #arity_note, ", plus optional `?key = value` query pairs — \
                 wrong number or shape of arguments",
            ))
        };
    };

    // `name = value` arms (declared spelling only). Placed BEFORE the
    // positional arms: a positional `$a:expr` would happily swallow
    // `post_id = p.id` as an assignment expression. The names must be the
    // declared ones, in declared order; anything else that *looks* named
    // (`ident = ...`) is caught by `misnamed_arms` below and answered with the
    // declared names rather than a baffling type error from the assignment.
    let named_arms = if declared && has_args {
        let named_pat: Vec<TokenStream2> = names
            .iter()
            .enumerate()
            .map(|(i, name)| {
                let id = Ident::new(name, Span::call_site());
                let a = format_ident!("__a{i}");
                quote!( #id = $ #a:expr )
            })
            .collect();
        let named_pat = quote!( #(#named_pat),* );
        quote! {
            (#lit_pat, #named_pat $(,)?) => {
                #web::path::build(&[#(#literal_tokens),*], &[#args_values], &[])
            };
            (#lit_pat, #named_pat, $(? $__k:ident = $__v:expr),+ $(,)?) => {
                {
                    #[allow(unused_imports)]
                    use #web::path::FallbackQueryValue as _;
                    #web::path::build(&[#(#literal_tokens),*], &[#args_values], #query_pairs)
                }
            };
        }
    } else {
        quote!()
    };

    // An argument that *looks* named (`ident = ...`) in ANY position, after the
    // correct `name = value` arms failed: a wrong name, a wrong order, a
    // half-named call (`post_id = 1, 2` or `1, id = 2`), or names written
    // against the normalized `{}` spelling. One arm per position, each skipping
    // the earlier arguments as plain `expr`s, so a positional arm can never
    // parse `id = 2` as an assignment expression and answer with a type error
    // about `()`. (`==`, `+=`, ... are single tokens and never match `=`.)
    let misnamed_arms = if has_args {
        let msg = if declared {
            format!(
                "path!(\"{normalized}\"): `name = value` arguments must use the declared \
                 placeholder names, in declared order: {names_list}"
            )
        } else {
            format!(
                "path!(\"{normalized}\"): `name = value` arguments need the declared, \
                 named spelling of this pattern; the normalized `{{}}` spelling takes \
                 positional arguments only"
            )
        };
        let arms = (0..placeholders.len()).map(|k| {
            let skipped = (0..k).map(|i| {
                let p = format_ident!("__p{i}");
                quote!( $ #p:expr, )
            });
            quote! {
                (#lit_pat, #(#skipped)* $__n:ident = $($__rest:tt)*) => {
                    compile_error!(#msg)
                };
            }
        });
        quote!( #(#arms)* )
    } else {
        quote!()
    };

    quote! { #named_arms #misnamed_arms #no_query #with_query #arity_error }
}

/// The placeholder names of a pattern spelling in order (`{id}` -> `id`,
/// `{*rest}` -> `rest`). For a normalized spelling every name is empty, which
/// callers never ask for.
fn placeholder_names(pattern: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = pattern;
    while let Some(open) = rest.find('{') {
        let Some(close) = rest[open..].find('}') else {
            break;
        };
        let inner = &rest[open + 1..open + close];
        out.push(inner.trim_start_matches('*').to_string());
        rest = &rest[open + close + 1..];
    }
    out
}

// =============================================================================
// `__onrush_no_route!` — the catch-all arm's "did you mean" diagnostic
// =============================================================================

/// Parsed input to `__onrush_no_route!($lit, [$($normalized),*], [$($declared),*])`
/// — see [`expand_routes`]'s catch-all arm, which is the only place that ever
/// emits a call to this macro.
struct NoRouteArgs {
    lit: Lit,
    normalized: Vec<String>,
    declared: Vec<String>,
}

impl Parse for NoRouteArgs {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let lit: Lit = input.parse()?;
        input.parse::<Token![,]>()?;
        let content;
        syn::bracketed!(content in input);
        let normalized = Punctuated::<LitStr, Token![,]>::parse_terminated(&content)?;
        input.parse::<Token![,]>()?;
        let content;
        syn::bracketed!(content in input);
        let declared = Punctuated::<LitStr, Token![,]>::parse_terminated(&content)?;
        Ok(NoRouteArgs {
            lit,
            normalized: normalized.into_iter().map(|l| l.value()).collect(),
            declared: declared.into_iter().map(|l| l.value()).collect(),
        })
    }
}

/// Erase placeholder names: `/posts/{id}` -> `/posts/{}`, `/f/{*rest}` -> `/f/{*}`.
fn erase_placeholder_names(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len());
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        if c == '{' {
            let mut inner = String::new();
            let mut closed = false;
            for d in chars.by_ref() {
                if d == '}' {
                    closed = true;
                    break;
                }
                inner.push(d);
            }
            if !closed {
                out.push('{');
                out.push_str(&inner);
            } else if inner.starts_with('*') {
                out.push_str("{*}");
            } else {
                out.push_str("{}");
            }
        } else {
            out.push(c);
        }
    }
    out
}

pub(crate) fn expand_no_route(input: TokenStream2) -> syn::Result<TokenStream2> {
    let args: NoRouteArgs = syn::parse2(input)?;
    let message = match &args.lit {
        Lit::Str(s) => {
            let typed = s.value();
            // Same shape as a declared pattern but different placeholder
            // names: named spellings must match the declaration exactly.
            let erased = erase_placeholder_names(&typed);
            let same_shape: Vec<&String> = args
                .declared
                .iter()
                .filter(|d| erase_placeholder_names(d) == erased)
                .collect();
            if erased != typed && !same_shape.is_empty() {
                let list = same_shape
                    .iter()
                    .map(|d| format!("{d:?}"))
                    .collect::<Vec<_>>()
                    .join(" or ");
                format!(
                    "no route matches {typed:?} — placeholder names must match the declaration \
                     exactly; did you mean {list}? (the normalized spelling {erased:?} is also accepted)"
                )
            } else {
                let mut known: Vec<String> = args.normalized.clone();
                known.extend(args.declared.iter().cloned());
                match closest_match(&typed, &known) {
                    Some(best) => format!("no route matches {typed:?} — did you mean {best:?}?"),
                    None => format!(
                        "no route matches {typed:?} — no declared route is close; check \
                         `routes!` and the pattern's `{{name}}`/`{{}}` placeholders"
                    ),
                }
            }
        }
        // `path!`'s first argument wasn't even a string literal (e.g. `path!(42)`) —
        // none of the pattern-specific arms could ever have matched this
        // either, so name the real problem instead of a bogus "did you mean".
        other => format!(
            "path!(...)'s first argument must be a string literal path pattern, not `{}`",
            quote!(#other)
        ),
    };
    Ok(quote! { compile_error!(#message) })
}

/// The known pattern closest to `needle` by Levenshtein distance, within edit
/// distance 3 (else `None` — a distance-4+ "suggestion" is more likely to
/// mislead than help).
fn closest_match<'a>(needle: &str, known: &'a [String]) -> Option<&'a str> {
    known
        .iter()
        .map(|k| (levenshtein(needle, k), k.as_str()))
        .filter(|(d, _)| *d <= 3)
        .min_by_key(|(d, _)| *d)
        .map(|(_, k)| k)
}

/// Classic Levenshtein edit distance (insert/delete/substitute, unit cost),
/// hand-rolled — no new dependency for one small DP table, the same posture
/// `onrush_view::path` takes for its percent encoder. Operates on `char`s:
/// route patterns are effectively ASCII, so this doesn't need to be
/// grapheme-aware.
fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur: Vec<usize> = vec![0; b.len() + 1];
    for i in 1..=a.len() {
        cur[0] = i;
        for j in 1..=b.len() {
            let cost = if a[i - 1] == b[j - 1] { 0 } else { 1 };
            cur[j] = (prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn split(pat: &str) -> (String, Vec<String>, Vec<Placeholder>) {
        validate_and_split(&LitStr::new(pat, Span::call_site())).unwrap()
    }

    #[test]
    fn validate_and_split_plain_literal() {
        let (norm, lits, ph) = split("/about");
        assert_eq!(norm, "/about");
        assert_eq!(lits, vec!["/about".to_string()]);
        assert!(ph.is_empty());
    }

    #[test]
    fn validate_and_split_bare_slash() {
        let (norm, lits, ph) = split("/");
        assert_eq!(norm, "/");
        assert_eq!(lits, vec!["/".to_string()]);
        assert!(ph.is_empty());
    }

    #[test]
    fn validate_and_split_named_placeholder() {
        let (norm, lits, ph) = split("/posts/{id}/edit");
        assert_eq!(norm, "/posts/{}/edit");
        assert_eq!(lits, vec!["/posts/".to_string(), "/edit".to_string()]);
        assert_eq!(ph.len(), 1);
        assert!(matches!(ph[0], Placeholder::Named));
    }

    #[test]
    fn validate_and_split_multiple_placeholders() {
        let (norm, lits, ph) = split("/posts/{post_id}/comments/{id}");
        assert_eq!(norm, "/posts/{}/comments/{}");
        assert_eq!(
            lits,
            vec![
                "/posts/".to_string(),
                "/comments/".to_string(),
                "".to_string(),
            ]
        );
        assert_eq!(ph.len(), 2);
        assert!(ph.iter().all(|p| matches!(p, Placeholder::Named)));
    }

    #[test]
    fn validate_and_split_wildcard() {
        let (norm, lits, ph) = split("/uploads/{*key}");
        assert_eq!(norm, "/uploads/{*}");
        assert_eq!(lits, vec!["/uploads/".to_string(), "".to_string()]);
        assert_eq!(ph.len(), 1);
        assert!(matches!(ph[0], Placeholder::Wildcard));
    }

    #[test]
    fn rejects_missing_leading_slash() {
        let err = validate_and_split(&LitStr::new("about", Span::call_site())).unwrap_err();
        assert!(err.to_string().contains("must start with `/`"), "{err}");
    }

    #[test]
    fn rejects_trailing_slash() {
        let err = validate_and_split(&LitStr::new("/posts/", Span::call_site())).unwrap_err();
        assert!(err.to_string().contains("must not end with `/`"), "{err}");
    }

    #[test]
    fn bare_slash_is_not_a_trailing_slash_violation() {
        assert!(validate_and_split(&LitStr::new("/", Span::call_site())).is_ok());
    }

    #[test]
    fn rejects_an_empty_segment() {
        let err = validate_and_split(&LitStr::new("//x", Span::call_site())).unwrap_err();
        assert!(err.to_string().contains("empty segment"), "{err}");
    }

    #[test]
    fn rejects_an_empty_segment_in_the_middle_of_a_pattern() {
        let err = validate_and_split(&LitStr::new("/posts//edit", Span::call_site())).unwrap_err();
        assert!(err.to_string().contains("empty segment"), "{err}");
    }

    #[test]
    fn rejects_old_axum_colon_syntax() {
        let err = validate_and_split(&LitStr::new("/posts/{:id}", Span::call_site())).unwrap_err();
        assert!(err.to_string().contains("must be an identifier"), "{err}");
    }

    #[test]
    fn rejects_empty_placeholder() {
        let err = validate_and_split(&LitStr::new("/posts/{}", Span::call_site())).unwrap_err();
        assert!(err.to_string().contains("empty"), "{err}");
    }

    #[test]
    fn rejects_unterminated_brace() {
        let err = validate_and_split(&LitStr::new("/posts/{id", Span::call_site())).unwrap_err();
        assert!(err.to_string().contains("unterminated"), "{err}");
    }

    #[test]
    fn rejects_unmatched_closing_brace() {
        let err = validate_and_split(&LitStr::new("/posts/}", Span::call_site())).unwrap_err();
        assert!(err.to_string().contains("unmatched"), "{err}");
    }

    #[test]
    fn rejects_space_in_pattern() {
        let err = validate_and_split(&LitStr::new("/we ird", Span::call_site())).unwrap_err();
        assert!(err.to_string().contains("valid path bytes"), "{err}");
    }

    #[test]
    fn rejects_query_syntax_in_pattern() {
        let err = validate_and_split(&LitStr::new("/x?y=1", Span::call_site())).unwrap_err();
        assert!(err.to_string().contains("valid path bytes"), "{err}");
    }

    #[test]
    fn rejects_fragment_syntax_in_pattern() {
        let err = validate_and_split(&LitStr::new("/x#frag", Span::call_site())).unwrap_err();
        assert!(err.to_string().contains("valid path bytes"), "{err}");
    }

    #[test]
    fn rejects_control_character_in_pattern() {
        let err = validate_and_split(&LitStr::new("/x\ny", Span::call_site())).unwrap_err();
        assert!(err.to_string().contains("valid path bytes"), "{err}");
    }

    #[test]
    fn rejects_wildcard_not_in_last_position() {
        let err = validate_and_split(&LitStr::new("/uploads/{*key}/meta", Span::call_site()))
            .unwrap_err();
        assert!(
            err.to_string().contains("must be the last segment"),
            "{err}"
        );
    }

    #[test]
    fn levenshtein_basics() {
        assert_eq!(levenshtein("", ""), 0);
        assert_eq!(levenshtein("abc", "abc"), 0);
        assert_eq!(levenshtein("abc", ""), 3);
        assert_eq!(levenshtein("/post/{}", "/posts/{}"), 1);
        assert_eq!(levenshtein("kitten", "sitting"), 3);
    }

    #[test]
    fn closest_match_finds_a_near_miss_within_distance_3() {
        let known = vec!["/posts/{}".to_string(), "/about".to_string()];
        assert_eq!(closest_match("/post/{}", &known), Some("/posts/{}"));
    }

    #[test]
    fn closest_match_gives_up_past_distance_3() {
        let known = vec!["/posts/{}".to_string()];
        assert_eq!(closest_match("/completely/different/thing", &known), None);
    }

    #[test]
    fn closest_match_on_empty_table_is_none() {
        assert_eq!(closest_match("/anything", &[]), None);
    }

    /// End-to-end shape check on the expansion itself: parse the spec's DSL
    /// example and assert the generated tokens contain what they must — every
    /// item name, the deduped/sorted `ROUTE_PATTERNS`, and the duplicate-arm
    /// collapse for `resources`' member route vs. an explicit `path!` pattern that
    /// happens to coincide with it. A full compile of the *generated* code
    /// (not just this shape check) is `tests/ui/pass/routes_basic.rs` and
    /// `examples/blog/tests/routes_umbrella.rs`.
    #[test]
    fn singularize_covers_the_regular_plurals_and_declines_the_rest() {
        for (plural, singular) in [
            ("posts", "post"),
            ("categories", "category"),
            ("addresses", "address"),
            ("boxes", "box"),
            ("batches", "batch"),
            ("buses", "bus"),
            ("blog_posts", "blog_post"),
        ] {
            assert_eq!(singularize(plural).as_deref(), Some(singular), "{plural}");
        }
        for word in ["staff", "people", "address", "s", ""] {
            assert_eq!(singularize(word), None, "{word:?}");
        }
    }

    #[test]
    fn a_nested_block_expands_to_the_parent_placeholder_routes() {
        let input: TokenStream2 = syn::parse_str(
            r#"
                resources "/admin/blog-posts" => PostsController {
                    resources "/comments" => CommentsController;
                }
            "#,
        )
        .unwrap();
        let expanded = expand_routes(input).unwrap().to_string();
        assert!(
            expanded.contains("\"GET,POST\" , \"/admin/blog-posts/{blog_post_id}/comments\""),
            "{expanded}"
        );
        assert!(
            expanded.contains(
                "\"GET,PUT,PATCH,DELETE\" , \"/admin/blog-posts/{blog_post_id}/comments/{id}\""
            ),
            "{expanded}"
        );
        assert!(expanded.contains("nested_resources"), "{expanded}");
        assert!(
            expanded.contains("\"/admin/blog-posts/{}/comments/{}\""),
            "{expanded}"
        );
    }

    #[test]
    fn a_many_marker_declares_the_bulk_route() {
        let input: TokenStream2 =
            syn::parse_str(r#"resources "/posts" => derived Post { actions many publish; };"#)
                .unwrap();
        let expanded = expand_routes(input).unwrap().to_string();
        assert!(
            expanded.contains("\"POST\" , \"/posts/{id}/publish\""),
            "{expanded}"
        );
        assert!(
            expanded.contains("\"POST\" , \"/posts/publish\""),
            "{expanded}"
        );
        assert!(expanded.contains("is_many"), "{expanded}");

        // A nested child's bulk route sits under the parent's placeholder.
        let nested: TokenStream2 = syn::parse_str(
            r#"resources "/posts" => derived Post { resources "/comments" => derived Comment { actions many flag; }; }"#,
        )
        .unwrap();
        let expanded = expand_routes(nested).unwrap().to_string();
        assert!(
            expanded.contains("\"POST\" , \"/posts/{post_id}/comments/flag\""),
            "{expanded}"
        );

        // A lone `many` is an action so named; `many collection x` is refused.
        let named: TokenStream2 =
            syn::parse_str(r#"resources "/posts" => derived Post { actions many, many many; };"#)
                .unwrap();
        let err = expand_routes(named).unwrap_err().to_string();
        assert!(err.contains("action `many` is listed twice"), "{err}");
        for both in ["many collection draft", "collection many draft"] {
            let input: TokenStream2 = syn::parse_str(&format!(
                r#"resources "/posts" => derived Post {{ actions {both}; }};"#
            ))
            .unwrap();
            let err = expand_routes(input).unwrap_err().to_string();
            assert!(err.contains("do not combine"), "{both}: {err}");
        }
    }

    #[test]
    fn a_derived_resource_expands_to_its_routes_actions_and_typed_handles() {
        let input: TokenStream2 = syn::parse_str(
            r#"
                resources "/posts" => derived Post with PostPages { actions publish, archive; };
                resources "/notes" => derived Note;
            "#,
        )
        .unwrap();
        let expanded = expand_routes(input).unwrap().to_string();
        // The seven routes' patterns, plus one POST per listed action, in ROUTE_PATTERNS.
        assert!(expanded.contains("\"GET,POST\" , \"/posts\""), "{expanded}");
        assert!(
            expanded.contains("\"POST\" , \"/posts/{id}/publish\""),
            "{expanded}"
        );
        assert!(
            expanded.contains("\"POST\" , \"/posts/{id}/archive\""),
            "{expanded}"
        );
        assert!(!expanded.contains("/notes/{id}/publish"), "{expanded}");
        // `path!` knows the action routes (both spellings).
        assert!(expanded.contains("\"/posts/{}/publish\""), "{expanded}");
        // The router call carries the override type and the typed handles, so a misspelled
        // action is a rustc error at the action's name.
        assert!(
            expanded.contains("derived_resources_any :: < Post , PostPages >"),
            "{expanded}"
        );
        assert!(
            expanded.contains("< Post > :: ACTION_PUBLISH"),
            "{expanded}"
        );
        assert!(expanded.contains("edges_project_html"), "{expanded}");
        assert!(
            expanded.contains(
                "derived_resources_any :: < Note , :: onrush_web :: crud :: DefaultPages >"
            ) || expanded.contains("crud :: DefaultPages"),
            "{expanded}"
        );
        // No `Controller::base_path()` assertion for a derived resource: it has no controller.
        assert!(
            !expanded.contains("Controller > :: base_path () , \"/posts\""),
            "{expanded}"
        );
    }

    #[test]
    fn a_derived_resource_can_parent_a_nested_block_but_not_be_one() {
        let ok: TokenStream2 = syn::parse_str(
            r#"
                resources "/posts" => derived Post {
                    actions publish;
                    resources "/comments" => CommentsController;
                }
            "#,
        )
        .unwrap();
        let expanded = expand_routes(ok).unwrap().to_string();
        assert!(
            expanded.contains("\"/posts/{post_id}/comments\""),
            "{expanded}"
        );
        assert!(expanded.contains("\"/posts/{id}/publish\""), "{expanded}");

        // A derived child nests: routes under the parent's placeholder, the nested mount, and
        // the compile-time checks that the child declares `#[rush(parent)]` and names `Post`.
        let nested: TokenStream2 = syn::parse_str(
            r#"
                resources "/posts" => derived Post {
                    resources "/comments" => derived Comment with CommentPages { actions flag; };
                }
            "#,
        )
        .unwrap();
        let expanded = expand_routes(nested).unwrap().to_string();
        for pattern in [
            "\"GET,POST\" , \"/posts/{post_id}/comments\"",
            "\"GET\" , \"/posts/{post_id}/comments/new\"",
            "\"GET,PUT,PATCH,DELETE\" , \"/posts/{post_id}/comments/{id}\"",
            "\"POST\" , \"/posts/{post_id}/comments/{id}/flag\"",
        ] {
            assert!(expanded.contains(pattern), "{pattern}: {expanded}");
        }
        assert!(expanded.contains("derived_nested_resources_any :: < Comment , CommentPages >"));
        assert!(expanded.contains("parent_named :: < Comment > (\"Post\")"));
        assert!(expanded.contains("is_parent_scoped :: < Comment >"));
        // A flat derived mount carries the compile-time refusal for parent-scoped resources.
        let flat: TokenStream2 = syn::parse_str(r#"resources "/notes" => derived Note;"#).unwrap();
        let expanded = expand_routes(flat).unwrap().to_string();
        assert!(
            expanded.contains("! :: onrush_web :: crud :: is_parent_scoped :: < Note >")
                || expanded.contains("is_parent_scoped :: < Note >"),
            "{expanded}"
        );
        // One level only, and no `as`/children on a derived child.
        let deep: TokenStream2 = syn::parse_str(
            r#"resources "/posts" => derived Post { resources "/c" => derived Comment { resources "/l" => Likes; }; }"#,
        )
        .unwrap();
        let err = expand_routes(deep).unwrap_err().to_string();
        assert!(err.contains("only `live;` and `actions"), "{err}");
        // A nested child takes `live;` on its own: the live mount function and its two routes.
        let live_child: TokenStream2 = syn::parse_str(
            r#"resources "/posts" => derived Post { resources "/comments" => derived Comment with CommentPages { live; }; }"#,
        )
        .unwrap();
        let expanded = expand_routes(live_child).unwrap().to_string();
        assert!(
            expanded.contains("derived_nested_resources_live_any :: < Comment , CommentPages >")
        );
        assert!(
            expanded.contains("\"/posts/{post_id}/comments/live\""),
            "{expanded}"
        );
        assert!(
            expanded.contains("\"/posts/{post_id}/comments/{id}/live\""),
            "{expanded}"
        );

        // The nested/flat duplicate check still sees a controller mounted both ways, under a
        // derived parent too.
        let dup: TokenStream2 = syn::parse_str(
            r#"
                resources "/posts" => derived Post { resources "/comments" => CommentsController; }
                resources "/comments" => CommentsController;
            "#,
        )
        .unwrap();
        let err = expand_routes(dup).unwrap_err().to_string();
        assert!(err.contains("also declared nested"), "{err}");
    }

    #[test]
    fn derived_misuse_is_a_targeted_error() {
        for (src, needle) in [
            (
                r#"resources "/posts" => derived Post { actions publish, publish; };"#,
                "listed twice",
            ),
            (
                r#"resources "/posts" => derived Post { actions publish; actions publish; };"#,
                "listed twice",
            ),
            // `actions` is reserved to a derived mount's block.
            (
                r#"resources "/posts" => PostsController { actions publish; }"#,
                "only `resources",
            ),
        ] {
            let input: TokenStream2 = syn::parse_str(src).unwrap();
            let err = expand_routes(input).unwrap_err().to_string();
            assert!(err.contains(needle), "{src}: {err}");
        }
    }

    #[test]
    fn a_module_called_derived_is_still_a_controller_path() {
        let input: TokenStream2 =
            syn::parse_str(r#"resources "/posts" => derived::PostsController;"#).unwrap();
        let expanded = expand_routes(input).unwrap().to_string();
        assert!(
            expanded.contains("resources :: < derived :: PostsController >"),
            "{expanded}"
        );
    }

    #[test]
    fn a_nested_block_rejects_everything_but_one_level_of_resources() {
        for (src, needle) in [
            (
                r#"resources "/posts" => P { resources "/c" => C { resources "/l" => L; } }"#,
                "one level deep",
            ),
            (
                r#"resources "/posts" => P { get "/x" => h; }"#,
                "only `resources",
            ),
            (r#"resources "/posts" => P { }"#, "empty `{ }` block"),
            (
                r#"resources "/posts" => P as post_id;"#,
                "only makes sense with",
            ),
            (
                r#"resources "/posts" => P { resources "/{x}/c" => C; }"#,
                "must not contain placeholders",
            ),
            (
                r#"resources "/posts" => P as id { resources "/c" => C; }"#,
                "`as id` would name the parent's placeholder",
            ),
            (
                r#"resources "/2fas" => P { resources "/c" => C; }"#,
                "cannot name a placeholder",
            ),
            (
                r#"resources "/posts" => P { resources "/comments" => C; } resources "/comments" => C;"#,
                "is also declared nested",
            ),
            (
                r#"resources "/comments" => C; resources "/posts" => P { resources "/comments" => C; }"#,
                "is also declared nested",
            ),
        ] {
            let input: TokenStream2 = syn::parse_str(src).unwrap();
            let err = expand_routes(input).unwrap_err().to_string();
            assert!(err.contains(needle), "{src}: {err}");
        }
    }

    #[test]
    fn expand_routes_produces_the_expected_shape() {
        let input: TokenStream2 = syn::parse_str(
            r#"
                fn app_routes;
                get  "/"                       => home;
                get  "/about"                  => about;
                resources "/posts"             => PostsController;
                post "/posts/{id}/comments"    => create_comment;
                get,post "/subscribe"          => subscribe;
                get  "/uploads/{*key}"         => serve_upload;
                declare "/login", "/logout";
            "#,
        )
        .unwrap();
        let expanded = expand_routes(input).unwrap().to_string();

        // The fn-name override was honored.
        assert!(expanded.contains("fn app_routes"), "{expanded}");
        assert!(!expanded.contains("fn routes ("), "{expanded}");

        // ROUTE_PATTERNS carries every declared (method, pattern), `resources`
        // expanded to its four routes, and `declare`d entries got method "*".
        assert!(expanded.contains("ROUTE_PATTERNS"));
        assert!(expanded.contains("\"GET\" , \"/\""));
        assert!(expanded.contains("\"GET,POST\" , \"/posts\""));
        assert!(expanded.contains("\"GET\" , \"/posts/new\""));
        assert!(expanded.contains("\"GET,PUT,PATCH,DELETE\" , \"/posts/{id}\""));
        assert!(expanded.contains("\"GET\" , \"/posts/{id}/edit\""));
        assert!(expanded.contains("\"POST\" , \"/posts/{id}/comments\""));
        assert!(expanded.contains("\"GET,POST\" , \"/subscribe\""));
        assert!(expanded.contains("\"GET\" , \"/uploads/{*key}\""));
        assert!(expanded.contains("\"*\" , \"/login\""));
        assert!(expanded.contains("\"*\" , \"/logout\""));

        // `path!` arms exist for a plain literal, a named placeholder (shared by
        // the `resources` member route), and a wildcard.
        assert!(expanded.contains("\"/about\""));
        assert!(expanded.contains("\"/posts/{}\""));
        assert!(expanded.contains("\"/uploads/{*}\""));
        // ... and `path!` additionally accepts the declared, named spelling;
        // no hidden forwarder macro remains, and no `path!` is emitted (removed in 0.23).
        assert!(!expanded.contains("__onrush_route_path"), "{expanded}");
        // Declared spellings with placeholders also get `name = value` arms.
        assert!(expanded.contains("id = $ __a0 : expr"), "{expanded}");
        assert!(expanded.contains("\"/posts/{id}\" ,"), "{expanded}");
        assert!(expanded.contains("\"/uploads/{*key}\" ,"), "{expanded}");
        assert!(expanded.contains("macro_rules ! path"), "{expanded}");
        assert!(!expanded.contains("macro_rules ! p "), "{expanded}");

        // The router body wires `resources`, a plain route, a multi-verb
        // route, and skips `declare`d entries (no `.route(\"/login\"` call).
        assert!(expanded.contains("resources :: < PostsController"));
        assert!(expanded.contains("get (home)"));
        assert!(expanded.contains("get (subscribe) . post (subscribe)"));
        assert!(!expanded.contains("route (\"/login\""));

        // `declare`d + hand-written routes self-register (source "declared");
        // `resources` does not get a *second*, redundant registration.
        assert!(expanded.contains("\"declared\" , \"declared\""));
        assert!(
            expanded
                .matches("register (\"GET,POST\" , \"/posts\"")
                .count()
                == 0
        );
    }

    #[test]
    fn duplicate_method_and_pattern_is_a_compile_error() {
        let input: TokenStream2 = syn::parse_str(
            r#"
                get "/x" => a;
                get "/x" => b;
            "#,
        )
        .unwrap();
        let err = expand_routes(input).unwrap_err();
        assert!(err.to_string().contains("duplicate route"), "{err}");
    }

    #[test]
    fn a_resource_route_colliding_with_an_explicit_one_is_a_compile_error() {
        // `resources "/posts"` wires GET /posts/{id}/edit; declaring the same
        // (method, pattern) explicitly is the same duplicate-route mistake.
        let input: TokenStream2 = syn::parse_str(
            r#"
                resources "/posts" => PostsController;
                get "/posts/{id}/edit" => custom_edit;
            "#,
        )
        .unwrap();
        let err = expand_routes(input).unwrap_err();
        assert!(err.to_string().contains("duplicate route"), "{err}");
    }

    /// Two *differently-spelled* patterns colliding after `{}`-normalization
    /// (`{id}` vs `{oid}`) is the exact class `push_entry`'s exact-spelling
    /// `seen` set misses — this is what left it compiling clean and panicking
    /// axum's real router at boot instead. See `check_wired_shape_conflict`'s
    /// doc.
    #[test]
    fn normalized_shape_conflict_between_two_route_statements_is_a_compile_error() {
        let input: TokenStream2 = syn::parse_str(
            r#"
                get "/orders/{id}" => show;
                get "/orders/{oid}" => show_again;
            "#,
        )
        .unwrap();
        let err = expand_routes(input).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("/orders/{oid}"), "{msg}");
        assert!(msg.contains("/orders/{id}"), "{msg}");
        assert!(msg.contains("conflicts with"), "{msg}");
        assert!(msg.contains("axum would reject this at startup"), "{msg}");
    }

    /// The conflict fires regardless of which verb(s) either statement
    /// declares — matchit's structural conflict check runs before method
    /// dispatch, so `GET /orders/{id}` and `POST /orders/{oid}` conflict just
    /// as much as two `GET`s would.
    #[test]
    fn normalized_shape_conflict_fires_across_different_verbs_too() {
        let input: TokenStream2 = syn::parse_str(
            r#"
                get "/orders/{id}" => show;
                post "/orders/{oid}" => replace;
            "#,
        )
        .unwrap();
        let err = expand_routes(input).unwrap_err();
        assert!(err.to_string().contains("conflicts with"), "{err}");
    }

    /// The other half of the collision surface: a hand-written route whose
    /// shape collides with one of `resources`' four *derived* member routes
    /// (here, `GET/PUT/PATCH/DELETE /posts/{id}`) must be caught too, not
    /// just collisions between two hand-written `Route` statements.
    #[test]
    fn normalized_shape_conflict_between_a_route_and_a_resources_member_is_a_compile_error() {
        let input: TokenStream2 = syn::parse_str(
            r#"
                resources "/posts" => PostsController;
                get "/posts/{post_id}" => custom_show;
            "#,
        )
        .unwrap();
        let err = expand_routes(input).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("/posts/{post_id}"), "{msg}");
        assert!(msg.contains("/posts/{id}"), "{msg}");
    }

    /// The exact same raw pattern spelling declared under two different verbs
    /// is the ordinary "separate `get`/`post` statements for one path" case —
    /// axum merges method routers registered against one identical path
    /// string, so this must keep compiling (only *different* spellings that
    /// collide in shape are new-conflict material).
    #[test]
    fn identical_pattern_spelling_under_different_verbs_is_not_a_conflict() {
        let input: TokenStream2 = syn::parse_str(
            r#"
                get "/orders/{id}" => show;
                post "/orders/{id}" => replace;
            "#,
        )
        .unwrap();
        expand_routes(input).unwrap();
    }

    /// `declare`d entries (Deliverable 2) are never wired into the real
    /// router — `RouteStmt::Declare` never emits a `router.route(...)` call
    /// (see `expand_routes`) — so two of them sharing a normalized shape
    /// can't produce axum's boot-time panic and must NOT be rejected by
    /// `check_wired_shape_conflict`; only `push_entry`'s ordinary
    /// exact-(method,-pattern) duplicate check still applies to them.
    #[test]
    fn declared_entries_sharing_a_normalized_shape_are_not_a_wired_conflict() {
        let input: TokenStream2 = syn::parse_str(r#"declare "/x/{a}", "/x/{b}";"#).unwrap();
        expand_routes(input).unwrap();
    }

    #[test]
    fn resources_base_rejects_placeholders() {
        let input: TokenStream2 = syn::parse_str(r#"resources "/posts/{id}" => C;"#).unwrap();
        let err = expand_routes(input).unwrap_err();
        assert!(
            err.to_string().contains("must not contain placeholders"),
            "{err}"
        );
    }

    #[test]
    fn unknown_verb_is_a_targeted_parse_error() {
        let input: TokenStream2 = syn::parse_str(r#"gett "/x" => a;"#).unwrap();
        let err = expand_routes(input).unwrap_err();
        assert!(err.to_string().contains("unknown verb"), "{err}");
    }

    #[test]
    fn fn_name_override_used_at_most_once() {
        let input: TokenStream2 = syn::parse_str(
            r#"
                fn a;
                fn b;
                get "/" => home;
            "#,
        )
        .unwrap();
        let err = expand_routes(input).unwrap_err();
        assert!(err.to_string().contains("at most once"), "{err}");
    }

    #[test]
    fn no_route_suggests_a_close_declared_pattern() {
        let input: TokenStream2 =
            syn::parse_str(r#""/post/{}", ["/posts/{}", "/about"], []"#).unwrap();
        let expanded = expand_no_route(input).unwrap().to_string();
        assert!(expanded.contains("compile_error"));
        assert!(expanded.contains("did you mean"));
        assert!(expanded.contains("/posts/{}"));
    }

    #[test]
    fn no_route_with_nothing_close_names_the_typed_pattern_without_a_bogus_suggestion() {
        let input: TokenStream2 =
            syn::parse_str(r#""/totally/unrelated", ["/about"], []"#).unwrap();
        let expanded = expand_no_route(input).unwrap().to_string();
        assert!(expanded.contains("no declared route is close"));
        assert!(!expanded.contains("did you mean"));
    }

    #[test]
    fn no_route_wrong_placeholder_name_suggests_the_declared_spelling() {
        let input: TokenStream2 =
            syn::parse_str(r#""/posts/{post}", ["/posts/{}"], ["/posts/{id}"]"#).unwrap();
        let expanded = expand_no_route(input).unwrap().to_string();
        assert!(
            expanded.contains("placeholder names must match"),
            "{expanded}"
        );
        assert!(expanded.contains("/posts/{id}"), "{expanded}");
    }

    #[test]
    fn no_route_mixed_spelling_names_the_declared_spelling() {
        // Half named, half normalized: matches neither arm set.
        let input: TokenStream2 = syn::parse_str(
            r#""/posts/{post_id}/comments/{}", ["/posts/{}/comments/{}"], ["/posts/{post_id}/comments/{id}"]"#,
        )
        .unwrap();
        let expanded = expand_no_route(input).unwrap().to_string();
        assert!(
            expanded.contains("placeholder names must match"),
            "{expanded}"
        );
        assert!(
            expanded.contains("/posts/{post_id}/comments/{id}"),
            "{expanded}"
        );
    }

    #[test]
    fn placeholder_names_in_order() {
        assert_eq!(
            placeholder_names("/posts/{post_id}/comments/{id}"),
            vec!["post_id", "id"]
        );
        assert_eq!(placeholder_names("/f/{*rest}"), vec!["rest"]);
        assert!(placeholder_names("/about").is_empty());
    }

    #[test]
    fn erase_placeholder_names_normalizes() {
        assert_eq!(erase_placeholder_names("/a/{x}/b/{*rest}"), "/a/{}/b/{*}");
        assert_eq!(erase_placeholder_names("/plain"), "/plain");
    }
}
