//! Unknown arguments and unknown `id` kinds are reported at the argument.
#[onrush_orm::resource(id = serial)]
struct A {
    title: String,
}

#[onrush_orm::resource(table = "x")]
struct B {
    title: String,
}

#[onrush_orm::resource(validate = check)]
struct C {
    title: String,
}

fn main() {}
