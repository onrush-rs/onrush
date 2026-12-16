//! # site — the onrush marketing site
//!
//! Onrush renders its own landing page and feature guide. Both pages use
//! the shared layout and local styles, so they also work offline.
//!
//! Run with `cargo run -p site`, then open <http://localhost:4321>.
//!
//! All the interesting wiring lives in [`site::build_app`] (`src/lib.rs`), so
//! `tests/` can boot the exact same application in-memory. `landing.html`/
//! `features.html` under `templates/` link with `{{ path(...) }}`, so this site's
//! own links ARE verified — see `tests/verified_paths.rs` and the "Verified paths"
//! section of the Controllers & Routing chapter.

use onrush::prelude::*;

#[tokio::main]
async fn main() -> onrush::Result<()> {
    let (app, router) = site::build_app(Config::from_env()?).await?;
    // `routes [--json|--check-templates DIR]` dumps or lints the declared-route
    // table instead of serving — what `rush routes` shells out to. Must run
    // *after* `build_app`: building the router is what populates the registry
    // that `routes!`'s generated fn feeds.
    if let Some(code) = onrush::web::routes::maybe_run_cli() {
        std::process::exit(code);
    }
    app.serve(router).await
}
