//! `path!` call sites (see `scripts/compile-budget.sh` for why this is its own file).

/// Calls `path!` so the generated macro's arms are exercised, not just emitted:
/// positional for single placeholders, `name = value` for the two-placeholder
/// attachment routes. (`scripts/compile-budget.sh` rewrites this file to `p!`
/// when the base revision predates `path!`.)
pub fn sample_paths(
    id: i64,
    attachment_id: i64,
    query: Option<&str>,
) -> Vec<onrush::view::path::Path> {
    vec![
        path!("/accounts/{id}", id),
        path!("/accounts/{id}/archive", id),
        path!(
            "/accounts/{id}/attachments/{attachment_id}",
            id = id,
            attachment_id = attachment_id
        ),
        path!("/accounts", ?page = 2, ?q = query),
        path!("/articles/{id}", id),
        path!("/articles/{id}/archive", id),
        path!(
            "/articles/{id}/attachments/{attachment_id}",
            id = id,
            attachment_id = attachment_id
        ),
        path!("/articles", ?page = 2, ?q = query),
        path!("/authors/{id}", id),
        path!("/authors/{id}/archive", id),
        path!(
            "/authors/{id}/attachments/{attachment_id}",
            id = id,
            attachment_id = attachment_id
        ),
        path!("/authors", ?page = 2, ?q = query),
        path!("/bookings/{id}", id),
        path!("/bookings/{id}/archive", id),
        path!(
            "/bookings/{id}/attachments/{attachment_id}",
            id = id,
            attachment_id = attachment_id
        ),
        path!("/bookings", ?page = 2, ?q = query),
        path!("/categories/{id}", id),
        path!("/categories/{id}/archive", id),
        path!(
            "/categories/{id}/attachments/{attachment_id}",
            id = id,
            attachment_id = attachment_id
        ),
        path!("/categories", ?page = 2, ?q = query),
        path!("/comments/{id}", id),
        path!("/comments/{id}/archive", id),
        path!(
            "/comments/{id}/attachments/{attachment_id}",
            id = id,
            attachment_id = attachment_id
        ),
        path!("/comments", ?page = 2, ?q = query),
        path!("/customers/{id}", id),
        path!("/customers/{id}/archive", id),
        path!(
            "/customers/{id}/attachments/{attachment_id}",
            id = id,
            attachment_id = attachment_id
        ),
        path!("/customers", ?page = 2, ?q = query),
        path!("/documents/{id}", id),
        path!("/documents/{id}/archive", id),
        path!(
            "/documents/{id}/attachments/{attachment_id}",
            id = id,
            attachment_id = attachment_id
        ),
        path!("/documents", ?page = 2, ?q = query),
        path!("/events/{id}", id),
        path!("/events/{id}/archive", id),
        path!(
            "/events/{id}/attachments/{attachment_id}",
            id = id,
            attachment_id = attachment_id
        ),
        path!("/events", ?page = 2, ?q = query),
        path!("/invoices/{id}", id),
        path!("/invoices/{id}/archive", id),
        path!(
            "/invoices/{id}/attachments/{attachment_id}",
            id = id,
            attachment_id = attachment_id
        ),
        path!("/invoices", ?page = 2, ?q = query),
        path!("/items/{}/edit", id),
        path!("/items/search", ?q = query),
        path!("/messages/{}/edit", id),
        path!("/messages/search", ?q = query),
        path!("/notifications/{}/edit", id),
        path!("/notifications/search", ?q = query),
        path!("/orders/{}/edit", id),
        path!("/orders/search", ?q = query),
        path!("/payments/{}/edit", id),
        path!("/payments/search", ?q = query),
        path!("/products/{}/edit", id),
        path!("/products/search", ?q = query),
        path!("/projects/{}/edit", id),
        path!("/projects/search", ?q = query),
        path!("/reviews/{}/edit", id),
        path!("/reviews/search", ?q = query),
        path!("/tasks/{}/edit", id),
        path!("/tasks/search", ?q = query),
        path!("/tickets/{}/edit", id),
        path!("/tickets/search", ?q = query),
    ]
}
