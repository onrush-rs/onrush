//! The blog binary. It serves the app that `blog::build_app` builds (see `src/lib.rs`).
//! The tests drive the same `build_app` in memory.

use onrush::prelude::*;

#[tokio::main]
async fn main() -> onrush::Result<()> {
    // A refusal (bad variable, placeholder secret, ..) prints as `error: <advice>` and exits 1.
    onrush::exit_on_refusal(run().await)
}

async fn run() -> onrush::Result<()> {
    // A `db` command needs no cookie secret, so this runs before `Config::from_env`. It
    // connects through `connect_repo`: the same repo (and pool limits) as the server.
    if let Some(code) =
        onrush::orm::migrations::maybe_run_cli_with(
            |url| async move { blog::connect_repo(&url).await },
        )
        .await?
    {
        std::process::exit(code);
    }
    let config = Config::from_env()?;
    let (app, router) = blog::build_app(config).await?;

    // `cargo run -p blog -- routes [--json]` prints the route registry, and
    // `routes --check-templates` lints `templates/**`'s static links against the
    // declared-route table, instead of serving (`rush routes` routes through
    // this for a scaffolded app; the blog wires it by hand since it predates
    // the scaffold). Must run *after* `build_app` — building the router is
    // what populates the registry `routes!`'s generated fn feeds.
    if let Some(code) = onrush::web::routes::maybe_run_cli() {
        std::process::exit(code);
    }

    // Distributed pub/sub, opt-in behind `--features cluster`. This is the *entire*
    // wiring: start a `ClusterNode` against the app's `PubSub` before serving and shut
    // it down after. With it, the very same `socket.broadcast(...)` that drives live
    // reactions now reaches every node sharing `ONRUSH_CLUSTER_SECRET` — so opening the
    // same post on two *different* nodes updates both at once, no app code changed.
    // `ClusterConfig::from_env` reads the `ONRUSH_CLUSTER_*` vars; with clustering
    // disabled (the default) `start` is a no-op that registers no forwarder, so the
    // blog stays a single node. Note onrush-web itself never sees iroh: the dependency
    // enters only through this app's optional `cluster` feature.
    #[cfg(feature = "cluster")]
    {
        let cluster = onrush::cluster::ClusterNode::start(
            onrush::cluster::ClusterConfig::from_env()?,
            app.pubsub().clone(),
        )
        .await?;
        // Print our cluster address so a second node can bootstrap off it: gossip
        // membership needs one reachable peer's id to join the swarm.
        if let Some(id) = cluster.endpoint_id() {
            println!("cluster node id: {id}");
            println!("  another node joins with: ONRUSH_CLUSTER_SEEDS={id}");
        }
        app.serve(router).await?;
        cluster.shutdown().await;
        Ok(())
    }
    #[cfg(not(feature = "cluster"))]
    app.serve(router).await
}
