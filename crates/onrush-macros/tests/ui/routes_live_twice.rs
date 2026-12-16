//! `live;` listed twice is a mistake worth a message, not a silent no-op.
use onrush_orm::prelude::*;

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
}

onrush_web::routes! {
    resources "/posts" => derived Post { live; live; };
}

fn main() {}
