mod common;

#[tokio::test]
async fn publishing_removes_a_title_from_all_draft_formats() {
    let author = common::signed_in_client().await;
    let mut articles = Vec::new();
    for title in ["Beta", "Alpha"] {
        let response = author
            .post_form("/articles", &[("title", title), ("body", "Unfinished")])
            .await;
        articles.push(response.redirect_target().unwrap().to_string());
    }
    let page = author.get("/drafts?per_page=1").await;
    page.assert_ok().assert_text_contains("Alpha");
    assert!(!page.text().contains("Beta") && !page.text().contains("Unfinished"));
    assert_eq!(
        author
            .get("/drafts?format=csv&page=2&per_page=1")
            .await
            .text(),
        "title\r\nBeta\r\n"
    );
    let search = author
        .get("/drafts?filter%5Btitle%5D=Beta&format=json")
        .await
        .json();
    assert_eq!(search["meta"]["total"], 1);
    assert_eq!(search["rows"][0][0], "Beta");
    author.get("/drafts?sort=body").await.assert_status(400);
    author
        .submit(
            "put",
            &articles[0],
            &[("title", "Beta"), ("body", "Ready"), ("published", "true")],
        )
        .await
        .assert_redirect(&articles[0]);
    let data = author.get("/drafts?format=json").await.json();
    assert_eq!(data["meta"]["total"], 1);
    assert_eq!(data["rows"][0][0], "Alpha");
    assert_eq!(
        author.get("/drafts?format=csv").await.text(),
        "title\r\nAlpha\r\n"
    );
    assert!(!author.get("/drafts").await.text().contains("Beta"));
    let other = second_browser(&author).await;
    assert_eq!(other.get("/drafts?format=csv").await.text(), "title\r\n");
}
