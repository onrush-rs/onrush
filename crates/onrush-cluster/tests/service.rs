//! `ClusterNode::service` runs the node as a background service: a disabled config
//! is a no-op that starts and stops cleanly, and an enabled one stops within its deadline.

use std::time::Duration;

use onrush_cluster::{ClusterConfig, ClusterNode};
use onrush_core::service::Service;
use onrush_pubsub::PubSub;

fn config(enabled: bool, key: &std::path::Path) -> ClusterConfig {
    ClusterConfig {
        enabled,
        secret: b"service-test-secret-service-test-secret".to_vec(),
        seeds: Vec::new(),
        key_path: key.to_path_buf(),
        address_lookup: Some(Default::default()),
    }
}

#[tokio::test]
async fn a_disabled_node_starts_and_stops_as_a_service() {
    let dir = onrush_test::unique_temp_dir("cluster-service");
    std::fs::create_dir_all(&dir).unwrap();
    let service = ClusterNode::service(config(false, &dir.join("k")), PubSub::new());
    assert_eq!(service.name(), "cluster");
    assert!(
        !service.enabled(),
        "a disabled config reports a disabled service"
    );
    let running = Box::new(service).start().await.unwrap();
    running.shutdown(Duration::from_secs(1)).await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn an_enabled_node_stops_cleanly_through_the_service() {
    let dir = onrush_test::unique_temp_dir("cluster-service-on");
    std::fs::create_dir_all(&dir).unwrap();
    let service = ClusterNode::service(config(true, &dir.join("k")), PubSub::new());
    assert!(service.enabled());
    let running = Box::new(service).start().await.unwrap();
    tokio::time::timeout(
        Duration::from_secs(10),
        running.shutdown(Duration::from_secs(5)),
    )
    .await
    .expect("cluster shutdown returns");
    let _ = std::fs::remove_dir_all(&dir);
}
