//! Asking the running app about itself — `rush dev`'s client for the dev-only
//! endpoint `onrush_web::Onrush::serve` mounts at `GET /__rush/dev/meta` (see
//! `onrush-web`'s `dev_reload` module, which hosts it).
//!
//! One question today: **where does this app load its templates from?** The
//! watcher needs it to split a change into template-only (no rebuild) or source
//! (rebuild), and only the app knows — `.templates(dir)` takes any path. The
//! watcher starts on the scaffold's `templates/` and is corrected from here once
//! the app is up, so the answer comes from the process that actually loads them
//! rather than from a second declaration somewhere that could drift from the
//! first.
//!
//! **A miss is not an error.** Every failure here — the app not listening yet,
//! an app built against an onrush too old to serve this route, an app with no
//! templates at all — leaves `rush dev` on its default and working exactly as it
//! did before this existed. That is why nothing in this module reports anything
//! to the user: the fast path staying un-taken is a missed optimization, never a
//! broken dev server, and a warning about it would be noise on every start
//! against an older app.

use std::path::PathBuf;
use std::time::Duration;

/// Delays between attempts, each relative to the previous one. The probe runs
/// right after the app process is spawned, so the first attempts routinely land
/// before it is listening; this covers roughly a second and a half of startup,
/// comfortably more than a debug binary needs to bind, without the caller
/// awaiting any of it (see `dev::run`, which drives this off the `select!`).
const ATTEMPTS: [Duration; 4] = [
    Duration::ZERO,
    Duration::from_millis(100),
    Duration::from_millis(400),
    Duration::from_millis(1000),
];

/// Ask `base_url` for the app's templates directory.
///
/// `None` means "keep whatever you have" and covers every uninteresting case:
/// the app never came up, it is too old to serve the route (404 — given up on
/// immediately, since retrying cannot change a routing table), or it configured
/// no templates directory at all (`stateless`, or a maud-only app).
pub async fn templates_dir(client: &reqwest::Client, base_url: &str) -> Option<PathBuf> {
    let url = format!("{base_url}/__rush/dev/meta");
    for delay in ATTEMPTS {
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        // Connection refused — most likely not listening yet. Try again.
        let Ok(response) = client.get(&url).send().await else {
            continue;
        };
        // Reached the app and it does not have this route: an older onrush.
        // Retrying is pointless — a running process's routes do not appear
        // later — so stop rather than spending the rest of the schedule.
        if !response.status().is_success() {
            return None;
        }
        let body = response.json::<serde_json::Value>().await.ok()?;
        return body.get("templates")?.as_str().map(PathBuf::from);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shape `onrush-web`'s handler actually serves, parsed the way this
    /// module parses it — the two halves are in different crates, so this pins
    /// the wire contract from this side.
    #[test]
    fn parses_the_templates_path_out_of_the_documented_body() {
        let body: serde_json::Value = serde_json::json!({ "templates": "/app/tpl" });
        assert_eq!(
            body.get("templates")
                .and_then(|v| v.as_str())
                .map(PathBuf::from),
            Some(PathBuf::from("/app/tpl"))
        );
    }

    /// An app with no templates configured reports `null`, which must read as
    /// "keep the default", never as an empty path (which would classify every
    /// change as template-only and stop rebuilding entirely).
    #[test]
    fn a_null_templates_field_yields_nothing_rather_than_an_empty_path() {
        let body: serde_json::Value = serde_json::json!({ "templates": null });
        assert_eq!(
            body.get("templates")
                .and_then(|v| v.as_str())
                .map(PathBuf::from),
            None
        );
    }
}
