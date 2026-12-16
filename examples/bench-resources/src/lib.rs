//! Compile-time budget fixture — **not an example to copy**.
//!
//! 20 `#[derive(Resource)]` models (`models.rs`), 20 controllers
//! (`controllers.rs`) and 200 declared routes for them
//! (4 from each `resources` entry plus 6 hand-declared per resource). Three more models
//! use the newer macros (`#[rush(actor)]`, `#[rush(parent)]`, `#[onrush::actions]`) and are
//! mounted as `derived` pages with `actions` and `live;`. They add 21 routes, so the
//! `routes!` table has 221. `samples.rs` calls `path!` positionally and with
//! `name = value` arguments.
//!
//! `scripts/compile-budget.sh` builds a clean copy of *this crate only*
//! (dependencies prebuilt) at the merge-base and at HEAD on the same machine and
//! compares the CPU time, so a change that makes the derive or `routes!`
//! expansion materially slower is flagged in CI instead of being noticed by users.
//! Nothing is committed as a baseline.
//!
//! The crate is a workspace member, so it also compiles and its `tests/` run under
//! `cargo test --workspace`; that keeps the fixture from rotting between budget runs.

async fn stub() -> &'static str {
    "ok"
}

// `routes!` sits above every `mod` whose code calls `path!` (`samples.rs` does).
onrush::routes! {
    resources "/accounts" => AccountsController;
    get    "/accounts/search" => stub;
    post   "/accounts/{id}/archive" => stub;
    post   "/accounts/{id}/restore" => stub;
    get    "/accounts/{id}/history" => stub;
    get    "/accounts/{id}/attachments/{attachment_id}" => stub;
    delete "/accounts/{id}/attachments/{attachment_id}" => stub;
    resources "/articles" => ArticlesController;
    get    "/articles/search" => stub;
    post   "/articles/{id}/archive" => stub;
    post   "/articles/{id}/restore" => stub;
    get    "/articles/{id}/history" => stub;
    get    "/articles/{id}/attachments/{attachment_id}" => stub;
    delete "/articles/{id}/attachments/{attachment_id}" => stub;
    resources "/authors" => AuthorsController;
    get    "/authors/search" => stub;
    post   "/authors/{id}/archive" => stub;
    post   "/authors/{id}/restore" => stub;
    get    "/authors/{id}/history" => stub;
    get    "/authors/{id}/attachments/{attachment_id}" => stub;
    delete "/authors/{id}/attachments/{attachment_id}" => stub;
    resources "/bookings" => BookingsController;
    get    "/bookings/search" => stub;
    post   "/bookings/{id}/archive" => stub;
    post   "/bookings/{id}/restore" => stub;
    get    "/bookings/{id}/history" => stub;
    get    "/bookings/{id}/attachments/{attachment_id}" => stub;
    delete "/bookings/{id}/attachments/{attachment_id}" => stub;
    resources "/categories" => CategoriesController;
    get    "/categories/search" => stub;
    post   "/categories/{id}/archive" => stub;
    post   "/categories/{id}/restore" => stub;
    get    "/categories/{id}/history" => stub;
    get    "/categories/{id}/attachments/{attachment_id}" => stub;
    delete "/categories/{id}/attachments/{attachment_id}" => stub;
    resources "/comments" => CommentsController;
    get    "/comments/search" => stub;
    post   "/comments/{id}/archive" => stub;
    post   "/comments/{id}/restore" => stub;
    get    "/comments/{id}/history" => stub;
    get    "/comments/{id}/attachments/{attachment_id}" => stub;
    delete "/comments/{id}/attachments/{attachment_id}" => stub;
    resources "/customers" => CustomersController;
    get    "/customers/search" => stub;
    post   "/customers/{id}/archive" => stub;
    post   "/customers/{id}/restore" => stub;
    get    "/customers/{id}/history" => stub;
    get    "/customers/{id}/attachments/{attachment_id}" => stub;
    delete "/customers/{id}/attachments/{attachment_id}" => stub;
    resources "/documents" => DocumentsController;
    get    "/documents/search" => stub;
    post   "/documents/{id}/archive" => stub;
    post   "/documents/{id}/restore" => stub;
    get    "/documents/{id}/history" => stub;
    get    "/documents/{id}/attachments/{attachment_id}" => stub;
    delete "/documents/{id}/attachments/{attachment_id}" => stub;
    resources "/events" => EventsController;
    get    "/events/search" => stub;
    post   "/events/{id}/archive" => stub;
    post   "/events/{id}/restore" => stub;
    get    "/events/{id}/history" => stub;
    get    "/events/{id}/attachments/{attachment_id}" => stub;
    delete "/events/{id}/attachments/{attachment_id}" => stub;
    resources "/invoices" => InvoicesController;
    get    "/invoices/search" => stub;
    post   "/invoices/{id}/archive" => stub;
    post   "/invoices/{id}/restore" => stub;
    get    "/invoices/{id}/history" => stub;
    get    "/invoices/{id}/attachments/{attachment_id}" => stub;
    delete "/invoices/{id}/attachments/{attachment_id}" => stub;
    resources "/items" => ItemsController;
    get    "/items/search" => stub;
    post   "/items/{id}/archive" => stub;
    post   "/items/{id}/restore" => stub;
    get    "/items/{id}/history" => stub;
    get    "/items/{id}/attachments/{attachment_id}" => stub;
    delete "/items/{id}/attachments/{attachment_id}" => stub;
    resources "/messages" => MessagesController;
    get    "/messages/search" => stub;
    post   "/messages/{id}/archive" => stub;
    post   "/messages/{id}/restore" => stub;
    get    "/messages/{id}/history" => stub;
    get    "/messages/{id}/attachments/{attachment_id}" => stub;
    delete "/messages/{id}/attachments/{attachment_id}" => stub;
    resources "/notifications" => NotificationsController;
    get    "/notifications/search" => stub;
    post   "/notifications/{id}/archive" => stub;
    post   "/notifications/{id}/restore" => stub;
    get    "/notifications/{id}/history" => stub;
    get    "/notifications/{id}/attachments/{attachment_id}" => stub;
    delete "/notifications/{id}/attachments/{attachment_id}" => stub;
    resources "/orders" => OrdersController;
    get    "/orders/search" => stub;
    post   "/orders/{id}/archive" => stub;
    post   "/orders/{id}/restore" => stub;
    get    "/orders/{id}/history" => stub;
    get    "/orders/{id}/attachments/{attachment_id}" => stub;
    delete "/orders/{id}/attachments/{attachment_id}" => stub;
    resources "/payments" => PaymentsController;
    get    "/payments/search" => stub;
    post   "/payments/{id}/archive" => stub;
    post   "/payments/{id}/restore" => stub;
    get    "/payments/{id}/history" => stub;
    get    "/payments/{id}/attachments/{attachment_id}" => stub;
    delete "/payments/{id}/attachments/{attachment_id}" => stub;
    resources "/products" => ProductsController;
    get    "/products/search" => stub;
    post   "/products/{id}/archive" => stub;
    post   "/products/{id}/restore" => stub;
    get    "/products/{id}/history" => stub;
    get    "/products/{id}/attachments/{attachment_id}" => stub;
    delete "/products/{id}/attachments/{attachment_id}" => stub;
    resources "/projects" => ProjectsController;
    get    "/projects/search" => stub;
    post   "/projects/{id}/archive" => stub;
    post   "/projects/{id}/restore" => stub;
    get    "/projects/{id}/history" => stub;
    get    "/projects/{id}/attachments/{attachment_id}" => stub;
    delete "/projects/{id}/attachments/{attachment_id}" => stub;
    resources "/reviews" => ReviewsController;
    get    "/reviews/search" => stub;
    post   "/reviews/{id}/archive" => stub;
    post   "/reviews/{id}/restore" => stub;
    get    "/reviews/{id}/history" => stub;
    get    "/reviews/{id}/attachments/{attachment_id}" => stub;
    delete "/reviews/{id}/attachments/{attachment_id}" => stub;
    resources "/tasks" => TasksController;
    get    "/tasks/search" => stub;
    post   "/tasks/{id}/archive" => stub;
    post   "/tasks/{id}/restore" => stub;
    get    "/tasks/{id}/history" => stub;
    get    "/tasks/{id}/attachments/{attachment_id}" => stub;
    delete "/tasks/{id}/attachments/{attachment_id}" => stub;
    resources "/memos" => derived crate::models::Memo { actions many publish, collection draft; live; };
    resources "/folders" => derived crate::models::Folder { live; resources "/entries" => derived crate::models::Entry { live; }; };
    resources "/tickets" => TicketsController;
    get    "/tickets/search" => stub;
    post   "/tickets/{id}/archive" => stub;
    post   "/tickets/{id}/restore" => stub;
    get    "/tickets/{id}/history" => stub;
    get    "/tickets/{id}/attachments/{attachment_id}" => stub;
    delete "/tickets/{id}/attachments/{attachment_id}" => stub;
}

pub mod controllers;
pub mod models;

pub use controllers::*;
pub mod samples;
pub use samples::sample_paths;
