//! Derived HTML: the seven RESTful pages of a resource, written once.
//!
//! `resources "/posts" => derived Post;` in `routes!` mounts `index`, `new`, `create`, `show`,
//! `edit`, `update` and `destroy` for a `#[derive(Resource)]` model, with default pages that
//! need no template of your own. [`RouterExt::derived_resources`](crate::router::RouterExt::derived_resources)
//! is what the macro expands to; call it yourself to wire the same thing by hand.
//!
//! # The engine
//!
//! [`index`], [`show`], [`new`], [`create`], [`edit`], [`update`], [`destroy`] and [`action`] are
//! plain generic `async fn`s taking a [`Conn`]. [`ResourcePages`] is a trait with one default
//! method per page that calls the matching function; an override implements the trait, overrides
//! the one page it changes, and may call the engine function for any page it wants to extend:
//!
//! ```no_run
//! use onrush::prelude::*;
//! # #[derive(Clone, toasty::Model, Resource)]
//! # struct Note {
//! #     #[key] #[auto] id: Uuid,
//! #     #[rush(required)] title: String,
//! # }
//! struct NotePages;
//!
//! impl ResourcePages<Note> for NotePages {
//!     // Everything else stays the default.
//!     async fn show(conn: Conn) -> Result<Response> {
//!         let note: Note = conn.record().await?;
//!         Ok(conn.render("note.html", context! { title => note.title.clone() }))
//!     }
//! }
//! # let _ = NotePages;
//! ```
//!
//! mounted with `resources "/notes" => derived Note with NotePages;`.
//!
//! # Authorization
//!
//! Every page uses the same data-layer rules as the [`Conn`] helpers; none is weaker.
//!
//! | Page | Read / write path |
//! |---|---|
//! | `index` | the actor's read scope (`as_actor` when `R` is actor-aware, otherwise a trusted read, refused with a `500` when `R` eagerly loads an actor-aware relation) |
//! | `show` | [`Conn::record`] (a hidden row is a `404`) |
//! | `edit` | [`Conn::record_updatable`] (a readable row the update rule refuses is a `403`) |
//! | `create` | `as_actor().create` when actor-aware (the owner is stamped), otherwise a trusted create |
//! | `update` | [`Conn::record_updatable`], then `as_actor().update` when actor-aware, otherwise a trusted update |
//! | `destroy` | `as_actor().destroy` when actor-aware (hidden = `404`, policy refusal = `403`), otherwise a trusted destroy; a row that others still use (`409`) redirects to the record with an error flash |
//! | `action` | `as_actor().run_with_args` when actor-aware, otherwise a trusted run (no page method: the app cannot override it) |
//! | `collection_action` | `as_actor().run_collection_with_args` when actor-aware (under the parent when nested), otherwise a trusted run: the row is created through the create path |
//! | `many_action` | `as_actor().run_many_with_args` when actor-aware (under the parent when nested), otherwise a trusted run: every id through the member engine in one transaction, all or nothing |
//!
//! A resource that is not actor-aware (no `#[rush(actor)]` and no `#[policy]`) is trusted: any
//! visitor who can reach the route can do all of the above, exactly as with the CRUD
//! `rush gen resource` writes. Put such routes behind your own guard (an extractor on a layer,
//! `CurrentUser`), or make the resource actor-aware.
//!
//! Typed actions add one rule. When an edge [`Policy`](crate::authz::Policy) is installed
//! (`.layer(Extension(shared(MyPolicy)))`) it is asked about `Action::Custom(name)` first, on
//! every derived action route, actor-aware or not, as the JSON edge does. With none installed an
//! actor-aware resource is decided by the data layer alone, and a **resource that is not
//! actor-aware runs the action trusted**, like the CRUD pages above (the JSON edge denies that
//! case by default; HTML CRUD never has).
//!
//! `browser_pipeline` supplies sessions, CSRF and origin verification, as for any route; the
//! derived routes need it. The application does **not** need a templates directory: with none
//! configured (`Onrush::templates(..)` never called) the built-in `onrush:` pages render from
//! the framework's own copies. The directory is what adds the app's `{table}_*.html`
//! overrides (and anything else of the app's that renders a template).
//!
//! # The admin mount
//!
//! `onrush-admin` mounts this same engine as a writable admin (`AdminResources::admin_resource`).
//! It uses the seam in [`admin_seat`](crate::admin_seat), which apps never call. On an admin
//! mount the engine differs from a derived mount in these ways:
//!
//! - Every call runs as the **acting actor** that the operator chose. It is never
//!   [`Actor::System`], and a derived mount is not affected.
//! - A resource that is not actor-aware is **not trusted**. The installed edge
//!   [`Policy`](crate::authz::Policy) must grant each operation. No policy means deny. Outside
//!   development, an actor-aware resource needs the policy too.
//! - Controls follow the acting actor, for a resource that is not actor-aware as well.
//! - A write made while the acting actor differs from the real actor emits an event with the
//!   target `onrush::admin::audit`.
//! - The pages are `onrush:admin/{index,show,form,error}.html`. An app template never replaces
//!   them. A refusal (`401`, `403`, `404`) renders inside the admin chrome.
//! - The index also reads `?per_page=` (1 to 200).
//!
//! # Nested resources (`#[rush(parent)]`)
//!
//! A resource whose foreign key is marked `#[rush(parent)]` is mounted **under its parent**:
//! `resources "/posts" => derived Post { resources "/comments" => derived Comment; }` serves
//! `/posts/{post_id}/comments[/new|/{id}[/edit]]` (or
//! [`RouterExt::derived_nested_resources`](crate::router::RouterExt::derived_nested_resources) by
//! hand). Every page, each action included, does the same three things:
//!
//! 1. loads the parent first, **under the parent's own read scope** (an actor-aware parent through
//!    the actor, a plain one trusted): a hidden, missing or malformed parent is a `404` before the
//!    child is touched, and returns the actor's handle narrowed to it
//!    ([`ActorRepo::under`](onrush_orm::ActorRepo::under));
//! 2. does everything below through that handle, so the **data layer** applies the parent check
//!    (the engine holds none of its own): the key is a filter in the same SQL as the child's own
//!    scope (`index`) and is matched on the locked row inside the write's transaction (`show`,
//!    `edit`, `update`, `destroy`, `action`: another parent's child is a `404`);
//! 3. on `create`, the handle stamps the key. It is outside the mass-assignable surface, so the
//!    form never offers it, and no write (`update`, an action) can change it.
//!
//! In the template context `resource.base_path` is the nested URL as requested
//! (`/posts/7/comments`), `resource.parent_url` the parent's page (`/posts/7`) and
//! `resource.table` the child's own segment (`comments`: the override is `comments_index.html`).
//! A flat mount of such a resource is refused (a compile error in `routes!`, a panic in
//! `derived_resources`), and so is calling one of these pages on a flat route (a `500`).
//!
//! # Related data (ADR 0017)
//!
//! * **Labels.** A `belongs_to` key is labelled by its relation: `customer_id` of
//!   `customer: BelongsTo<Customer>` is "Customer", on the form, the index header and the show
//!   page. An action input with `#[rush(references = Product)]` is "Product". Any other column is
//!   its humanized name. With a locale catalogue, a column argument of an action form is named
//!   like the same column on the other pages, and a `references` input by the title key of its
//!   target (`onrush-resource-product-title`).
//! * **Values.** If the target has a `#[rush(label)]` column or a `label_with` function, the index and the show page print
//!   its text where the raw key was, as a link to the show page of the target when it has one
//!   flat derived mount. The read is the viewer's (an actor-aware target through the actor scope;
//!   any other target trusted, unless an edge [`Policy`](crate::authz::Policy) refuses `Show`; with
//!   no edge policy an anonymous viewer reads the label only when the app mounts the derived
//!   pages of the target). A key that the viewer cannot read,
//!   or that names no row, prints `(hidden)`: neither the label nor the key of that row is in the
//!   HTML. One query reads the labels of each reference column of a page. In the context,
//!   `fields[].value` is the label and `fields[].url` the link. `record` keeps the raw key. A
//!   target without a label, and a parent-scoped target, print the raw key. A target that drops
//!   `show` (`#[rush(operations(..))]`) prints its label with no link.
//!   An admin mount does the same as its **acting** actor (the picker too), and links to the one
//!   flat admin mount of the target, if there is one.
//! * **Required keys.** A `required` writable key with no `<select>` (no label on the target, an
//!   anonymous viewer of a target with no derived pages) stays in the form as a plain input.
//!   A long list with a text label uses htmx search when available.
//! * **Login.** When the app manages a [`LoginPage`] (`rush gen auth` installs
//!   `onrush::auth::login_page::<User>()`), a `401` for a browser navigation is a `303` to that
//!   page, with a flash. An htmx or JSON request, and a request for the login page itself, keep
//!   the `401`. An admin mount keeps its own `401` page.
//! * **Buttons.** `#[action(available = Self::is_open)]` hides the button of a row for which the
//!   `fn(&Self) -> bool` says `false`. It is a hint for these pages only: it feeds
//!   `actions[].allowed`, and the engine, the policies and the other edges never read it.
//! * **Flash.** A run of an action flashes `Done: {action}.` (`Done: open.`), or the text of
//!   `#[action(done = "..")]`. A bulk run adds the count (`Voided. (2 records)`).
//! * **Words.** Every built-in text of these pages has a key and an English default
//!   ([`copy::COPY`](crate::copy::COPY)). An app with a locale resolver translates them, and
//!   renames a resource, a column or an action per locale (see `docs/src/i18n.md`). The templates
//!   print them as `rush_ui` values. `rush_ui` is a reserved context key.
//!
//! # Controls follow what the actor can do
//!
//! The built-in pages offer a control only when the current actor certainly can use it, and the
//! context says so as [`Can`] (`can`) and `allowed` on each action. This is cosmetic: it never
//! replaces or weakens the check the route makes, which is the one in the table above.
//!
//! * A resource that is not actor-aware is trusted: `New`, `Edit` and `Delete` are always
//!   offered. Each listed action is offered unless an installed edge
//!   [`Policy`](crate::authz::Policy) denies `Action::Custom(name)`, asked as the action route
//!   asks it.
//! * An actor-aware resource asks the data layer's own rule through
//!   [`ActorRepo::may`](onrush_orm::ActorRepo::may) against the loaded record, without writing
//!   or erroring: the owner default, or a `#[policy(update)]`, `#[policy(destroy)]` and
//!   `#[policy(action = ..)]` rule of either shape (an action with none takes the update rule).
//!   `New` is offered unless [`ActorRepo::may_create`](onrush_orm::ActorRepo::may_create) says the
//!   create is certainly refused (an anonymous actor on an owner-scoped resource). A
//!   `#[policy(create)]` runs on the inserted row and cannot be pre-checked, so `New` stays.
//! * A data-layer check that cannot be made (a database error) shows the control: the route
//!   decides. An edge `Policy` refuses by returning an error, so any error it returns, a
//!   failure included, hides the action's button.
//!
//! # Templates and the context they receive
//!
//! Each page renders `{table}_index.html`, `{table}_show.html` or `{table}_form.html` (`new`,
//! `edit` and the re-rendered invalid forms all use `form`) when the app's template environment
//! has that name, and the built-in `onrush:resource/index.html`, `onrush:resource/show.html`
//! and `onrush:resource/form.html` otherwise. `{table}` is the mount's base path without its
//! leading slash (`/posts` -> `posts`; further slashes and `-` become `_`), the names
//! `rush eject` and `rush gen resource --eject` write (copies of the built-ins) and
//! `rush gen resource --controller` writes (for its controller). Only the names match the
//! latter: a template written for a controller expects that controller's context (its index
//! iterates `records.items`, a page), not this one, so delete or rewrite such a file when
//! switching a resource to `derived`. All of
//! them are rendered through `page_template`, so the layout context (`csrf_token`, flash, assets)
//! is there too, and each built-in template `{% extends "onrush:layout" %}`.
//!
//! **This context is a public contract.** Every template receives `title` (the page heading) and
//! `resource`:
//!
//! | `resource.` | |
//! |---|---|
//! | `name` | the model name (`BlogPost`) |
//! | `singular` | humanized (`Blog post`) |
//! | `plural` | the mount's last segment, humanized (`Blog posts`); a nested mount with a `title` uses the plural of the title |
//! | `base_path` | the mount (`/blog_posts`) |
//! | `table` | the template prefix (`blog_posts`) |
//!
//! `index.html` also gets `records` (the page's records as objects, `#[rush(private)]` columns
//! never present), `columns` (`[{name, label}]`, the serialized columns the table shows: not the
//! `#[rush(soft_delete)]` marker), `table` (the ready-made, escaped `<table>`: [`record_table`]),
//! `new_url`, `csv_url` (the `?format=csv` download of the list: see [`crate::csv`]), `can`, `page`, `collection_actions`, `bulk_table`, `bulk_actions` and `errors`. `collection_actions` is
//! `[{name, label, description, url, form, allowed}]` for the collection actions the mount lists
//! (`actions collection draft;`), shaped like `show.html`'s `actions`, `allowed` decided per actor
//! with no record (the edge `Policy` asked `Custom(name)` with no id, then
//! [`ActorRepo::may_run_collection`]); `errors` is the form-wide `_base` messages of a collection
//! action that was refused as invalid and re-rendered this page with a `422`, otherwise empty
//! (its field messages are in its `form`). `bulk_actions` is `[{name, label, description, url, allowed}]`,
//! one per listed action marked `#[action(many)]` (empty when the page has none, or no rows), and `bulk_table` is
//! the same table as `table` with a leading checkbox column (`name="ids[]"`, valued by each row's key): the
//! built-in page wraps `bulk_table` in a CSRF'd `<form method="post">` with one `<button formaction="{url}">` per
//! allowed action, and falls back to `table` when `bulk_actions` is empty. `table` itself is unchanged, so a
//! template that never reads `bulk_*` shows no checkboxes. `allowed` is cosmetic and cheap: an installed edge
//! `Policy` asked `Custom(name)` for this page's rows until one allows (the data layer is not consulted per row; the
//! route decides per id). A failed bulk run re-renders this page with the failure's status (`404`, `403`, `422` or
//! `400`) and its reason in `errors`. On this page **only `can.create` is decided**: `can.edit` and
//! `can.destroy` are always `true`, "not decided", because there is no single record (a template
//! must not read them per row; deciding each of the page's 25 rows would cost a pre-check, a
//! locked-row read under a `#[policy]`, per row per page view, for a cosmetic hint. Per-row
//! controls on a custom index are the row's own `show` page's `can`, or an `{% if %}` on data
//! the template already has). `page` is
//! `{number, per_page, total, total_pages, has_prev, has_next, prev_url, next_url}` (the urls are
//! `null` when there is no such page).
//!
//! `show.html` also gets `record` (an object), `fields` (`[{name, label, value, datetime, url}]`,
//! `value` a display string (a time in the app zone), `datetime` the RFC 3339 UTC instant of a date-time column or
//! `null` (also `null` outside the years 0000-9999, which RFC 3339 cannot spell); the soft-delete marker is not listed), `details` (the escaped `<dl>`:
//! [`record_details`]), `actions` (`[{name, label, description, url, form, allowed}]` for the
//! actions the mount lists, `form` an escaped, CSRF'd form with an input per declared argument,
//! `allowed` whether the actor can run it), `edit_url`, `index_url`, `delete_form` (an escaped
//! form that `DELETE`s), `can` (`{create, edit, destroy}`: see [`Can`]) and `errors` (the form-wide `_base` messages of an action that
//! was refused as invalid and re-rendered the page with a `422`, otherwise empty; that action's
//! field messages are in its `form`, by their inputs). It also gets `children`
//! (`[{label, url, inline, table, records, total, more, can_create, new_url, new_label,
//! view_all, empty}]`): one entry for the nested index of each derived child mounted under this
//! resource. A child that the viewer can list is `inline`: `table` holds its first rows
//! (`ResourcePages::INLINE_ROWS` of the child, default 10) as the child index prints them
//! (`resources "/orders" => derived Order { resources "/order_lines" => derived OrderLine; }`),
//! or, on an admin mount, of each child that
//! `onrush_admin::AdminResources::admin_resource_nested` mounts. It is empty for a resource with no
//! nested child. It also gets `history` (`[{at, when, operation, actor, impersonator, changes}]`, `when` is `at` as the other date-time columns print it, with
//! `changes` as `[{field, before, after, redacted}]`): the audit trail of the record, newest
//! first, of a `#[rush(audited)]` resource: on a derived page for a viewer who may update the
//! row or run one of its listed actions (the user by `#[rush(label)]`, `ResourcePages::HISTORY_ROWS` entries, default 20), on an
//! admin mount for every viewer (100 entries). It is empty everywhere else.
//!
//! [`ResourcePages::extend_context`] adds keys to every one of these contexts (see "Customise one
//! step at a time" in the controllers chapter). After a refused write the engine renders the
//! page again through the page method of the app, and [`Conn::page_failure`] holds the refusal.
//!
//! `form.html` also gets `form` (the escaped form: [`Conn::form_for`] /
//! [`Conn::form_for_record`], with `errors` placed by their inputs), `record` (an object on the
//! edit page, `null` on `new`), `is_new` and `index_url`.
//!
//! A template that predates `can` / `allowed` keeps rendering: it simply offers every control,
//! as before.
//!
//! `index.html` and `show.html` also get `live_open` and `live_close`. Each is ready-made, escaped
//! markup: print it with plain `{{ … }}`. Both are **empty** unless the mount is `derived … {
//! live; }`, so one template serves both cases.
//!
//! # Live pages (`live;`)
//!
//! Write `resources "/posts" => derived Post { live; };` to make the index page and the show page
//! refresh themselves. The [`live`] module describes the mechanism.
//!
//! - The mount adds `GET {base}/live` and `GET {base}/{id}/live`. They are `text/event-stream`
//!   routes.
//! - A stream carries **no data**. It sends `refresh` (get this page again) or, on a show page,
//!   `gone`.
//! - A stream subscribes to the change notices of the resource. After a notice, it waits
//!   [`live::SETTLE`] for the burst to end, and then it drains the queue.
//! - It reads **one time, under the scope of the viewer**. It uses the query of the page
//!   (`ActorRepo`, `under` for a nested parent, the actor that the framework checks for revocation).
//! - It sends `refresh` only if a digest of what the page shows changed. A record that the viewer
//!   cannot read sends no frame. A write that rolls back sends no frame.
//! - The refresh is a plain `GET` of the page. The HTML comes from the same code, the same
//!   template and the same scope as the first paint.
//! - A viewer who cannot read a record gets `404` before the stream opens. A `GET` needs no CSRF
//!   token.
//! - A stream of a signed-in viewer checks the session again, as a live socket does. A revoked
//!   session ends the stream.
//!
//! A custom template stays live if it prints `{{ live_open }}` before its body and
//! `{{ live_close }}` after it (inside `{% block content %}`).
//!
//! - `live_open` is the `<div id="rush-live-region" data-rush-live-url=…>` that the script finds.
//! - `live_close` closes the `<div>` and adds the script. The script has the CSP nonce of the
//!   request.
//! - The refresh replaces everything inside the region. Keep client state outside it.
//! - A template without the tags renders correctly but is not live. Templates that you ejected
//!   before 0.23 have no tags.
//!
//! The compiler refuses `live;` on a controller mount. It also refuses `live;` listed twice.
//!
//! A nested derived child takes `live;` in its own block (`resources "/comments" => derived
//! Comment { live; };`). Each mount opts in on its own.
//!
//! - The child adds `GET {parent}/{post_id}/comments/live` and `…/{id}/live`.
//! - A stream finds the parent with the same `under` call as the child pages. A hidden parent
//!   gives `404` at connect.
//! - The index stream listens to the parent topic of its own parent. A write to the children of
//!   another parent does not wake it. A bulk notice that names another parent is dropped
//!   before any read.
//! - A row that moves to another parent refreshes the index of both parents.
//! - The parent page does not refresh when its children change.
//!
//! # How columns display
//!
//! Booleans read `Yes`/`No`, a `#[rush(decimal)]` `12.34`, and a `#[rush(datetime)]`,
//! `#[rush(created_at)]` or `#[rush(updated_at)]` column (epoch seconds, found through the
//! resource's declared lifecycle metadata, never by name) a time in the zone of the app
//! (`RUSH_TIME_ZONE`, default `UTC`), `2026-12-03 15:05 CET`, wrapped in
//! `<time datetime="2026-12-03T14:05:07Z">` in [`record_table_in`] and [`record_details_in`].
//! The `datetime` attribute is always the UTC instant. The `#[rush(soft_delete)]` column is
//! bookkeeping and is not shown. A `#[rush(datetime)]` form input shows the value in the app
//! zone, and `create`, `update` and the actions read a zone-less submission in that zone (a
//! skipped local time is a field error; a repeated one is the earlier instant; an unchanged
//! edit keeps the stored instant).
//!
//! Every value is escaped by the template engine (`SafeHtml` values are already escaped), and a
//! `#[rush(private)]` column is in none of it: it is not serialized.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;

use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, get, post};
use onrush_core::error::ValidationErrors;
use onrush_core::time::TimeZone;
use onrush_core::{Action, Actor, AnyId, Error, Result};
use onrush_orm::schema::InputSource;
use onrush_orm::{
    ActionRef, ActionSpec, Actions, ActorRepo, Constraint, DisplayPage, FieldType, Resource,
    ResourceSchema,
};
pub use onrush_orm::{AnyActionRef, CollectionActionRef};
use onrush_view::SafeHtml;
use onrush_view::escape_html;
use onrush_view::path::encode_segment;
use serde::Serialize;
use serde_json::Value;

use crate::authz::AuthzContext;
use crate::extract::Conn;
use crate::references::{self, Refs, Shown};
use crate::router::AppRouter;
use crate::session::Flash;
use crate::state::AppState;

/// Records per page on the derived `index`.
pub const PER_PAGE: usize = 25;

/// Where a derived route is mounted, handed to the engine through the [`Conn`].
#[derive(Clone)]
pub(crate) struct Mount {
    /// The mount's own base: the whole path of a flat mount (`/notes`), the child's own
    /// segment of a nested one (`/comments`).
    base: &'static str,
    /// Set for a nested mount: where its parent lives.
    parent: Option<ParentMount>,
    actions: Arc<[&'static str]>,
    /// The collection actions the mount lists (`POST {base}/{name}`), each with the data
    /// layer's pre-check for the index page's buttons.
    collection: Arc<[CollectionMount]>,
    /// The listed member actions marked `#[action(many)]`: the index page's bulk buttons, each
    /// a `POST {base}/{name}` over the checked rows.
    many: Arc<[&'static str]>,
    /// `live;` on the `routes!` mount: the index and show pages open a [`live`] change stream.
    live: bool,
    /// Mounted by `onrush-admin` ([`mount_admin`]): the pages use the admin templates, check
    /// the edge policy as the admin rules say, and audit writes made while impersonating.
    pub(crate) admin: bool,
    /// An admin mount's nested child segments (`/comments`): the show page links to each.
    admin_children: Arc<[&'static str]>,
    /// A nested admin mount's parent type, which the edge policy is asked `Show` about.
    admin_parent: Option<AdminParent>,
    /// The app's [`ResourcePages::extend_context`], type-erased over the pages type.
    extend: ExtendFn,
    /// [`ResourcePages::HISTORY_ROWS`] of the pages type.
    history_rows: usize,
    /// `R` is actor-aware: an anonymous viewer gets `404` for a row that it cannot read, so the
    /// [`LoginPage`] redirect also answers that `404` (ADR 0017).
    actor_aware: bool,
}

/// [`ResourcePages::extend_context`] with its pages type erased, so the engine functions (which
/// are generic over the resource only) can call it.
type ExtendFn = Arc<
    dyn for<'a> Fn(
            &'a Conn,
            PageCtx<'a>,
            &'a mut Extras,
        ) -> std::pin::Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>
        + Send
        + Sync,
>;

/// Which derived page is being rendered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PageKind {
    /// `GET /base`, and the re-render after a refused collection action or bulk run.
    Index,
    /// `GET /base/{id}`, and the re-render after a refused action.
    Show,
    /// `GET /base/new`, and the re-render after a refused `create`.
    New,
    /// `GET /base/{id}/edit`, and the re-render after a refused `update`.
    Edit,
}

/// The page that [`ResourcePages::extend_context`] is extending.
#[derive(Debug, Clone, Copy)]
pub struct PageCtx<'a> {
    kind: PageKind,
    record: Option<&'a Value>,
}

impl<'a> PageCtx<'a> {
    /// Which page it is.
    pub fn kind(&self) -> PageKind {
        self.kind
    }

    /// The record as the template sees it: serialized, no `#[rush(private)]` column. `Some` on
    /// the show and edit pages, `None` on the others.
    pub fn record(&self) -> Option<&'a Value> {
        self.record
    }
}

/// The values that [`ResourcePages::extend_context`] adds to a page's template context.
///
/// A key that the page already has is refused: the hook adds data, it never edits a control that
/// the engine decided (`actions`, `can`, `form`, ...).
pub struct Extras {
    taken: std::collections::BTreeSet<String>,
    added: BTreeMap<String, minijinja::Value>,
}

impl Extras {
    /// Add `value` to the context as `key`.
    ///
    /// A `SafeHtml` value keeps its mark, so `{{ key }}` prints it unescaped. Any other string is
    /// escaped by the template engine.
    ///
    /// # Errors
    ///
    /// A `500` when the page already has `key` (a built-in or an earlier insert).
    pub fn insert(&mut self, key: &str, value: impl Serialize) -> Result<()> {
        if self.taken.contains(key) || self.added.contains_key(key) {
            return Err(Error::internal(format!(
                "extend_context may not replace the context key `{key}`: pick another name"
            )));
        }
        self.added
            .insert(key.to_string(), minijinja::Value::from_serialize(&value));
        Ok(())
    }
}

/// Why a derived write did not succeed and the page is shown again: the data for the page
/// method that re-renders. Read it with [`Conn::page_failure`].
#[derive(Debug, Clone)]
pub struct PageFailure {
    page: PageKind,
    status: StatusCode,
    action: Option<&'static str>,
    errors: ValidationErrors,
    messages: Vec<String>,
}

impl PageFailure {
    /// The status the page is answered with (`422` for invalid input).
    pub fn status(&self) -> StatusCode {
        self.status
    }

    /// The page that is shown again.
    pub fn page(&self) -> PageKind {
        self.page
    }

    /// The name of the action that was refused, for an action; `None` for `create` and `update`.
    pub fn action(&self) -> Option<&'static str> {
        self.action
    }

    /// The validation errors, by field. Empty for a refused bulk run. The messages are in the
    /// locale of the request (`Conn::locale`): a built-in message and a message with a key are
    /// translated when the catalogue has them. JSON and MCP keep the English text.
    pub fn errors(&self) -> &ValidationErrors {
        &self.errors
    }

    /// The reasons of a refused bulk run (`many`), as one sentence each. Empty otherwise.
    pub fn messages(&self) -> &[String] {
        &self.messages
    }
}

/// What a write step answers: it is done (a redirect, a flash), or the page must be shown again.
pub(crate) enum Step {
    Done(Response),
    Failed(PageFailure),
}

impl Conn {
    /// The refusal that this request is re-rendering a page for, if any. It is set on the page
    /// method that the engine calls after a refused `create`, `update`, action, collection
    /// action or bulk run, so an app page can show the errors. `None` on a plain `GET`.
    pub fn page_failure(&self) -> Option<&PageFailure> {
        self.failure.as_ref()
    }
}

/// Finish a write step: a done step is its response. A failed step stores its [`PageFailure`]
/// in the `Conn`, calls `page` (the page method that shows it again), and answers with the
/// failure's status unless the page itself answered something other than `200`.
pub(crate) async fn settle<F, Fut>(mut conn: Conn, step: Step, page: F) -> Result<Response>
where
    F: FnOnce(Conn) -> Fut,
    Fut: Future<Output = Result<Response>>,
{
    match step {
        Step::Done(response) => Ok(response),
        Step::Failed(failure) => {
            let status = failure.status;
            conn.failure = Some(failure);
            let mut response = page(conn).await?;
            if response.status() == StatusCode::OK {
                *response.status_mut() = status;
            }
            Ok(response)
        }
    }
}

/// What a nested admin mount asks the edge policy about its parent: the parent's model name
/// and whether the data layer scopes it by actor.
#[derive(Clone, Copy)]
pub(crate) struct AdminParent {
    resource: crate::authz::ResourceRef,
    actor_aware: bool,
}

/// The admin half of [`mount_with`]: the show page's child links and, for a nested child, its
/// parent.
struct AdminMount<'a> {
    children: &'a [&'static str],
    parent: Option<AdminParent>,
}

/// One collection action of a mount: its name and, type-erased over the resource, whether a
/// handle (the actor's, or the one narrowed to the parent) certainly passes its actor-only gate.
#[derive(Clone)]
pub(crate) struct CollectionMount {
    name: &'static str,
    may: Arc<dyn Fn(&ActorRepo<'_>) -> bool + Send + Sync>,
}

/// The parent half of a nested mount: `/posts/{post_id}/comments` is parent base `/posts`,
/// placeholder `post_id`, own base `/comments`.
#[derive(Clone, Copy)]
pub(crate) struct ParentMount {
    base: &'static str,
    param: &'static str,
}

// ---------------------------------------------------------------------------------------
// The override trait
// ---------------------------------------------------------------------------------------

/// The pages of a derived resource. Every method defaults to the engine function of the same
/// name, so an override implements the trait, writes the one page it changes, and leaves the
/// rest. [`DefaultPages`] overrides nothing.
///
/// The methods are associated functions (no `self`), like [`Controller`](crate::Controller)'s,
/// and each takes the [`Conn`]. Mount an override with `resources "/notes" => derived Note with
/// NotePages;`.
///
/// There are two ways to customise, from small to large.
///
/// 1. [`extend_context`](Self::extend_context) adds data to the context of a built-in page or of
///    your own `{table}_{index,show,form}.html`. It runs on every render of a page, the
///    re-render after a refused write included.
/// 2. A page method (`show`, `edit`, ...) replaces one page. After a refused write the engine
///    calls the page method that shows the error again, with [`Conn::page_failure`] set, so a
///    replaced page is used there too.
///
/// There is **no method for an action** (`POST /base/{id}/{action}`, a collection action, a bulk
/// run): the engine alone gates and runs it (the edge [`Policy`](crate::authz::Policy), then the
/// data layer). An override cannot skip the check. Customise how an action *looks* with
/// `extend_context` and a template.
pub trait ResourcePages<R>: Send + Sync + 'static
where
    R: Resource + Actions + Serialize,
{
    /// `GET /base`: see [`index`].
    fn index(conn: Conn) -> impl Future<Output = Result<Response>> + Send {
        index::<R>(conn)
    }
    /// `GET /base/new`: see [`new`].
    fn new(conn: Conn) -> impl Future<Output = Result<Response>> + Send {
        new::<R>(conn)
    }
    /// `POST /base`: see [`create`]. A refused create calls [`new`](Self::new) with
    /// [`Conn::page_failure`] set.
    fn create(mut conn: Conn) -> impl Future<Output = Result<Response>> + Send {
        async move {
            let step = create_step::<R>(&mut conn).await?;
            settle(conn, step, Self::new).await
        }
    }
    /// `GET /base/{id}`: see [`show`].
    fn show(conn: Conn) -> impl Future<Output = Result<Response>> + Send {
        show::<R>(conn)
    }
    /// `GET /base/{id}/edit`: see [`edit`].
    fn edit(conn: Conn) -> impl Future<Output = Result<Response>> + Send {
        edit::<R>(conn)
    }
    /// `PUT`/`PATCH /base/{id}`: see [`update`]. A refused update calls [`edit`](Self::edit)
    /// with [`Conn::page_failure`] set.
    fn update(mut conn: Conn) -> impl Future<Output = Result<Response>> + Send {
        async move {
            let step = update_step::<R>(&mut conn).await?;
            settle(conn, step, Self::edit).await
        }
    }
    /// `DELETE /base/{id}`: see [`destroy`].
    fn destroy(conn: Conn) -> impl Future<Output = Result<Response>> + Send {
        destroy::<R>(conn)
    }

    /// Add data to the template context of a page, before it renders.
    ///
    /// The engine calls it for the index, show, new and edit pages: the first render and the
    /// re-render after a refused write (check [`Conn::page_failure`] if the difference matters).
    /// Read through the actor's scope (`conn.as_actor().await` for an actor-aware resource), as
    /// any page does: the hook is a read, and it cannot change whether a write runs.
    ///
    /// ```
    /// use onrush::prelude::*;
    /// use onrush::web::crud::{Extras, PageCtx, PageKind};
    /// # #[onrush::resource]
    /// # struct Note { #[key] #[auto] id: Uuid, #[rush(required)] title: String }
    ///
    /// struct NotePages;
    ///
    /// impl ResourcePages<Note> for NotePages {
    ///     async fn extend_context(
    ///         conn: &Conn,
    ///         page: PageCtx<'_>,
    ///         extras: &mut Extras,
    ///     ) -> Result<()> {
    ///         if page.kind() == PageKind::Show {
    ///             let notes = conn.repo().list::<Note>().await?;
    ///             let titles: Vec<&str> = notes.iter().map(|n| n.title.as_str()).collect();
    ///             extras.insert("all_titles", &titles)?;
    ///         }
    ///         Ok(())
    ///     }
    /// }
    /// ```
    ///
    /// A key that the page already has is a `500` (see [`Extras::insert`]).
    fn extend_context<'a>(
        conn: &'a Conn,
        page: PageCtx<'a>,
        extras: &'a mut Extras,
    ) -> impl Future<Output = Result<()>> + Send + 'a {
        let _ = (conn, page, extras);
        async { Ok(()) }
    }

    /// The most entries of the **History** section on the show page of an
    /// `#[rush(audited)]` resource, newest first. `0` turns the section off. The section shows
    /// only to a viewer who may update the row or run one of the actions that the mount lists.
    const HISTORY_ROWS: usize = 20;

    /// The most rows of this resource's table on the show page of its parent (a nested derived
    /// child). `0` turns the table off: the parent page keeps a link to the child index.
    const INLINE_ROWS: usize = 10;
}

/// The pages with nothing overridden: what `resources "/posts" => derived Post;` mounts.
pub struct DefaultPages;

impl<R> ResourcePages<R> for DefaultPages where R: Resource + Actions + Serialize {}

/// Whether an action's `#[action(edges(..))]` includes `html`. `const`, so `routes!` turns a
/// listed action that leaves it out into a compile error.
#[doc(hidden)]
pub const fn projects_html<R>(action: ActionRef<R>) -> bool {
    action.edges().contains(onrush_orm::Edges::HTML)
}

/// Whether an action's edges include `html` (`routes!`'s compile-time check for a listed
/// action of either kind).
#[doc(hidden)]
pub const fn edges_project_html(edges: onrush_orm::Edges) -> bool {
    edges.contains(onrush_orm::Edges::HTML)
}

/// Whether `R` declares `#[rush(parent)]`. `const`, so `routes!` turns a flat mount of a
/// parent-scoped resource, and a nested derived child without the attribute, into compile
/// errors.
#[doc(hidden)]
pub const fn is_parent_scoped<R: Resource>() -> bool {
    R::RUSH_PARENT.is_some()
}

/// Whether `R`'s `#[rush(parent)]` relation names the parent model `name` (the type's last
/// path segment). `const`, for `routes!`'s check that a derived child sits under its own
/// parent. `false` for a resource without the attribute.
#[doc(hidden)]
pub const fn parent_named<R: Resource>(name: &str) -> bool {
    let Some(link) = R::RUSH_PARENT else {
        return false;
    };
    let (a, b) = (link.parent.as_bytes(), name.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

// ---------------------------------------------------------------------------------------
// Mounting
// ---------------------------------------------------------------------------------------

/// Mount `P`'s pages for `R` under `base`; what
/// [`RouterExt::derived_resources`](crate::router::RouterExt::derived_resources) calls.
pub(crate) fn mount_derived<R, P>(
    router: AppRouter,
    base: &'static str,
    actions: &[AnyActionRef<R>],
    live: bool,
) -> AppRouter
where
    R: Resource + Actions + Serialize,
    P: ResourcePages<R>,
{
    assert!(
        base.starts_with('/') && !base.ends_with('/') && !base.contains('{'),
        "derived_resources: the base path must start with `/`, not end with one and contain no \
         placeholders (got {base:?})"
    );
    if let Some(field) = R::parent_field() {
        panic!(
            "derived_resources: `{}` has a #[rush(parent)] column (`{field}`), so it is only \
             mounted nested under its parent (`derived_nested_resources`, or `resources \"/x\" \
             => derived Parent {{ resources \"/children\" => derived {0}; }}` in `routes!`): a \
             flat mount would leave the parent key unscoped",
            R::resource_schema().name
        );
    }
    onrush_orm::policy::assert_sign_in_enforced::<R>("derived_resources");
    references::register_flat(R::resource_schema().name, base);
    mount_with::<R, P>(router, base.to_string(), base, None, actions, live, None)
}

/// Mount `P`'s pages for `R` **nested** under a parent: `{parent_base}/{{param}}{base}`; what
/// [`RouterExt::derived_nested_resources`](crate::router::RouterExt::derived_nested_resources)
/// calls. `R` must declare `#[rush(parent)]`.
pub(crate) fn mount_derived_nested<R, P>(
    router: AppRouter,
    parent_base: &'static str,
    param: &'static str,
    base: &'static str,
    actions: &[AnyActionRef<R>],
    live: bool,
) -> AppRouter
where
    R: Resource + Actions + Serialize,
    P: ResourcePages<R>,
{
    for (what, v) in [("parent base", parent_base), ("base", base)] {
        assert!(
            v.starts_with('/') && !v.ends_with('/') && !v.contains('{'),
            "derived_nested_resources: the {what} must start with `/`, not end with one and \
             contain no placeholders (got {v:?})"
        );
    }
    assert!(
        !param.is_empty() && param != "id" && !param.contains(['{', '}', '/']),
        "derived_nested_resources: the parent placeholder must be a plain name other than `id` \
         (got {param:?})"
    );
    assert!(
        R::RUSH_PARENT.is_some(),
        "derived_nested_resources: `{}` has no #[rush(parent)] column to stamp from the parent; \
         add `#[rush(parent)]` to its foreign key (with the `belongs_to` relation naming the \
         parent model)",
        R::resource_schema().name
    );
    if let Some(link) = R::RUSH_PARENT {
        register_nested(
            link.parent,
            parent_base,
            base,
            <P as ResourcePages<R>>::INLINE_ROWS,
            inline_fn::<R>,
            names_fn::<R>,
        );
    }
    let route_base = format!("{parent_base}/{{{param}}}{base}");
    let parent = ParentMount {
        base: parent_base,
        param,
    };
    mount_with::<R, P>(router, route_base, base, Some(parent), actions, live, None)
}

/// A typed action that the HTML edge projects but that the mount does not list has no route (the
/// request is a `405`). Say so at boot, with the line to add. A warning, never an error: the app
/// may run the action on other edges only (`#[action(edges(json, mcp))]` says so).
fn warn_unrouted_actions<R: Resource>(base: &str, listed: &[AnyActionRef<R>]) {
    let schema = R::resource_schema();
    for spec in schema
        .actions
        .iter()
        .filter(|s| s.typed && s.edges.contains(onrush_orm::Edges::HTML))
    {
        let collection = !spec.member;
        if listed
            .iter()
            .any(|a| a.name() == spec.name && a.is_collection() == collection)
        {
            continue;
        }
        let line = match (collection, spec.many) {
            (true, _) => format!("actions collection {};", spec.name),
            (false, true) => format!("actions many {};", spec.name),
            (false, false) => format!("actions {};", spec.name),
        };
        tracing::warn!(
            resource = schema.name,
            action = spec.name,
            base,
            "the action `{}` of `{}` has an HTML edge but the mount of `{base}` does not list it, \
             so its route answers 405: add `{line}` to the `derived` mount in `routes!`, or \
             narrow it with `#[action(edges(json, mcp))]`",
            spec.name,
            schema.name,
        );
    }
}

fn mount_with<R, P>(
    router: AppRouter,
    route_base: String,
    base: &'static str,
    parent: Option<ParentMount>,
    actions: &[AnyActionRef<R>],
    live: bool,
    admin: Option<AdminMount<'_>>,
) -> AppRouter
where
    R: Resource + Actions + Serialize,
    P: ResourcePages<R>,
{
    let schema = R::resource_schema();
    for a in actions {
        let spec = schema
            .actions
            .iter()
            .find(|s| s.name == a.name() && s.typed && s.member != a.is_collection());
        match spec {
            None => panic!(
                "derived_resources: `{}` has no typed action `{}` (declare it with \
                 `#[onrush::actions]`)",
                schema.name,
                a.name()
            ),
            Some(spec) if !spec.edges.contains(onrush_orm::Edges::HTML) => panic!(
                "derived_resources: action `{}` of `{}` is not projected to the HTML edge (its \
                 `#[action(edges(..))]` leaves out `html`)",
                a.name(),
                schema.name
            ),
            Some(_) => {}
        }
    }
    if admin.is_none() {
        warn_unrouted_actions::<R>(base, actions);
    }
    let mount = Mount {
        base,
        parent,
        actions: actions
            .iter()
            .filter(|a| !a.is_collection())
            .map(|a| a.name())
            .collect(),
        collection: actions
            .iter()
            .filter(|a| a.is_collection())
            .map(|a| {
                let (name, edges) = (a.name(), a.edges());
                CollectionMount {
                    name,
                    may: Arc::new(move |h: &ActorRepo<'_>| {
                        h.may_run_collection(CollectionActionRef::<R>::with_edges(name, edges))
                    }),
                }
            })
            .collect(),
        many: actions
            .iter()
            .filter(|a| !a.is_collection())
            .map(|a| a.name())
            .filter(|n| {
                schema
                    .actions
                    .iter()
                    .any(|s| s.name == *n && s.typed && s.member && s.many)
            })
            .collect(),
        live,
        admin: admin.is_some(),
        admin_children: admin.as_ref().map_or(&[][..], |a| a.children).into(),
        admin_parent: admin.and_then(|a| a.parent),
        extend: extend_fn::<R, P>(),
        history_rows: <P as ResourcePages<R>>::HISTORY_ROWS,
        actor_aware: R::rush_actor_aware(),
    };

    // Each handler is the page's `ResourcePages` method with the mount slipped into the `Conn`.
    macro_rules! page {
        ($method:ident) => {{
            let mount = mount.clone();
            move |mut conn: Conn| {
                conn.mount = Some(mount.clone());
                let frame = ErrorFrame::of(&conn);
                handler_future(answering(frame, <P as ResourcePages<R>>::$method(conn)))
            }
        }};
    }

    let base = route_base.as_str();
    let member = format!("{base}/{{id}}");
    let edit_path = format!("{base}/{{id}}/edit");
    let new_path = format!("{base}/new");
    let name = base.trim_start_matches('/');

    let collection: MethodRouter<AppState> = get(page!(index)).post(page!(create));
    let dispatch = {
        let mount = mount.clone();
        move |mut conn: Conn| {
            conn.mount = Some(mount.clone());
            let frame = ErrorFrame::of(&conn);
            handler_future(answering(frame, member_dispatch::<R, P>(conn)))
        }
    };
    let member_routes: MethodRouter<AppState> = get(page!(show))
        .post(dispatch)
        .put(page!(update))
        .patch(page!(update))
        .delete(page!(destroy));

    crate::routes::register("GET,POST", base, "derived", format!("{name} index/create"));
    crate::routes::register("GET", &new_path, "derived", format!("{name} new"));
    crate::routes::register(
        "GET,PUT,PATCH,DELETE",
        &member,
        "derived",
        format!("{name} show/update/destroy"),
    );
    crate::routes::register("GET", &edit_path, "derived", format!("{name} edit"));

    let mut router = router
        .route(base, collection)
        .route(&new_path, get(page!(new)))
        .route(&member, member_routes)
        .route(&edit_path, get(page!(edit)));

    if live {
        // The change streams: `GET {base}/live` (the index) and `GET {base}/{id}/live` (one
        // record). Static segments beside `{id}`/`{id}/edit`, so they never shadow a page.
        let index_live = format!("{base}/live");
        let show_live = format!("{base}/{{id}}/live");
        crate::routes::register("GET", &index_live, "derived", format!("{name} live index"));
        crate::routes::register("GET", &show_live, "derived", format!("{name} live show"));
        let index_mount = mount.clone();
        let show_mount = mount.clone();
        router = router
            .route(
                &index_live,
                get(move |mut conn: Conn| {
                    conn.mount = Some(index_mount.clone());
                    live::index::<R>(conn)
                }),
            )
            .route(
                &show_live,
                get(move |mut conn: Conn| {
                    conn.mount = Some(show_mount.clone());
                    live::show::<R>(conn)
                }),
            );
    }

    for &act in actions {
        let mount = mount.clone();
        match act {
            AnyActionRef::Member(act) => {
                let is_many = mount.many.contains(&act.name());
                let many_mount = mount.clone();
                let handler = move |mut conn: Conn| {
                    conn.mount = Some(mount.clone());
                    let frame = ErrorFrame::of(&conn);
                    handler_future(answering(
                        frame,
                        action_page(conn, act, <P as ResourcePages<R>>::show),
                    ))
                };
                let path = format!("{base}/{{id}}/{}", act.name());
                crate::routes::register("POST", &path, "derived", format!("{name} {}", act.name()));
                router = router.route(&path, post(handler));
                // `#[action(many)]`: the bulk form beside it, `POST {base}/{name}` over the
                // checked rows. Names share one namespace per resource, so it never meets a
                // collection action's route of the same shape.
                if is_many {
                    let handler = move |mut conn: Conn| {
                        conn.mount = Some(many_mount.clone());
                        let frame = ErrorFrame::of(&conn);
                        handler_future(answering(
                            frame,
                            many_page(conn, act, <P as ResourcePages<R>>::index),
                        ))
                    };
                    let path = format!("{base}/{}", act.name());
                    crate::routes::register(
                        "POST",
                        &path,
                        "derived",
                        format!("{name} {} (many)", act.name()),
                    );
                    router = router.route(&path, post(handler));
                }
            }
            AnyActionRef::Collection(act) => {
                let handler = move |mut conn: Conn| {
                    conn.mount = Some(mount.clone());
                    let frame = ErrorFrame::of(&conn);
                    handler_future(answering(
                        frame,
                        collection_page(conn, act, <P as ResourcePages<R>>::index),
                    ))
                };
                // A static segment beside `{id}`: matchit prefers it, and no key is a name.
                // (`GET` on it is a `405`, not show's `404`.)
                let path = format!("{base}/{}", act.name());
                crate::routes::register("POST", &path, "derived", format!("{name} {}", act.name()));
                router = router.route(&path, post(handler));
            }
        }
    }
    router
}

/// [`ResourcePages::extend_context`] of `P`, type-erased for the [`Mount`].
fn extend_fn<R, P>() -> ExtendFn
where
    R: Resource + Actions + Serialize,
    P: ResourcePages<R>,
{
    fn call<'a, R, P>(
        conn: &'a Conn,
        page: PageCtx<'a>,
        extras: &'a mut Extras,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>
    where
        R: Resource + Actions + Serialize,
        P: ResourcePages<R>,
    {
        Box::pin(<P as ResourcePages<R>>::extend_context(conn, page, extras))
    }
    Arc::new(call::<R, P>)
}

/// The typed actions of `R` that project to the HTML edge, as an admin mount lists them.
fn admin_actions<R>() -> Vec<AnyActionRef<R>>
where
    R: Resource + Actions + Serialize,
{
    R::resource_schema()
        .actions
        .iter()
        .filter(|a| a.typed && a.edges.contains(onrush_orm::Edges::HTML))
        .map(|a| {
            if a.member {
                AnyActionRef::Member(ActionRef::<R>::with_edges(a.name, a.edges).with_many(a.many))
            } else {
                AnyActionRef::Collection(CollectionActionRef::<R>::with_edges(a.name, a.edges))
            }
        })
        .collect()
}

/// Mount the admin pages of `R` under `base`, for `onrush-admin`: the seven pages, plus every
/// typed action of `R` that projects to the HTML edge (member actions on the show page,
/// collection actions on the index, `#[action(many)]` as checkboxes). `children` are the
/// segments (`/comments`) of the nested admin mounts the show page links to.
///
/// Not for applications; use `onrush_admin::AdminResources::admin_resource`. The routes need
/// the `AdminMarker` layer that crate adds: without it the pages refuse to run.
#[doc(hidden)]
pub fn mount_admin<R>(router: AppRouter, base: &str, children: &[&str]) -> AppRouter
where
    R: Resource + Actions + Serialize,
{
    assert!(
        base.starts_with('/') && !base.ends_with('/') && !base.contains('{'),
        "admin_resource: the base path must start with `/`, not end with one and contain no \
         placeholders (got {base:?})"
    );
    if let Some(field) = R::parent_field() {
        panic!(
            "admin_resource({base:?}): `{}` has a #[rush(parent)] column (`{field}`), so a flat \
             listing of every row would skip its parent's read scope; mount it under its parent \
             with `admin_resource_nested::<Parent>(.., |nest| nest.child::<{0}>(\"/segment\"))`",
            R::resource_schema().name
        );
    }
    // The mount keeps the base for the life of the process (one boot-time string per mount).
    let base: &'static str = Box::leak(base.to_string().into_boxed_str());
    references::register_admin_flat(R::resource_schema().name, base);
    let children: Vec<&'static str> = children
        .iter()
        .map(|c| &*Box::leak(c.to_string().into_boxed_str()))
        .collect();
    mount_with::<R, DefaultPages>(
        router,
        base.to_string(),
        base,
        None,
        &admin_actions::<R>(),
        false,
        Some(AdminMount {
            children: &children,
            parent: None,
        }),
    )
}

/// The placeholder an admin child route names its parent's id with: the parent type's name in
/// snake case plus `_id`, as [`Conn::under`](crate::Conn::under) reads it (`post_id`).
#[doc(hidden)]
pub fn admin_parent_param<P: Resource>() -> String {
    let mut out = String::new();
    for (i, c) in P::resource_schema().name.chars().enumerate() {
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

/// Mount the admin pages of the parent-scoped `R` **nested** under its parent `P`, for
/// `onrush-admin`: `{parent_base}/{post_id}{base}` (`/admin/posts/{post_id}/comments`). Every
/// page loads the parent first as the acting actor (a hidden parent is `404`), then reads and
/// writes through the handle narrowed to it.
///
/// Not for applications; use `onrush_admin::AdminResources::admin_resource_nested`. The routes
/// need the `AdminMarker` layer that crate adds.
///
/// # Panics
///
/// At boot, when `R` has no `#[rush(parent)]` column, when that column names another parent
/// than `P`, or when a path does not have the shape the assertions name.
#[doc(hidden)]
pub fn mount_admin_nested<P, R>(router: AppRouter, parent_base: &str, base: &str) -> AppRouter
where
    P: Resource,
    R: Resource + Actions + Serialize,
{
    for (what, v) in [("parent base", parent_base), ("child segment", base)] {
        assert!(
            v.starts_with('/') && !v.ends_with('/') && !v.contains('{'),
            "admin_resource_nested: the {what} must start with `/`, not end with one and \
             contain no placeholders (got {v:?})"
        );
    }
    let link = R::RUSH_PARENT.unwrap_or_else(|| {
        panic!(
            "admin_resource_nested: `{}` has no #[rush(parent)] column; mount it with \
             `admin_resource`",
            R::resource_schema().name
        )
    });
    assert!(
        (link.parent_type)() == std::any::TypeId::of::<P>(),
        "admin_resource_nested: `{}` has `#[rush(parent)] {}` naming `{}`, not `{}`",
        R::resource_schema().name,
        link.field,
        link.parent,
        P::resource_schema().name
    );
    let param: &'static str = Box::leak(admin_parent_param::<P>().into_boxed_str());
    let parent_base: &'static str = Box::leak(parent_base.to_string().into_boxed_str());
    let base: &'static str = Box::leak(base.to_string().into_boxed_str());
    let route_base = format!("{parent_base}/{{{param}}}{base}");
    let parent = ParentMount {
        base: parent_base,
        param,
    };
    mount_with::<R, DefaultPages>(
        router,
        route_base,
        base,
        Some(parent),
        &admin_actions::<R>(),
        false,
        Some(AdminMount {
            children: &[],
            parent: Some(AdminParent {
                resource: crate::authz::ResourceRef::of::<P>(),
                actor_aware: P::rush_actor_aware(),
            }),
        }),
    )
}

/// The login page of the app, for the derived pages (ADR 0017). Manage it at boot:
/// `Onrush::new(config, repo).manage(LoginPage::at("/login"))`. `onrush::auth::login_page::<U>()`
/// builds it from `AuthUser::LOGIN_PATH`, and `rush gen auth` installs that line.
///
/// A derived page then answers a `401` (an anonymous viewer of an actor-aware resource) with a
/// `303` to this path and the flash "You must log in to access this page." (the text
/// `login_required`, in the locale of the request), for any method. It
/// does so only for a browser navigation: an htmx fragment request, a client whose `Accept`
/// prefers JSON, and a request for this path itself keep the `401`. Without a managed
/// `LoginPage`, every `401` stays. The value is per app: two apps in one process never share it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginPage {
    path: String,
}

impl LoginPage {
    /// The login page at `path`, a path on this origin (`/login`).
    ///
    /// # Panics
    ///
    /// Panics at boot when `path` is not a local path: it must start with one `/`, and it must
    /// not hold a backslash. So the redirect can never leave the origin.
    pub fn at(path: impl Into<String>) -> Self {
        let path = path.into();
        assert!(
            path.starts_with('/') && !path.starts_with("//") && !path.contains('\\'),
            "LoginPage::at needs a local path such as \"/login\", got {path:?}"
        );
        Self { path }
    }

    /// The path of the login page.
    pub fn path(&self) -> &str {
        &self.path
    }
}

/// What a mount needs to answer a refusal itself. An admin mount answers inside its own chrome,
/// so the acting-actor banner and its reset control stay on screen. A derived mount answers a
/// `401` to a browser navigation with a redirect to the login page, when the app manages a
/// [`LoginPage`] (ADR 0017). Every other error goes to the app's error pages.
pub(crate) struct ErrorFrame {
    admin: Option<AdminFrame>,
    login: Option<LoginGate>,
}

struct AdminFrame {
    session: crate::session::Session,
    chrome: Value,
    base: &'static str,
    locale: Arc<crate::error::ErrorLocale>,
}

struct LoginGate {
    session: crate::session::Session,
    to: String,
    /// The resource is actor-aware: an anonymous `404` is "log in to see it", and it hides
    /// nothing, because every key (readable, hidden or missing) gets the same redirect.
    not_found_too: bool,
    /// The flash text, in the locale of the request.
    text: String,
}

impl ErrorFrame {
    pub(crate) fn of(conn: &Conn) -> Option<Self> {
        let mount = conn.mount.as_ref()?;
        if mount.admin {
            let seat = conn.seat.as_ref()?;
            return Some(Self {
                admin: Some(AdminFrame {
                    session: conn.session().clone(),
                    chrome: seat.chrome(),
                    base: mount.base,
                    locale: conn.locale_arc().clone(),
                }),
                login: None,
            });
        }
        let to = conn.login_to.clone()?;
        Some(Self {
            admin: None,
            login: Some(LoginGate {
                session: conn.session().clone(),
                to,
                // A `404` only for a session with no user at all; a `401` always (a revoked
                // session has a user id, and the data layer still saw no actor).
                not_found_too: mount.actor_aware && !conn.session().is_logged_in(),
                text: conn.t_builtin("login_required"),
            }),
        })
    }

    /// The error as this mount answers it.
    fn answer(self, error: Error) -> Result<Response> {
        match (self.admin, self.login) {
            (Some(admin), _) => admin.answer(error),
            (None, Some(gate))
                if matches!(error, Error::Unauthorized(_))
                    || (gate.not_found_too && matches!(error, Error::NotFound(_))) =>
            {
                Ok(crate::response::redirect_with_flash(
                    &gate.session,
                    &gate.to,
                    Flash::Error,
                    &gate.text,
                ))
            }
            _ => Err(error),
        }
    }
}

impl AdminFrame {
    /// The error as an admin page. A server error (`5xx`) stays an error: its detail is logged,
    /// never shown.
    fn answer(self, error: Error) -> Result<Response> {
        let (status, message) = match &error {
            Error::BadRequest(m)
            | Error::Unauthorized(m)
            | Error::Forbidden(m)
            | Error::NotFound(m)
            | Error::Conflict(m)
            | Error::PayloadTooLarge(m) => (error.status_code(), m.clone()),
            Error::ForbiddenKey(_) => (
                error.status_code(),
                self.locale.refusal_reason(&error).unwrap_or_default(),
            ),
            _ => return Err(error),
        };
        let code = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST);
        let last = self.base.rsplit('/').next().unwrap_or(self.base);
        let plural = humanize(last);
        let mut ui = crate::copy::ui_map(&self.locale, crate::copy::ADMIN_KEYS);
        ui.insert(
            "back_to_index".into(),
            crate::copy::text(
                &self.locale,
                "back_to_index",
                &[("resource", &plural.to_lowercase())],
            ),
        );
        let ctx = serde_json::json!({
            "title": code.canonical_reason().unwrap_or("Error"),
            "status": status,
            "message": message,
            "resource": { "plural": plural },
            "admin": self.chrome,
            "rush_ui": ui,
        });
        Ok(crate::response::page_template_status(
            &self.session,
            code,
            "onrush:admin/error.html",
            ctx,
        ))
    }
}

/// The future of a mounted route handler, type-erased.
///
/// Every route of a derived resource boxes its handler future. The page futures are generic over
/// the resource and its pages, and they nest: the `create` handler holds the write engine
/// (policies, invariants, sequence, audit) and then the page that shows a refusal. A rich
/// resource that is also mounted in the admin made the layout of that type exceed the default
/// query depth of rustc (`queries overflow the depth limit`), and only in a release build of the
/// app binary. A box has a fixed layout, so each handler starts a new, short chain. The cost is
/// one allocation for each request. `examples/depth-guard` fails to compile without it.
type HandlerFuture = std::pin::Pin<Box<dyn Future<Output = Result<Response>> + Send>>;

fn handler_future<F>(future: F) -> HandlerFuture
where
    F: Future<Output = Result<Response>> + Send + 'static,
{
    Box::pin(future)
}

/// Run an admin page; answer its refusal in the admin chrome (see [`ErrorFrame`]).
async fn answering<F>(frame: Option<ErrorFrame>, page: F) -> Result<Response>
where
    F: Future<Output = Result<Response>>,
{
    match (page.await, frame) {
        (Err(error), Some(frame)) => frame.answer(error),
        (other, _) => other,
    }
}

/// `POST /base/{id}` carrying `_method=PUT|PATCH|DELETE`: the same dispatch
/// [`RouterExt::resources`](crate::router::RouterExt::resources) does, and a bare `POST` is a
/// `405`, never a silent update.
async fn member_dispatch<R, P>(conn: Conn) -> Result<Response>
where
    R: Resource + Actions + Serialize,
    P: ResourcePages<R>,
{
    let method = conn
        .params()
        .get(onrush_view::form::METHOD_FIELD)
        .map(|s| s.to_ascii_uppercase());
    match method.as_deref() {
        Some("DELETE") => <P as ResourcePages<R>>::destroy(conn).await,
        Some("PUT") | Some("PATCH") => <P as ResourcePages<R>>::update(conn).await,
        None => Ok((
            StatusCode::METHOD_NOT_ALLOWED,
            [(header::ALLOW, "GET, POST, PUT, PATCH, DELETE")],
        )
            .into_response()),
        Some(_) => Ok(crate::controller::not_implemented()),
    }
}

// ---------------------------------------------------------------------------------------
// Naming and urls
// ---------------------------------------------------------------------------------------

pub mod live;

fn mount_of(conn: &Conn) -> Result<&Mount> {
    conn.mount.as_ref().ok_or_else(|| {
        Error::internal(
            "a `crud::*` page ran outside `derived_resources`: mount it with `resources \"/x\" => \
             derived R;` in `routes!` (or `RouterExt::derived_resources`), or call it from a \
             `ResourcePages` method",
        )
    })
}

pub(crate) fn humanize(name: &str) -> String {
    let spaced = name.replace(['_', '-'], " ");
    let mut chars = spaced.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// The singular name of the target `name` of a reference (ADR 0017): its `#[rush(title)]`
/// when the resource has one (ADR 0028), else `BlogPost` -> `Blog post`.
pub(crate) fn singular_label(name: &str) -> String {
    onrush_orm::choice_source(name)
        .and_then(|c| (c.schema)().title)
        .map_or_else(|| singular_of(name), str::to_string)
}

/// `BlogPost` -> `Blog post`.
fn singular_of(name: &str) -> String {
    let mut out = String::new();
    for (i, c) in name.chars().enumerate() {
        if c.is_uppercase() && i != 0 {
            out.push(' ');
            out.extend(c.to_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

/// The plural of an English noun phrase: `Order line` -> `Order lines`. A catalogue entry
/// (`resource_<name>_plural`) replaces it where the rule is wrong.
fn pluralize(title: &str) -> String {
    let lower = title.to_lowercase();
    let consonant_y = lower.ends_with('y')
        && lower
            .chars()
            .rev()
            .nth(1)
            .is_some_and(|c| !"aeiou".contains(c));
    if consonant_y {
        format!("{}ies", &title[..title.len() - 1])
    } else if ["s", "x", "z", "ch", "sh"]
        .iter()
        .any(|e| lower.ends_with(e))
    {
        format!("{title}es")
    } else {
        format!("{title}s")
    }
}

/// The singular and plural name of `R` in the locale of the request. `last` is the last segment
/// of its mount.
fn names_of<R: Resource>(conn: &Conn, last: &str, nested: bool) -> (String, String) {
    let last = last.trim_start_matches('/');
    let locale = conn.locale();
    let name = R::resource_schema().name;
    let title = R::resource_schema().title;
    // A nested mount is often a short segment (`/lines`): with an explicit title, the list
    // is named by the title instead (`Order lines`).
    let plural = match (nested, title) {
        (true, Some(t)) => pluralize(t),
        _ => humanize(last),
    };
    (
        locale.t(
            &crate::copy::resource_key(name, "title"),
            &title.map_or_else(|| singular_of(name), str::to_string),
        ),
        locale.t(&crate::copy::resource_key(name, "plural"), &plural),
    )
}

/// What every derived template receives as `resource`.
#[derive(Debug, Clone, Serialize)]
pub struct ResourceInfo {
    /// The model name (`BlogPost`).
    pub name: &'static str,
    /// Humanized (`Blog post`).
    pub singular: String,
    /// The mount's last segment, humanized (`Blog posts`).
    pub plural: String,
    /// The mount (`/blog_posts`); for a nested resource the mount **as requested**, the
    /// parent's id filled in (`/posts/7/comments`).
    pub base_path: String,
    /// The template prefix (`blog_posts`); a nested resource's own segment (`comments`).
    pub table: String,
    /// A nested resource's parent's page (`/posts/7`), `null` for a flat mount.
    pub parent_url: Option<String>,
}

impl ResourceInfo {
    fn of<R: Resource>(conn: &Conn) -> Result<Self> {
        let mount = mount_of(conn)?;
        let name = R::resource_schema().name;
        let last = mount.base.rsplit('/').next().unwrap_or(mount.base);
        let (base_path, parent_url) = match &mount.parent {
            None => (mount.base.to_string(), None),
            Some(p) => {
                let raw = conn.raw_segment(p.param).ok_or_else(|| {
                    Error::internal(format!(
                        "a nested `crud::*` page ran on a route without its `{{{}}}` segment",
                        p.param
                    ))
                })?;
                let parent = format!("{}/{}", p.base, encode_segment(raw));
                (format!("{parent}{}", mount.base), Some(parent))
            }
        };
        let (singular, plural) = names_of::<R>(conn, last, mount.parent.is_some());
        Ok(Self {
            name,
            singular,
            plural,
            base_path,
            table: mount.base.trim_start_matches('/').replace(['/', '-'], "_"),
            parent_url,
        })
    }

    fn member_url(&self, id: impl std::fmt::Display) -> String {
        format!("{}/{}", self.base_path, encode_segment(&id.to_string()))
    }

    fn lower(&self) -> String {
        self.singular.to_lowercase()
    }
}

/// The template to render: the app's `{table}_{kind}.html` when its environment has it, else
/// the built-in `onrush:resource/{kind}.html`.
fn template_for(conn: &Conn, info: &ResourceInfo, kind: &str) -> String {
    // The admin keeps its own pages: an app's `{table}_*.html` never applies to them.
    if conn.mount.as_ref().is_some_and(|m| m.admin) {
        return format!("onrush:admin/{kind}.html");
    }
    let app = format!("{}_{kind}.html", info.table);
    if onrush_view::templating::has_template(&app) {
        app
    } else {
        format!("onrush:resource/{kind}.html")
    }
}

// ---------------------------------------------------------------------------------------
// Values
// ---------------------------------------------------------------------------------------

/// `record` as the public object a template (and a table) reads: serialized, with every
/// `#[rush(private)]` column removed even if a hand-written `Serialize` emitted one.
fn public_value<R: Resource + Serialize>(record: &R, viewer: &Actor) -> Value {
    let value = serde_json::to_value(record).unwrap_or(Value::Null);
    // Also the columns that `viewer` may not read (`#[rush(read_if = ..)]`, ADR 0042).
    onrush_orm::project(R::resource_schema(), value, viewer)
}

/// The viewer whose read rules (`#[rush(read_if = ..)]`) a derived page applies: the actor of
/// the request (the acting actor on an admin mount). A resource with no read rule needs no
/// actor, so no session is read and `System` stands for "no projection".
async fn viewer_of<R: Resource>(conn: &Conn) -> Actor {
    if R::resource_schema().read_rules.is_empty() {
        Actor::System
    } else {
        conn.actor().await
    }
}

/// One column of the derived views.
#[derive(Debug, Clone, Serialize)]
pub struct Column {
    /// The serialized field name.
    pub name: String,
    /// Its humanized label.
    pub label: String,
    #[serde(skip)]
    field_type: Option<FieldType>,
}

/// The columns the derived views show, in declaration order: the exact scalars `Serialize`
/// emits (private columns are not among them), less the `#[rush(soft_delete)]` marker, which is
/// bookkeeping rather than content. The `#[rush(created_at)]` / `#[rush(updated_at)]` columns
/// (found by the resource's declared lifecycle metadata, never by name) are epoch seconds and
/// display like a `#[rush(datetime)]` one. A hand-written `Resource` with no output metadata
/// falls back to the keys of `sample`.
fn columns_of<R: Resource>(page: DisplayPage, sample: Option<&Value>, refs: &Refs) -> Vec<Column> {
    let out = R::output_fields();
    let label = |name: &str| refs.label(R::resource_schema(), name);
    let mut columns: Vec<Column> = if !out.is_empty() {
        out.iter()
            .map(|f| Column {
                name: f.name.to_string(),
                label: label(f.name),
                field_type: Some(f.field_type),
            })
            .collect()
    } else {
        let private = R::resource_schema().private;
        sample
            .and_then(Value::as_object)
            .map(|o| {
                o.keys()
                    .filter(|k| !private.contains(&k.as_str()))
                    .map(|k| Column {
                        name: k.clone(),
                        label: label(k),
                        field_type: None,
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    let soft_delete = R::soft_delete_field();
    columns.retain(|c| Some(c.name.as_str()) != soft_delete);
    // A column that the viewer may not read has no column (`#[rush(read_if = ..)]`).
    columns.retain(|c| R::resource_schema().can_read(&c.name, &refs.viewer));
    // `#[rush(hide(..))]`: presentation only, the serialized record keeps the column (ADR 0028).
    columns.retain(|c| !R::resource_schema().is_hidden_in(&c.name, page));
    let updated = R::updated_at_fields();
    // `output_fields` types a column by its Rust type (an `i64`), so the `#[rush(datetime)]` /
    // `#[rush(decimal)]` markers are read from the schema, which carries them.
    let schema = R::resource_schema();
    for c in &mut columns {
        if Some(c.name.as_str()) == R::created_at_field() || updated.contains(&c.name.as_str()) {
            c.field_type = Some(FieldType::DateTime);
        } else if let Some(marked) = schema
            .queryable_fields
            .iter()
            .chain(schema.fields)
            .find(|f| f.name == c.name)
            .map(|f| f.field_type)
            .filter(|t| matches!(t, FieldType::DateTime | FieldType::Decimal))
        {
            c.field_type = Some(marked);
        }
    }
    columns
}

/// The `datetime` attribute (RFC 3339, UTC) of a `<time>` for an epoch-seconds `value` of a
/// date-time column; `None` for anything else (null, a non-integer, or an instant outside the
/// years 0000-9999 that RFC 3339 can spell: the text is still shown, the attribute is omitted).
fn rfc3339(field_type: Option<FieldType>, value: &Value) -> Option<String> {
    /// `0000-01-01T00:00:00Z` and `9999-12-31T23:59:59Z`.
    const RFC3339_RANGE: std::ops::RangeInclusive<i64> = -62_167_219_200..=253_402_300_799;
    match (field_type, value.as_i64()) {
        (Some(FieldType::DateTime), Some(epoch)) if RFC3339_RANGE.contains(&epoch) => {
            Some(format!(
                "{}:{:02}Z",
                onrush_orm::format_datetime_local(epoch),
                epoch.rem_euclid(60)
            ))
        }
        _ => None,
    }
}

/// A cell's inner HTML: the escaped display text, inside `<time datetime="…">` for a date-time.
fn value_html(
    field_type: Option<FieldType>,
    value: &Value,
    max: Option<usize>,
    refs: &Refs,
) -> String {
    let text = display_refs(field_type, value, refs);
    let text = max.map_or(text.clone(), |m| truncate(&text, m));
    let text = escape_html(&text);
    match rfc3339(field_type, value) {
        Some(dt) => format!(r#"<time datetime="{dt}">{text}</time>"#),
        None => text,
    }
}

/// [`display_in`] in `UTC`: for keys and other values that are not shown to a viewer as a time.
fn display(field_type: Option<FieldType>, value: &Value) -> String {
    display_in(field_type, value, &TimeZone::utc())
}

/// A value as display text: booleans as Yes/No, a `#[rush(datetime)]` as
/// `YYYY-MM-DD HH:MM ABBR` in `zone` (the app zone, `UTC` by default), a `#[rush(decimal)]` as
/// `12.34`, `null` as empty. A page with a locale and the `icu` feature prints dates and numbers in
/// that locale (see `Refs::format_tag`).
fn display_in(field_type: Option<FieldType>, value: &Value, zone: &TimeZone) -> String {
    display_words(field_type, value, zone, "Yes", "No", None)
}

/// [`display_in`], with the booleans and the zone of the page `refs`.
fn display_refs(field_type: Option<FieldType>, value: &Value, refs: &Refs) -> String {
    match value {
        Value::Bool(_) => display_words(
            field_type,
            value,
            &refs.zone,
            &refs.t("yes"),
            &refs.t("no"),
            refs.format_tag(),
        ),
        _ => display_words(
            field_type,
            value,
            &refs.zone,
            "Yes",
            "No",
            refs.format_tag(),
        ),
    }
}

fn display_words(
    field_type: Option<FieldType>,
    value: &Value,
    zone: &TimeZone,
    yes: &str,
    no: &str,
    tag: Option<&str>,
) -> String {
    match (field_type, value) {
        (_, Value::Null) => String::new(),
        (_, Value::Bool(true)) => yes.into(),
        (_, Value::Bool(false)) => no.into(),
        (Some(FieldType::DateTime), Value::Number(n)) => match n.as_i64() {
            Some(epoch) => onrush_view::localize::date_time(zone, epoch, tag),
            None => n.to_string(),
        },
        // Minor units (`#[rush(decimal)]`): two places, grouped as the locale does. With no
        // locale it is the plain `12.34` that it has always been.
        (Some(FieldType::Decimal), Value::Number(n)) => match n.as_i64() {
            Some(cents) if tag.is_some() => {
                onrush_view::localize::decimal(onrush_core::Decimal::new(cents, 2), 2, true, tag)
            }
            Some(cents) => onrush_orm::format_decimal(cents),
            None => n.to_string(),
        },
        // An exact `Decimal` (a JSON string): with a locale, the places that it has, grouped.
        // A text that is no decimal prints as it is.
        (Some(FieldType::Numeric), Value::String(s)) if tag.is_some() => match s
            .parse::<onrush_core::Decimal>()
        {
            Ok(d) => {
                onrush_view::localize::decimal(d, onrush_view::localize::places_of(&d), true, tag)
            }
            Err(_) => s.clone(),
        },
        (_, Value::String(s)) => s.clone(),
        (_, Value::Number(n)) => n.to_string(),
        (_, other) => other.to_string(),
    }
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// The index `<table>` for `records`: one row per record, one column per serialized field
/// (the key column only when nothing else is serialized), the first column linking to
/// `{base}/{id}`. Every cell is escaped; long text is cut at 80 characters (the show page has
/// it whole); a `#[rush(private)]` column never appears.
/// Date-times print in `UTC`: use [`record_table_in`] with `conn.time_zone()` to print them in
/// the zone of the app.
pub fn record_table<R: Resource + Serialize>(base: &str, records: &[R]) -> SafeHtml {
    record_table_in::<R>(base, records, &TimeZone::utc())
}

/// [`record_table`], with the date-times printed in `zone` (`conn.time_zone()`).
pub fn record_table_in<R: Resource + Serialize>(
    base: &str,
    records: &[R],
    zone: &TimeZone,
) -> SafeHtml {
    record_table_for(base, records, zone, &Actor::Anonymous)
}

/// [`record_table_in`] for a viewer: a column that has a read rule (`#[rush(read_if = ..)]`)
/// shows only when `viewer` may read it. [`record_table_in`] reads as `Anonymous`.
pub fn record_table_for<R: Resource + Serialize>(
    base: &str,
    records: &[R],
    zone: &TimeZone,
    viewer: &Actor,
) -> SafeHtml {
    let values: Vec<Value> = records.iter().map(|r| public_value(r, viewer)).collect();
    let mut refs = Refs::in_zone(zone);
    refs.viewer = *viewer;
    table_html::<R>(base, &values, &refs)
}

fn table_html<R: Resource>(base: &str, values: &[Value], refs: &Refs) -> SafeHtml {
    table_html_with::<R>(base, values, false, &[], refs)
}

/// [`table_html`], optionally with a leading checkbox column (`ids[]`, valued by each row's
/// key) for the bulk actions' form.
fn table_html_with<R: Resource>(
    base: &str,
    values: &[Value],
    selectable: bool,
    skip: &[&str],
    refs: &Refs,
) -> SafeHtml {
    let key = R::primary_key_fields().first().copied().unwrap_or("id");
    let all = columns_of::<R>(DisplayPage::Index, values.first(), refs);
    let shown: Vec<&Column> = {
        let without_key: Vec<&Column> = all
            .iter()
            .filter(|c| c.name != key && !skip.contains(&c.name.as_str()))
            .collect();
        if without_key.is_empty() {
            all.iter().collect()
        } else {
            without_key
        }
    };
    let blank = escape_html(&refs.t("cell_blank"));
    let mut html = String::from(r#"<table class="records"><thead><tr>"#);
    if selectable {
        html.push_str(&format!(
            r#"<th scope="col"><span class="visually-hidden">{}</span></th>"#,
            escape_html(&refs.t("select_row"))
        ));
    }
    for c in &shown {
        html.push_str(&format!(
            r#"<th scope="col">{}</th>"#,
            escape_html(&c.label)
        ));
    }
    html.push_str("</tr></thead><tbody>");
    for v in values {
        let href = v
            .get(key)
            .map(|id| format!("{base}/{}", encode_segment(&display(None, id))));
        html.push_str("<tr>");
        if selectable {
            let id = v.get(key).map(|id| display(None, id)).unwrap_or_default();
            html.push_str(&format!(
                r#"<td><input type="checkbox" name="ids[]" value="{}" aria-label="{}"></td>"#,
                escape_html(&id),
                escape_html(&refs.t("select_row"))
            ));
        }
        for (i, c) in shown.iter().enumerate() {
            let value = v.get(c.name.as_str()).unwrap_or(&Value::Null);
            // A reference prints its label (ADR 0017); the label links to its own page unless
            // the row link already wraps the cell.
            let (cell, own_link) = match refs.shown(&c.name, value) {
                Shown::Plain => (value_html(c.field_type, value, Some(80), refs), None),
                Shown::Label(r) => (escape_html(&truncate(&r.label, 80)), r.url.as_deref()),
                Shown::Hidden => (escape_html(&refs.t("hidden")), None),
            };
            match (&href, i, own_link) {
                (Some(href), 0, _) => html.push_str(&format!(
                    r#"<td><a href="{}">{}</a></td>"#,
                    escape_html(href),
                    if cell.is_empty() { &blank } else { &cell }
                )),
                (_, _, Some(url)) => html.push_str(&format!(
                    r#"<td><a href="{}">{cell}</a></td>"#,
                    escape_html(&onrush_view::sanitize_url(url))
                )),
                _ => html.push_str(&format!("<td>{cell}</td>")),
            }
        }
        html.push_str("</tr>");
    }
    html.push_str("</tbody></table>");
    SafeHtml::from_trusted(html)
}

/// The show page's definition list for `record`: a `<dt>` label and a `<dd>` value per
/// serialized field, all escaped, no `#[rush(private)]` column.
/// Date-times print in `UTC`: use [`record_details_in`] with `conn.time_zone()` to print them in
/// the zone of the app.
pub fn record_details<R: Resource + Serialize>(record: &R) -> SafeHtml {
    record_details_in(record, &TimeZone::utc())
}

/// [`record_details`], with the date-times printed in `zone` (`conn.time_zone()`).
pub fn record_details_in<R: Resource + Serialize>(record: &R, zone: &TimeZone) -> SafeHtml {
    record_details_for(record, zone, &Actor::Anonymous)
}

/// [`record_details_in`] for a viewer: a column that has a read rule (`#[rush(read_if = ..)]`)
/// shows only when `viewer` may read it. [`record_details_in`] reads as `Anonymous`.
pub fn record_details_for<R: Resource + Serialize>(
    record: &R,
    zone: &TimeZone,
    viewer: &Actor,
) -> SafeHtml {
    let mut refs = Refs::in_zone(zone);
    refs.viewer = *viewer;
    details_html::<R>(&public_value(record, viewer), &refs)
}

/// One row of a show page's `fields`.
#[derive(Debug, Clone, Serialize)]
pub struct FieldView {
    /// The serialized field name.
    pub name: String,
    /// Its humanized label.
    pub label: String,
    /// The display text (see the module docs).
    pub value: String,
    /// For a date-time column (`#[rush(datetime)]`, `#[rush(created_at)]`, `#[rush(updated_at)]`)
    /// with a value: the RFC 3339 UTC instant, for a `<time datetime="{{ f.datetime }}">`.
    /// `null` otherwise.
    pub datetime: Option<String>,
    /// For a resolved reference (a `belongs_to` key whose target has `#[rush(label)]` or `label_with`): the
    /// target's derived show page, when it has one and the viewer can read the row. `null`
    /// otherwise. `value` then holds the target's label, or `(hidden)`, never the raw key.
    pub url: Option<String>,
}

fn field_views<R: Resource>(value: &Value, refs: &Refs) -> Vec<FieldView> {
    columns_of::<R>(DisplayPage::Show, Some(value), refs)
        .into_iter()
        .map(|c| {
            let v = value.get(c.name.as_str()).unwrap_or(&Value::Null);
            let (text, datetime, url) = match refs.shown(&c.name, v) {
                Shown::Plain => (
                    display_refs(c.field_type, v, refs),
                    rfc3339(c.field_type, v),
                    None,
                ),
                Shown::Label(r) => (r.label.clone(), None, r.url.clone()),
                Shown::Hidden => (refs.t("hidden"), None, None),
            };
            FieldView {
                value: text,
                datetime,
                url,
                name: c.name,
                label: c.label,
            }
        })
        .collect()
}

fn details_html<R: Resource>(value: &Value, refs: &Refs) -> SafeHtml {
    let mut html = String::from(r#"<dl class="record">"#);
    for (c, f) in columns_of::<R>(DisplayPage::Show, Some(value), refs)
        .into_iter()
        .zip(field_views::<R>(value, refs))
    {
        let cell = match refs.shown(&c.name, value.get(c.name.as_str()).unwrap_or(&Value::Null)) {
            Shown::Plain => value_html(
                c.field_type,
                value.get(c.name.as_str()).unwrap_or(&Value::Null),
                None,
                refs,
            ),
            _ => match &f.url {
                Some(url) => format!(
                    r#"<a href="{}">{}</a>"#,
                    escape_html(&onrush_view::sanitize_url(url)),
                    escape_html(&f.value)
                ),
                None => escape_html(&f.value),
            },
        };
        html.push_str(&format!(
            "<dt>{}</dt><dd>{cell}</dd>",
            escape_html(&f.label)
        ));
    }
    html.push_str("</dl>");
    SafeHtml::from_trusted(html)
}

impl Conn {
    /// A one-button form: a CSRF'd `POST` to `url` whose only control is a submit button
    /// labeled `label` (escaped). The derived show page's action buttons are this; use it for a
    /// hand-written page's "Publish" or "Archive" button.
    ///
    /// The `url` goes through the form builder's URL scheme filter like every `Form` action.
    pub fn action_button(&self, url: &str, label: &str) -> SafeHtml {
        self.form(url).submit(label)
    }
}

// ---------------------------------------------------------------------------------------
// The pages
// ---------------------------------------------------------------------------------------

/// A nested request's data handle: the parent read **first** under the parent's own read scope
/// (a hidden, missing or malformed parent is a `404` before the child is touched), then the
/// actor's handle **narrowed to that parent** ([`ActorRepo::under`]), so every read, write and
/// check of the child below carries the parent key in the data layer. `None` for a flat mount;
/// a parent-scoped resource reached without its nested mount is a `500` (a hand-written page
/// calling the engine outside `derived_nested_resources`), never an unscoped read.
async fn nested<R: Resource>(conn: &Conn) -> Result<Option<ActorRepo<'_>>> {
    let mount = mount_of(conn)?;
    let Some(parent) = &mount.parent else {
        if R::RUSH_PARENT.is_some() {
            return Err(Error::internal(format!(
                "`{}` has a #[rush(parent)] column and must be mounted nested under its parent; \
                 a flat page would read and write it without the parent's scope",
                R::resource_schema().name
            )));
        }
        return Ok(None);
    };
    if R::RUSH_PARENT.is_none() {
        return Err(Error::internal(format!(
            "`{}` is mounted nested but has no #[rush(parent)] column",
            R::resource_schema().name
        )));
    }
    let raw: String = conn.route_param(parent.param)?;
    let under = conn.as_actor().await.under_parent_of::<R>(&raw).await?;
    // An admin page reads the parent too: outside development the edge policy must grant
    // `Show` on it, as the parent's own admin page asks. The id parsed, so it is valid here.
    if let Some(p) = mount.admin_parent {
        let id = raw
            .parse::<AnyId>()
            .map_err(|_| Error::not_found("no such resource"))?;
        admin_check_named(conn, p.resource, p.actor_aware, Action::Show, Some(id)).await?;
    }
    Ok(Some(under))
}

/// The record `{id}` names through this mount's data layer: the child under its parent
/// (another parent's child is a `404`) or `conn.record()` for a flat mount.
async fn record_of<R: Resource>(conn: &Conn, under: Option<&ActorRepo<'_>>) -> Result<R> {
    match under {
        Some(u) => u.fetch_or_404::<R>(conn.id_for::<R>()?).await,
        None => conn.record().await,
    }
}

/// [`record_of`] for a page that edits the record (see [`Conn::record_updatable`]).
async fn record_updatable_of<R: Resource>(conn: &Conn, under: Option<&ActorRepo<'_>>) -> Result<R> {
    match under {
        Some(u) => u.fetch_updatable::<R>(conn.id_for::<R>()?).await,
        None => conn.record_updatable().await,
    }
}

#[derive(Serialize)]
struct PageInfo {
    number: usize,
    per_page: usize,
    total: u64,
    total_pages: usize,
    has_prev: bool,
    has_next: bool,
    prev_url: Option<String>,
    next_url: Option<String>,
}

/// What the current actor can certainly use, as templates read it (`can.create`, `can.edit`,
/// `can.destroy`). Cosmetic: a `false` hides a control, a `true` promises nothing; the routes
/// the controls point at decide for themselves, with the rules the module docs list.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Can {
    /// A new record may be created (the `New` link). `false` only when the create is refused
    /// before any row exists (an anonymous actor on an owner-scoped resource).
    pub create: bool,
    /// This record may be updated (the `Edit` link). Always `true` ("not decided") on the index
    /// page's `can`: there is no record there, and rows are not checked one by one.
    pub edit: bool,
    /// This record may be destroyed (the `Delete` button).
    pub destroy: bool,
}

/// The edge-policy rule of an **admin** mount (`onrush-admin`); a derived mount has none and
/// always passes.
///
/// The admin never runs trusted. Outside development and an in-process test
/// ([`AppState::is_test_harness`]) every operation needs an installed edge
/// [`Policy`](crate::authz::Policy) that grants it to the acting actor (no policy denies). An
/// in-process test that installs a `Policy` is asked like production. In
/// development (and such a test with no `Policy`) a resource that is not actor-aware needs it for every **write**, since nothing
/// else scopes that write. An actor-aware resource in development is decided by the data layer
/// alone. A custom action asks the policy in its own route, so here only a missing policy is
/// refused.
async fn admin_check<R: Resource>(conn: &Conn, action: Action, id: Option<AnyId>) -> Result<()> {
    // Every derived and admin route and every control starts here, so this is the one place
    // that applies `#[rush(operations(..))]`: an operation that the resource leaves out is a
    // `404`, as if the route did not exist, and its controls are hidden.
    let operation = match action {
        Action::Create => Some("create"),
        Action::Update => Some("update"),
        Action::Destroy => Some("destroy"),
        Action::List => Some("list"),
        Action::Show => Some("show"),
        Action::Custom(_) => None,
    };
    if let Some(operation) = operation
        && !R::resource_schema().exposes(operation, onrush_orm::Edges::HTML)
    {
        return Err(Error::not_found(format!(
            "{} does not expose `{operation}`",
            R::resource_schema().name
        )));
    }
    admin_check_named(
        conn,
        crate::authz::ResourceRef::of::<R>(),
        R::rush_actor_aware(),
        action,
        id,
    )
    .await
}

/// [`admin_check`] for the resource `name` (`actor_aware` as its data layer says), when the
/// caller does not have its type: a nested admin page asks about its parent.
async fn admin_check_named(
    conn: &Conn,
    name: crate::authz::ResourceRef,
    actor_aware: bool,
    action: Action,
    id: Option<AnyId>,
) -> Result<()> {
    if !conn.mount.as_ref().is_some_and(|m| m.admin) {
        return Ok(());
    }
    let Some(seat) = conn.seat.as_ref() else {
        return Err(Error::internal(
            "an admin page ran without an admin seat: mount it with \
             `onrush_admin::AdminResources::admin_resource`",
        ));
    };
    // In development, reads and the writes that the data layer scopes need no policy. An
    // in-process test (`Config::for_test()`) is the same until the app installs an edge
    // `Policy`: then the admin asks it, as in production, so a test can check "only admins open
    // the back office".
    let scoped_by_data_layer = actor_aware || !action.is_mutating();
    let open = conn.state().is_dev() || (conn.state().is_test_harness() && conn.policy.is_none());
    if open && scoped_by_data_layer {
        return Ok(());
    }
    if matches!(action, Action::Custom(_)) {
        return match conn.policy {
            Some(_) => Ok(()),
            None => Err(Error::forbidden(
                "no authorization policy is configured for the admin",
            )),
        };
    }
    let ctx = policy_ctx(conn, seat.acting());
    crate::authz::enforce(conn.policy.as_ref(), &ctx, name, action, id).await
}

/// The context an edge [`Policy`](crate::authz::Policy) is asked with: `actor` (the acting
/// actor), and on an admin route that impersonates, the real actor as
/// [`impersonator`](AuthzContext::impersonator).
pub(crate) fn policy_ctx(conn: &Conn, actor: Actor) -> AuthzContext<'_> {
    let ctx = AuthzContext::with_actor(conn.session(), actor);
    match conn.seat.as_ref().filter(|s| s.impersonating()) {
        Some(seat) => ctx.impersonated_by(seat.real()),
        None => ctx,
    }
}

/// The real operator of a request that impersonates, for the audit trail: every audit row of a
/// write made in [`within_operator`] names it (`onrush::audit::impersonating`).
fn operator_of(conn: &Conn) -> Option<Actor> {
    conn.seat
        .as_ref()
        .filter(|s| s.impersonating())
        .map(|s| s.real())
}

/// Run `fut` as `operator`, when there is one.
async fn within_operator<F: Future>(operator: Option<Actor>, fut: F) -> F::Output {
    match operator {
        Some(real) => onrush_orm::audit::impersonating(real, fut).await,
        None => fut.await,
    }
}

/// [`admin_check`] for a write route, and a refusal made while impersonating is audited. A page
/// that only shows a form (`new`, `edit`) calls [`admin_check`]: it writes nothing.
async fn admin_gate<R: Resource>(conn: &Conn, action: Action, id: Option<AnyId>) -> Result<()> {
    let shown = id.map(|i| i.to_string());
    let result = admin_check::<R>(conn, action, id).await;
    if result.is_err() && action.is_mutating() {
        audit::<R>(conn, action, shown.as_deref(), "denied");
    }
    result
}

/// A refusal with a reason (`Access::deny_with(..)`) is shown as an error flash on a redirect to
/// `to`, not as an error page. Any other error stays an error.
fn refusal_to_flash(conn: &Conn, error: Error, to: &str) -> Result<Response> {
    match conn.locale().refusal_reason(&error) {
        Some(reason) => Ok(conn.flash(Flash::Error, &reason).redirect(to)),
        None => Err(error),
    }
}

/// [`refusal_to_flash`] as the end of a write [`Step`].
fn refusal_step(conn: &Conn, error: Error, to: &str) -> Result<Step> {
    refusal_to_flash(conn, error, to).map(Step::Done)
}

/// Pass `result` through; an error is audited first (a write refused before the data layer ran:
/// an edge-policy refusal, or a record the acting actor cannot update).
fn audit_refusal<R: Resource, T>(
    conn: &Conn,
    action: Action,
    id: Option<String>,
    result: Result<T>,
) -> Result<T> {
    if result.is_err() {
        audit_result::<R, _>(conn, action, id, &result);
    }
    result
}

fn actor_tag(actor: Actor) -> String {
    match actor {
        Actor::Anonymous => "anonymous".to_string(),
        Actor::User { id, .. } => format!("user:{id}"),
        _ => "other".to_string(),
    }
}

/// The audit event: one structured `tracing` event, target `onrush::admin::audit`, for a write
/// made while the admin acts as someone other than the signed-in actor.
fn audit<R: Resource>(conn: &Conn, action: Action, id: Option<&str>, outcome: &str) {
    let Some(seat) = conn.seat.as_ref().filter(|s| s.impersonating()) else {
        return;
    };
    let operation = match action {
        Action::Custom(name) => name,
        Action::Create => "create",
        Action::Update => "update",
        Action::Destroy => "destroy",
        Action::List => "list",
        Action::Show => "show",
    };
    tracing::info!(
        target: "onrush::admin::audit",
        real_actor = %actor_tag(seat.real()),
        acting_actor = %actor_tag(seat.acting()),
        resource = R::resource_schema().name,
        operation,
        id = id.unwrap_or(""),
        outcome,
        "admin write while impersonating"
    );
}

/// [`audit`] the outcome of a data-layer write.
fn audit_result<R: Resource, T>(
    conn: &Conn,
    action: Action,
    id: Option<String>,
    result: &Result<T>,
) {
    let outcome = match result {
        Ok(_) => "ok".to_string(),
        Err(Error::Validation(_)) => "invalid".to_string(),
        Err(Error::Forbidden(_) | Error::ForbiddenKey(_)) => "denied".to_string(),
        Err(e) => format!("error:{}", e.status_code()),
    };
    audit::<R>(conn, action, id.as_deref(), &outcome);
}

/// Whether a create is possible for this actor: an actor-aware resource asks the data layer's
/// pre-insert rule, any other resource is trusted (an admin mount asks the edge policy too).
async fn can_create<R: Resource>(
    conn: &Conn,
    under: Option<&ActorRepo<'_>>,
    actor: &Actor,
) -> bool {
    match under {
        Some(u) => {
            admin_check::<R>(conn, Action::Create, None).await.is_ok() && u.may_create::<R>()
        }
        None => {
            admin_check::<R>(conn, Action::Create, None).await.is_ok()
                && (!R::rush_actor_aware() || conn.repo().as_actor(*actor).may_create::<R>())
        }
    }
}

/// The actor a page's controls are decided for, resolved **once per render** (a
/// revocation-checked session read; `conn.actor()` is deliberately not memoized, so asking per
/// control would repeat it). Only resolved when a control can depend on it: an actor-aware
/// resource or an installed edge policy; otherwise `Anonymous` is a placeholder nothing reads.
async fn page_actor<R: Resource>(conn: &Conn) -> Actor {
    if R::rush_actor_aware() || conn.policy.is_some() {
        conn.actor().await
    } else {
        Actor::Anonymous
    }
}

/// Whether the actor may take `action` on `record`: an admin mount's edge-policy rule first,
/// then the data layer's own rule. A flat resource that is not actor-aware is trusted. A failure to decide is `true`: hiding is cosmetic and
/// the route decides again, so an error must not hide a control the actor may use.
async fn may<R: Resource>(
    conn: &Conn,
    under: Option<&ActorRepo<'_>>,
    actor: &Actor,
    record: &R,
    action: Action,
) -> bool {
    // An admin mount asks the edge policy first, as the route does (a derived mount passes).
    let id = record.rush_key().map(Into::into);
    if admin_check::<R>(conn, action, id).await.is_err() {
        return false;
    }
    if !R::rush_actor_aware() && under.is_none() {
        return true;
    }
    let decided = match under {
        Some(u) => u.may(action, record).await,
        None => conn.repo().as_actor(*actor).may(action, record).await,
    };
    match decided {
        Ok(allowed) => allowed,
        Err(e) => {
            tracing::warn!(error = %e, "derived page: could not pre-check {action:?}; showing the control");
            true
        }
    }
}

/// Whether the actor may run typed action `name` on `record`: an installed edge
/// [`Policy`](crate::authz::Policy) first, asked `Custom(name)` as the action route asks it,
/// then the data layer ([`may`]).
async fn may_run<R: Resource>(
    conn: &Conn,
    under: Option<&ActorRepo<'_>>,
    actor: &Actor,
    record: &R,
    name: &'static str,
) -> bool {
    if let (Some(policy), Some(id)) = (&conn.policy, record.rush_key()) {
        let ctx = policy_ctx(conn, *actor);
        let asked = policy
            .authorize(
                &ctx,
                crate::authz::ResourceRef::of::<R>(),
                Action::Custom(name),
                Some(id.into()),
            )
            .await;
        if asked.is_err() {
            return false;
        }
    }
    may(conn, under, actor, record, Action::Custom(name)).await
}

#[derive(Serialize)]
struct IndexCtx {
    title: String,
    resource: ResourceInfo,
    records: Vec<Value>,
    columns: Vec<Column>,
    table: SafeHtml,
    new_url: String,
    /// The `?format=csv` download of the same list (see [`crate::csv`]).
    csv_url: String,
    can: Can,
    collection_actions: Vec<ActionView>,
    bulk_table: SafeHtml,
    bulk_actions: Vec<BulkView>,
    errors: Vec<String>,
    page: PageInfo,
    /// Opens the live region (`live;` mounts only; empty otherwise): see [`live`].
    live_open: SafeHtml,
    /// Closes it and carries the client script (empty unless `live;`).
    live_close: SafeHtml,
    /// The admin chrome (`onrush-admin` mounts only): the actor banner and picker.
    #[serde(skip_serializing_if = "Option::is_none")]
    admin: Option<Value>,
    /// The built-in words of the page, in the locale of the request (see [`crate::copy`]).
    rush_ui: BTreeMap<String, String>,
}

/// One bulk button of the index page (`#[action(many)]`).
#[derive(Serialize)]
struct BulkView {
    name: &'static str,
    label: String,
    /// `{label} selected`, in the locale of the request.
    button: String,
    description: Option<&'static str>,
    url: String,
    allowed: bool,
}

#[derive(Serialize)]
struct ActionView {
    name: &'static str,
    label: String,
    description: Option<&'static str>,
    url: String,
    form: SafeHtml,
    allowed: bool,
}

#[derive(Serialize)]
struct ShowCtx {
    title: String,
    resource: ResourceInfo,
    record: Value,
    fields: Vec<FieldView>,
    details: SafeHtml,
    actions: Vec<ActionView>,
    edit_url: String,
    index_url: String,
    delete_form: SafeHtml,
    can: Can,
    errors: Vec<String>,
    /// Opens the live region (`live;` mounts only; empty otherwise): see [`live`].
    live_open: SafeHtml,
    /// Closes it and carries the client script (empty unless `live;`).
    live_close: SafeHtml,
    /// The admin chrome (`onrush-admin` mounts only): the actor banner and picker.
    #[serde(skip_serializing_if = "Option::is_none")]
    admin: Option<Value>,
    /// Links to the nested admin pages of this record (admin mounts with children only).
    children: Vec<ChildLink>,
    /// The built-in words of the page, in the locale of the request (see [`crate::copy`]).
    rush_ui: BTreeMap<String, String>,
    /// The audit trail of this record, newest first (admin mounts of an `#[rush(audited)]`
    /// resource only; empty otherwise). ADR 0033.
    history: Vec<HistoryView>,
}

/// One audit row on the admin show page.
#[derive(Serialize)]
struct HistoryView {
    /// Unix seconds.
    at: i64,
    /// `at` as date and time in the app zone, in the locale of the page (with `i18n-icu`).
    when: String,
    operation: String,
    actor: String,
    /// The real operator, when the admin acted as another user.
    impersonator: Option<String>,
    changes: Vec<HistoryChange>,
}

#[derive(Serialize)]
struct HistoryChange {
    field: String,
    /// `None` when the write has no before value (a create, a bulk write) or the field is redacted.
    before: Option<String>,
    after: Option<String>,
    /// A `private` or attachment field: it changed, and its values are not stored.
    redacted: bool,
}

/// A stored JSON value as the text an admin reads.
fn history_text(value: &Value) -> String {
    match value {
        Value::Null => "(empty)".to_string(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// How [`history_of`] prints the trail of one page.
struct HistoryScope<'a> {
    /// The most entries.
    rows: usize,
    /// A derived page: the columns that its show page prints, and how it prints their values.
    /// A change to any other column is left out, unless the column is only redacted (a
    /// `private` column prints "changed", never a value). `None` is the admin page: every
    /// change.
    shown: Option<(&'a [Column], &'a Refs)>,
}

/// The audit trail of record `id`, newest first. Empty for a resource that is not audited, and
/// for `rows == 0`. A derived page names the users by their `#[rush(label)]` when the app named
/// its user model ([`RepoBuilder::actor_model`](onrush_orm::RepoBuilder::actor_model)).
async fn history_of<R: Resource>(
    conn: &Conn,
    id: R::Id,
    scope: HistoryScope<'_>,
) -> Result<Vec<HistoryView>> {
    if !R::RUSH_AUDITED || scope.rows == 0 {
        return Ok(Vec::new());
    }
    // The trail shows a column that the viewer may not read without its values (ADR 0042).
    let viewer = viewer_of::<R>(conn).await;
    let entries = conn
        .repo()
        .audit_entries()
        .resource::<R>()
        .readable_by(viewer)
        .row(id)
        .newest_first()
        .limit(scope.rows as u64)
        .all()
        .await?;
    let schema = R::resource_schema();
    let labels = match scope.shown {
        Some(_) => {
            let mut ids: Vec<String> = Vec::new();
            for entry in &entries {
                let users = entry.actor.user_id().map(str::to_string).into_iter();
                for id in users.chain(entry.impersonator.clone()) {
                    if !ids.contains(&id) {
                        ids.push(id);
                    }
                }
            }
            references::actor_labels(conn, &ids).await?
        }
        None => None,
    };
    let who = |id: &str| match &labels {
        Some(found) => match found.get(id) {
            Some(label) => label.clone(),
            None => conn.t_builtin("hidden"),
        },
        None => conn.t_builtin_with("history_user", &[("id", id)]),
    };
    // The keys of a labelled foreign key print as the page prints them: the label of a row
    // that the viewer reads, `(hidden)` for any other row, never its key.
    let trail_refs = match scope.shown {
        Some(_) => {
            let rows: Vec<Value> = entries
                .iter()
                .flat_map(|entry| &entry.changes)
                .filter(|change| !change.redacted)
                .flat_map(|change| {
                    [&change.before, &change.after]
                        .into_iter()
                        .flatten()
                        .map(|v| serde_json::json!({ change.field.as_str(): v }))
                })
                .collect();
            Some(references::load::<R>(conn, &rows, None).await?)
        }
        None => None,
    };
    // The same text as the other date-time columns: the zone of the app and, with `i18n-icu`,
    // the locale of the page.
    let zone = conn.time_zone();
    let locale = conn.locale();
    let tag = Some(locale)
        .filter(|l| onrush_view::localize::ENABLED && l.is_resolved())
        .map(crate::error::ErrorLocale::tag);
    Ok(entries
        .into_iter()
        .map(|entry| HistoryView {
            at: entry.at,
            when: onrush_view::localize::date_time(&zone, entry.at, tag),
            operation: entry.operation,
            actor: match &entry.actor {
                onrush_orm::audit::AuditActor::User(id) => who(id),
                onrush_orm::audit::AuditActor::System => conn.t_builtin("history_system"),
                _ => conn.t_builtin("history_anonymous"),
            },
            impersonator: entry.impersonator.as_deref().map(who),
            changes: entry
                .changes
                .into_iter()
                .filter_map(|change| {
                    let Some((columns, refs)) = scope.shown else {
                        return Some(HistoryChange {
                            before: change.before.as_ref().map(history_text),
                            after: change.after.as_ref().map(history_text),
                            field: change.field,
                            redacted: change.redacted,
                        });
                    };
                    let column = columns.iter().find(|c| c.name == change.field);
                    // Only the columns of the page. A redacted column is not one of them (it is
                    // `private`, or a read rule hides it), and still shows that it changed,
                    // unless `hide(show)` or a read rule keeps it from the viewer.
                    if column.is_none()
                        && !(change.redacted
                            && !schema.is_hidden_in(&change.field, DisplayPage::Show)
                            && schema.can_read(&change.field, &viewer))
                    {
                        return None;
                    }
                    let text = |v: &Value| match (v, trail_refs.as_ref()) {
                        (Value::Null, _) => history_text(v),
                        (_, Some(trail)) => match trail.shown(&change.field, v) {
                            Shown::Label(found) => found.label.clone(),
                            Shown::Hidden => conn.t_builtin("hidden"),
                            Shown::Plain => {
                                display_refs(column.and_then(|c| c.field_type), v, refs)
                            }
                        },
                        (_, None) => display_refs(column.and_then(|c| c.field_type), v, refs),
                    };
                    Some(HistoryChange {
                        field: column
                            .map_or_else(|| refs.label(schema, &change.field), |c| c.label.clone()),
                        before: change.before.as_ref().map(text),
                        after: change.after.as_ref().map(text),
                        redacted: change.redacted,
                    })
                })
                .collect(),
        })
        .collect())
}

/// One derived nested child, as its parent's show page sees it.
struct NestedChild {
    /// The parent model's name.
    parent: &'static str,
    /// The parent's mount base.
    parent_base: &'static str,
    /// The child's own segment (`/lines`).
    base: &'static str,
    /// [`ResourcePages::INLINE_ROWS`] of the child's pages.
    rows: usize,
    /// Reads the child's table (typed over the child, so the parent page can call it).
    inline: InlineFn,
    /// Names the child (its plural is the label of its link).
    names: NamesFn,
}

/// What an inline child table needs to know about the page it sits on.
struct InlineReq<'a> {
    /// The parent's member URL (`/orders/7`).
    member: &'a str,
    /// The parent's id as the route spells it.
    parent_id: &'a str,
    /// The child's own segment (`/lines`).
    segment: &'static str,
    /// The most rows to read.
    rows: usize,
}

/// The inline table of one child: what [`inline_table`] reads.
struct InlineTable {
    records: Vec<Value>,
    table: SafeHtml,
    total: u64,
    can_create: bool,
    singular: String,
    plural: String,
}

type InlineFuture<'a> =
    std::pin::Pin<Box<dyn Future<Output = Result<Option<InlineTable>>> + Send + 'a>>;
type InlineFn = for<'a> fn(&'a Conn, &'a InlineReq<'a>) -> InlineFuture<'a>;
/// The singular and plural name of a child, from its segment (see [`names_of`]).
type NamesFn = fn(&Conn, &str) -> (String, String);

fn names_fn<C: Resource>(conn: &Conn, segment: &str) -> (String, String) {
    names_of::<C>(conn, segment, true)
}

/// The derived nested children, by parent. A nested mount adds its entry when it is mounted;
/// the parent's show page reads the entries of its own mount (ADR 0011). A mount that is built
/// twice has one entry.
static NESTED: std::sync::Mutex<Vec<NestedChild>> = std::sync::Mutex::new(Vec::new());

fn register_nested(
    parent: &'static str,
    parent_base: &'static str,
    base: &'static str,
    rows: usize,
    inline: InlineFn,
    names: NamesFn,
) {
    let mut list = NESTED.lock().unwrap_or_else(|e| e.into_inner());
    if !list
        .iter()
        .any(|c| (c.parent, c.parent_base, c.base) == (parent, parent_base, base))
    {
        list.push(NestedChild {
            parent,
            parent_base,
            base,
            rows,
            inline,
            names,
        });
    }
}

fn inline_fn<'a, C: Resource + Serialize>(
    conn: &'a Conn,
    req: &'a InlineReq<'a>,
) -> InlineFuture<'a> {
    Box::pin(inline_table::<C>(conn, req))
}

/// The table of the children of one parent row, for the parent's show page: the first
/// `req.rows` rows that the viewer reads, through the same scope, order and columns as the
/// child's own index. `None` when the viewer has no such list: the child has no `list` on the
/// HTML edge, the parent is not readable under the viewer's scope, or the viewer may not list
/// the child (an owned child with no read policy, or `sign_in_required`, for an anonymous viewer).
async fn inline_table<C: Resource + Serialize>(
    conn: &Conn,
    req: &InlineReq<'_>,
) -> Result<Option<InlineTable>> {
    if !C::resource_schema().exposes("list", onrush_orm::Edges::HTML) {
        return Ok(None);
    }
    // A viewer that may not list the children (a hidden parent, a refused or anonymous actor on
    // an owned child: `401`) gets the link only. The parent page itself stays readable.
    let refused = |e: &Error| {
        matches!(
            e,
            Error::NotFound(_)
                | Error::Forbidden(_)
                | Error::ForbiddenKey(_)
                | Error::Unauthorized(_)
        )
    };
    let under = match conn
        .as_actor()
        .await
        .under_parent_of::<C>(req.parent_id)
        .await
    {
        Ok(under) => under,
        Err(e) if refused(&e) => return Ok(None),
        Err(other) => return Err(other),
    };
    let page = match rows_of::<C>(conn, Some(&under), 1, req.rows).await {
        Ok(page) => page,
        Err(e) if refused(&e) => return Ok(None),
        Err(other) => return Err(other),
    };
    let viewer = viewer_of::<C>(conn).await;
    let records: Vec<Value> = page
        .items
        .iter()
        .map(|r| public_value(r, &viewer))
        .collect();
    let refs = references::load::<C>(conn, &records, None).await?;
    let base = format!("{}{}", req.member, req.segment);
    let table = if records.is_empty() {
        SafeHtml::from_trusted(String::new())
    } else {
        // Every row has the same parent: its key column says nothing here.
        let parent = C::RUSH_PARENT.map(|link| link.field);
        let skip: Vec<&str> = parent.into_iter().collect();
        table_html_with::<C>(&base, &records, false, &skip, &refs)
    };
    let actor = page_actor::<C>(conn).await;
    let (singular, plural) = names_of::<C>(conn, req.segment, true);
    Ok(Some(InlineTable {
        records,
        table,
        total: page.total,
        can_create: can_create::<C>(conn, Some(&under), &actor).await,
        singular,
        plural,
    }))
}

/// The links of a show page to the nested index of each child: the admin's children, or the
/// derived children mounted under this resource. A derived child that the viewer can list also
/// carries its table (`inline`).
async fn child_links<R: Resource>(
    conn: &Conn,
    mount: &Mount,
    member: &str,
    parent_id: &str,
) -> Result<Vec<ChildLink>> {
    let plain = |segment: &str| ChildLink {
        label: humanize(segment.trim_start_matches('/')),
        url: format!("{member}{segment}"),
        inline: false,
        table: SafeHtml::from_trusted(String::new()),
        records: Vec::new(),
        total: 0,
        more: false,
        can_create: false,
        new_url: String::new(),
        new_label: String::new(),
        view_all: String::new(),
        empty: String::new(),
    };
    if mount.admin {
        return Ok(mount.admin_children.iter().map(|s| plain(s)).collect());
    }
    let name = R::resource_schema().name;
    let found: Vec<(&'static str, usize, InlineFn, NamesFn)> = NESTED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|c| c.parent == name && c.parent_base == mount.base)
        .map(|c| (c.base, c.rows, c.inline, c.names))
        .collect();
    let mut links = Vec::new();
    for (segment, rows, inline, names) in found {
        let mut link = plain(segment);
        // The plural name of the child, as its own index names it, with a table or without.
        link.label = names(conn, segment).1;
        if rows > 0 {
            let req = InlineReq {
                member,
                parent_id,
                segment,
                rows,
            };
            if let Some(t) = inline(conn, &req).await? {
                let count = t.total.to_string();
                link.inline = true;
                link.more = t.total > t.records.len() as u64;
                link.view_all = conn.t_builtin_with("view_all", &[("count", &count)]);
                link.empty = conn
                    .t_builtin_with("no_records_yet", &[("resource", &t.plural.to_lowercase())]);
                link.new_label = conn
                    .t_builtin_with("new_resource", &[("resource", &t.singular.to_lowercase())]);
                link.new_url = format!("{member}{segment}/new");
                link.can_create = t.can_create;
                link.label = t.plural;
                link.table = t.table;
                link.records = t.records;
                link.total = t.total;
            }
        }
        links.push(link);
    }
    Ok(links)
}

/// A link from a show page to the nested index of one child resource. A derived child that the
/// viewer can list is `inline`: its first rows are in `table` (and `records`, serialized as the
/// child's own index gives them), `total` counts all of them.
#[derive(Serialize)]
struct ChildLink {
    label: String,
    url: String,
    /// The child's table is on the page: print it. A link only otherwise.
    inline: bool,
    /// The rows as a table, empty when there is none.
    table: SafeHtml,
    /// The rows the table shows, as the child's index serializes them.
    records: Vec<Value>,
    /// All the rows that the viewer can read, not only the ones shown.
    total: u64,
    /// More rows than the table shows: link to `url`.
    more: bool,
    /// The viewer may create a child: show `new_url`.
    can_create: bool,
    new_url: String,
    /// `New order line`, in the locale of the request.
    new_label: String,
    /// `View all 12`, in the locale of the request.
    view_all: String,
    /// `No order lines yet.`, in the locale of the request.
    empty: String,
}

#[derive(Serialize)]
struct FormCtx {
    title: String,
    resource: ResourceInfo,
    record: Option<Value>,
    form: SafeHtml,
    index_url: String,
    is_new: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    admin: Option<Value>,
    /// The built-in words of the page, in the locale of the request (see [`crate::copy`]).
    rush_ui: BTreeMap<String, String>,
}

/// The highest `?page=` the index reads; a larger one is treated as this, then redirected to
/// the last page.
const MAX_PAGE: usize = 1 << 32;

/// `GET /base`: one page (`?page=N`, 25 per page; a page past the last one redirects to the
/// last one) of the records the actor can read, newest
/// first when the resource has a `#[rush(created_at)]` column, by key otherwise (`?sort=field` or
/// `?sort=-field` orders by a column, like the JSON list), rendered as a
/// table with previous/next links.
pub async fn index<R: Resource + Serialize>(conn: Conn) -> Result<Response> {
    let failure = conn.failure.as_ref().filter(|f| f.page == PageKind::Index);
    // The re-render of a refused collection action or bulk run is the gated request's own page:
    // its gate ran in the step.
    if failure.is_none() {
        admin_gate::<R>(&conn, Action::List, None).await?;
    }
    if failure.is_none() && crate::csv::wants_csv(&axum::http::HeaderMap::new(), conn.input())? {
        return index_csv::<R>(&conn).await;
    }
    let info = ResourceInfo::of::<R>(&conn)?;
    // Clamped so the offset always fits the database range (a huge `?page=` is not a 400);
    // a page past the last one redirects to the last one below.
    let number = match failure {
        Some(_) => 1,
        None => conn.input_or("page", 1usize).clamp(1, MAX_PAGE),
    };
    let under = nested::<R>(&conn).await?;
    let failed = failure.and_then(|f| {
        f.action
            .filter(|_| f.messages.is_empty())
            .map(|n| (n, &f.errors))
    });
    let refused = failure.map(|f| f.messages.clone()).unwrap_or_default();
    let status = failure.map_or(StatusCode::OK, |f| f.status);
    index_page::<R>(
        &conn,
        &info,
        under.as_ref(),
        number,
        failed,
        refused,
        status,
    )
    .await
}

/// The index as a CSV download (`?format=csv`): the rows the page would list, through the same
/// read scope, in the same order (newest first with a `created_at` column), with the
/// `filter[..]` and `sort` parameters of the JSON list. See [`crate::csv`].
async fn index_csv<R: Resource + Serialize>(conn: &Conn) -> Result<Response> {
    let under = nested::<R>(conn).await?;
    let actor = conn.actor().await;
    let scope = if under.is_some() {
        let param = mount_of(conn)?.parent.as_ref().map(|p| p.param);
        let raw: String = conn.route_param(param.unwrap_or("id"))?;
        onrush_orm::ExportScope::UnderParent { actor, parent: raw }
    } else if R::rush_actor_aware() {
        onrush_orm::ExportScope::Actor(actor)
    } else {
        // A trusted read: refused when `R` eagerly loads actor-aware rows (the page is too).
        let _ = conn.scoped_query::<R>("crud::index").await?;
        onrush_orm::ExportScope::Trusted
    };
    let mut list = onrush_orm::ListQuery::parse_as::<R>(conn.input(), &actor, PER_PAGE, PER_PAGE)?;
    if list.order.is_none()
        && let Some(created) = R::created_at_field()
    {
        list.order = Some((created, onrush_orm::SortDir::Desc));
    }
    let titles = crate::csv::titles_requested(conn.input())?;
    let viewer = crate::csv::ExportViewer {
        actor,
        impersonator: conn
            .seat
            .as_ref()
            .filter(|s| s.impersonating())
            .map(|s| s.real()),
        session: conn.session(),
        policy: conn.policy.as_ref(),
        zone: conn.time_zone(),
        locale: Some(conn.locale_arc().clone()),
    };
    crate::csv::respond::<R>(conn.repo().clone(), scope, list, titles, &viewer).await
}

/// The rows of index page `number`, through the actor's read scope: what the index page renders
/// and what the `live;` stream re-reads, one query so the two cannot disagree. `?sort=` orders
/// them (see [`index_sort`]).
async fn index_rows<R: Resource>(
    conn: &Conn,
    under: Option<&ActorRepo<'_>>,
    number: usize,
) -> Result<onrush_orm::Page<R>> {
    let sort = index_sort::<R>(conn).await?;
    rows_ordered::<R>(conn, under, number, per_page(conn), sort).await
}

/// The `?sort=field` or `?sort=-field` of the index page. It uses the parser and the allow-list of
/// the JSON list: only a queryable column that the viewer may read (`#[rush(read_if = ..)]`)
/// sorts, and any other name is the same 400. A blank value means no sort.
///
/// Only a `GET` (the page, the live stream) reads it. The re-render of a refused collection
/// action or bulk run is a `POST`: its form body is the input of the action, and a field of the
/// action named `sort` must not order the page (or turn the 422 into a 400).
async fn index_sort<R: Resource>(
    conn: &Conn,
) -> Result<Option<(&'static str, onrush_orm::SortDir)>> {
    if conn.submitted {
        return Ok(None);
    }
    let Some(raw) = conn.input().get("sort").filter(|s| !s.trim().is_empty()) else {
        return Ok(None);
    };
    let only_sort = BTreeMap::from([("sort".to_string(), raw.trim().to_string())]);
    // The viewer of the read rules: the acting actor on an admin mount, and no session read
    // when the resource has no `read_if` column.
    let viewer = viewer_of::<R>(conn).await;
    Ok(onrush_orm::ListQuery::parse_as::<R>(&only_sort, &viewer, PER_PAGE, PER_PAGE)?.order)
}

/// [`index_rows`] with a page size and no `?sort=`: the inline table of a parent's show page reads
/// the first rows of the same list.
async fn rows_of<R: Resource>(
    conn: &Conn,
    under: Option<&ActorRepo<'_>>,
    number: usize,
    size: usize,
) -> Result<onrush_orm::Page<R>> {
    rows_ordered::<R>(conn, under, number, size, None).await
}

async fn rows_ordered<R: Resource>(
    conn: &Conn,
    under: Option<&ActorRepo<'_>>,
    number: usize,
    size: usize,
    sort: Option<(&'static str, onrush_orm::SortDir)>,
) -> Result<onrush_orm::Page<R>> {
    let mut query = match under {
        Some(u) => u.query::<R>()?,
        None => conn.scoped_query::<R>("crud::index").await?,
    };
    if let Some((field, dir)) = sort {
        query = query.order_by_dyn(field, dir);
    } else if let Some(created) = R::created_at_field() {
        query = query.order_by_dyn(created, onrush_orm::SortDir::Desc);
    }
    query = query.order_by_dyn(
        R::primary_key_fields().first().copied().unwrap_or("id"),
        onrush_orm::SortDir::Asc,
    );
    query.paginate(number, size).await
}

/// Records per index page: [`PER_PAGE`], except on an admin mount, which also reads
/// `?per_page=` (1 to 200).
fn per_page(conn: &Conn) -> usize {
    if conn.mount.as_ref().is_some_and(|m| m.admin) {
        conn.input_or("per_page", PER_PAGE).clamp(1, 200)
    } else {
        PER_PAGE
    }
}

/// The index page, optionally re-rendered for a refused action: `failed` is a collection
/// action's name and its errors (shown under that action's form), `refused` the messages of a
/// refused bulk run (shown at the top, with the bulk run's status).
async fn index_page<R: Resource + Serialize>(
    conn: &Conn,
    info: &ResourceInfo,
    under: Option<&ActorRepo<'_>>,
    number: usize,
    failed: Option<(&str, &ValidationErrors)>,
    refused: Vec<String>,
    status: StatusCode,
) -> Result<Response> {
    // An action's refusal re-renders this page too: an admin mount asks the policy for `List`
    // here, so the rows never show to an actor the policy does not grant them.
    admin_check::<R>(conn, Action::List, None).await?;
    let page = index_rows::<R>(conn, under, number).await?;
    let keep_per_page =
        conn.mount.as_ref().is_some_and(|m| m.admin) && conn.input().get("per_page").is_some();
    // The links keep the order that the viewer chose. `index_rows` has validated the name.
    let sort_param = index_sort::<R>(conn).await?.map(|(field, dir)| match dir {
        onrush_orm::SortDir::Desc => format!("-{field}"),
        _ => field.to_string(),
    });
    let page_url = |n: usize| {
        let mut url = format!("{}?page={n}", info.base_path);
        if keep_per_page {
            url.push_str(&format!("&per_page={}", per_page(conn)));
        }
        if let Some(sort) = &sort_param {
            url.push_str(&format!("&sort={sort}"));
        }
        url
    };
    if failed.is_none() && refused.is_empty() && page.items.is_empty() && page.page > 1 {
        return Ok(conn.redirect(&page_url(page.total_pages().max(1))));
    }
    let viewer = viewer_of::<R>(conn).await;
    let records: Vec<Value> = page
        .items
        .iter()
        .map(|r| public_value(r, &viewer))
        .collect();
    let refs = references::load::<R>(conn, &records, None).await?;
    let mut errors = match failed {
        Some((_, e)) => base_messages(e),
        None => Vec::new(),
    };
    errors.extend(refused);
    let bulk_actions = bulk_views::<R>(conn, info, &page.items).await;
    let (live_open, live_close) = match conn.mount.as_ref().filter(|m| m.live) {
        Some(_) => live::region(
            conn,
            &format!(
                "{}/live?page={}{}",
                info.base_path,
                page.page,
                sort_param
                    .as_ref()
                    .map(|s| format!("&sort={s}"))
                    .unwrap_or_default()
            ),
            live::index_digest(&records, page.total, page.page),
            None,
        ),
        None => Default::default(),
    };
    let ctx = IndexCtx {
        title: info.plural.clone(),
        table: table_html::<R>(&info.base_path, &records, &refs),
        bulk_table: if bulk_actions.is_empty() {
            SafeHtml::from_trusted(String::new())
        } else {
            table_html_with::<R>(&info.base_path, &records, true, &[], &refs)
        },
        bulk_actions,
        columns: columns_of::<R>(DisplayPage::Index, records.first(), &refs),
        new_url: format!("{}/new", info.base_path),
        csv_url: match &sort_param {
            Some(sort) => format!("{}?format=csv&sort={sort}", info.base_path),
            None => format!("{}?format=csv", info.base_path),
        },
        can: Can {
            // Only `can.create` is decided here, and no edge policy takes part in it: a trusted
            // resource needs no actor (`page_actor` would resolve one when a policy is installed).
            // `can_create` applies `#[rush(operations(..))]`; the short cut checks it itself.
            create: !R::rush_actor_aware()
                && under.is_none()
                && !conn.mount.as_ref().is_some_and(|m| m.admin)
                && R::resource_schema().exposes("create", onrush_orm::Edges::HTML)
                || can_create::<R>(conn, under, &conn.actor().await).await,
            edit: R::resource_schema().exposes("update", onrush_orm::Edges::HTML),
            destroy: R::resource_schema().exposes("destroy", onrush_orm::Edges::HTML),
        },
        collection_actions: collection_views::<R>(conn, under, info, failed).await?,
        errors,
        page: PageInfo {
            number: page.page,
            per_page: page.per_page,
            total: page.total,
            total_pages: page.total_pages(),
            has_prev: page.has_prev(),
            has_next: page.has_next(),
            prev_url: page.has_prev().then(|| page_url(page.page - 1)),
            next_url: page.has_next().then(|| page_url(page.page + 1)),
        },
        live_open,
        live_close,
        admin: conn.seat.as_ref().map(|s| s.chrome()),
        rush_ui: index_ui(conn, info, &page),
        records,
        resource: info.clone(),
    };
    render_page(
        conn,
        status,
        &template_for(conn, info, "index"),
        ctx,
        PageCtx {
            kind: PageKind::Index,
            record: None,
        },
    )
    .await
}

/// The built-in words of the show page.
fn show_ui(conn: &Conn, info: &ResourceInfo) -> BTreeMap<String, String> {
    let mut ui = conn.ui(&[
        "edit",
        "history",
        "history_by",
        "history_changed_unrecorded",
        "history_changes",
        "history_what",
        "history_when",
        "history_who",
        "related",
    ]);
    ui.insert(
        "back_to_index".into(),
        conn.t_builtin_with(
            "back_to_index",
            &[("resource", &info.plural.to_lowercase())],
        ),
    );
    admin_ui(conn, &mut ui, info);
    ui
}

/// The built-in words of the index page.
fn index_ui<T>(
    conn: &Conn,
    info: &ResourceInfo,
    page: &onrush_orm::Page<T>,
) -> BTreeMap<String, String> {
    let mut ui = conn.ui(&["download_csv", "next", "pagination", "previous"]);
    ui.insert(
        "new_resource".into(),
        conn.t_builtin_with("new_resource", &[("resource", &info.lower())]),
    );
    ui.insert(
        "no_records_yet".into(),
        conn.t_builtin_with(
            "no_records_yet",
            &[("resource", &info.plural.to_lowercase())],
        ),
    );
    ui.insert(
        "page_of".into(),
        conn.t_builtin_with(
            "page_of",
            &[
                ("number", &page.page.to_string()),
                ("total", &page.total_pages().to_string()),
            ],
        ),
    );
    admin_ui(conn, &mut ui, info);
    ui
}

/// The words of the admin chrome, on an admin mount.
fn admin_ui(conn: &Conn, ui: &mut BTreeMap<String, String>, info: &ResourceInfo) {
    if conn.seat.is_some() {
        ui.extend(conn.ui(crate::copy::ADMIN_KEYS));
        ui.insert(
            "back_to_index".into(),
            conn.t_builtin_with(
                "back_to_index",
                &[("resource", &info.plural.to_lowercase())],
            ),
        );
    }
}

/// The label of the button of the action `name` (`resource_<name>_action_<action>` renames it).
fn action_label(conn: &Conn, info: &ResourceInfo, name: &str) -> String {
    conn.locale().t(
        &crate::copy::resource_key(info.name, &format!("action_{name}")),
        &humanize(name),
    )
}

/// The index page's bulk buttons: one per listed `#[action(many)]` action, with `allowed` decided
/// as cosmetically as the rest of the page. An installed edge [`Policy`](crate::authz::Policy)
/// is asked `Custom(name)` for the rows on this page until one allows it (no row is no button:
/// nothing to select); the data layer is not consulted, because deciding each of 25 rows
/// would cost a pre-check per row per view. The route decides again, per id.
async fn bulk_views<R: Resource>(conn: &Conn, info: &ResourceInfo, rows: &[R]) -> Vec<BulkView> {
    let Some(mount) = conn.mount.as_ref() else {
        return Vec::new();
    };
    if mount.many.is_empty() || rows.is_empty() {
        return Vec::new();
    }
    let schema = R::resource_schema();
    let actor = page_actor::<R>(conn).await;
    let mut views = Vec::new();
    for &name in mount.many.iter() {
        let Some(spec) = schema
            .actions
            .iter()
            .find(|s| s.name == name && s.typed && s.member && s.many)
        else {
            continue;
        };
        let mut allowed = admin_check::<R>(conn, Action::Custom(name), None)
            .await
            .is_ok();
        if let (true, Some(policy)) = (allowed, &conn.policy) {
            allowed = false;
            let ctx = policy_ctx(conn, actor);
            for id in rows.iter().filter_map(|r| r.rush_key()) {
                if policy
                    .authorize(
                        &ctx,
                        crate::authz::ResourceRef::of::<R>(),
                        Action::Custom(name),
                        Some(id.into()),
                    )
                    .await
                    .is_ok()
                {
                    allowed = true;
                    break;
                }
            }
        }
        let label = action_label(conn, info, name);
        views.push(BulkView {
            name,
            button: conn.t_builtin_with("bulk_selected", &[("action", &label)]),
            label,
            description: spec.description,
            url: format!("{}/{}", info.base_path, encode_segment(name)),
            allowed,
        });
    }
    views
}

/// The form-wide (`_base`) messages of an invalid action.
fn base_messages(errors: &ValidationErrors) -> Vec<String> {
    errors
        .iter()
        .filter(|(field, _)| field.as_str() == ValidationErrors::BASE)
        .flat_map(|(_, messages)| messages.iter().cloned())
        .collect()
}

/// One [`ActionView`] per collection action the mount lists, for the index page: a CSRF'd form
/// with an input per declared argument (kept from the submission when `failed` names it) and
/// `allowed` by the same two steps the member actions use, with no record: an installed edge
/// [`Policy`](crate::authz::Policy) asked `Custom(name)` with `id: None`, then the data layer's
/// [`ActorRepo::may_run_collection`] (a resource that is not actor-aware is trusted).
async fn collection_views<R: Resource>(
    conn: &Conn,
    under: Option<&ActorRepo<'_>>,
    info: &ResourceInfo,
    failed: Option<(&str, &ValidationErrors)>,
) -> Result<Vec<ActionView>> {
    let Some(mount) = conn.mount.as_ref() else {
        return Ok(Vec::new());
    };
    if mount.collection.is_empty() {
        return Ok(Vec::new());
    }
    let schema = R::resource_schema();
    let viewer = viewer_of::<R>(conn).await;
    let actor = page_actor::<R>(conn).await;
    let mut views = Vec::new();
    for c in mount.collection.iter() {
        let Some(spec) = schema
            .actions
            .iter()
            .find(|s| s.name == c.name && s.typed && !s.member)
        else {
            continue;
        };
        let url = format!("{}/{}", info.base_path, encode_segment(c.name));
        let mut form = conn.form(&url);
        let none = BTreeMap::new();
        let submitted = match failed {
            Some((n, _)) if n == c.name => conn.params(),
            _ => &none,
        };
        let choices = crate::choices::for_action(conn, schema, spec).await?;
        let comma = onrush_view::localize::uses_decimal_comma(conn.locale().tag());
        for input in schema.action_inputs(spec) {
            let arg = input.field;
            // A column argument that the viewer may not read is not read from the viewer
            // either (`#[rush(read_if = ..)]`): no input.
            if input.source == InputSource::Column && !schema.can_read(arg.name, &viewer) {
                continue;
            }
            let mut field = crate::form_for::field_for_input_with(
                schema,
                &input,
                &choices,
                Some(conn.locale()),
            );
            if let Some(text) = arg.description {
                field = field.hint(text);
            }
            form =
                form.field(crate::form_for::decimal_field(field, arg, comma).value_from(submitted));
        }
        if let Some((n, errors)) = failed
            && n == c.name
        {
            form = form.errors(errors);
        }
        let mut allowed = admin_check::<R>(conn, Action::Custom(c.name), None)
            .await
            .is_ok();
        if let (true, Some(policy)) = (allowed, &conn.policy) {
            let ctx = policy_ctx(conn, actor);
            allowed = policy
                .authorize(
                    &ctx,
                    crate::authz::ResourceRef::of::<R>(),
                    Action::Custom(c.name),
                    None,
                )
                .await
                .is_ok();
        }
        if allowed {
            allowed = match under {
                Some(u) => (c.may)(u),
                None if R::rush_actor_aware() => (c.may)(&conn.repo().as_actor(actor)),
                None => true,
            };
        }
        let label = action_label(conn, info, c.name);
        views.push(ActionView {
            name: c.name,
            description: spec.description,
            url,
            form: form.submit(&label),
            label,
            allowed,
        });
    }
    Ok(views)
}

/// `GET /base/{id}`: the record (a hidden or missing one is a `404`), its fields, an edit link,
/// a delete button and one form per action the mount lists. After a refused action it is the
/// page that shows the action's errors again, with the action's status.
pub async fn show<R: Resource + Serialize>(conn: Conn) -> Result<Response> {
    admin_gate::<R>(&conn, Action::Show, Some(conn.id_for::<R>()?.into())).await?;
    let info = ResourceInfo::of::<R>(&conn)?;
    let under = nested::<R>(&conn).await?;
    let record: R = record_of(&conn, under.as_ref()).await?;
    show_page(&conn, under.as_ref(), &info, &record).await
}

/// The show page. When the request is the re-render of a refused action
/// ([`Conn::page_failure`]), the action's form shows the submitted input and its errors.
async fn show_page<R: Resource + Serialize>(
    conn: &Conn,
    under: Option<&ActorRepo<'_>>,
    info: &ResourceInfo,
    record: &R,
) -> Result<Response> {
    let failure = conn.failure.as_ref();
    let failed = failure.and_then(|f| f.action.map(|n| (n, &f.errors)));
    let status = failure.map_or(StatusCode::OK, |f| f.status);
    let schema = R::resource_schema();
    let viewer = viewer_of::<R>(conn).await;
    let value = public_value(record, &viewer);
    let key = R::primary_key_fields().first().copied().unwrap_or("id");
    let id = value.get(key).map(|v| display(None, v)).unwrap_or_default();
    let member = info.member_url(&id);
    let mount = conn.mount.as_ref().expect("checked by the caller");
    let actor = page_actor::<R>(conn).await;

    let mut actions = Vec::new();
    // `true` when the actor may run one of the listed actions, whatever the row state
    // (`available` only hides a button): it opens the History of an action-only workflow.
    let mut may_run_any = false;
    for name in mount.actions.iter() {
        let Some(spec) = schema.actions.iter().find(|s| s.name == *name && s.typed) else {
            continue;
        };
        let url = format!("{member}/{}", encode_segment(name));
        let mut form = conn.form(&url);
        let none = BTreeMap::new();
        let submitted = match failed {
            Some((n, _)) if n == *name => conn.params(),
            _ => &none,
        };
        let choices = crate::choices::for_action(conn, schema, spec).await?;
        let comma = onrush_view::localize::uses_decimal_comma(conn.locale().tag());
        for input in schema.action_inputs(spec) {
            let arg = input.field;
            // A column argument that the viewer may not read is not read from the viewer
            // either (`#[rush(read_if = ..)]`): no input.
            if input.source == InputSource::Column && !schema.can_read(arg.name, &viewer) {
                continue;
            }
            let mut field = crate::form_for::field_for_input_with(
                schema,
                &input,
                &choices,
                Some(conn.locale()),
            );
            if let Some(text) = arg.description {
                field = field.hint(text);
            }
            // Only a column is pre-filled from the record: an input is not a column.
            if input.source == InputSource::Column
                && let Some(v) = value.get(arg.name)
            {
                field = crate::form_for::prefill(field, arg, v, &conn.time_zone());
            }
            form =
                form.field(crate::form_for::decimal_field(field, arg, comma).value_from(submitted));
        }
        if let Some((n, errors)) = failed
            && n == *name
        {
            form = form.errors(errors);
        }
        let label = action_label(conn, info, name);
        let permitted = may_run(conn, under, &actor, record, name).await;
        may_run_any |= permitted;
        actions.push(ActionView {
            name,
            description: spec.description,
            url,
            form: form.submit(&label),
            label,
            // `#[action(available = ..)]` is a cosmetic row-state hint (ADR 0017): the engine and
            // the policies still decide every run.
            allowed: spec.available_for(record) && permitted,
        });
    }

    let errors = match failed {
        Some((_, e)) => base_messages(e),
        None => Vec::new(),
    };
    let (live_open, live_close) = match mount.live {
        true => live::region(
            conn,
            &format!("{member}/live"),
            live::record_digest(&value),
            Some(&info.base_path),
        ),
        false => Default::default(),
    };
    // Reuse the actor that the controls resolved, when they resolved one (no second session read).
    let known = (R::rush_actor_aware() || conn.policy.is_some()).then_some(actor);
    let refs = references::load::<R>(conn, std::slice::from_ref(&value), known).await?;
    let can = Can {
        create: can_create::<R>(conn, under, &actor).await,
        edit: may(conn, under, &actor, record, Action::Update).await,
        destroy: may(conn, under, &actor, record, Action::Destroy).await,
    };
    let fields = field_views::<R>(&value, &refs);
    // The History section is for a viewer who may change the row: edit it, or run one of its
    // actions (an action-only workflow has `operations(list, show)` and no edit). An admin page
    // lists it for whoever the admin gate lets in.
    let may_change = can.edit || may_run_any;
    let history = match record.rush_key() {
        Some(id) if conn.seat.is_some() => {
            history_of::<R>(
                conn,
                id,
                HistoryScope {
                    rows: 100,
                    shown: None,
                },
            )
            .await?
        }
        Some(id) if may_change => {
            let columns = columns_of::<R>(DisplayPage::Show, Some(&value), &refs);
            history_of::<R>(
                conn,
                id,
                HistoryScope {
                    rows: mount.history_rows,
                    shown: Some((&columns, &refs)),
                },
            )
            .await?
        }
        _ => Vec::new(),
    };
    let ctx = ShowCtx {
        title: info.singular.clone(),
        resource: info.clone(),
        fields,
        details: details_html::<R>(&value, &refs),
        record: value.clone(),
        actions,
        edit_url: format!("{member}/edit"),
        index_url: info.base_path.clone(),
        delete_form: conn
            .form(&member)
            .method("delete")
            .submit(conn.t_builtin("delete")),
        can,
        errors,
        live_open,
        live_close,
        admin: conn.seat.as_ref().map(|s| s.chrome()),
        children: child_links::<R>(conn, mount, &member, &id).await?,
        rush_ui: show_ui(conn, info),
        history,
    };
    render_page(
        conn,
        status,
        &template_for(conn, info, "show"),
        ctx,
        PageCtx {
            kind: PageKind::Show,
            record: Some(&value),
        },
    )
    .await
}

/// Render a derived page: the engine's context, plus whatever [`ResourcePages::extend_context`]
/// adds. An admin mount renders its own context unchanged.
async fn render_page<S: Serialize>(
    conn: &Conn,
    status: StatusCode,
    template: &str,
    ctx: S,
    page: PageCtx<'_>,
) -> Result<Response> {
    // `<html lang>` follows the locale of the request, once the app has a locale resolver
    // (without one the tag is `en`, the layout default). A `lang` of the app's own wins.
    let lang = Some(conn.locale().tag()).filter(|tag| *tag != "en");
    let Some(mount) = conn.mount.as_ref().filter(|m| !m.admin) else {
        return Ok(match lang {
            Some(tag) => {
                let mut keys = keys_of(&ctx);
                keys.entry("lang".to_string())
                    .or_insert_with(|| minijinja::Value::from(tag));
                conn.render_status(status, template, keys)
            }
            None => conn.render_status(status, template, ctx),
        });
    };
    let mut keys = keys_of(&ctx);
    let mut taken: std::collections::BTreeSet<String> = keys.keys().cloned().collect();
    // The layout's own keys (`csrf`, `flash_message`, ...) win over the page's, so an extra
    // with one of these names would be dropped without a word. Refuse it as a built-in key.
    let chrome = onrush_view::layout::layout_chrome_context(None, None, None);
    if let Ok(iter) = chrome.try_iter() {
        taken.extend(iter.filter_map(|k| k.as_str().map(str::to_string)));
    }
    taken.insert("rush_origin".to_string());
    taken.insert("rush_time_zone".to_string());
    let mut extras = Extras {
        taken,
        added: BTreeMap::new(),
    };
    (mount.extend)(conn, page, &mut extras).await?;
    if extras.added.is_empty() && lang.is_none() {
        return Ok(conn.render_status(status, template, ctx));
    }
    keys.extend(extras.added);
    if let Some(tag) = lang {
        keys.entry("lang".to_string())
            .or_insert_with(|| minijinja::Value::from(tag));
    }
    Ok(conn.render_status(status, template, keys))
}

/// The top-level keys of a page context, as template values.
fn keys_of<S: Serialize>(ctx: &S) -> BTreeMap<String, minijinja::Value> {
    let base = minijinja::Value::from_serialize(ctx);
    let mut keys = BTreeMap::new();
    if let Ok(iter) = base.try_iter() {
        for key in iter {
            if let (Some(name), Ok(value)) = (key.as_str(), base.get_item(&key)) {
                keys.insert(name.to_string(), value);
            }
        }
    }
    keys
}

async fn form_page(
    conn: &Conn,
    info: &ResourceInfo,
    record: Option<Value>,
    form: SafeHtml,
    status: StatusCode,
) -> Result<Response> {
    let is_new = record.is_none();
    let kind = if is_new {
        PageKind::New
    } else {
        PageKind::Edit
    };
    let shown = record.clone();
    let ctx = FormCtx {
        title: conn.t_builtin_with(
            if is_new {
                "new_resource"
            } else {
                "edit_resource"
            },
            &[("resource", &info.lower())],
        ),
        resource: info.clone(),
        record,
        form,
        index_url: info.base_path.clone(),
        is_new,
        admin: conn.seat.as_ref().map(|s| s.chrome()),
        rush_ui: {
            let mut ui = BTreeMap::new();
            admin_ui(conn, &mut ui, info);
            ui
        },
    };
    render_page(
        conn,
        status,
        &template_for(conn, info, "form"),
        ctx,
        PageCtx {
            kind,
            record: shown.as_ref(),
        },
    )
    .await
}

/// The status and errors of a refused write that this page shows again, for `page`.
fn failure_for(conn: &Conn, page: PageKind) -> (StatusCode, Option<&ValidationErrors>) {
    match conn.failure.as_ref().filter(|f| f.page == page) {
        Some(f) => (f.status, Some(&f.errors)),
        None => (StatusCode::OK, None),
    }
}

/// `GET /base/new`: an empty form for the resource's writable fields (query-string values
/// prefill it). After a refused `create` it is the same form with the input kept, each error by
/// its field, and a `422`.
pub async fn new<R: Resource + Serialize>(conn: Conn) -> Result<Response> {
    let (status, errors) = failure_for(&conn, PageKind::New);
    if errors.is_none() {
        admin_check::<R>(&conn, Action::Create, None).await?;
    }
    let info = ResourceInfo::of::<R>(&conn)?;
    let under = nested::<R>(&conn).await?;
    if errors.is_none() {
        // A form that no create can follow is not shown (the same refusal as the create route
        // and the index: an anonymous viewer of a `sign_in_required` resource, or of an owner
        // resource, is sent to the login page; a signed-in one gets a `403`).
        let actor = conn.actor().await;
        if !can_create::<R>(&conn, under.as_ref(), &actor).await {
            return Err(match actor {
                Actor::Anonymous => Error::unauthorized("authentication required"),
                _ => Error::forbidden("you may not create this record"),
            });
        }
    }
    let mut form = new_form::<R>(&conn, &info).await?;
    if let Some(errors) = errors {
        form = form.errors(errors);
    }
    let form = form.actions(|row| {
        row.submit(conn.t_builtin("save"))
            .link(&info.base_path, conn.t_builtin("cancel"))
    });
    form_page(&conn, &info, None, form, status).await
}

async fn new_form<R: Resource + Serialize>(
    conn: &Conn,
    info: &ResourceInfo,
) -> Result<onrush_view::form::Form> {
    let choices = conn
        .page_choices::<R>(Some(&format!("{}/new", info.base_path)), None)
        .await?;
    let viewer = viewer_of::<R>(conn).await;
    Ok(conn.form_for_derived::<R>(&info.base_path, &choices, &viewer))
}

/// `POST /base`: create from the submitted fields. Invalid input re-renders the form with a
/// `422`, the input kept and each error by its field; success flashes and redirects (`303`) to
/// the new record's page.
pub async fn create<R: Resource + Serialize>(mut conn: Conn) -> Result<Response> {
    let step = create_step::<R>(&mut conn).await?;
    settle(conn, step, new::<R>).await
}

/// `create` without the page: the gate and the write.
pub(crate) async fn create_step<R: Resource + Serialize>(conn: &mut Conn) -> Result<Step> {
    within_operator(operator_of(conn), create_step_run::<R>(conn)).await
}

pub(crate) async fn create_step_run<R: Resource + Serialize>(conn: &mut Conn) -> Result<Step> {
    admin_gate::<R>(conn, Action::Create, None).await?;
    let info = ResourceInfo::of::<R>(conn)?;
    let under = nested::<R>(conn).await?;
    // The form shows a date-time in the app zone: read it back in the same zone.
    let input =
        crate::form_for::localize::<R>(conn.input(), None, &conn.time_zone(), conn.locale().tag());
    let created = match (input, under) {
        (Err(e), _) => Err(e),
        // Nested: the handle stamps the parent key (already scope-checked), never read from the
        // form (it is outside the changeset's allowlist).
        (Ok(input), Some(u)) => u.create::<R>(&input).await,
        (Ok(input), None) if R::rush_actor_aware() => {
            conn.as_actor().await.create::<R>(&input).await
        }
        // Trusted for `R`, but the keys of the caller are checked (ADR 0015).
        (Ok(input), None) => {
            conn.repo()
                .trusted_as(conn.actor().await)
                .create::<R>(&input)
                .await
        }
    };
    audit_result::<R, _>(
        conn,
        Action::Create,
        created
            .as_ref()
            .ok()
            .and_then(|r| r.rush_key())
            .map(|k| k.to_string()),
        &created,
    );
    match created {
        Ok(record) => {
            let to = match record.rush_key() {
                Some(id) => info.member_url(id),
                None => info.base_path.clone(),
            };
            Ok(Step::Done(
                conn.flash(
                    Flash::Success,
                    &conn.t_builtin_with("flash_created", &[("title", &info.singular)]),
                )
                .redirect(&to),
            ))
        }
        Err(Error::Validation(errors)) => Ok(Step::Failed(PageFailure {
            page: PageKind::New,
            status: StatusCode::UNPROCESSABLE_ENTITY,
            action: None,
            errors: conn.locale().localize_errors(&errors),
            messages: Vec::new(),
        })),
        Err(other) => refusal_step(conn, other, &info.base_path),
    }
}

/// `GET /base/{id}/edit`: the form filled from the record. A missing or hidden record is a
/// `404`; one the actor can read but may not update is a `403`, not a form. After a refused
/// `update` it is the same form with the input kept, each error by its field, and a `422`.
pub async fn edit<R: Resource + Serialize>(conn: Conn) -> Result<Response> {
    let (status, errors) = failure_for(&conn, PageKind::Edit);
    admin_check::<R>(&conn, Action::Update, Some(conn.id_for::<R>()?.into())).await?;
    let info = ResourceInfo::of::<R>(&conn)?;
    let under = nested::<R>(&conn).await?;
    let record: R = match record_updatable_of(&conn, under.as_ref()).await {
        Ok(record) => record,
        Err(e) => return refusal_to_flash(&conn, e, &info.member_url(conn.id_for::<R>()?)),
    };
    if under.is_none()
        && errors.is_none()
        && conn.request_head().method == axum::http::Method::GET
        && conn.session().is_htmx()
    {
        for field in R::associations() {
            if let Some(q) = conn
                .input()
                .single(&format!("_rush_search_{}", field.name))?
            {
                let options = crate::choices::association_options(&conn, field, Some(q))
                    .await?
                    .ok_or_else(|| Error::forbidden("relationship unavailable"))?;
                (field.run)(
                    conn.repo(),
                    conn.actor().await,
                    conn.id_for::<R>()?,
                    onrush_orm::SelectionRequest::Read,
                )
                .await?;
                let ids = conn.input().get_all("_rush_ids");
                let select = association_select(&conn, field, options, &ids).await?;
                return Ok(axum::response::Html(select).into_response());
            }
        }
    }
    let viewer = viewer_of::<R>(&conn).await;
    let mut form = edit_form(&conn, &info, &record, &viewer).await?;
    if let Some(errors) = errors {
        form = form.errors(errors);
    }
    let form = form.actions(|row| {
        row.submit(conn.t_builtin("save"))
            .link(info.member_url(id_of(&record)), conn.t_builtin("cancel"))
    });
    let form = association_forms::<R>(&conn, &info, form).await?;
    form_page(
        &conn,
        &info,
        Some(public_value(&record, &viewer)),
        form,
        status,
    )
    .await
}

// Each picker has its own PATCH. Saving ordinary fields cannot clear a
// selection, and a failed link edit cannot partially save those fields.
async fn association_forms<R: Resource>(
    conn: &Conn,
    info: &ResourceInfo,
    form: SafeHtml,
) -> Result<SafeHtml> {
    if R::associations().is_empty() || info.parent_url.is_some() {
        return Ok(form);
    }
    let id = conn.id_for::<R>()?;
    let actor = conn.actor().await;
    let mut html = form.as_str().to_owned();
    for field in R::associations() {
        let (options, search) = match crate::choices::association_options(conn, field, None).await?
        {
            Some(options) => (options, false),
            None if !crate::choices::search_enabled() => continue,
            None => match crate::choices::association_options(conn, field, Some("")).await? {
                Some(options) => (options, true),
                None => continue,
            },
        };
        let selection =
            match (field.run)(conn.repo(), actor, id, onrush_orm::SelectionRequest::Read).await {
                Err(e) if matches!(e.status_code(), 401 | 403) => continue,
                other => other?,
            };
        let label = conn.locale().t(
            &crate::copy::resource_key(info.name, &format!("field_{}", field.name)),
            &humanize(field.name),
        );
        let keys = selection
            .ids
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        let ids = keys.iter().map(String::as_str).collect::<Vec<_>>();
        let mut select = format!(
            r#"<label for="rush-{}">{}</label>"#,
            field.name,
            escape_html(&label)
        );
        if search {
            let url = format!("{}/edit", info.member_url(id));
            let placeholder = conn.locale().t("onrush-search", "Search");
            select.push_str(
                crate::choices::search_input(
                    &url,
                    &format!("_rush_search_{}", field.name),
                    &format!("rush-{}", field.name),
                    &placeholder,
                    &label,
                )
                .as_str(),
            );
        }
        select.push_str(&association_select(conn, field, options, &ids).await?);
        let picker = conn
            .form(&info.member_url(id))
            .method("patch")
            .field(onrush_view::form::Field::hidden("_rush_relation").value(field.name))
            .field(onrush_view::form::Field::hidden("_rush_previous").value(keys.join(",")))
            .html(SafeHtml::from_trusted(select))
            .submit(format!("{} {}", conn.t_builtin("save"), label));
        html.push_str(picker.as_str());
    }
    Ok(SafeHtml::from_trusted(html))
}

// Keep the current selection even when the search matches a different page.
// Resolve submitted IDs through the same viewer, never echo a submitted label.
async fn association_select<R: Resource>(
    conn: &Conn,
    field: &onrush_orm::Association<R>,
    mut options: Vec<onrush_orm::Choice>,
    ids: &[&str],
) -> Result<String> {
    if ids.len() > onrush_orm::CHOICES_MAX {
        return Err(Error::bad_request("too many choices"));
    }
    crate::choices::retain_labels(conn, field.target, &mut options, ids).await?;
    let mut html = format!(
        r#"<select multiple id="rush-{}" name="_rush_ids">"#,
        field.name
    );
    for option in options {
        let selected = if ids.contains(&option.value.as_str()) {
            " selected"
        } else {
            ""
        };
        html.push_str(&format!(
            r#"<option value="{}"{}>{}</option>"#,
            escape_html(&option.value),
            selected,
            escape_html(&option.label)
        ));
    }
    html.push_str("</select>");
    Ok(html)
}

fn id_of<R: Resource + Serialize>(record: &R) -> String {
    let key = R::primary_key_fields().first().copied().unwrap_or("id");
    public_value(record, &Actor::System)
        .get(key)
        .map(|v| display(None, v))
        .unwrap_or_default()
}

async fn edit_form<R: Resource + Serialize>(
    conn: &Conn,
    info: &ResourceInfo,
    record: &R,
    viewer: &Actor,
) -> Result<onrush_view::form::Form> {
    let choices = conn
        .page_choices::<R>(
            Some(&format!("{}/edit", info.member_url(id_of(record)))),
            Some(record),
        )
        .await?;
    Ok(
        conn.form_for_record_derived::<R>(
            &info.member_url(id_of(record)),
            record,
            &choices,
            viewer,
        ),
    )
}

/// `PUT`/`PATCH /base/{id}` (a form sends `_method=PATCH`): update from the submitted fields,
/// a field left out keeps its value. Invalid input re-renders the edit form with a `422`;
/// success flashes and redirects (`303`) to the record's page. A hidden record is a `404`, one
/// the actor may not update a `403`.
pub async fn update<R: Resource + Serialize>(mut conn: Conn) -> Result<Response> {
    let step = update_step::<R>(&mut conn).await?;
    settle(conn, step, edit::<R>).await
}

/// `update` without the page: the gate and the write.
pub(crate) async fn update_step<R: Resource + Serialize>(conn: &mut Conn) -> Result<Step> {
    within_operator(operator_of(conn), update_step_run::<R>(conn)).await
}

pub(crate) async fn update_step_run<R: Resource + Serialize>(conn: &mut Conn) -> Result<Step> {
    let id = conn.id_for::<R>()?;
    admin_gate::<R>(conn, Action::Update, Some(id.into())).await?;
    let info = ResourceInfo::of::<R>(conn)?;
    let under = nested::<R>(conn).await?;
    let loaded = record_updatable_of::<R>(conn, under.as_ref()).await;
    if let Err(e) = &loaded
        && e.refusal_reason().is_some()
    {
        audit_result::<R, _>(conn, Action::Update, Some(id.to_string()), &loaded);
        let Err(e) = loaded else { unreachable!() };
        return refusal_step(conn, e, &info.member_url(id));
    }
    let record: R = audit_refusal::<R, _>(conn, Action::Update, Some(id.to_string()), loaded)?;
    // The edit form shows a date-time in the app zone: read it back in the same zone. An input
    // that still shows the stored instant keeps it (the repeated hour of a clock change).
    let stored = public_value(&record, &Actor::System);
    let updated = if !R::associations().is_empty()
        && under.is_none()
        && let Some(name) = conn.input().single("_rush_relation")?
    {
        if R::permitted()
            .iter()
            .any(|key| conn.input().get(key).is_some())
        {
            return Err(Error::bad_request(
                "save fields and relationships separately",
            ));
        }
        let field = R::associations()
            .iter()
            .find(|f| f.name == name)
            .ok_or_else(|| Error::bad_request("unknown relationship"))?;
        if crate::choices::association_options(conn, field, Some(""))
            .await?
            .is_none()
            && crate::choices::association_options(conn, field, None)
                .await?
                .is_none()
        {
            return Err(Error::forbidden("relationship unavailable"));
        }
        let ids = conn
            .input()
            .get_all("_rush_ids")
            .into_iter()
            .map(|s| {
                s.parse()
                    .map_err(|_| Error::bad_request("invalid relationship id"))
            })
            .collect::<Result<Vec<_>>>()?;
        (field.run)(
            conn.repo(),
            conn.actor().await,
            id,
            if let Some(previous) = conn.input().single("_rush_previous")? {
                let original = previous
                    .split_terminator(',')
                    .map(|s| {
                        s.parse()
                            .map_err(|_| Error::bad_request("invalid previous selection"))
                    })
                    .collect::<Result<Vec<_>>>()?;
                onrush_orm::SelectionRequest::Compare { original, ids }
            } else {
                onrush_orm::SelectionRequest::Replace(ids)
            },
        )
        .await
        .map(|_| record)
    } else {
        match crate::form_for::localize::<R>(
            conn.input(),
            Some(&stored),
            &conn.time_zone(),
            conn.locale().tag(),
        ) {
            Err(e) => Err(e),
            Ok(input) => {
                if let Some(u) = &under {
                    u.update::<R>(id, &input).await
                } else if R::rush_actor_aware() {
                    conn.as_actor().await.update::<R>(id, &input).await
                } else {
                    conn.repo()
                        .trusted_as(conn.actor().await)
                        .update::<R>(id, &input)
                        .await
                }
            }
        }
    };
    audit_result::<R, _>(conn, Action::Update, Some(id.to_string()), &updated);
    match updated {
        Ok(_) => Ok(Step::Done(
            conn.flash(
                Flash::Success,
                &conn.t_builtin_with("flash_updated", &[("title", &info.singular)]),
            )
            .redirect(&info.member_url(id)),
        )),
        Err(Error::Validation(errors)) => Ok(Step::Failed(PageFailure {
            page: PageKind::Edit,
            status: StatusCode::UNPROCESSABLE_ENTITY,
            action: None,
            errors: conn.locale().localize_errors(&errors),
            messages: Vec::new(),
        })),
        Err(other) => refusal_step(conn, other, &info.member_url(id)),
    }
}

/// `DELETE /base/{id}` (a form sends `_method=DELETE`): destroy, flash, redirect (`303`) to the
/// index. A missing or hidden record is a `404`; with a `#[policy(destroy)]` a refusal is a `403`.
/// A record that other rows still use (a foreign key) is not deleted: the page redirects (`303`)
/// to the record, with an error flash that names what blocks the delete.
pub async fn destroy<R: Resource + Serialize>(conn: Conn) -> Result<Response> {
    let id = conn.id_for::<R>()?;
    admin_gate::<R>(&conn, Action::Destroy, Some(id.into())).await?;
    let info = ResourceInfo::of::<R>(&conn)?;
    let under = nested::<R>(&conn).await?;
    let operator = operator_of(&conn);
    let gone = within_operator(operator, async {
        if let Some(u) = &under {
            u.destroy::<R>(id).await
        } else if R::rush_actor_aware() {
            conn.as_actor().await.destroy::<R>(id).await
        } else {
            conn.repo()
                .trusted_as(conn.actor().await)
                .destroy::<R>(id)
                .await
        }
    })
    .await;
    audit_result::<R, _>(&conn, Action::Destroy, Some(id.to_string()), &gone);
    // Other rows still use this one: the page that has the button shows why, as a flash.
    if let Err(Error::Conflict(message)) = &gone {
        return Ok(conn
            .flash(
                Flash::Error,
                &conn.t_builtin_with("delete_blocked", &[("reason", message)]),
            )
            .redirect(&info.member_url(id)));
    }
    let gone = match gone {
        Err(e) => return refusal_to_flash(&conn, e, &info.member_url(id)),
        Ok(gone) => gone,
    };
    if !gone {
        return Err(Error::not_found("no such resource"));
    }
    Ok(conn
        .flash(
            Flash::Success,
            &conn.t_builtin_with("flash_deleted", &[("title", &info.singular)]),
        )
        .redirect(&info.base_path))
}

/// `POST /base/{id}/{action}`: run the typed action `action` on the record. The form body's
/// fields named in the action's `args(..)` are its arguments (the rest, including the CSRF
/// token, are ignored), cast and validated like any write. Success flashes and redirects (`303`)
/// to the record's page; invalid arguments re-render it with a `422`.
///
/// Who may run it: an installed edge [`Policy`](crate::authz::Policy) is asked first
/// (`Action::Custom(name)`); then an actor-aware resource runs through the actor scope (a hidden
/// record is a `404`, a policy refusal a `403`), and a resource that is not actor-aware runs it
/// trusted. See the module docs.
pub async fn action<R: Resource + Actions + Serialize>(
    conn: Conn,
    action: ActionRef<R>,
) -> Result<Response> {
    action_page(conn, action, show::<R>).await
}

/// [`action`] with the page that shows a refusal chosen by the caller (the mount passes the
/// app's [`ResourcePages::show`]). The gate and the run are the same either way.
pub(crate) async fn action_page<R, F, Fut>(
    mut conn: Conn,
    action: ActionRef<R>,
    page: F,
) -> Result<Response>
where
    R: Resource + Actions + Serialize,
    F: FnOnce(Conn) -> Fut,
    Fut: Future<Output = Result<Response>>,
{
    let step = action_step::<R>(&mut conn, action).await?;
    settle(conn, step, page).await
}

/// `action` without the page: the gate and the run.
async fn action_step<R: Resource + Actions + Serialize>(
    conn: &mut Conn,
    action: ActionRef<R>,
) -> Result<Step> {
    within_operator(operator_of(conn), action_step_run::<R>(conn, action)).await
}

async fn action_step_run<R: Resource + Actions + Serialize>(
    conn: &mut Conn,
    action: ActionRef<R>,
) -> Result<Step> {
    let mut args = ActionArgs::take::<R>(conn, action.name());
    let info = ResourceInfo::of::<R>(conn)?;
    let under = nested::<R>(conn).await?;
    let id = conn.id_for::<R>()?;
    let name = action.name();
    admin_gate::<R>(conn, Action::Custom(name), Some(id.into())).await?;
    if let Some(policy) = &conn.policy {
        let ctx = policy_ctx(conn, conn.actor().await);
        let asked = policy
            .authorize(
                &ctx,
                crate::authz::ResourceRef::of::<R>(),
                Action::Custom(name),
                Some(id.into()),
            )
            .await;
        audit_refusal::<R, _>(conn, Action::Custom(name), Some(id.to_string()), asked)?;
    }
    let ran = if let Some(e) = args.invalid.take() {
        Err(e)
    } else if let Some(u) = &under {
        u.run_with_args(action, id, &args).await
    } else if R::rush_actor_aware() {
        conn.as_actor().await.run_with_args(action, id, &args).await
    } else {
        conn.repo()
            .trusted_as(conn.actor().await)
            .run_with_args(action, id, &args)
            .await
    };
    args.scrub();
    audit_result::<R, _>(conn, Action::Custom(name), Some(id.to_string()), &ran);
    match ran {
        Ok(_) => Ok(Step::Done(
            conn.flash(Flash::Success, &done_text::<R>(conn, &info, name))
                .redirect(&info.member_url(id)),
        )),
        Err(Error::Validation(errors)) => Ok(Step::Failed(PageFailure {
            page: PageKind::Show,
            status: StatusCode::UNPROCESSABLE_ENTITY,
            action: Some(name),
            errors: conn.locale().localize_errors(&errors),
            messages: Vec::new(),
        })),
        Err(other) => refusal_step(conn, other, &info.member_url(id)),
    }
}

/// `POST /base/{action}`: run the collection action `action` (creates one record). The form
/// body's fields named in the action's `args(..)` are its arguments (the rest, including the
/// CSRF token, are ignored), cast and validated like any write. Success flashes and redirects
/// (`303`) to the new record's page; invalid input re-renders the **index** with a `422`, the
/// errors under that action's form.
///
/// Who may run it: a nested mount reads the parent first (a hidden one is a `404`); an
/// installed edge [`Policy`](crate::authz::Policy) is asked next (`Action::Custom(name)` with
/// `id: None`); then an actor-aware resource runs through the actor scope (`401` anonymous on an
/// owner resource, `403` refused, the create rule on the inserted row), and a resource that is
/// not actor-aware runs it trusted. See the module docs.
pub async fn collection_action<R: Resource + Actions + Serialize>(
    conn: Conn,
    action: CollectionActionRef<R>,
) -> Result<Response> {
    collection_page::<R, _, _>(conn, action, index::<R>).await
}

/// [`collection_action`] with the page that shows a refusal chosen by the caller.
pub(crate) async fn collection_page<R, F, Fut>(
    mut conn: Conn,
    action: CollectionActionRef<R>,
    page: F,
) -> Result<Response>
where
    R: Resource + Actions + Serialize,
    F: FnOnce(Conn) -> Fut,
    Fut: Future<Output = Result<Response>>,
{
    let step = collection_step::<R>(&mut conn, action).await?;
    settle(conn, step, page).await
}

async fn collection_step<R: Resource + Actions + Serialize>(
    conn: &mut Conn,
    action: CollectionActionRef<R>,
) -> Result<Step> {
    within_operator(operator_of(conn), collection_step_run::<R>(conn, action)).await
}

async fn collection_step_run<R: Resource + Actions + Serialize>(
    conn: &mut Conn,
    action: CollectionActionRef<R>,
) -> Result<Step> {
    let mut args = ActionArgs::take::<R>(conn, action.name());
    let info = ResourceInfo::of::<R>(conn)?;
    let under = nested::<R>(conn).await?;
    let name = action.name();
    admin_gate::<R>(conn, Action::Custom(name), None).await?;
    if let Some(policy) = &conn.policy {
        let ctx = policy_ctx(conn, conn.actor().await);
        let asked = policy
            .authorize(
                &ctx,
                crate::authz::ResourceRef::of::<R>(),
                Action::Custom(name),
                None,
            )
            .await;
        audit_refusal::<R, _>(conn, Action::Custom(name), None, asked)?;
    }
    let ran = if let Some(e) = args.invalid.take() {
        Err(e)
    } else if let Some(u) = &under {
        u.run_collection_with_args(action, &args).await
    } else if R::rush_actor_aware() {
        conn.as_actor()
            .await
            .run_collection_with_args(action, &args)
            .await
    } else {
        conn.repo()
            .trusted_as(conn.actor().await)
            .run_collection_with_args(action, &args)
            .await
    };
    args.scrub();
    audit_result::<R, _>(
        conn,
        Action::Custom(name),
        ran.as_ref()
            .ok()
            .and_then(|r| r.rush_key())
            .map(|k| k.to_string()),
        &ran,
    );
    match ran {
        Ok(record) => {
            let to = match record.rush_key() {
                Some(id) => info.member_url(id),
                None => info.base_path.clone(),
            };
            Ok(Step::Done(
                conn.flash(Flash::Success, &done_text::<R>(conn, &info, name))
                    .redirect(&to),
            ))
        }
        Err(Error::Validation(errors)) => Ok(Step::Failed(PageFailure {
            page: PageKind::Index,
            status: StatusCode::UNPROCESSABLE_ENTITY,
            action: Some(name),
            errors: conn.locale().localize_errors(&errors),
            messages: Vec::new(),
        })),
        Err(other) => refusal_step(conn, other, &info.base_path),
    }
}

/// `POST /base/{action}` for an action marked `#[action(many)]`: run the member action over
/// the rows checked on the index page (`ids[]`), **all or nothing**, in one transaction
/// ([`ActorRepo::run_many`](onrush_orm::ActorRepo::run_many)). The action's declared arguments
/// are read from the form as for the single run.
///
/// * **Success** flashes (`Done: publish (3 records).`; with `#[action(done = "Published.")]`,
///   `Published. (3 records)`, and just the text for one row) and redirects (`303`) to the
///   index.
/// * **Nothing checked** flashes an error and redirects to the index: no run, no `4xx`.
/// * **Any failure** changes nothing and re-renders the **index** with the failure's own status
///   and the reason in `errors`: `404` (a selected row is missing or hidden from the actor),
///   `403` (a row is readable but the action's policy refuses it), `422` (validation, naming
///   the id), `400` (a malformed id, or more than
///   [`RUN_MANY_MAX`](onrush_orm::RUN_MANY_MAX) of them).
///
/// Gating, in order: a nested mount reads the parent first (a hidden one is a `404`); an
/// installed edge [`Policy`](crate::authz::Policy) is asked `Custom(name)` **once per distinct
/// id** with `Some(id)`, as the single action route asks it (a policy written for the member
/// action covers the bulk form unchanged); then the data layer runs each id exactly as a single
/// run would (an actor-aware resource through the actor scope, other resources trusted).
pub async fn many_action<R: Resource + Actions + Serialize>(
    conn: Conn,
    action: ActionRef<R>,
) -> Result<Response> {
    many_page::<R, _, _>(conn, action, index::<R>).await
}

/// [`many_action`] with the page that shows a refusal chosen by the caller.
pub(crate) async fn many_page<R, F, Fut>(
    mut conn: Conn,
    action: ActionRef<R>,
    page: F,
) -> Result<Response>
where
    R: Resource + Actions + Serialize,
    F: FnOnce(Conn) -> Fut,
    Fut: Future<Output = Result<Response>>,
{
    let step = many_step::<R>(&mut conn, action).await?;
    settle(conn, step, page).await
}

async fn many_step<R: Resource + Actions + Serialize>(
    conn: &mut Conn,
    action: ActionRef<R>,
) -> Result<Step> {
    within_operator(operator_of(conn), many_step_run::<R>(conn, action)).await
}

async fn many_step_run<R: Resource + Actions + Serialize>(
    conn: &mut Conn,
    action: ActionRef<R>,
) -> Result<Step> {
    let mut args = ActionArgs::take::<R>(conn, action.name());
    let info = ResourceInfo::of::<R>(conn)?;
    let under = nested::<R>(conn).await?;
    let name = action.name();
    // The gate comes before the input checks: their refusal re-renders the index.
    admin_gate::<R>(conn, Action::Custom(name), None).await?;
    let mut ids: Vec<R::Id> = Vec::new();
    let mut malformed = false;
    for raw in conn.params().get_all("ids") {
        match raw.trim().parse::<R::Id>() {
            Ok(id) => ids.push(id),
            Err(_) => malformed = true,
        }
    }
    let refuse = |status: StatusCode, message: String| {
        Ok(Step::Failed(PageFailure {
            page: PageKind::Index,
            status,
            action: Some(name),
            errors: ValidationErrors::new(),
            messages: vec![message],
        }))
    };
    if malformed {
        return refuse(StatusCode::BAD_REQUEST, conn.t_builtin("bulk_invalid_id"));
    }
    if ids.is_empty() {
        return Ok(Step::Done(
            conn.flash(
                Flash::Error,
                &conn.t_builtin_with("bulk_select_first", &[("resource", &info.lower())]),
            )
            .redirect(&info.base_path),
        ));
    }
    if let Err(e) = onrush_orm::check_run_many_len(ids.len()) {
        return refuse(StatusCode::BAD_REQUEST, e.to_string());
    }
    if let Some(policy) = &conn.policy {
        let ctx = policy_ctx(conn, conn.actor().await);
        let mut seen = std::collections::HashSet::new();
        for id in ids.iter().filter(|id| seen.insert(**id)) {
            let asked = policy
                .authorize(
                    &ctx,
                    crate::authz::ResourceRef::of::<R>(),
                    Action::Custom(name),
                    Some((*id).into()),
                )
                .await;
            audit_refusal::<R, _>(conn, Action::Custom(name), Some(id.to_string()), asked)?;
        }
    }
    let ran = if let Some(e) = args.invalid.take() {
        Err(e)
    } else if let Some(u) = &under {
        u.run_many_with_args(action, &ids, &args).await
    } else if R::rush_actor_aware() {
        conn.as_actor()
            .await
            .run_many_with_args(action, &ids, &args)
            .await
    } else {
        conn.repo()
            .trusted_as(conn.actor().await)
            .run_many_with_args(action, &ids, &args)
            .await
    };
    args.scrub();
    audit_result::<R, _>(
        conn,
        Action::Custom(name),
        Some(
            ids.iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(","),
        ),
        &ran,
    );
    match ran {
        Ok(records) => {
            let n = records.len();
            let action_text = action_label(conn, &info, name).to_lowercase();
            let text = if let Some(done) = custom_done_text::<R>(conn, &info, name) {
                // The app chose the text: keep it, and add the count when there are many rows.
                if n == 1 {
                    done
                } else {
                    conn.t_builtin_with(
                        "flash_action_done_count",
                        &[("done", &done), ("count", &n.to_string())],
                    )
                }
            } else if n == 1 {
                conn.t_builtin_with("flash_action_done_one", &[("action", &action_text)])
            } else {
                conn.t_builtin_with(
                    "flash_action_done_many",
                    &[("action", &action_text), ("count", &n.to_string())],
                )
            };
            Ok(Step::Done(
                conn.flash(Flash::Success, &text).redirect(&info.base_path),
            ))
        }
        Err(Error::Validation(errors)) => {
            let locale: &crate::error::ErrorLocale = conn.locale();
            let errors = locale.localize_errors(&errors);
            let messages: Vec<String> = errors
                .iter()
                .flat_map(|(field, messages)| {
                    messages.iter().map(move |m| {
                        if field == ValidationErrors::BASE {
                            m.clone()
                        } else {
                            format!(
                                "{}: {m}",
                                crate::form_for::column_label_in(
                                    Some(locale),
                                    R::resource_schema(),
                                    field
                                )
                            )
                        }
                    })
                })
                .collect();
            refuse(StatusCode::UNPROCESSABLE_ENTITY, messages.join(" "))
        }
        Err(e) if matches!(e.status_code(), 400 | 403 | 404) => {
            let status = StatusCode::from_u16(e.status_code()).unwrap_or(StatusCode::BAD_REQUEST);
            let message = match e.status_code() {
                404 => conn.t_builtin("bulk_not_found"),
                403 => match conn.locale().refusal_reason(&e) {
                    Some(reason) => conn.t_builtin_with("bulk_refused", &[("reason", &reason)]),
                    None => conn.t_builtin_with(
                        "bulk_forbidden",
                        &[("action", &action_label(conn, &info, name).to_lowercase())],
                    ),
                },
                _ => e.to_string(),
            };
            refuse(status, message)
        }
        Err(other) => Err(other),
    }
}

/// The flash text of a successful run (ADR 0017, ADR 0036): the action's
/// `#[action(done = "..")]`, else `Done: {action}.` with the label of the action in lower case
/// (`Done: open.`). The catalogue of the app replaces either one
/// (`resource_<name>_action_<action>_done`).
fn done_text<R: Resource>(conn: &Conn, info: &ResourceInfo, name: &str) -> String {
    custom_done_text::<R>(conn, info, name).unwrap_or_else(|| {
        conn.t_builtin_with(
            "flash_action_done",
            &[("action", &action_label(conn, info, name).to_lowercase())],
        )
    })
}

/// The `done` text that the app chose for an action: `#[action(done = "..")]`, or the catalogue
/// message `resource_<name>_action_<action>_done` (which wins). `None` means the generic text.
fn custom_done_text<R: Resource>(conn: &Conn, info: &ResourceInfo, name: &str) -> Option<String> {
    let key = crate::copy::resource_key(info.name, &format!("action_{name}_done"));
    conn.locale().translation(&key).or_else(|| {
        R::resource_schema()
            .actions
            .iter()
            .find(|s| s.name == name && s.typed)
            .and_then(|s| s.done)
            .map(str::to_string)
    })
}

/// The submitted params an action declares as arguments, nothing else.
///
/// It is the one copy of the request values that the edge hands to the engine. Its secret input
/// values (the `Secret` fields of the action's input struct) are zeroed as soon as the engine has
/// cast them ([`scrub`](Self::scrub)), and again when this value drops, so an early return cannot
/// leave one behind. The same keys are zeroed in the `Conn` params when this is built. The raw
/// request body is not reachable from here (see the `Secret` rustdoc).
struct ActionArgs {
    map: BTreeMap<String, String>,
    spec: Option<&'static ActionSpec>,
    /// A date-time argument that the app zone cannot read (a skipped local time): the run
    /// returns this error instead of running.
    invalid: Option<Error>,
}

impl ActionArgs {
    /// Read the declared arguments of `name` from the request, then zero the secret values in
    /// the `Conn` params: this map holds the only copy from now on.
    fn take<R: Resource>(conn: &mut Conn, name: &str) -> Self {
        let schema: &'static ResourceSchema = R::resource_schema();
        let Some(spec) = schema.actions.iter().find(|s| s.name == name) else {
            return Self {
                map: BTreeMap::new(),
                spec: None,
                invalid: None,
            };
        };
        let mut map = schema
            .action_inputs(spec)
            .map(|input| input.field)
            .filter(|f| !f.constraints.contains(&Constraint::ReadOnly))
            .filter_map(|f| {
                conn.params()
                    .get(f.name)
                    .map(|v| (f.name.to_string(), v.to_string()))
            })
            .collect();
        conn.scrub_secrets(spec);
        // The action form shows a date-time in the app zone: read it back in the same zone.
        let invalid = crate::form_for::localize_fields(
            &mut map,
            schema.action_inputs(spec).map(|input| input.field),
            None,
            &conn.time_zone(),
            conn.locale().tag(),
        )
        .err();
        Self {
            map,
            spec: Some(spec),
            invalid,
        }
    }

    /// Zero the secret values now. Call it when the engine returns, on success and on error.
    fn scrub(&mut self) {
        if let Some(spec) = self.spec {
            spec.scrub_secrets(&mut self.map);
        }
    }
}

impl Drop for ActionArgs {
    fn drop(&mut self) {
        self.scrub();
    }
}

impl std::ops::Deref for ActionArgs {
    type Target = BTreeMap<String, String>;
    fn deref(&self) -> &Self::Target {
        &self.map
    }
}

#[cfg(test)]
mod rfc3339_tests {
    use super::*;

    /// ADR 0036: the English plural of a title (a catalogue entry replaces it where it is wrong).
    #[test]
    fn a_title_is_pluralized() {
        assert_eq!(pluralize("Order line"), "Order lines");
        assert_eq!(pluralize("Category"), "Categories");
        assert_eq!(pluralize("Day"), "Days");
        assert_eq!(pluralize("Box"), "Boxes");
        assert_eq!(pluralize("Branch"), "Branches");
        assert_eq!(pluralize("Class"), "Classes");
    }

    fn dt(epoch: i64) -> Option<String> {
        rfc3339(Some(FieldType::DateTime), &Value::from(epoch))
    }

    #[test]
    fn datetime_attribute_only_inside_years_0000_to_9999() {
        assert_eq!(dt(0).as_deref(), Some("1970-01-01T00:00:00Z"));
        assert_eq!(dt(-62_167_219_200).as_deref(), Some("0000-01-01T00:00:00Z"));
        assert_eq!(dt(253_402_300_799).as_deref(), Some("9999-12-31T23:59:59Z"));
        // Year -1, year 10000 and the i64 extremes: no attribute, and no panic, text kept.
        for epoch in [
            -62_167_219_201,
            -1 - 62_167_219_200,
            253_402_300_800,
            i64::MIN,
            i64::MAX,
        ] {
            assert_eq!(dt(epoch), None, "{epoch}");
            let html = value_html(
                Some(FieldType::DateTime),
                &Value::from(epoch),
                None,
                &Refs::in_zone(&TimeZone::utc()),
            );
            assert!(!html.contains("<time"), "{html}");
            // A spelled instant ends in the zone; one no calendar can spell stays a number.
            assert!(html.ends_with("UTC") || html == epoch.to_string(), "{html}");
        }
    }
}
