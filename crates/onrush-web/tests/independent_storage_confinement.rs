#![cfg(unix)]
use axum::body::Bytes;
use onrush_web::{LocalStorage, Storage};
use std::os::unix::fs::symlink;

#[tokio::test]
async fn replaced_root_and_final_symlink_never_redirect_storage_operations() {
    let base = std::env::temp_dir().join(format!("independent-storage-{}", uuid::Uuid::new_v4()));
    let root = base.join("root");
    let outside = base.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("secret"), b"external-secret").unwrap();
    let storage = LocalStorage::new(&root);
    storage
        .store("initial", Bytes::from_static(b"initial"), None)
        .await
        .unwrap();
    // The adapter pins its root directory object; replacing the pathname cannot
    // redirect an already granted capability to another directory.
    std::fs::rename(&root, base.join("pinned-root")).unwrap();
    symlink(&outside, &root).unwrap();
    assert!(storage.load("secret").await.unwrap().is_none());
    storage
        .store("secret", Bytes::from_static(b"inside"), None)
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(outside.join("secret")).unwrap(),
        b"external-secret"
    );
    assert_eq!(
        std::fs::read(base.join("pinned-root/secret")).unwrap(),
        b"inside"
    );
    // A fresh adapter rejects the symlinked root itself.
    assert!(LocalStorage::new(&root).load("secret").await.is_err());
    // Deletion unlinks only the final directory entry; it never follows it.
    symlink(outside.join("secret"), base.join("pinned-root/final-link")).unwrap();
    assert!(storage.delete("final-link").await.unwrap());
    assert_eq!(
        std::fs::read(outside.join("secret")).unwrap(),
        b"external-secret"
    );
    drop(storage);
    std::fs::remove_dir_all(base).unwrap();
}
