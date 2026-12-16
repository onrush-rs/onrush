//! The binary whose compile is the guard. There is **no** `recursion_limit` attribute here:
//! see the module docs of the library.

use onrush::prelude::*;

#[tokio::main]
async fn main() -> onrush::Result<()> {
    onrush::exit_on_refusal(run().await)
}

async fn run() -> onrush::Result<()> {
    let (app, router) = depth_guard::build_app(Config::from_env()?).await?;
    app.serve(router).await
}
