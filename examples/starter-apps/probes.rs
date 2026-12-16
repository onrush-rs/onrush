use crate::resources::reading::Reading;
use onrush::{data::Selection, operations::Dashboard, prelude::*};

#[derive(Clone)]
pub struct Failed(pub Uuid);

pub async fn record(conn: Conn) -> Result<Response> {
    let reading = conn
        .as_actor()
        .await
        .create::<Reading>(conn.input())
        .await?;
    // Only a successful insert on this route can trigger an event.
    if !reading.healthy {
        conn.pubsub().emit(Failed(reading.id));
    }
    Ok(conn.redirect("/status"))
}

pub async fn status(conn: Conn) -> Result<Response> {
    let board = Dashboard::for_viewer(&conn, "My probes").await?;
    let fields = [Reading::HOST.name(), Reading::LATENCY.name()];
    let failures = Selection::<Reading>::new("Failed checks", fields)
        .filter(Reading::HEALTHY.eq(false))
        .load(&board.db())
        .await?;
    let slow = Selection::<Reading>::new("Over 500 ms", fields)
        .filter(Reading::LATENCY.gt(500))
        .order_by(Reading::LATENCY, SortDir::Desc)
        .load(&board.db())
        .await?;
    Ok(board.panel(failures).panel(slow).render())
}
