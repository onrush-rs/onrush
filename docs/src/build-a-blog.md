# Build a Blog

This tutorial is for beginners. It goes step by step. You must know a little Rust. You do not need to know how to structure a web app. The tutorial goes slowly through the questions that cause problems: *where does each file go, who calls what, and how do the pieces connect?*

At the end you have a working blog. You can create, list, edit and delete posts. Each post has comments. You also understand **how the building blocks connect**, so you can add your own.

We build the blog as you do in a real project. We scaffold an app with the `rush` CLI, generate a resource and wire it in. We read the generated code as we go.

## The chapters

1. **[Project structure](tutorial/project-structure.md)** — run `rush new`, run the app, and
   tour every file. Learn what `main.rs`, `lib.rs`, `resources/` and `controllers/` are
   for, and where *wiring* happens.
2. **[Your first resource](tutorial/first-resource.md)** — generate `Post`, read the
   model that the derive gives you, and learn what a "resource" is.
3. **[Controllers & routing](tutorial/controllers-routing.md)** — learn where the controller
   lives, what the seven actions are, and which two edits wire it into the router.
4. **[The view layer](tutorial/views.md)** — learn where the HTML comes from: HTML
   templates, the layout, forms, validation errors and flash messages.
5. **[A second, related resource](tutorial/relationships.md)** — generate `Comment`,
   relate it to `Post` and show comments on the post page.
6. **[Going further](tutorial/going-further.md)** — see the complete example app and find where to
   learn pagination, uploads, live views, a JSON API and authentication.
7. **[Going distributed](tutorial/going-distributed.md)** (experimental) — take the example blog’s live
   reactions counter and make it span two clustered nodes. You change no
   application code.

After chapter 5, try [Review an article](tutorial/editor-review.md). Generate a form, check a fee, and compare two private versions of a review. The example runs against SQLite in memory.

Chapters 1–5 use the app you create. The finished examples and the two-node
exercise use the [Onrush checkout](getting-started.md#run-the-blog-example).
Keep these directories separate so each app has its own database.

## Before you start

Install the `rush` CLI first. The binary is `rush`. The crate is `onrush-cli`:

```sh
cargo install --locked onrush-cli
```

> Do not run `cargo install rush-cli` or `cargo install rush`. Those names resolve to
> unrelated crates.io projects. If you already ran one of them, run `cargo uninstall rush-cli` first. You can also
> add `--force` to the command above.

For prerequisites, see [Getting Started](getting-started.md). Then go to
[Chapter 1](tutorial/project-structure.md).
