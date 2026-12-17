# 4. The view layer

Pages live in `.html` files under `templates/`. [minijinja](https://docs.rs/minijinja), a runtime Jinja2 engine, renders them. **The engine escapes every interpolated
value as HTML automatically**, so user content cannot inject markup. This chapter shows
where the pages that you clicked came from.

## Templates and `conn.render`

A page is an HTML file with `{{ … }}` holes for your data. This is the generated
`templates/posts_index.html`:

```jinja
{% extends "onrush:layout" %}
{% block content %}
<div style="display:flex; justify-content:space-between; align-items:center;">
  <h1>Posts</h1>
  <a class="btn" href="/posts/new">New Post</a>
</div>
<ul>
{% for record in records.items %}  <li><a href='{{ path("/posts/{id}", record.id) }}'>{{ record.title }}</a></li>
{% endfor %}</ul>
{# …pagination links, from records.meta, follow in the generated file #}
{% endblock %}
```

`{{ record.title }}` interpolates a value (escaped). `{% for %}` and `{% if %}` are control
flow. The first line, `{% extends "onrush:layout" %}`, puts the page in the default onrush
**layout**. The layout is the `<html>` shell with a title, styles and a slot where **flash messages**
appear. `{% block content %}` is where the body of your page goes.

Render a template from a handler with **`conn.render`**. Pass a context that the
`context!` macro builds (the prelude re-exports it). This is the generated `index`. The
paginated `Page` serializes as `{ items, meta }`. `#[derive(Resource)]` owns the `Serialize` of each
record. For this reason the `Page` goes straight into the template:

```rust
# use onrush::prelude::*;
# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[rush(required)] title: String,
#     #[rush(required, textarea)] body: String,
#     published: bool,
# }
# async fn index(conn: Conn) -> Result<Response> {
let page = conn.input_or("page", 1);
let records = conn.repo().query::<Post>()
    .order_by(Post::ID, SortDir::Desc)
    .paginate(page, 25)
    .await?;
Ok(conn.render("posts_index.html", context! { title => "Posts", records => records }))
# }
```

`conn.render(name, ctx)` renders your template inside the default layout. The
session of the request is already passed in. This is what lets the layout show flashes. It also
injects the CSRF token of the session into the page head. Outside a controller, the free
function is `page_template(&session, name, ctx)`. Two more functions exist:

- `layout_template(name, ctx)` is for pages that take no session, for example a public page that you can cache.
- `render_template(name, ctx)` is for a bare fragment with no layout.

The engine escapes every interpolated value. A `post.title` of
`<script>alert(1)</script>` renders as harmless text. It does not run as a script. The one
opt-out is the `| safe` filter (`{{ trusted_html | safe }}`). It is the explicit marker, easy to find with grep, for "this string is already trusted HTML". In development the engine
**hot-reloads**. Edit a `.html` file and the next request reads it from disk again. You do not recompile.

Every handler ends the same way: `Ok(conn.render(...))`. You do not call `.into_response()`. You do not set
status codes by hand for the successful path.

## Forms, the safe way

Look at `new` in the generated `PostsController`. It has no form code. It has only
`conn.form_for::<Post>(..)`. The form is **derived from the `Post` model**. The model is
the one place that says what the form contains.

```rust
# use onrush::prelude::*;
# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[rush(required)] title: String,
#     #[rush(required, textarea)] body: String,
#     published: bool,
# }
# onrush::routes! { resources "/posts" => derived Post; }
async fn new(conn: Conn) -> Result<Response> {
    let form = conn.form_for::<Post>(&path!("/posts"));
    Ok(conn.render("posts_form.html", context! { title => "New Post", form => form }))
}
```

The field kinds follow the types that you gave the generator:

- `title:string` became a one-line text input.
- `body:text` became a multi-line textarea. The generator marks it `#[rush(textarea)]` on the model.
- `published:bool` became a checkbox. It renders a hidden `value="false"` input before
  the box, so an unchecked box persists `false`.

`required`, `min_length`/`max_length` and
`min`/`max` become the matching HTML attributes. The label is the humanized column name. A
`///` doc comment on a field becomes the hint under the input. Only the columns that a client can set
appear. These never appear: a `private`, `actor`, `readonly` or `skip` column, the key, the timestamps, a foreign key
and an attachment.

You get back the ordinary `Form` builder. Each extra is one call:

- `.field(..)` adds an input that the model does not declare.
- `.submit("Publish")` or `.actions(..)` replaces the default "Save" button.
- `.fieldset(..)` groups fields.

The form escapes everything that it prints as HTML. The CSRF token is already in it. Put it directly in the context and print it with plain
`{{ form }}`.

The derived form also does two more things. Each one fixes a classic web bug:

- **Old input**: the form fills the inputs from the submitted values of the request. After a failed
  submission, the user keeps what they typed.
- **`.errors(&errors)`** renders the validation messages of each field inline, next to the input. It renders the
  form-wide messages (`_base`) above the fields.

The edit page is `conn.form_for_record(&action, &record)`. The inputs hold the current
values of the record (then what the user submitted over them). The form sends `PATCH` through the `_method`
override.

If a form is not the form of a resource, build it by hand with `conn.form(action)` and `Field`
values. Never build HTML with `format!`. Example: `conn.form("/search").method("get").field(
Field::text("q")).submit("Search")`. For the complete builder, see [Views & Templating](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-view/docs/views-templating.md#the-form-builder).

## The validation re-render pattern

This is the most important handler pattern in onrush. The generated `create`
shows it:

```rust
# use onrush::prelude::*;
# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[rush(required)] title: String,
#     #[rush(required, textarea)] body: String,
#     published: bool,
# }
# onrush::routes! { resources "/posts" => derived Post; }
# async fn create(conn: Conn) -> Result<Response> {
let created = match conn.local_input::<Post>() {
    Ok(input) => conn.repo().create::<Post>(&input).await,
    Err(e) => Err(e),
};
match created {
    // The flash is the last thing set before the redirect (it is written to the
    // session when called, so nothing fallible may follow it).
    Ok(record) => Ok(conn
        .flash(Flash::Success, "Post created!")
        .redirect(&path!("/posts/{id}", record.id))),

    // Validation failed: re-render the SAME form, now with the user's input (`form_for`
    // reads it from the request) and the per-field errors, with HTTP 422.
    Err(Error::Validation(errors)) => {
        let form = conn.form_for::<Post>(&path!("/posts")).errors(&errors);
        // `render_invalid` is a 422 render: htmx 4 swaps it, browsers show the form.
        Ok(conn.render_invalid("posts_form.html", context! { title => "New Post", form => form }))
    }

    // Anything else is a real error — let it bubble up.
    Err(other) => Err(other),
}
# }
```

The form goes into the context as it is. It prints as HTML that is already safe. Put it in
`templates/posts_form.html`, the shared new/edit page that the generator emits, with plain
`{{ form }}`. Do not use `| safe`. Keep `| safe` for raw HTML that you wrote yourself:

```jinja
{% extends "onrush:layout" %}
{% block content %}
<h1>{{ title }}</h1>
{{ form }}
{% endblock %}
```

The shape is always:

- **success**: redirect with a flash
- **`Err(Error::Validation)`**: re-render the form with `params` and `errors`
- **everything else**: `Err(other)`

Match the validation arm *before* the catch-all.

## Flash messages

`conn.flash(Flash::Success, "Post created!").redirect(&path!("/posts/{id}", record.id))` stores a
one-time message in the session *and* redirects. `conn.redirect_flash(url, kind, msg)` does the
same in one call. The next page that `conn.render(...)` renders
shows the message. Then the message is gone. Outside a controller, use `redirect_with_flash(&session, …)`. `Flash::Error` is the red variant.

## Sending HTML without a template file

A handler can already hold *finished* HTML. Examples are a fragment that you built by hand, or a document that you
assembled yourself. The handler can return the HTML directly with **`Html`**. `Html` sets only the content
type:

```rust
# use onrush::prelude::*;
# async fn page(title: String) -> Result<Response> {
let body = format!("<h1>{}</h1>", escape_html(&title));
Ok(Html(body).into_response())
# }
```

`Html` adds no layout and escapes nothing. You must escape every dynamic value in it
with `escape_html(&s)`. Put anything that is page-shaped in a `.html` template. A template is
autoescaped, hot-reloaded and wrapped in the layout by `page_template`.
See [Views & Templating](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-view/docs/views-templating.md).

---

You now have a complete app with one resource, and you understand every layer. Now add a
second resource and connect it to the first: **[A second, related resource →](relationships.md)**
