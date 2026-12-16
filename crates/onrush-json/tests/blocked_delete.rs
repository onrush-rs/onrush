//! R3-B2 on the JSON edge: deleting a row that other rows still use is a `409` with the
//! code `conflict` and a message that names what blocks it, never the driver text.

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use onrush_core::Config;
use onrush_json::JsonApi;
use onrush_orm::uuid::Uuid;
use onrush_orm::{Changeset, Repo, Resource, toasty};
use onrush_pubsub::PubSub;
use onrush_web::AppState;
use onrush_web::authz::{AllowAll, shared};
use serde_json::Value;
use tower::ServiceExt;

#[derive(Clone, toasty::Model, Resource)]
#[table = "jbd_products"]
struct Product {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "jbd_lines"]
struct Line {
    #[key]
    #[auto]
    id: Uuid,
    #[index]
    product_id: Uuid,
    #[belongs_to(key = product_id, references = id)]
    product: onrush_orm::BelongsTo<Product>,
}

#[tokio::test]
async fn a_blocked_delete_is_a_409_conflict() {
    let repo = Repo::builder()
        .register::<Product>()
        .register::<Line>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let tea = repo
        .create_with(Changeset::<Product>::new().put(Product::NAME, "Tea"))
        .await
        .unwrap();
    repo.create_with(Changeset::<Line>::new().put(Line::PRODUCT_ID, tea.id))
        .await
        .unwrap();
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let app = JsonApi::new()
        .resource::<Product>("/api/products")
        .into_router()
        .layer(axum::Extension(shared(AllowAll)))
        .with_state(state);
    let resp = app
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/products/{}", tea.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    let body: Value =
        serde_json::from_slice(&to_bytes(resp.into_body(), 1 << 20).await.unwrap()).unwrap();
    assert_eq!(body["code"], "conflict", "{body}");
    assert_eq!(body["error"], "Product is still used by 1 line", "{body}");
    assert!(repo.fetch::<Product>(tea.id).await.unwrap().is_some());
}
