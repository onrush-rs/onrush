//! Fixture models — 20 `#[derive(Resource)]` types of 6-10
//! fields each, mixing constraints, lifecycle columns and a few relations, plus three
//! `#[onrush::resource]` models for the newer macros: `#[rush(actor)]`, `#[rush(parent)]`,
//! `#[rush(readonly)]`, `#[rush(decimal)]`, `#[rush(sequence(scope = ..))]` (the entries of a folder)
//! and `#[onrush::actions]` with a `#[policy(read)]`.
//! See `scripts/compile-budget.sh` and this crate's `Cargo.toml`.

use onrush::prelude::*;

#[derive(Clone, toasty::Model, Resource)]
pub struct Account {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, min_length = 3, max_length = 140)]
    title: String,
    #[rush(required, min_length = 1)]
    body: String,
    #[rush(required, max_length = 24)]
    status: String,
    #[rush(created_at)]
    created_at: i64,
    #[rush(updated_at)]
    updated_at: i64,
    #[rush(soft_delete)]
    deleted_at: Option<i64>,
}

#[derive(Clone, toasty::Model, Resource)]
pub struct Article {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(min = 0, max = 10)]
    priority: i64,
    #[rush(min = 0)]
    quantity: i64,
    #[rush(decimal, min = 0)]
    amount: i64,
    rating: Option<f64>,
    #[has_many]
    comments: toasty::Deferred<Vec<Comment>>,
}

#[derive(Clone, toasty::Model, Resource)]
pub struct Author {
    #[key]
    #[auto]
    id: Uuid,
    rating: Option<f64>,
    published: bool,
    featured: bool,
    notes: Option<String>,
    #[unique]
    #[rush(required, max_length = 80)]
    slug: String,
    #[rush(created_at)]
    created_at: i64,
    #[rush(updated_at)]
    updated_at: i64,
}

#[derive(Clone, toasty::Model, Resource)]
pub struct Booking {
    #[key]
    #[auto]
    id: Uuid,
    notes: Option<String>,
    #[unique]
    #[rush(required, max_length = 80)]
    slug: String,
    external_ref: Option<String>,
    views: i64,
    #[rush(max_length = 60)]
    label: String,
    due_at: Option<i64>,
}

#[derive(Clone, toasty::Model, Resource)]
pub struct Category {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(max_length = 60)]
    label: String,
    due_at: Option<i64>,
    #[rush(required, min_length = 3, max_length = 140)]
    title: String,
    #[rush(required, min_length = 1)]
    body: String,
    #[rush(required, max_length = 24)]
    status: String,
    #[rush(min = 0, max = 10)]
    priority: i64,
    #[rush(created_at)]
    created_at: i64,
    #[rush(updated_at)]
    updated_at: i64,
    #[rush(soft_delete)]
    deleted_at: Option<i64>,
}

#[derive(Clone, toasty::Model, Resource)]
pub struct Comment {
    #[key]
    #[auto]
    id: Uuid,
    #[index]
    article_id: Uuid,
    #[belongs_to(key = article_id, references = id)]
    article: toasty::Deferred<Article>,
    #[rush(required, min_length = 3, max_length = 140)]
    title: String,
    #[rush(required, min_length = 1)]
    body: String,
    published: bool,
    #[rush(min = 0)]
    votes: i64,
}

#[derive(Clone, toasty::Model, Resource)]
pub struct Customer {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(min = 0, max = 10)]
    priority: i64,
    #[rush(min = 0)]
    quantity: i64,
    #[rush(min = 0)]
    amount: f64,
    rating: Option<f64>,
    #[rush(created_at)]
    created_at: i64,
    #[rush(updated_at)]
    updated_at: i64,
}

#[derive(Clone, toasty::Model, Resource)]
pub struct Document {
    #[key]
    #[auto]
    id: Uuid,
    rating: Option<f64>,
    published: bool,
    featured: bool,
    notes: Option<String>,
    #[unique]
    #[rush(required, max_length = 80)]
    slug: String,
}

#[derive(Clone, toasty::Model, Resource)]
pub struct Event {
    #[key]
    #[auto]
    id: Uuid,
    notes: Option<String>,
    #[unique]
    #[rush(required, max_length = 80)]
    slug: String,
    external_ref: Option<String>,
    views: i64,
    #[rush(max_length = 60)]
    label: String,
    due_at: Option<i64>,
    #[rush(created_at)]
    created_at: i64,
    #[rush(updated_at)]
    updated_at: i64,
    #[rush(soft_delete)]
    deleted_at: Option<i64>,
}

#[derive(Clone, toasty::Model, Resource)]
pub struct Invoice {
    #[key]
    #[auto]
    id: Uuid,
    views: i64,
    #[rush(max_length = 60)]
    label: String,
    due_at: Option<i64>,
    #[rush(required, min_length = 3, max_length = 140)]
    title: String,
    #[rush(required, min_length = 1)]
    body: String,
    #[rush(required, max_length = 24)]
    status: String,
    #[rush(min = 0, max = 10)]
    priority: i64,
    #[has_many]
    payments: toasty::Deferred<Vec<Payment>>,
}

#[derive(Clone, toasty::Model, Resource)]
pub struct Item {
    #[key]
    #[auto]
    id: Uuid,
    #[index]
    order_id: Uuid,
    #[belongs_to(key = order_id, references = id)]
    order: toasty::Deferred<Order>,
    #[rush(required, min_length = 3, max_length = 140)]
    title: String,
    #[rush(required, min_length = 1)]
    body: String,
    #[rush(created_at)]
    created_at: i64,
    #[rush(updated_at)]
    updated_at: i64,
}

#[derive(Clone, toasty::Model, Resource)]
pub struct Message {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(min = 0, max = 10)]
    priority: i64,
    #[rush(min = 0)]
    quantity: i64,
    #[rush(min = 0)]
    amount: f64,
    rating: Option<f64>,
    #[rush(required, max_length = 80)]
    subject: String,
    notes: Option<String>,
}

#[derive(Clone, toasty::Model, Resource)]
pub struct Notification {
    #[key]
    #[auto]
    id: Uuid,
    rating: Option<f64>,
    published: bool,
    featured: bool,
    notes: Option<String>,
    #[unique]
    #[rush(required, max_length = 80)]
    slug: String,
    #[rush(created_at)]
    created_at: i64,
    #[rush(updated_at)]
    updated_at: i64,
    #[rush(soft_delete)]
    deleted_at: Option<i64>,
}

#[derive(Clone, toasty::Model, Resource)]
pub struct Order {
    #[key]
    #[auto]
    id: Uuid,
    notes: Option<String>,
    #[unique]
    #[rush(required, max_length = 80)]
    slug: String,
    external_ref: Option<String>,
    views: i64,
    #[rush(max_length = 60)]
    label: String,
    due_at: Option<i64>,
    #[has_many]
    items: toasty::Deferred<Vec<Item>>,
}

#[derive(Clone, toasty::Model, Resource)]
pub struct Payment {
    #[key]
    #[auto]
    id: Uuid,
    #[index]
    invoice_id: Uuid,
    #[belongs_to(key = invoice_id, references = id)]
    invoice: toasty::Deferred<Invoice>,
    #[rush(max_length = 60)]
    label: String,
    due_at: Option<i64>,
    #[rush(required, min_length = 3, max_length = 140)]
    title: String,
    #[rush(required, min_length = 1)]
    body: String,
    #[rush(required, max_length = 24)]
    status: String,
    #[rush(created_at)]
    created_at: i64,
    #[rush(updated_at)]
    updated_at: i64,
}

#[derive(Clone, toasty::Model, Resource)]
pub struct Product {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, min_length = 3, max_length = 140)]
    title: String,
    #[rush(required, min_length = 1)]
    body: String,
    #[rush(required, max_length = 24)]
    status: String,
    #[rush(min = 0)]
    price: f64,
    featured: bool,
    #[has_many]
    reviews: toasty::Deferred<Vec<Review>>,
}

#[derive(Clone, toasty::Model, Resource)]
pub struct Project {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(min = 0, max = 10)]
    priority: i64,
    #[rush(min = 0)]
    quantity: i64,
    #[rush(min = 0)]
    amount: f64,
    rating: Option<f64>,
    #[rush(created_at)]
    created_at: i64,
    #[rush(updated_at)]
    updated_at: i64,
    #[rush(soft_delete)]
    deleted_at: Option<i64>,
}

#[derive(Clone, toasty::Model, Resource)]
pub struct Review {
    #[key]
    #[auto]
    id: Uuid,
    #[index]
    product_id: Uuid,
    #[belongs_to(key = product_id, references = id)]
    product: toasty::Deferred<Product>,
    rating: Option<f64>,
    published: bool,
    featured: bool,
    notes: Option<String>,
}

#[derive(Clone, toasty::Model, Resource)]
pub struct Task {
    #[key]
    #[auto]
    id: Uuid,
    notes: Option<String>,
    #[unique]
    #[rush(required, max_length = 80)]
    slug: String,
    external_ref: Option<String>,
    views: i64,
    #[rush(max_length = 60)]
    label: String,
    due_at: Option<i64>,
    #[rush(created_at)]
    created_at: i64,
    #[rush(updated_at)]
    updated_at: i64,
}

#[derive(Clone, toasty::Model, Resource)]
pub struct Ticket {
    #[key]
    #[auto]
    id: Uuid,
    views: i64,
    #[rush(max_length = 60)]
    label: String,
    due_at: Option<i64>,
    #[rush(required, min_length = 3, max_length = 140)]
    title: String,
    #[rush(required, min_length = 1)]
    body: String,
    #[rush(required, max_length = 24)]
    status: String,
    #[rush(min = 0, max = 10)]
    priority: i64,
}

/// An owner-scoped note with typed actions.
#[onrush::resource]
pub struct Memo {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, max_length = 140)]
    title: String,
    #[rush(required)]
    body: String,
    #[rush(readonly)]
    published: bool,
    #[rush(actor)]
    author_id: Uuid,
    #[rush(created_at)]
    created_at: i64,
}

#[onrush::actions]
impl Memo {
    /// Publish a draft.
    #[action(many)]
    fn publish(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Memo::PUBLISHED, true))
    }

    /// Start a draft from a title.
    #[action(args(Memo::TITLE))]
    fn draft() -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Memo::BODY, "Write something here."))
    }

    /// Readers see published memos. Authors also see their drafts.
    #[policy(read)]
    fn visible(actor: &Actor) -> Filter<Memo> {
        Filter::owned_by(actor).or(Memo::PUBLISHED.eq(true))
    }
}

/// An owner-scoped folder that holds entries.
#[onrush::resource]
pub struct Folder {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, max_length = 80)]
    name: String,
    #[rush(actor)]
    owner_id: Uuid,
    #[has_many]
    entries: toasty::Deferred<Vec<Entry>>,
}

/// An entry that is reachable only through its folder.
// `number` is `entry 1, 2, 3` of each folder: the server assigns it on create, and the
// unique index over the scope and the number backs it.
#[onrush::resource]
#[unique(folder_id, number)]
pub struct Entry {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(parent)]
    #[index]
    folder_id: Uuid,
    #[rush(sequence(scope = folder_id))]
    number: i64,
    #[belongs_to(key = folder_id, references = id)]
    folder: toasty::Deferred<Folder>,
    #[rush(required, max_length = 140)]
    title: String,
}
