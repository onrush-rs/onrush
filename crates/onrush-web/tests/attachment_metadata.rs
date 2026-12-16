//! `#[rush(attachment)]` (M-49, Part C task C1): the derive discovers `Option<String>`
//! storage-key columns and overrides `Resource::attachment_fields`/`attachment_key`
//! accordingly. Static metadata only — an instance's `attachment_key` is exercised in
//! Task C2 against a repo-fetched record, so no literal construction of a
//! `toasty::Model` is needed here.

use onrush_orm::Resource;

#[derive(Clone, toasty::Model, Resource)]
struct Doc {
    #[key]
    #[auto]
    id: onrush_orm::uuid::Uuid,
    title: String,
    #[rush(attachment)]
    cover: Option<String>,
}

#[test]
fn attachment_fields_lists_the_marked_column() {
    assert_eq!(Doc::attachment_fields(), &["cover"]);
}

#[test]
fn attachment_column_is_excluded_from_client_params() {
    // `cover` is server-managed: not in the mass-assignable/permitted set.
    assert!(!Doc::permitted().contains(&"cover"));
    assert!(Doc::permitted().contains(&"title"));
}
