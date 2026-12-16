//! Router conveniences layered over `axum::Router`.
//!
//! rush doesn't replace axum's router — it's excellent — it just adds the one thing
//! a Phoenix-shaped framework needs: [`RouterExt::resources`], which expands a
//! [`Controller`] into the seven RESTful routes. Everything else (custom routes,
//! nesting, layers) is plain axum.

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, get};
use tower::{ServiceBuilder, ServiceExt};
use tower_http::services::ServeDir;

use crate::controller::{Controller, not_implemented};
use crate::extract::Conn;
use crate::state::AppState;

/// The concrete router type rush apps build: an axum router carrying [`AppState`].
pub type AppRouter = Router<AppState>;

/// Extension methods on `Router<AppState>`.
pub trait RouterExt {
    /// Mount a [`Controller`]'s seven RESTful actions under its
    /// [`base_path`](Controller::base_path).
    fn resources<C: Controller>(self) -> Self;

    /// Mount a [`Controller`]'s seven RESTful actions **under a parent resource**:
    /// `nested_resources::<CommentsController>("/posts", "post_id")` wires
    /// `/posts/{post_id}/comments`, `/posts/{post_id}/comments/new`,
    /// `/posts/{post_id}/comments/{id}` and `/posts/{post_id}/comments/{id}/edit`.
    ///
    /// `C::base_path()` is the child's own segment (`"/comments"`), relative to the parent;
    /// `parent_base` is the parent's [`base_path`](Controller::base_path) and `param` the
    /// placeholder naming the parent's id (`routes!` derives it: `/posts` → `post_id`). The
    /// router only matches the URL: the child controller loads the parent with
    /// `Conn::parent`, so the actor's read scope decides whether the parent exists.
    fn nested_resources<C: Controller>(self, parent_base: &str, param: &str) -> Self;

    /// Mount the **derived HTML** pages of resource `R` under `base`: the seven RESTful routes
    /// served by [`ResourcePages`](crate::crud::ResourcePages) `P` (use
    /// [`DefaultPages`](crate::crud::DefaultPages) for the built-in pages), plus
    /// `POST {base}/{id}/{action}` for each typed action in `actions`
    /// (`&[Post::ACTION_PUBLISH]`).
    ///
    /// `routes!`'s `resources "/posts" => derived Post { actions publish; };` expands to this
    /// (and adds the compile-time checks and the `path!` arms); call it directly to wire the
    /// same thing by hand. `base` must start with `/`, not end with one and have no
    /// placeholders. **Panics at router build** (so at boot, never per request) when a listed
    /// action is not a typed action of `R` or its `#[action(edges(..))]` leaves out `html`.
    /// `routes!` makes both a compile error instead. See [`crud`](crate::crud) for what the pages
    /// do, who may do it, and the template contract.
    fn derived_resources<R, P>(
        self,
        base: &'static str,
        actions: &[onrush_orm::ActionRef<R>],
    ) -> Self
    where
        R: onrush_orm::Resource + onrush_orm::Actions + serde::Serialize,
        P: crate::crud::ResourcePages<R>;

    /// [`derived_resources`](Self::derived_resources) with a list that may mix member and
    /// **collection** actions (`AnyActionRef::from(Post::ACTION_DRAFT)`): a collection action is
    /// `POST {base}/{name}`, and its button is on the index page. What `routes!` expands to.
    /// The same panics (an unknown action, one that leaves out `html`).
    fn derived_resources_any<R, P>(
        self,
        base: &'static str,
        actions: &[onrush_orm::AnyActionRef<R>],
    ) -> Self
    where
        R: onrush_orm::Resource + onrush_orm::Actions + serde::Serialize,
        P: crate::crud::ResourcePages<R>;

    /// [`derived_resources_any`](Self::derived_resources_any) with **`live;`**. The index page and
    /// the show page open a change stream (`GET {base}/live`, `GET {base}/{id}/live`). They
    /// refresh when a committed write changes what the viewer sees. `routes!` expands
    /// `derived Post { live; }` to this call. See [`crud::live`](crate::crud::live).
    fn derived_resources_live_any<R, P>(
        self,
        base: &'static str,
        actions: &[onrush_orm::AnyActionRef<R>],
    ) -> Self
    where
        R: onrush_orm::Resource + onrush_orm::Actions + serde::Serialize,
        P: crate::crud::ResourcePages<R>;

    /// [`derived_nested_resources`](Self::derived_nested_resources) with a list that may mix
    /// member and collection actions (see [`derived_resources_any`](Self::derived_resources_any)).
    fn derived_nested_resources_any<R, P>(
        self,
        parent_base: &'static str,
        param: &'static str,
        base: &'static str,
        actions: &[onrush_orm::AnyActionRef<R>],
    ) -> Self
    where
        R: onrush_orm::Resource + onrush_orm::Actions + serde::Serialize,
        P: crate::crud::ResourcePages<R>;

    /// [`derived_nested_resources_any`](Self::derived_nested_resources_any) with **`live;`**.
    /// The child's index page and show page open a change stream
    /// (`GET {parent_base}/{param}{base}/live` and `…/{id}/live`). The index stream listens on
    /// the parent topic of its own parent, not on the whole table. `routes!` expands
    /// `resources "/comments" => derived Comment { live; }` inside a parent's block to this
    /// call. See [`crud::live`](crate::crud::live).
    fn derived_nested_resources_live_any<R, P>(
        self,
        parent_base: &'static str,
        param: &'static str,
        base: &'static str,
        actions: &[onrush_orm::AnyActionRef<R>],
    ) -> Self
    where
        R: onrush_orm::Resource + onrush_orm::Actions + serde::Serialize,
        P: crate::crud::ResourcePages<R>;

    /// [`derived_resources`](Self::derived_resources) for a resource with a `#[rush(parent)]`
    /// column, mounted **nested**: `{parent_base}/{{param}}{base}` (what `routes!` expands a
    /// derived child inside a parent's `{ … }` block to). Every page loads the parent first
    /// under the parent's own read scope (a hidden or missing parent is a `404`), lists with
    /// the foreign key as a filter, reads members with a foreign-key match, and stamps the key
    /// on create. Panics when `R` has no `#[rush(parent)]` column.
    fn derived_nested_resources<R, P>(
        self,
        parent_base: &'static str,
        param: &'static str,
        base: &'static str,
        actions: &[onrush_orm::ActionRef<R>],
    ) -> Self
    where
        R: onrush_orm::Resource + onrush_orm::Actions + serde::Serialize,
        P: crate::crud::ResourcePages<R>;

    /// Serve files from a directory under `mount` (e.g.
    /// `.static_files("/static", "public")`). Use it to serve a built Tailwind
    /// stylesheet, a vendored htmx, images, etc.
    fn static_files(self, mount: &str, dir: impl AsRef<std::path::Path>) -> Self;

    /// In production, serve the current and retained files built by `rush assets digest`.
    /// Without a build, and always in development, hash source files at boot.
    fn static_assets(
        self,
        mount: &str,
        dir: impl AsRef<std::path::Path>,
        environment: onrush_core::Environment,
    ) -> onrush_core::Result<Self>
    where
        Self: Sized;

    /// Like [`static_files`](Self::static_files), but **fingerprinted** for
    /// production caching. Every file under `dir` is content-hashed at boot and
    /// registered, so [`asset`](onrush_view::assets::asset) — and, automatically, the
    /// layout's self-hosted stylesheet/htmx URLs and the `asset()` template global —
    /// return a content-hashed URL (`/static/app-1a2b3c4d.css`). Those hashed URLs are
    /// served `Cache-Control: public, max-age=31536000, immutable`, so browsers cache
    /// them for a year and never revalidate; a content change mints a new hash (hence
    /// a new URL), busting the cache exactly when — and only when — the bytes change.
    ///
    /// The file on disk keeps its plain name (the hash lives only in the URL), so no
    /// build step or file renaming is needed. A request for the plain, un-hashed URL
    /// is still served (without the immutable header), so nothing 404s during a deploy.
    fn fingerprinted_static(self, mount: &str, dir: impl AsRef<std::path::Path>) -> Self;

    /// Like [`fingerprinted_static`](Self::fingerprinted_static), but resolves
    /// `asset()` URLs from a manifest file **written ahead of time** (by
    /// [`onrush_view::assets::write_manifest`] or `rush assets fingerprint`) instead
    /// of hashing every file in `dir` at boot. The files still have to be present in
    /// `dir` — this only skips re-reading and re-hashing their bytes on every
    /// restart, which matters once `dir` holds enough files (or big enough ones)
    /// that walking it becomes measurable boot-time work, and an immutable deploy
    /// already knows the manifest a build produced is correct.
    ///
    /// A missing or unreadable manifest is not fatal — same as a missing `dir` for
    /// [`fingerprinted_static`](Self::fingerprinted_static) — it just means nothing
    /// extra is registered (a dev warning names the path). For assets that aren't
    /// served by this app at all (a CDN — see
    /// [`onrush_view::assets::hosted_at`]), don't call this or
    /// [`fingerprinted_static`](Self::fingerprinted_static); call
    /// [`onrush_view::assets::load_manifest`] directly instead, which registers the
    /// URL mapping without mounting any route.
    fn fingerprinted_static_with_manifest(
        self,
        mount: &str,
        dir: impl AsRef<std::path::Path>,
        manifest_path: impl AsRef<std::path::Path>,
    ) -> Self;

    /// Mount the observability endpoints `GET /health` (JSON probe) and
    /// `GET /metrics` (Prometheus). Equivalent to merging
    /// [`observe::observability_router`](crate::observe::observability_router).
    fn observability(self) -> Self;
}

impl RouterExt for AppRouter {
    fn resources<C: Controller>(self) -> Self {
        mount_resources::<C>(self, "")
    }

    fn nested_resources<C: Controller>(self, parent_base: &str, param: &str) -> Self {
        mount_resources::<C>(self, &format!("{parent_base}/{{{param}}}"))
    }

    fn derived_resources<R, P>(
        self,
        base: &'static str,
        actions: &[onrush_orm::ActionRef<R>],
    ) -> Self
    where
        R: onrush_orm::Resource + onrush_orm::Actions + serde::Serialize,
        P: crate::crud::ResourcePages<R>,
    {
        let actions: Vec<_> = actions.iter().map(|a| (*a).into()).collect();
        crate::crud::mount_derived::<R, P>(self, base, &actions, false)
    }
    fn derived_resources_any<R, P>(
        self,
        base: &'static str,
        actions: &[onrush_orm::AnyActionRef<R>],
    ) -> Self
    where
        R: onrush_orm::Resource + onrush_orm::Actions + serde::Serialize,
        P: crate::crud::ResourcePages<R>,
    {
        crate::crud::mount_derived::<R, P>(self, base, actions, false)
    }
    fn derived_resources_live_any<R, P>(
        self,
        base: &'static str,
        actions: &[onrush_orm::AnyActionRef<R>],
    ) -> Self
    where
        R: onrush_orm::Resource + onrush_orm::Actions + serde::Serialize,
        P: crate::crud::ResourcePages<R>,
    {
        crate::crud::mount_derived::<R, P>(self, base, actions, true)
    }
    fn derived_nested_resources_any<R, P>(
        self,
        parent_base: &'static str,
        param: &'static str,
        base: &'static str,
        actions: &[onrush_orm::AnyActionRef<R>],
    ) -> Self
    where
        R: onrush_orm::Resource + onrush_orm::Actions + serde::Serialize,
        P: crate::crud::ResourcePages<R>,
    {
        crate::crud::mount_derived_nested::<R, P>(self, parent_base, param, base, actions, false)
    }
    fn derived_nested_resources_live_any<R, P>(
        self,
        parent_base: &'static str,
        param: &'static str,
        base: &'static str,
        actions: &[onrush_orm::AnyActionRef<R>],
    ) -> Self
    where
        R: onrush_orm::Resource + onrush_orm::Actions + serde::Serialize,
        P: crate::crud::ResourcePages<R>,
    {
        crate::crud::mount_derived_nested::<R, P>(self, parent_base, param, base, actions, true)
    }
    fn derived_nested_resources<R, P>(
        self,
        parent_base: &'static str,
        param: &'static str,
        base: &'static str,
        actions: &[onrush_orm::ActionRef<R>],
    ) -> Self
    where
        R: onrush_orm::Resource + onrush_orm::Actions + serde::Serialize,
        P: crate::crud::ResourcePages<R>,
    {
        let actions: Vec<_> = actions.iter().map(|a| (*a).into()).collect();
        crate::crud::mount_derived_nested::<R, P>(self, parent_base, param, base, &actions, false)
    }

    fn static_files(self, mount: &str, dir: impl AsRef<std::path::Path>) -> Self {
        // `ServeDir` already rejects `..` traversal, but it happily serves **dotfiles**
        // (`.env`, `.git/config`, …) if they're in the directory. tower-http 0.6 has no
        // toggle for that, so we guard the service: any request whose path contains a
        // dot-prefixed segment is a `404` before it reaches the filesystem.
        //
        // Note: `ServeDir` still *follows symlinks*. Don't symlink secrets into a served
        // directory — point `static_files` at a directory that contains only public assets.
        // Pin the request body to axum's `Body` so the response-body mapping isn't
        // ambiguous (ServeDir is generic over the request body type).
        let serve =
            ServiceExt::<Request>::map_response(ServeDir::new(dir), |res| res.map(Body::new));
        let guarded = ServiceBuilder::new()
            .layer(axum::middleware::from_fn(reject_dotfiles))
            .service(serve);
        self.nest_service(mount, guarded)
    }

    fn static_assets(
        self,
        mount: &str,
        dir: impl AsRef<std::path::Path>,
        environment: onrush_core::Environment,
    ) -> onrush_core::Result<Self> {
        use onrush_view::assets::digest;
        let dir = dir.as_ref();
        if environment.is_prod()
            && let Some(paths) = digest::load(mount, dir).map_err(|e| {
                onrush_core::Error::refusal(format!(
                    "cannot load asset digest in {}: {e}",
                    dir.display()
                ))
            })?
        {
            let files = dir.join(digest::DIRECTORY).join("files");
            let serve = ServeDir::new(files)
                .precompressed_gzip()
                .precompressed_br()
                .fallback(ServeDir::new(dir));
            return Ok(mount_assets(
                self,
                mount,
                paths,
                ServiceExt::<Request>::map_response(serve, |res| res.map(Body::new)),
            ));
        }
        Ok(self.fingerprinted_static(mount, dir))
    }

    fn fingerprinted_static(self, mount: &str, dir: impl AsRef<std::path::Path>) -> Self {
        let dir = dir.as_ref();
        // Hash every file now and register it, so `asset()` resolves the hashed URL.
        // The returned reverse map lets the handler map a hashed request back to the
        // file on disk. A missing/unreadable dir is not fatal — serve nothing extra.
        let reverse = onrush_view::assets::fingerprint_dir(mount, dir).unwrap_or_else(|e| {
            tracing::warn!(dir = %dir.display(), error = %e, "fingerprinted_static: could not read the asset directory");
            std::collections::HashMap::new()
        });
        mount_fingerprinted(self, mount, dir, reverse)
    }

    fn fingerprinted_static_with_manifest(
        self,
        mount: &str,
        dir: impl AsRef<std::path::Path>,
        manifest_path: impl AsRef<std::path::Path>,
    ) -> Self {
        let dir = dir.as_ref();
        let manifest_path = manifest_path.as_ref();
        // Trust a manifest written ahead of time instead of hashing `dir` now — same
        // "not fatal" fallback as `fingerprinted_static` on a missing/unreadable dir.
        let reverse =
            onrush_view::assets::load_manifest(mount, manifest_path).unwrap_or_else(|e| {
                tracing::warn!(
                    manifest = %manifest_path.display(),
                    error = %e,
                    "fingerprinted_static_with_manifest: could not read the asset manifest"
                );
                std::collections::HashMap::new()
            });
        mount_fingerprinted(self, mount, dir, reverse)
    }

    fn observability(self) -> Self {
        self.merge(crate::observe::observability_router())
    }
}

/// Reject any request whose path has a dot-prefixed segment (e.g. `.env`, `.git`), so a
/// stray dotfile in a served directory is never exposed.
///
/// The guard reads the path **exactly the way `ServeDir` does**: percent-decoded once,
/// then split into segments. Checking the raw path instead would let an encoded
/// separator hide a leading dot from us — `/config%2f.env` looks like a single harmless
/// segment, but `ServeDir` decodes it to `config/.env` and serves the secret. Both sides
/// have to agree on where the segment boundaries are, so decoding (not merely
/// normalizing `%2e`) is what closes the gap.
async fn reject_dotfiles(req: Request, next: Next) -> Response {
    if has_dot_segment(req.uri().path().as_bytes()) {
        // Empty body on purpose: the pipeline restyles an empty 404 into the negotiated
        // (HTML or JSON, localized) error page; a text body would pass through unstyled.
        return StatusCode::NOT_FOUND.into_response();
    }
    next.run(req).await
}

/// Percent-decode `path` in a single pass — the same decoding `ServeDir` applies before
/// resolving a file: `%` followed by two hex digits becomes that byte, anything else is
/// literal — and report whether any resulting segment starts with a `.`.
///
/// Works on bytes rather than `str`, so a path that doesn't decode to valid UTF-8 is
/// still inspected (`ServeDir` 404s those anyway) and multi-byte characters can't be
/// mistaken for separators. Splits on `\` as well as `/` because Windows path parsing —
/// which is what `ServeDir` feeds the decoded path into — treats both as separators.
fn has_dot_segment(path: &[u8]) -> bool {
    let mut decoded = Vec::with_capacity(path.len());
    let mut i = 0;
    while i < path.len() {
        let byte = if path[i] == b'%' {
            match (
                path.get(i + 1).and_then(hex_digit),
                path.get(i + 2).and_then(hex_digit),
            ) {
                (Some(hi), Some(lo)) => {
                    i += 2;
                    (hi << 4) | lo
                }
                // A stray `%` (or one not followed by two hex digits) stays literal.
                _ => path[i],
            }
        } else {
            path[i]
        };
        decoded.push(byte);
        i += 1;
    }
    decoded
        .split(|&b| b == b'/' || b == b'\\')
        .any(|seg| seg.first() == Some(&b'.'))
}

/// The numeric value of an ASCII hex digit, or `None` if it isn't one.
fn hex_digit(b: &u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Mount the guarded, fingerprint-aware service both
/// [`RouterExt::fingerprinted_static`] and
/// [`RouterExt::fingerprinted_static_with_manifest`] build under `mount` — they
/// differ only in how `reverse` (hashed-relative-path → original-relative-path) was
/// obtained: hashing `dir` now, or trusting a manifest written earlier.
fn mount_fingerprinted(
    router: AppRouter,
    mount: &str,
    dir: &std::path::Path,
    reverse: std::collections::HashMap<String, String>,
) -> AppRouter {
    let serve = ServiceExt::<Request>::map_response(ServeDir::new(dir), |res| res.map(Body::new));
    mount_assets(router, mount, reverse, serve)
}

fn mount_assets<S>(
    router: AppRouter,
    mount: &str,
    reverse: std::collections::HashMap<String, String>,
    serve: S,
) -> AppRouter
where
    S: tower::Service<Request, Response = Response, Error = std::convert::Infallible>
        + Clone
        + Send
        + Sync
        + 'static,
    S::Future: Send + 'static,
{
    let resolver = std::sync::Arc::new(reverse);
    let guarded = ServiceBuilder::new()
        .layer(axum::middleware::from_fn(reject_dotfiles))
        .layer(axum::middleware::from_fn(
            move |req: Request, next: Next| {
                let resolver = resolver.clone();
                async move { resolve_fingerprint(resolver, req, next).await }
            },
        ))
        .service(serve);
    router.nest_service(mount, guarded)
}

/// The [`fingerprinted_static`](RouterExt::fingerprinted_static) resolver: if the
/// request path (mount already stripped by `nest_service`) is a known content-hashed
/// name, rewrite it to the real file on disk and mark the response `immutable`. A
/// plain, un-hashed request falls through untouched (served, but not immutable).
async fn resolve_fingerprint(
    reverse: std::sync::Arc<std::collections::HashMap<String, String>>,
    mut req: Request,
    next: Next,
) -> Response {
    let rel = req.uri().path().trim_start_matches('/');
    let original = reverse.get(rel).cloned();
    if let Some(original) = &original {
        // Serve the real file for the hashed URL.
        if let Ok(uri) = format!("/{original}").parse::<axum::http::Uri>() {
            *req.uri_mut() = uri;
        }
    }
    let mut res = next.run(req).await;
    if original.is_some() && res.status().is_success() {
        res.headers_mut().append(
            axum::http::header::VARY,
            axum::http::HeaderValue::from_static("Accept-Encoding"),
        );
        // Content-addressed URL ⇒ safe to cache forever without revalidation.
        res.headers_mut().insert(
            axum::http::header::CACHE_CONTROL,
            axum::http::HeaderValue::from_static("public, max-age=31536000, immutable"),
        );
    }
    res
}

/// Wire `C`'s four route shapes with `prefix` in front of its own `base_path()` (empty for a
/// top-level resource, `/posts/{post_id}` for a nested one).
fn mount_resources<C: Controller>(router: AppRouter, prefix: &str) -> AppRouter {
    let child = C::base_path();
    let base = format!("{prefix}{child}");
    let base = base.as_str();
    let member = format!("{base}/{{id}}");
    let edit = format!("{base}/{{id}}/edit");
    let new = format!("{base}/new");

    // Collection: GET (index) + POST (create).
    let collection: MethodRouter<AppState> = get(C::index).post(C::create);

    // Member: real verbs for API/htmx clients, plus a POST dispatcher so plain
    // HTML forms can reach PUT/PATCH/DELETE through a `_method` field. The
    // dispatch happens here (at the route) rather than in middleware, because
    // `Router::layer` middleware runs after routing and can't re-target a route.
    let member_routes: MethodRouter<AppState> = get(C::show)
        .post(member_dispatch::<C>)
        .put(C::update)
        .patch(C::update)
        .delete(C::destroy);

    // Record the generated routes so `onrush-introspect`'s `list_routes` can see them.
    let name = child.trim_start_matches('/');
    crate::routes::register(
        "GET,POST",
        base,
        "controller",
        format!("{name} index/create"),
    );
    crate::routes::register("GET", &new, "controller", format!("{name} new"));
    crate::routes::register(
        "GET,PUT,PATCH,DELETE",
        &member,
        "controller",
        format!("{name} show/update/destroy"),
    );
    crate::routes::register("GET", &edit, "controller", format!("{name} edit"));

    router
        .route(base, collection)
        .route(&new, get(C::new))
        .route(&member, member_routes)
        .route(&edit, get(C::edit))
}

/// Translate a `POST /resource/{id}` carrying `_method=PUT|PATCH|DELETE` into the
/// corresponding controller action.
///
/// A bare `POST` with **no** `_method` override is rejected with `405` rather than
/// silently treated as an update: rush's form helper always emits `_method` for
/// PUT/PATCH/DELETE, so a missing override means the request didn't come from a rush
/// form — and "a stray POST to `/posts/1` mutates the record" is exactly the surprise
/// we don't want. An unrecognized value yields `501`.
async fn member_dispatch<C: Controller>(conn: Conn) -> Result<Response, onrush_core::Error> {
    let method = conn
        .params()
        .get(onrush_view::form::METHOD_FIELD)
        .map(|s| s.to_ascii_uppercase());
    match method.as_deref() {
        Some("DELETE") => C::destroy(conn).await,
        Some("PUT") | Some("PATCH") => C::update(conn).await,
        // Empty body on purpose: the pipeline renders the negotiated (HTML or JSON)
        // 405 page around it. RFC 9110: a 405 must advertise the accepted methods.
        None => Ok((
            StatusCode::METHOD_NOT_ALLOWED,
            [(axum::http::header::ALLOW, "GET, POST, PUT, PATCH, DELETE")],
        )
            .into_response()),
        Some(_) => Ok(not_implemented()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::AppState;
    use onrush_core::Config;
    use onrush_orm::Repo;
    use onrush_pubsub::PubSub;

    /// Removes a temp directory when dropped, so the test cleans up even if an
    /// assertion panics mid-way.
    struct TempDir(std::path::PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn static_files_serves_assets_but_hides_dotfiles() {
        // A unique temp dir with a public asset and a secret dotfile.
        let dir = onrush_test::unique_temp_dir("static-test");
        let _cleanup = TempDir(dir.clone());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("app.css"), "body{}").unwrap();
        std::fs::write(dir.join(".env"), "SECRET=1").unwrap();
        // …and the same pair one level down, to exercise nested paths.
        std::fs::create_dir_all(dir.join("config")).unwrap();
        std::fs::write(dir.join("config").join("theme.css"), "body{}").unwrap();
        std::fs::write(dir.join("config").join(".env"), "SECRET=2").unwrap();

        let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
        let state = AppState::new(&Config::for_test(), repo, PubSub::new());
        let app = Router::new()
            .static_files("/static", &dir)
            .with_state(state);

        let get = |uri: &str| {
            app.clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        };

        // A normal asset is served…
        assert_eq!(
            get("/static/app.css").await.unwrap().status(),
            StatusCode::OK
        );
        // …but a dotfile that exists on disk is hidden (404)…
        assert_eq!(
            get("/static/.env").await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
        // …including via a percent-encoded dot.
        assert_eq!(
            get("/static/%2eenv").await.unwrap().status(),
            StatusCode::NOT_FOUND
        );

        // A nested asset is served…
        assert_eq!(
            get("/static/config/theme.css").await.unwrap().status(),
            StatusCode::OK
        );
        // …a nested dotfile is not…
        assert_eq!(
            get("/static/config/.env").await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
        // …and neither is one whose separator is percent-encoded, which `ServeDir`
        // decodes back into a path separator before it resolves the file.
        for uri in [
            "/static/config%2f.env",
            "/static/config%2F.env",
            "/static/config%2f%2eenv",
            "/static/config%5c.env",
        ] {
            assert_eq!(
                get(uri).await.unwrap().status(),
                StatusCode::NOT_FOUND,
                "{uri} must not reach the filesystem"
            );
        }
        // An encoded separator in front of a *public* file still works, so the guard
        // rejects the dotfile rather than the encoding.
        assert_eq!(
            get("/static/config%2ftheme.css").await.unwrap().status(),
            StatusCode::OK
        );

        // `_cleanup` removes the temp dir on drop.
    }

    #[tokio::test]
    async fn fingerprinted_static_hashes_urls_and_caches_immutably() {
        let dir = onrush_test::unique_temp_dir("fp-test");
        let _cleanup = TempDir(dir.clone());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("app.css"), "body{color:red}").unwrap();

        // A distinct mount keeps the process-global manifest clear of other tests.
        let mount = format!("/fp{}", std::process::id());
        let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
        let state = AppState::new(&Config::for_test(), repo, PubSub::new());
        let app = Router::new()
            .fingerprinted_static(&mount, &dir)
            .with_state(state);
        let get = |uri: String| {
            app.clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        };

        // asset() now yields a hashed URL under our mount.
        let hashed = onrush_view::assets::asset(&format!("{mount}/app.css"));
        assert!(
            hashed.contains("/app-") && hashed.ends_with(".css"),
            "{hashed}"
        );
        assert_ne!(hashed, format!("{mount}/app.css"));

        // The hashed URL serves the file AND is cached immutably for a year.
        let resp = get(hashed.clone()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let cache = resp
            .headers()
            .get(axum::http::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(cache.contains("immutable"), "cache-control was {cache:?}");
        assert!(
            cache.contains("max-age=31536000"),
            "cache-control was {cache:?}"
        );

        // The plain (un-hashed) URL still serves during a deploy, but NOT immutable.
        let plain = get(format!("{mount}/app.css")).await.unwrap();
        assert_eq!(plain.status(), StatusCode::OK);
        let plain_cache = plain
            .headers()
            .get(axum::http::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            !plain_cache.contains("immutable"),
            "plain URL must not be immutable"
        );

        // A wrong hash is a plain 404 (no such file, and not in the manifest).
        let bogus = get(format!("{mount}/app-deadbeefdeadbeef.css"))
            .await
            .unwrap();
        assert_eq!(bogus.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn fingerprinted_static_with_manifest_serves_without_rehashing() {
        let dir = onrush_test::unique_temp_dir("fpm-test");
        let _cleanup = TempDir(dir.clone());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("app.js"), "console.log(1)").unwrap();

        // A distinct mount keeps the process-global manifest clear of other tests.
        let mount = format!("/fpm{}", std::process::id());
        let manifest_path = dir.join("manifest.json");
        // Precompute the manifest the way `rush assets fingerprint` (or an earlier
        // boot's `fingerprinted_static`) would, then throw away the in-process
        // registration so this test genuinely exercises loading it back from disk.
        onrush_view::assets::fingerprint_dir(&mount, &dir).unwrap();
        let expected_hashed = onrush_view::assets::asset(&format!("{mount}/app.js"));
        onrush_view::assets::write_manifest(&mount, &manifest_path).unwrap();
        // A second, distinct mount name so `fingerprinted_static_with_manifest` below
        // is genuinely the only thing that populates it — proof it doesn't re-hash.
        let loaded_mount = format!("{mount}-loaded");

        let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
        let state = AppState::new(&Config::for_test(), repo, PubSub::new());
        let app = Router::new()
            .fingerprinted_static_with_manifest(&loaded_mount, &dir, &manifest_path)
            .with_state(state);
        let get = |uri: String| {
            app.clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        };

        // The loaded mount resolves to the exact same hashed name the original
        // fingerprinting produced.
        let hashed = onrush_view::assets::asset(&format!("{loaded_mount}/app.js"));
        assert_eq!(hashed, expected_hashed.replace(&mount, &loaded_mount));

        // …and serves the real file, immutably cached.
        let resp = get(hashed).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let cache = resp
            .headers()
            .get(axum::http::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(cache.contains("immutable"), "cache-control was {cache:?}");
    }
}
