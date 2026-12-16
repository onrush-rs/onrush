//! A multipart upload larger than the spool threshold spills to a temp file
//! (payload is not held whole in memory), and small ones stay in memory.
use onrush_web::axum::{
    Router,
    body::Body,
    extract::Extension,
    http::{Request, StatusCode, header},
    routing::post,
};
use onrush_web::{FormData, UploadLimits};
use tower::ServiceExt; // oneshot

fn multipart_body(field: &str, filename: &str, bytes: &[u8]) -> (String, Vec<u8>) {
    let boundary = "X-RUSH-BOUNDARY";
    let mut body = Vec::new();
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        format!(
            "Content-Disposition: form-data; name=\"{field}\"; filename=\"{filename}\"\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

async fn echo(form: FormData) -> String {
    let f = form.file("f").expect("a file");
    // "mem" if bytes() is Some (in memory), "spilled" otherwise.
    format!(
        "{}:{}",
        if f.bytes().is_some() {
            "mem"
        } else {
            "spilled"
        },
        f.size()
    )
}

fn app() -> Router {
    Router::new().route("/u", post(echo)).layer(Extension(
        UploadLimits::new()
            .spool_threshold(16)
            .per_file(1 << 20)
            .total(1 << 20),
    ))
}

#[tokio::test]
async fn small_upload_stays_in_memory() {
    let (ct, body) = multipart_body("f", "a.txt", b"tiny");
    let res = app()
        .oneshot(
            Request::post("/u")
                .header(header::CONTENT_TYPE, ct)
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let text = String::from_utf8(
        onrush_web::axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert_eq!(text, "mem:4");
}

#[tokio::test]
async fn large_upload_spills_to_disk() {
    let big = vec![b'z'; 1000]; // > 16-byte threshold
    let (ct, body) = multipart_body("f", "b.bin", &big);
    let res = app()
        .oneshot(
            Request::post("/u")
                .header(header::CONTENT_TYPE, ct)
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    let text = String::from_utf8(
        onrush_web::axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert_eq!(text, "spilled:1000");
}
