//! `name = value` arguments to `path!` must use the declared placeholder
//! names in declared order; a wrong name, a wrong order, a half-named call and
//! a wrong arity all answer with the declared names, never a baffling type
//! error from an accidental assignment expression.

async fn show() -> &'static str {
    "show"
}

onrush_web::routes! {
    get "/posts/{post_id}/comments/{id}" => show;
    get "/posts/{id}"                    => show;
}

fn main() {
    // Wrong name.
    let _ = path!("/posts/{post_id}/comments/{id}", post = 1, id = 2);

    // Right names, wrong order.
    let _ = path!("/posts/{post_id}/comments/{id}", id = 2, post_id = 1);

    // Half named.
    let _ = path!("/posts/{post_id}/comments/{id}", post_id = 1, 2);

    // Wrong name on a single placeholder, with a query pair.
    let _ = path!("/posts/{id}", slug = 1, ?page = 2);

    // Wrong arity (named).
    let _ = path!("/posts/{post_id}/comments/{id}", post_id = 1);

    // Half named, positional first: `id = 2` must not parse as an assignment.
    let id = 0;
    let _ = path!("/posts/{post_id}/comments/{id}", 1, id = 2);

    // Names against the normalized spelling.
    let _ = path!("/posts/{}/comments/{}", post_id = 1, id = 2);
}
