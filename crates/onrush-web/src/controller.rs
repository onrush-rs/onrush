#![doc = include_str!("../docs/controllers-routing.md")]

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use crate::extract::Conn;
use onrush_core::Error;

/// A resourceful controller. Override the actions you support; leave the rest.
///
/// Every action takes exactly one parameter: a [`Conn`], the request already
/// unpacked. The state, the session, the path segments, the params and any
/// uploaded files are all on it, and the response helpers close over the session
/// — so an action opens with the work it actually does instead of an extractor
/// preamble. Member actions read their id with `conn.id_for::<R>()?` (`R` is the
/// resource, so the id is a `Uuid` for the default key and an `i64` for an `--id i64`
/// one), which 404s a path segment that doesn't parse as that key.
///
/// Actions are still plain `async fn`s taking an axum extractor, so one can be
/// wired as a standalone route by hand; and `Conn` itself works in any handler,
/// controller or not.
///
/// A typical `create` handles the validation-failure case by re-rendering the form
/// with the user's input (`Field::value_from`) and the per-field errors. Note the
/// single `Result<Response>`: its error type is `onrush_core::Error` — the same
/// error `repo` returns — so `?`, `Err(other)`, and matching
/// `Err(Error::Validation(errors))` all just work:
///
/// ```
/// use onrush::prelude::*;
///
/// # #[derive(Clone, toasty::Model, Resource)]
/// # struct Post {
/// #     #[key] #[auto] id: Uuid,
/// #     #[rush(required, max_length = 140)] title: String,
/// #     #[rush(required)] body: String,
/// # }
/// async fn create(conn: Conn) -> Result<Response> {
///     match conn.repo().create::<Post>(conn.params()).await {
///         Ok(post) => Ok(conn.redirect_flash(
///             &format!("/posts/{}", post.id), Flash::Success, "Created!")),
///         Err(Error::Validation(errors)) => {
///             let form = Form::new("/posts")
///                 .csrf(conn.session().csrf_token())
///                 .field(Field::text("title").value_from(conn.params()).errors(errors.get("title")))
///                 .submit("Save");
///             // `templates/posts/new.html` extends `onrush:layout` and prints `{{ form }}`;
///             // the builder returns a `SafeHtml`, already escaped, so it isn't escaped twice.
///             Ok(conn.render("posts/new.html", context! {
///                 title => "New post",
///                 form => form,
///             }))
///         }
///         Err(other) => Err(other),
///     }
/// }
/// # let _ = create; // proves the signature/body type-check; never called (no live server here)
/// ```
#[allow(unused_variables)]
pub trait Controller: Send + Sync + 'static {
    /// The base path for this resource, e.g. `"/posts"`. Must start with `/` and
    /// not end with one.
    fn base_path() -> &'static str;

    /// `GET /base` — list the collection. Query-string filters (`?page=2&q=…`)
    /// arrive in `conn.params()`.
    fn index(conn: Conn) -> impl std::future::Future<Output = Result<Response, Error>> + Send {
        async { Ok(not_implemented()) }
    }

    /// `GET /base/new` — render the form to create one. Query-string prefills
    /// arrive in `conn.params()`.
    fn new(conn: Conn) -> impl std::future::Future<Output = Result<Response, Error>> + Send {
        async { Ok(not_implemented()) }
    }

    /// `POST /base` — create from `conn.params()` (and `conn.files()`, for a
    /// multipart form).
    fn create(conn: Conn) -> impl std::future::Future<Output = Result<Response, Error>> + Send {
        async { Ok(not_implemented()) }
    }

    /// `GET /base/{id}` — show one. The id is `conn.id_for::<R>()?`.
    fn show(conn: Conn) -> impl std::future::Future<Output = Result<Response, Error>> + Send {
        async { Ok(not_implemented()) }
    }

    /// `GET /base/{id}/edit` — render the form to edit one.
    fn edit(conn: Conn) -> impl std::future::Future<Output = Result<Response, Error>> + Send {
        async { Ok(not_implemented()) }
    }

    /// `PUT`/`PATCH /base/{id}` — persist changes.
    fn update(conn: Conn) -> impl std::future::Future<Output = Result<Response, Error>> + Send {
        async { Ok(not_implemented()) }
    }

    /// `DELETE /base/{id}` — delete one.
    fn destroy(conn: Conn) -> impl std::future::Future<Output = Result<Response, Error>> + Send {
        async { Ok(not_implemented()) }
    }
}

/// The response for an action a controller didn't implement: an empty `501`, which
/// the response pipeline renders as the negotiated (HTML or JSON) error page.
/// Outside a pipeline or `final_router` it stays empty (it used to carry the text
/// "This action is not implemented.").
pub fn not_implemented() -> Response {
    StatusCode::NOT_IMPLEMENTED.into_response()
}
