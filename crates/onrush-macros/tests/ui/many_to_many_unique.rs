use onrush_orm::{resource, BelongsTo, ManyToMany};

#[resource(id = i64)]
struct Book {
    title: String,
    #[many_to_many(through = BookTag)]
    tags: ManyToMany<Tag>,
}

#[resource(id = i64)]
struct Tag {
    #[rush(label)]
    name: String,
}

#[resource(id = i64)]
struct BookTag {
    #[index]
    book_id: i64,
    #[belongs_to(key = book_id, references = id)]
    book: BelongsTo<Book>,
    #[index]
    tag_id: i64,
    #[belongs_to(key = tag_id, references = id)]
    tag: BelongsTo<Tag>,
}

fn main() {}
