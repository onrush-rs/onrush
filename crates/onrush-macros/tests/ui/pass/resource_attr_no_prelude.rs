//! `#[onrush_orm::resource]` needs nothing in scope: no prelude, no `toasty` import
//! (the expansion glob-imports it for Toasty's derive), and two models in one module
//! don't collide. (Every crate here has `toasty` in its extern prelude, so this case
//! cannot prove the import itself: `resource_attr::tests` pins that at token level.)
#[onrush_orm::resource]
struct Post {
    title: String,
}

#[onrush_orm::resource]
struct Note {
    body: String,
}

fn main() {
    let _ = <Post as onrush_orm::Resource>::resource_schema();
    let _ = <Note as onrush_orm::Resource>::resource_schema();
}
