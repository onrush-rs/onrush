use crate::resources::article::Article;
use onrush::{data::Selection, prelude::*};

pub async fn drafts(conn: Conn) -> Result<Response> {
    // The title can be searched and exported. Keep the draft body private.
    Selection::<Article>::new("My drafts", [Article::TITLE.name()])
        .filter(Article::PUBLISHED.eq(false))
        .order_by(Article::TITLE, SortDir::Asc)
        .page(&conn.as_actor().await, conn.input())
        .await?
        .respond(&conn)
}
