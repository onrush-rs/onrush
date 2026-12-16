//! Render the real site with no socket or database. The book is built alongside it.
use onrush::prelude::Config;
use onrush_test::TestClient;
use std::{fs, path::PathBuf};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let output = PathBuf::from(std::env::args_os().nth(1).expect("output directory"));
    fs::create_dir_all(&output)?;
    let (app, routes) = site::build_app(Config::for_test()).await?;
    let state = app.state().clone();
    let client = TestClient::from_final(app.final_router(routes).await?, state);

    for (route, file) in [("/", "index.html"), ("/features", "features.html")] {
        let response = client.get(route).await;
        response.assert_ok();
        // Keep links relative for project Pages, a custom domain and an unzipped preview.
        // Match only href attributes so the Rust code samples stay intact.
        let mut html = response.text();
        for (path, target) in [("/features", "features.html"), ("/", "index.html")] {
            for end in ['"', '#'] {
                html = html.replace(
                    &format!("href=\"{path}{end}"),
                    &format!("href=\"{target}{end}"),
                );
            }
        }
        for chapter in ["getting-started", "beta", "tutorial/editor-review", "mcp"] {
            html = html.replace(
                &format!(
                    "href=\"https://github.com/onrush-rs/onrush/blob/main/docs/src/{chapter}.md\""
                ),
                &format!("href=\"book/{chapter}.html\""),
            );
        }
        fs::write(output.join(file), html)?;
    }
    Ok(())
}
