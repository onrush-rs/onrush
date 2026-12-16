//! Pool limits: a bounded wait turns pool exhaustion into a retryable 503 (with a hint
//! for the in-memory single-connection pool) instead of a hang or a 500.

use onrush_orm::uuid::Uuid;
use onrush_orm::{DEFAULT_POOL_WAIT, PoolOptions, Repo, Resource, toasty};
use std::{collections::HashMap, time::Duration};

#[derive(Clone, toasty::Model, Resource)]
struct Thing {
    #[key]
    #[auto]
    id: Uuid,
    name: String,
}

#[tokio::test]
async fn exhausted_pool_is_a_503_with_a_hint() {
    let repo = Repo::builder()
        .register::<Thing>()
        .pool(PoolOptions {
            max_size: Some(1),
            wait_timeout: Some(Duration::from_millis(200)),
            ..PoolOptions::default()
        })
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();

    repo.list::<Thing>().await.unwrap();
    let _held = repo.db().connection().await.unwrap();
    let started = std::time::Instant::now();
    let err = repo.list::<Thing>().await.unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(err.status_code(), 503, "{err}");
    assert!(err.to_string().contains("repo.transaction"), "{err}");
}

#[test]
fn the_pool_wait_defaults_to_five_seconds_and_zero_means_unbounded() {
    assert_eq!(DEFAULT_POOL_WAIT, Duration::from_secs(5));
    assert_eq!(PoolOptions::default().wait_timeout, None);
    // `DATABASE_POOL_TIMEOUT=0` is the explicit opt-out.
    let zero: HashMap<String, String> =
        [("DATABASE_POOL_TIMEOUT".to_string(), "0".to_string())].into();
    let o = PoolOptions::from_env_map(&zero).unwrap();
    assert_eq!(o.wait_timeout, Some(Duration::ZERO));
}

#[tokio::test]
async fn an_unset_wait_is_bounded_by_the_default() {
    // No `wait_timeout`: the second connection is refused with a 503 after the 5 s
    // default, not held forever. (Paused time is not available, so this really waits.)
    let repo = Repo::builder()
        .register::<Thing>()
        .pool(PoolOptions {
            max_size: Some(1),
            ..PoolOptions::default()
        })
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let _held = repo.db().connection().await.unwrap();
    let started = std::time::Instant::now();
    let err = repo.list::<Thing>().await.unwrap_err();
    let waited = started.elapsed();
    assert_eq!(err.status_code(), 503, "{err}");
    assert!(
        waited >= Duration::from_secs(4) && waited < Duration::from_secs(8),
        "{waited:?}"
    );
}

#[test]
fn pool_options_parse_env() {
    let map = |pairs: &[(&str, &str)]| -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    };
    assert_eq!(
        PoolOptions::from_env_map(&map(&[])).unwrap(),
        PoolOptions::default()
    );
    let o = PoolOptions::from_env_map(&map(&[
        ("DATABASE_POOL_SIZE", "8"),
        ("DATABASE_POOL_TIMEOUT", " 5 "),
    ]))
    .unwrap();
    assert_eq!(o.max_size, Some(8));
    assert_eq!(o.wait_timeout, Some(Duration::from_secs(5)));
    for bad in [
        ("DATABASE_POOL_SIZE", "0"),
        ("DATABASE_POOL_TIMEOUT", "soon"),
        ("DATABASE_POOL_TIMEOUT", "-1"),
    ] {
        let err = PoolOptions::from_env_map(&map(&[bad])).unwrap_err();
        // Plain advice for `main` and the `db` commands: no `BadRequest(..)` or `Internal(..)`.
        assert!(err.is_refusal(), "{err:?}");
        let debug = format!("{err:?}");
        assert!(debug.starts_with(bad.0), "{debug}");
    }
}
