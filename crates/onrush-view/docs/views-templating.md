# Views & Templating

`onrush-view` renders HTML that is **safe by default**. You author pages as HTML files. The
`templating` module renders them. It is a [minijinja](https://docs.rs/minijinja) engine with
autoescaping forced on for every template. Every interpolated value is escaped, unless you
explicitly opt out with the `| safe` filter.

The crate adds these parts that a real app needs:

- `templating` is the HTML-file engine. It loads a `templates/` directory, renders a template to a
  `String`, and hot-reloads in development. It is the one template system of onrush.
- `layout` is a clean, responsive default page shell. It has htmx and the onrush-live client wired
  in. Your templates `{% extends "onrush:layout" %}`, or you replace it.
- `form` has form, input and label helpers. They render validation errors inline and carry a CSRF
  token. They return finished, escaped HTML, so the easy path is the safe path.
- `htmx` has typed attribute helpers for [htmx](https://htmx.org). htmx is the default way to get
  interactivity without JavaScript.
- `escape_html` is minimal escaping. Use it for the string-building helpers and for any fragment HTML
  that you assemble by hand.

```rust
use onrush::prelude::*;

let name = "<script>alert(1)</script>";
let fragment = format!("<p>Hello, {}!</p>", escape_html(name));
// The script tag is escaped, not executed:
assert!(fragment.contains("&lt;script&gt;"));
```

## HTML templates — escaped by default

Point the engine at your templates directory once at boot, on the app builder. The `rush new`
scaffold does this in `build_app`:

```rust,ignore
use onrush::prelude::*;

let app = Onrush::new(config, repo)
    .templates("templates")
    .startup()
    .await?;
```

The path is relative to the working directory of the process. This is what an application needs.
`templates/` ships next to the binary, and the path follows the deployment and not the build
machine. Some code must boot from *any* directory. Examples are an example inside a Cargo workspace
and a test binary. This code pins the path to its own source tree with `crate_dir!("templates")`
(prelude). The macro expands to `CARGO_MANIFEST_DIR` in the *calling* crate. Never use it in a
deployed app.

`Onrush::startup()` applies this in one fixed order. It also applies the assets choice, the
`template_env` hooks and any `.boot(...)` steps. Then it runs the preflights. `serve()` calls it for
you, so an app that only serves never writes it. The free function under it is
`onrush::view::templating::configure_dir("templates")`. It is still there for code that has no app
value to hang it on, for example a `LiveSession` unit test. It stays first-call-wins for the whole
process.

Author a page as an HTML file, `templates/hello.html`:

```jinja
{% extends "onrush:layout" %}
{% block content %}
<h1>Hello, {{ name }}!</h1>
<p>Welcome to onrush.</p>
{% endblock %}
```

Then render it from a handler. Build the context with the `context!` macro (re-exported in the
prelude):

```rust
use onrush::prelude::*;

async fn hello(session: Session) -> Result<Response> {
    Ok(page_template(&session, "hello.html", context! { name => "onrush" }))
}
# let _ = hello; // proves the signature/body type-check; never called (no live server here)
```

**Do not put a model with a `#[rush(read_if)]` column in the context.**
The `Serialize` of a model does not know the viewer, so `context! { order => order }` prints the
column to every viewer. Use `conn.view(&order).await` (or `conn.view_all(&rows).await`): it is
the row as JSON without the columns that the viewer may not read. See
[Field read rules](https://github.com/onrush-rs/onrush/blob/main/docs/src/authorization-actors.md#field-read-rules).

If `name` were `"<script>alert(1)</script>"`, the engine emits
`Hello, &lt;script&gt;alert(1)&lt;/script&gt;!`. The script tag is escaped, not executed. The one
opt-out is the `| safe` filter (`{{ trusted_html | safe }}`). It is the explicit, greppable marker
for "this string is already trusted HTML".

In development, the engine **hot-reloads**. If you edit a `.html` file, the next request reads it
again from disk. You do not recompile. The `hot-reload` feature is on by default. It is active only
in development mode. Suppose you run under
[`rush dev`](https://github.com/onrush-rs/onrush/blob/main/docs/src/cli.md#rush-dev). That edit also
nudges any open browser tab to reload. There is still no rebuild, because this re-read already
picks up the change. Only an edit of Rust code or of the manifest triggers the (slower)
rebuild-and-restart path of `rush dev`.

Two mechanisms make a typo fail fast. Without them, the page renders silently wrong:

- **A boot-time check.** `Onrush::startup()` parses every template as a pre-flight, right after the
  schema check. `serve()` runs `startup()`. A test harness that drives the router directly calls it
  itself.
  - A syntax error fails at boot, not on the first request.
  - A configured `templates/` directory that does not exist is a boot error. It names the absolute
    path. The path resolves against the boot working directory. A release binary that you launch from
    the wrong place therefore fails loudly. It does not give a 500 on every page.
  - A template name that misses at render time reports
    `template "psts_index.html" not found: searched <absolute dir> (N templates loaded)`. It also
    gives a did-you-mean for near-miss names.
- **Strict undefined variables in development.** In development, the engine runs the *SemiStrict*
  mode of minijinja. Printing, iterating or reaching into an undefined value (`{{ titel }}`,
  `{{ record.nonexistent }}`) is a loud render error. It is not an empty string. Truthiness checks
  and fallbacks still work: `{% if maybe %}` and `{{ x | default("…") }}` are fine. Optional context
  keys therefore stay optional. Production stays lenient. A missing optional value never gives a 500
  on a live page.
- **A `none` prints nothing.** `{{ x }}` prints nothing when `x` is `none`, for example an
  `Option<SafeHtml>` that is `None`. Stock minijinja prints a word (`none`, or `None` in a later minijinja). Every other value
  prints and escapes as before. `default` replaces an undefined value only, not a `none`.
  For a visible placeholder, write `{{ x if x is not none else "-" }}`.

These are the three render helpers (all in the prelude):

| Helper | Use it for |
|---|---|
| `page_template(&session, name, ctx)` | A page wrapped in the default layout, with the session's flash + CSRF token injected (HTTP 200). |
| `page_template_status(&session, status, name, ctx)` | The same rendering with an explicit status, normally `StatusCode::UNPROCESSABLE_ENTITY` (422) for validation forms. |
| `layout_template(name, ctx)` | The same, **without a session** — for static/cached, anonymous pages (no flash, no CSRF token baked in). |
| `render_template(name, ctx)` | A bare template with **no** layout — fragments, htmx partials, custom shells. |

## The default layout

`page_template` and `layout_template` wrap your page in the default document of onrush. It has
these parts:

- a `<head>` with sensible meta tags,
- a small built-in stylesheet,
- the htmx runtime,
- the onrush-live client.

A fresh app therefore looks intentional, and live views and htmx work out of the box. Your page
template opts in with one line:

```jinja
{% extends "onrush:layout" %}
{% block content %}
  <!-- your page body -->
{% endblock %}
```

The layout supplies the *chrome*:

- the page `title` (from your context). A context without one falls back to the brand, so no page
  ships an empty `<title>`.
- the configured stylesheet, htmx and live assets,
- any pending flash message,
- for `page_template`, the CSRF token of the session as `<meta name="csrf-token" content="…">` in
  the document head. This is the Rails and Phoenix convention. Client-side code and the
  `TestClient` of `onrush-test` find the token on any page.

The chrome is authoritative. Your context cannot clobber the CSRF token or the assets by accident.

`layout_template` renders no CSRF token, so you can cache its output across sessions. Use it on static
pages. A baked-in token must never be shared between sessions.

### Layout blocks and knobs

The layout exposes more overridable blocks than `content`. You can add to the `<head>` or replace a
region without a fork of the shell:

```jinja
{% extends "onrush:layout" %}
{% block head %}<meta name="description" content="…">{% endblock %}
{% block title %}{{ title }} · My App{% endblock %}
{% block footer %}<footer>© {{ year }}</footer>{% endblock %}
{% block content %}…{% endblock %}
{% block scripts %}<script src="/static/app.js"></script>{% endblock %}
```

The blocks are `title`, `head` (empty by default), `header`, `content`, `footer`, and `scripts`
(empty by default). `scripts` renders *after* the htmx and live-client `<script>` tags. Use `scripts`
and not `head` for anything that needs `window.htmx` to already exist. An example is the registration
of an htmx extension (see [htmx](#htmx) below). A script in `head` runs before htmx has loaded. It
would need its own deferral.

Two context knobs work without a block override:

- `lang` sets `<html lang>` (default `en`).
- `brand` sets the home-link text of the header and the `<title>` fallback (default `onrush`).

To replace the shell entirely, author your own base template. Use `{% extends "your_base.html" %}`
instead. The name `onrush:layout` is only the built-in default.

## Template helpers

Every onrush template can call the built-in helper functions. Their output is already escaped and
marked safe. You do not need `| safe`:

| Helper | Renders |
|---|---|
| `{{ csrf_field() }}` | The hidden `_csrf_token` input a hand-authored form needs to pass the CSRF check |
| `{{ form_open("/posts/9", "delete") }}` | `<form …>` with the `_method` override and CSRF field, mirroring the Rust `Form` builder; method defaults to `post` |
| `{{ form_close() }}` | `</form>` |
| `{{ class_merge(a, b, …) }}` | The truthy class fragments joined by single spaces (`false`, `none` and empty or undefined ones dropped, no doubled or leading whitespace) — a `clsx`-style helper for partials that take a `class` argument. Returns a plain string, so autoescape still applies; a whitespace-safe join: it does not deduplicate or resolve conflicting utilities |
| `{{ x \| decimal(2) }}` | An exact decimal with a fixed number of places (default `2`), rounded half away from zero. It reads the string that a `Decimal` serializes to, a whole number or a decimal string. `none` prints nothing. A float, `true` or `false` is a render error, because a float has already lost its digits. Use it for a computed value. A field with `#[rush(scale = N)]` already serializes with `N` places |
| `{{ x \| money }}` / `{{ x \| money("EUR ") }}` | Like `decimal(2)`, with `,` between the thousands and an optional symbol before the amount (`EUR 1,234.50`). A negative amount is `-EUR 1,234.50`. It reads major units: a `#[rush(decimal)]` column holds minor units (`1999` for `19.99`), so it prints `1,999.00`. Show such a column with `onrush::orm::format_decimal` in Rust. `money("zł", after=true)` puts the symbol after the amount, after a no-break space |
| `{{ ts \| local_time }}` / `{{ ts \| local_time("America/New_York") }}` | An epoch-second value in the app zone (`RUSH_TIME_ZONE`, default `UTC`), or in the zone that you name: `2026-12-03 15:05 CET`. `none` and an empty string print nothing. A float or text that is not a whole number is a render error, and so is an unknown zone. `page_template`, `fragment` and `conn.render` supply the app zone. `render_template`, `layout_template` and a template that a job or a mailer renders have none: they print UTC. Pass the zone as the argument there. A live view is the exception: its `render_template` adds the app zone, so the filters print it with no argument |
| `{{ ts \| local_date }}` | The local date of an epoch-second value, `2026-12-03`. It takes the same zone argument. Group a report by this date, or compare it with `TimeZone::day` |

With the `i18n-icu` feature and a `locale` value in the context, `decimal`, `money`, `local_time` and `local_date` print the separators, the date pattern and the month names of that locale (`12 345,50`, `3 gru 2026, 15:05 CET` in `pl`). Without a locale the output is the one above. See [Internationalization](https://github.com/onrush-rs/onrush/blob/main/docs/src/i18n.md), "Formatting numbers and dates".

You can author a form **entirely in the template**, with no Rust string-building:

```jinja
{{ form_open("/posts/" ~ post.id, "put") }}
  <label>Title <input name="title" value="{{ post.title }}"></label>
  <button type="submit">Save</button>
{{ form_close() }}
```

`csrf_field()` and `form_open()` read the `csrf` value that `page_template(&session, …)` injects. If
you render them through the helpers that have no session, the result is a loud error that names the
fix. The form is never silently unprotected.

### `SafeHtml` — framework HTML without `| safe`

The terminal calls of `Form` (`.submit(...)`, `.actions(...)`, `.finish()`) and `Field::render` return
a [`SafeHtml`]. This is finished markup that the builder already escaped. Put it straight in a context.
Print it with plain `{{ form }}`. You need no `| safe` and no wrapper:

```rust
use onrush::prelude::*;

# fn _example(session: Session) {
let form = Form::new("/posts")
    .csrf(session.csrf_token())
    .field(Field::text("title"))
    .submit("Save");
page_template(&session, "form_page.html", context! { form => form });
# }
```

In a controller, `conn.form("/posts")` is the same `Form::new("/posts").csrf(...)`. The CSRF token of
the request is already in it. For the own form of a resource, `conn.form_for::<R>(..)` (below) also
derives the fields.

`SafeHtml` reads like the string that it wraps. It has `Display`, `Deref<Target = str>` (so
`form.contains("<form")` works), `Into<String>` and `IntoResponse` (an HTML body). But it is not
`Html`. The `Html` of the prelude is the `Html<String>` of axum. The other markup helpers also return
a `SafeHtml`: `htmx::script`, `htmx::script_from`, `htmx::flash_oob`, `htmx::flash_banner`,
`live_container`, `live_render` and `conn.live`.

- For raw markup that you built by hand, use `SafeHtml::from_trusted(html)`. It is the one spelling,
  and the one to grep for. It does no escaping. Escape every dynamic value first (`escape_html`).
  Never pass it user input.
- `SafeHtml::concat([a, b])`, `collect::<SafeHtml>()` and `push(&other)` join fragments. The result
  stays a `SafeHtml`.

This keeps `| safe` inside templates what it must be: a **rare, greppable red flag** that marks raw
HTML which a user can influence.

## Verified paths in templates

This is the template-side half of
[Verified paths](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-web/docs/controllers-routing.md#verified-paths).
Rust code gets a compile error for an undeclared route through `path!`. A template gets the same
check. minijinja is not compiled, so the check is a render-time check plus an offline lint.

`{{ path(pattern, ...) }}` builds a link in the same way as `path!`. It uses the identical
`onrush_view::path::build`. There is one implementation, not two that can drift:

```jinja
<a href="{{ path('/posts/{}', p.id) }}">{{ p.title }}</a>          {# → /posts/42 #}
<a href="{{ path('/posts/{id}', p.id) }}">{{ p.title }}</a>        {# named spelling also accepted #}
<a href="{{ path('/uploads/{*}', key) }}">download</a>             {# wildcard: `/` survives #}
<a href="{{ path('/posts', page=2, q=maybe_q) }}">next</a>         {# kwargs → query string; a `none` value is skipped #}
<form action="{{ path('/orders/{order_id}/lines/{id}/remove', order_id=o.id, id=l.id) }}">  {# by name, like path! #}
```

Positional arguments fill the `{}` and `{*}` placeholders of the pattern in order. Two spellings are
accepted: the normalized `{}` spelling that `path!` uses, and a named `{id}` spelling. In both cases
you can supply the values by position. You can also supply a value by keyword with the name of its
placeholder (`id=l.id`), as `path!` does. Positional values fill the first placeholders. Keywords fill
the others. A placeholder with two values, or with none, is a render error that names it. A written
name must be the declared one. A keyword that is not a placeholder name becomes a query parameter,
`key=value`. A misspelled placeholder keyword is also a query parameter, but then its placeholder has
no value, and the call fails. The function skips a parameter entirely when its value
is `none`. Every value renders through the same percent-encoder that `path!` and `build` use. So
`path("/posts/{}", "../admin")` is as safe as its Rust equivalent.

**Unknown pattern or wrong placeholder names.** In `dev_mode()` *or* under `cargo test`
(`Environment::Test`), this is a render error that names the pattern. A named placeholder that differs
from the declaration is the same kind of error. An example is `path('/posts/{post}')` against a
declared `{id}`. The error names the declared spelling. The normalized `{}` spelling is always
accepted. A template typo must fail as loudly as a Rust typo. That has to include your test suite,
because it is the one place where templates render automatically and constantly.

In production, it is a `tracing::warn!` (once for each distinct pattern in each process, not once for
each render). The interpolated path still renders. A linting concern must not fail the request of a
real user.

An app that has not adopted `routes!` at all has an empty table of declared routes. The function treats
this as "unknown, do not verify", not as "everything is unknown". `path()` therefore still works for its
convenience in query building before you declare anything.

A malformed pattern (unmatched `{` or `}`), a placeholder with no value or with two values, or too many
positional values is *always* a render error, in every environment. There is no sensible "render
anyway" fallback for any of them. This is the runtime analogue of the own compile-time arity check of
`path!`.

The boot preflight does not check the arguments of `path()`. It parses each template, but it renders
none, so it sees no values. Two checks find a wrong call: the render of the page, and the linter below.

### The template linter

`path()` catches a mistake when the page actually renders. The linter catches the same class of mistake
**offline**, across every template. This includes plain `href="…"` and `action="…"` attributes that
never call `path()` at all:

```sh
rush routes --check-templates          # the app's configured templates dir, or "templates"
rush routes --check-templates templates/admin
```

The linter scans `.html`, `.htm` and `.xml` files. It looks for these candidates:

- `href=`, `action=`, and `hx-get`/`hx-post`/`hx-put`/`hx-patch`/`hx-delete=`,
- `path(…)` calls. The linter also checks the arguments of a call whose first argument is one string
  literal and that ends on the same line: every placeholder needs one value, by position or by its
  name, and a placeholder must not get two. It does not check a call that spans lines, or a pattern
  that the template builds (`path('/posts/{id}' ~ suffix, ..)`).

It accepts either quote style, `"…"` or `'…'`. HTML allows both, and so does a `path('…')` call. It
normalizes a `{{ … }}` hole to `{}`. So `href="/posts/{{ p.id }}"` is checked exactly like
`path("/posts/{}", p.id)`. It strips a trailing query string or fragment before it matches.
`href="/posts?page=2"` and `href="/about#team"` are checked as `/posts` and `/about`, because a
declared pattern is only ever a path. It reports every candidate that has no matching declared pattern
as `file:line: "candidate" — reason` (the *full* text, query and fragment included). The exit code is
`1` if it found anything.

It skips what obviously is not an internal path: `http(s)://`, `//`, `#`, `mailto:`, `tel:`, `data:`, a
bare `{{`, `{%` or `?`, and the empty string. The same rule as for `path()` itself applies: an empty
table means "do not verify". An app with no `routes!` invocation has nothing to check against. The
linter finds nothing. It does not flag everything.

Two helpers of `onrush-test` package this for `cargo test`. A broken link then fails the suite. It does
not wait for someone to click it:

```rust,ignore
use onrush_test::{assert_paths_reachable, assert_templates_link_to_known_paths};

// Every declared pattern is actually wired: substitutes `1` for `{}` / `x` for
// `{*}` and drives the real router in-memory, panicking (naming the pattern)
// on a 404 — the thing that proves a `declare`d or `resources`-generated
// pattern isn't just declared, it's *live*.
assert_paths_reachable(router, my_app::ROUTE_PATTERNS).await;

// Every template link resolves — wraps `lint_templates`, panicking with the
// full list of findings if any exist.
assert_templates_link_to_known_paths("templates");
```

## Partials & macros

Reuse across templates is plain Jinja. There is no framework machinery. `{% include %}` inlines a
fragment file (auto-escaped like everything else):

```jinja
{# templates/partials/nav.html #}
<nav><a href="/">Home</a> <a href="/posts">Posts</a></nav>

{# any page #}
{% include "partials/nav.html" %}
```

`{% macro %}` is the parameterized version. Define it once and import it anywhere:

```jinja
{# templates/partials/ui.html #}
{% macro badge(text, kind="info") %}<span class="badge badge--{{ kind }}">{{ text }}</span>{% endmacro %}

{# any page #}
{% from "partials/ui.html" import badge %}
{{ badge("New", kind="success") }}
```

Prefer includes and macros for HTML reuse. Use a Rust helper that returns a `String` of finished HTML
only when the fragment needs real logic or data access.

## Extending the environment

`Onrush::template_env` is the builder form of `templating::configure_env`. It registers a hook that
customizes every template environment that onrush builds. You can add your own filters, functions and
globals. Hooks run again on each rebuild during development hot-reload, so they survive template edits.
They must be registered before the first engine is built. Declaring them on the builder guarantees
this:

```rust,ignore
let app = Onrush::new(config, repo)
    .templates("templates")
    .template_env(|env| {
        env.add_filter("cents", |cents: i64| format!("{}.{:02}", cents / 100, cents % 100));
    });
```

The free function that it wraps registers into the same process-global list. Use it for code that has
no app value:

```rust
onrush::view::templating::configure_env(|env| {
    env.add_filter("cents", |cents: i64| format!("{}.{:02}", cents / 100, cents % 100));
});
```

This is also how template-level i18n arrives. `onrush-i18n` ships a `t()` function (see
[Internationalization](https://github.com/onrush-rs/onrush/blob/main/docs/src/i18n.md#template-level-t)):

```rust,ignore
// The `i18n` feature isn't enabled on this doctest surface (the Internationalization
// chapter hasn't been converted to a doctested guide yet — see `docs/src/i18n.md`),
// and this needs a real `locales/` directory on disk, so it's shown for reference
// only, not compiled.
use onrush::i18n::{I18n, langid};

let i18n = I18n::from_dir("locales", langid!("en-US"))?.shared();
let app = Onrush::new(config, repo).templates("templates").template_env({
    let i18n = i18n.clone();
    move |env| onrush::i18n::add_t_function(env, i18n.clone())
});
```

## Sending HTML without a template file

A page belongs in a template. There, escaping is the default and not your responsibility. But a handler
can have *finished* HTML in hand and need only the content type. It can return the HTML directly with
`Html`:

```rust
use onrush::prelude::*;

async fn snippet(user_text: &str) -> Result<Response> {
    let body = format!("<p>{}</p>", onrush::view::escape_html(user_text));
    Ok(Html(body).into_response())
}
# let _ = snippet; // proves the signature/body type-check; never called (no live server here)
```

`Html` escapes nothing and adds no layout. The browser gets whatever you give it. You must escape every
dynamic value in it. `onrush::view::escape_html(&s)` escapes the characters that matter in element text
and double-quoted attributes (`& < > "`). Use `Html` for a hand-built fragment or for a document that
you assembled yourself. For anything shaped like a page, write a template and render it with
`page_template`. `page_template` injects the CSRF token, the flash and the configured assets. It
escapes your data for you.

## Assets and styling

The default layout emits a small onrush stylesheet. It also emits htmx, **vendored and self-hosted**
from `/static/vendor/htmx.min.js`. It does not use the CDN. `rush new` scaffolds that file (checked in)
and the `rush-assets.json` declaration. The declaration lets `rush assets vendor` verify the file again
on every build. A fresh app has no third-party trust to configure away. See "Vendoring remote assets"
below for the mechanics. Choose the assets on the app builder with `Onrush::assets`. `startup()` applies
it before any request is served:

```rust,ignore
// Development: Tailwind via the Play CDN (zero build step); add DaisyUI components:
Onrush::new(config, repo).assets(Assets::default().tailwind_play());
Onrush::new(config, repo).assets(Assets::default().tailwind_play_daisyui());

// Production: a pre-built stylesheet you serve
let app = Onrush::new(config, repo).assets(Assets::default().stylesheet_href("/static/app.css"));
let router = Router::new()/* … */.static_files("/static", "public");

// Trust the CDN instead of the vendored default — an explicit opt-in, e.g. for a
// static export with no build step of its own to run `rush assets vendor` in.
Onrush::new(config, repo).assets(Assets::default().htmx_cdn());
```

This is the free function under it, for code that has no app value:

```rust
use onrush::prelude::*;

assets::configure(Assets::default().tailwind_play());
```

For a CDN that you really cannot vendor from, `htmx::script_from(HtmxSource::CdnPinned("sha384-…"))`
still renders a tag with an SRI pin. But prefer vendoring (next). A checksum that the build verifies
once is better than a hash that the browser of every visitor must check again.

### Vendoring remote assets: checksum-pinned, no CDN trust at request time

Before, a third-party script or stylesheet (htmx, a font, a small library) gave you two honest choices.
You could trust a CDN on every request. Or you could download the file yourself and hope that you did
not mistype the URL. `rush assets vendor` replaces both with one choice. You declare the remote asset
with the `sha256:` checksum that you verified. The tool downloads it into your static directory. It
verifies the checksum again every time. The build fails loudly on the day the upstream file changes. It
does not silently ship whatever changed.

Declare it in `rush-assets.json` at the app root:

```json
{
  "asset": [
    {
      "url": "https://unpkg.com/htmx.org@4.0.0/dist/htmx.min.js",
      "checksum": "sha256:<from `rush assets checksum <url>`>",
      "dest": "static/vendor/htmx.min.js"
    }
  ]
}
```

Get the pin with the command below. Review the file yourself first. The command only reports what it
downloaded. It does not vouch for it:

```sh
rush assets checksum https://unpkg.com/htmx.org@4.0.0/dist/htmx.min.js
```

Then vendor it. It is safe to run on every build and CI run. A `dest` that is already on disk and that
hashes to `checksum` is left alone (no network call). A checksum mismatch is a hard error. The tool
writes nothing:

```sh
rush assets vendor
```

The vendored file is now an ordinary self-hosted asset. For htmx at the scaffolded path, you need no
configuration. It is the own htmx choice of `Assets::default()`. The pattern is the same for any other
vendored asset (a font, a stylesheet). Reference it exactly like any other self-hosted URL:

```rust
use onrush::prelude::*;

assets::configure(Assets::default().stylesheet_href("/static/vendor/app.css"));
let router = Router::new()/* … */.fingerprinted_static("/static", "static");
# let _ = router;
```

### Fingerprinting: cache assets forever, safely

New apps use `static_assets("/static", "static", app.config().environment)?`.
Write `{{ asset('/static/app.css') }}` in the template. Run `rush assets digest`
before a production deploy to serve physical versions with gzip and Brotli.
The generated Dockerfile does this for you. The router uses the manifest
in `static/.rush-digest/` in production. Without one, or during development,
it uses the boot-time hashing described below.

You cannot cache a static asset with a plain URL aggressively. If you change `app.css`, browsers keep
the stale copy until it expires. **Fingerprinting** fixes that. Swap `static_files` for
`fingerprinted_static`. The app then hashes the content of every file at boot.

```rust
use onrush::prelude::*;

let router = Router::new()/* … */.fingerprinted_static("/static", "public");
# let _ = router;
```

Now `/static/app.css` is served at a content-addressed URL like `/static/app-1a2b3c4d5e6f7080.css`. It
has `Cache-Control: public, max-age=31536000, immutable`. It is cached for a year and never
revalidated. When the bytes of the file change, its hash (and URL) change. The browser fetches the new
version **exactly** when it must. There is no build step and no file renaming. The hash lives only in
the URL. The file on disk keeps its plain name. The plain URL still serves (without the immutable
header), so nothing gives a 404 in the middle of a deploy.

You do not have to touch the layout. The app rewrites a self-hosted `stylesheet_href` or
`htmx_self_hosted` URL to its fingerprinted form automatically. For your own asset URLs in templates,
wrap them with the **`asset()`** global. In Rust, use `onrush::view::assets::asset("/static/logo.png")`,
or just `assets::asset(...)` with `use onrush::prelude::*;`:

```html
<img src="{{ asset("/static/logo.png") }}" alt="logo">
```

`asset()` is the identity for anything that it has not fingerprinted (a CDN URL, or when you used plain
`static_files`). It is always safe to wrap. Keep asset filenames URL-safe (letters, digits, `-`, `_`,
`.`). A name with spaces or reserved characters does not round-trip through the hashed URL.

`rush gen tailwind` scaffolds a **Tailwind v4** setup without Node, for the standalone Tailwind CLI. It
has a single `assets/tailwind.css` (v4 is CSS-first, so there is no `tailwind.config.js`). Its `@source`
directives scan your `templates/**/*.html` (where class names live) and your `.rs` files. See
[The CLI](https://github.com/onrush-rs/onrush/blob/main/docs/src/cli.md#rush-gen-tailwind).

### Replace the default stylesheet

A new app keeps the built-in stylesheet. It is inlined in a `<style>` tag by the layout and by the
built-in error page. An app can replace it fully. Give one of these values to `Onrush::assets`:

```rust
use onrush::prelude::*;

// Your own CSS (for example the output of `rush gen tailwind`): linked, nothing inlined.
let own_css = Assets::default().stylesheet_href("/static/app.css");
// No stylesheet at all (your layout links its own CSS).
let no_css = Assets::default().no_stylesheet();
# let _ = (own_css, no_css);
```

To start from the built-in stylesheet and edit it, run `rush eject css`. It writes the default CSS to `static/app.css` and adds the `stylesheet_href` line for you.

To **add** to a stylesheet, use `extra_stylesheet`. It links one more file after the base, in call order. Your rules then win over the base rules. It works with the built-in stylesheet, with `stylesheet_href` and with `no_stylesheet`. The error page links it too. A file in your fingerprinted static directory gets a content hash. An absolute URL (a CDN) is linked as written. A same-origin `href` is a plain `<link>`, so a CSP of `style-src 'self'` allows it. For a CDN `href`, add its host to `style-src` in your `CspPolicy`.

```rust
use onrush::prelude::*;

// The built-in stylesheet, then a few overrides.
let themed = Assets::default().extra_stylesheet("/static/theme.css");
# let _ = themed;
```

`rush gen tailwind` writes the first value for you. After it, onrush links no default CSS.
The built-in pages follow the same choice: the layout, the error pages, the derived resource
pages, `rush eject` copies and the auth pages. Your stylesheet is then the only one.
With `no_stylesheet()`, the built-in error page has no CSS at all, because it does not use your
layout. To style it, write `templates/errors/default.html` (see
[Error pages](https://github.com/onrush-rs/onrush/blob/main/docs/src/i18n.md#error-pages)).

Built-in HTML never uses inline `style` attributes. It uses class names only, so a Tailwind or
plain stylesheet can target them. The default stylesheet styles some of these classes. The
others are hooks for your own CSS:

| Source | Classes |
|---|---|
| Layout | `container`, `rush-header`, `brand`, `rush-footer`, `flash`, `flash--info`, `flash--success`, `flash--warning`, `flash--error` |
| Built-in error page | `container`, `field-errors`, `error-detail` |
| `Form` and `Field` | `field`, `field--error`, `field-errors`, `form-errors`, `hint`, `checkbox` |
| Derived pages | `resource-header`, `resource-action`, `resource-danger`, `resource-child`, `resource-children`, `resource-history`, `resource-links`, `bulk-actions`, `bulk-buttons`, `pagination`, `empty`, `records`, `record`, `visually-hidden` |

To own the markup too, replace the layout. Write your own base template and extend it from the
ejected pages in place of `onrush:layout`. Derived pages keep working, because they only need the
blocks and the context that the page template documents.

The built-in resource and admin templates print their words as `{{ rush_ui.<key> }}` values
(`rush_ui.download_csv`, `rush_ui.edit`, ...). An ejected copy keeps them, so a catalogue still
translates it. The keys are in the i18n chapter. `rush_ui` is a reserved context key.

Two small parts do not follow this choice. The live client always inlines a short `<style>`
with state rules only (`.htmx-request`, `.rush-*-loading`, `[data-rush-live]`). These rules dim a
loading control and mark a live error. Your CSS can override them. The admin pages add a small `<style>` of their own. The dev
mailbox, the jobs dashboard, the MCP consent page and the core fallback error page carry their own CSS and ignore this choice.

### Serving assets from a CDN

You can point every asset URL under a mount at an external host instead of the own routes of this app.
The host can be a CDN, an object store or a reverse proxy. Use `assets::hosted_at(mount, base_url)`.
After that call, `asset()` for a path under `mount` returns `{base_url}/{hashed-filename}` and not
`{mount}/{hashed-filename}`. The app registers **no route** for `mount` at all. Do not call
`fingerprinted_static` or `static_files` for it:

```rust,no_run
// `fingerprint_dir` hashes real files on disk (a "public" directory this doctest
// sandbox doesn't have) — shown `no_run` for that reason, not because the API itself
// is in question.
use onrush::prelude::*;

assets::fingerprint_dir("/static", "public").unwrap(); // hash the files; nothing served
assets::hosted_at("/static", "https://cdn.example.com/assets");
// Now `asset("/static/app.css")` → "https://cdn.example.com/assets/app-<hash>.css".
// Upload public/'s hashed files to the CDN yourself as part of your deploy.
```

### The manifest: resolving URLs without the files on disk

`fingerprint_dir` (and `fingerprinted_static`) hash the bytes of every file to build the `asset()`
mapping. The files must be *present* wherever it runs. Two situations do not have the files:

- The CDN case above. This app never has the files. It only uploads them at deploy time.
- An immutable deploy where every boot hashes unchanged files again. This is wasted work.

The fix is a manifest file. It is the same content-hash mapping. The app writes it once and loads it. It
does not compute it again:

```sh
# Offline, no app boot required — same hashing `fingerprinted_static` does at boot.
rush assets fingerprint /static public --out static-manifest.json
```

Load it at boot instead of hashing:

```rust,no_run
// `load_manifest` reads a real manifest file this doctest sandbox doesn't have —
// shown `no_run` for that reason, not because the API itself is in question.
use onrush::prelude::*;

// The CDN case: register the URL mapping only, no local files, no route.
assets::load_manifest("/static", "static-manifest.json").unwrap();
assets::hosted_at("/static", "https://cdn.example.com/assets");

// The immutable-deploy case: still serve `public` locally, just skip re-hashing it.
let router = Router::new()/* … */
    .fingerprinted_static_with_manifest("/static", "public", "static-manifest.json");
```

`assets::write_manifest(mount, path)` writes the same file from in-process state (after
`fingerprint_dir` or `fingerprinted_static`). Use it if you prefer to produce the file from a running
boot and not with the offline `rush assets fingerprint` command.

## The `Form` builder

`Form` renders a `<form>` and handles method override transparently. Build it by **composing pieces**.
Never `format!` rendered HTML fragments together. These are the pieces:

- `.field(...)` is one labeled input.
- `.fieldset(...)` groups several fields under a `<legend>`.
- `.html(...)` is a hand-rolled fragment that is not a field.
- A terminal call finishes the form. It returns the escaped `<form>...</form>` as a `SafeHtml`.

Call `.csrf(token)` to embed a CSRF token. It is required for state-changing forms
(`POST`/`PUT`/`PATCH`/`DELETE`). A read-only `GET` form can omit it.

```rust
use onrush::prelude::*;

# fn _example(session: Session, params: std::collections::BTreeMap<String, String>, errors: ValidationErrors) {
let form = Form::new("/posts")            // action
    .method("post")            // "get", "post", "put", "patch", "delete"
    .csrf(session.csrf_token()) // required for state-changing forms
    .field(Field::text("title").label("Title").value_from(&params).errors(errors.get("title")))
    .field(Field::textarea("body").label("Body"))
    .field(Field::checkbox("published").label("Published"))
    .submit("Save post");       // the common case: one submit button, terminal
# let _ = form;
# }
```

`.submit(label)` is the terminal call for the common case of a single button. For a closing row with
more than one button or link (Save next to Cancel), use `.actions(...)` instead. It is also terminal. A
small `SubmitRow` closure builds it. The "Cancel" link therefore never needs hand-written `<a>`
markup either:

```rust
use onrush::prelude::*;

# struct Post { id: i64 }
# fn _example(session: Session, values: std::collections::BTreeMap<String, String>, post: Post) {
let form = Form::new(format!("/posts/{}", post.id))
    .method("put")
    .csrf(session.csrf_token())
    .field(Field::text("title").label("Title").value_from(&values))
    .actions(|row| row.submit("Save").link(format!("/posts/{}", post.id), "Cancel"));
# let _ = form;
# }
```

A form can have no submit button of its own. An example is a form that a `rush-click` handler elsewhere
on the page drives entirely. It finishes with `.finish()` instead. This gives the same wrapping, with
no closing row appended.

Render the resulting `SafeHtml` into a page template. The builder escaped its own inputs, so it prints
with plain `{{ form }}` (see [`SafeHtml`](#safehtml--framework-html-without--safe) above):

```jinja
{% extends "onrush:layout" %}
{% block content %}
<h1>{{ title }}</h1>
{{ form }}
{% endblock %}
```

```rust
use onrush::prelude::*;

# fn _example(session: Session, form: SafeHtml) {
page_template(&session, "form_page.html", context! { title => "New post", form => form });
# }
```

For the methods `put`, `patch` and `delete`, `Form` renders `method="post"` on the `<form>` element. It
injects a hidden `<input name="_method" value="PUT">` field.

A form that contains a file input needs `multipart/form-data` encoding. Without it, the browser submits
only the *name* of the file, never its contents. Set it explicitly with `.multipart(true)`:

```rust
use onrush::prelude::*;

# struct Post { id: i64 }
# fn _example(session: Session, post: Post) {
Form::new(format!("/posts/{}/cover", post.id))
    .csrf(session.csrf_token())
    .multipart(true)   // required whenever the form has a Field::file / <input type="file">
    .field(Field::file("cover").label("Cover image").accept("image/*"))
    .submit("Upload");
# }
```

See [File Uploads](https://github.com/onrush-rs/onrush/blob/main/docs/src/uploads.md) for the handler side.

### A form from a resource: `conn.form_for::<R>(action)`

For the own form of a resource, do not list the fields. `conn.form_for::<R>(action)` derives them from
the schema of the model. The one declaration that feeds the changeset, the JSON API and the MCP tools
therefore feeds the form too. It returns the ordinary `Form`. This includes the CSRF token and the
handling of its own origin. It has a "Save" button until `.submit(..)` or `.actions(..)` replaces it.
Anything extra uses the builder that you already know.

```rust
use onrush::prelude::*;

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key] #[auto] id: Uuid,
    /// Shown in lists and the browser tab.
    #[rush(required, max_length = 140)] title: String,
    #[rush(textarea)] body: String,
    #[rush(url)] source: Option<String>,
    published: bool,
    #[rush(private)] review_token: Option<String>,
}

# fn _example(conn: &Conn, post: &Post, errors: &ValidationErrors) -> Response {
// New: the inputs are filled from what the request submitted.
let new_form = conn.form_for::<Post>("/posts");
// Edit: the record's values (then a submitted body's over them), sent as PATCH.
let edit_form = conn.form_for_record(&format!("/posts/{}", post.id), post);
// A failed create or update: the same form, with the messages next to their inputs,
// printed by the template with plain `{{ form }}`: a `Form` is already-safe HTML in a context.
conn.render_invalid("posts_form.html", context! { form => conn.form_for::<Post>("/posts").errors(errors) })
# }
```

The fields come from the **writable surface** of the resource. The form offers nothing that the
changeset would drop. These never render, not even as a hidden input:

- `private`, `actor`, `readonly`, `skip` and attachment columns,
- the key and the timestamps,
- the soft-delete marker,
- relation fields,
- the foreign key of a `belongs_to`. A parent usually comes from the URL and you set it with `put`. If
  a form really must pick a parent, add the field yourself with `.field(..)`.

To leave a field out of the HTML is not protection. A foreign key is still in the cast allowlist. So
`create` and `update` accept a submitted `post_id`, unless the column is `#[rush(readonly)]` (then only
`put` sets it). The input follows the column:

| Column | Input |
|---|---|
| `String` | `text`; `#[rush(textarea)]` a `<textarea>`, `email` an email input, `url` a url input, `one_of = [..]` a `<select>`: a blank option (clears an optional column; a required one must be picked), then those values |
| `bool` | checkbox (unchecked submits `false`) |
| `i64` / `f64` | number / number with `step="any"` |
| `#[rush(decimal)]` | number stepped to `0.01`, shown as `12.34` |
| `#[rush(datetime)]` | `datetime-local`, in the app zone (`RUSH_TIME_ZONE`, default `UTC`); a stored value with seconds keeps them, with `step="1"`. Read the submission with `conn.local_input::<R>()`, not `conn.input()`, when the zone is not `UTC` |
| `Uuid` (and any column type added later) | text |

`required`, `min_length`/`max_length` and `min`/`max` become the matching attributes. This is a
convenience in the browser. The server still validates. The label is the `#[rush(title = "..")]` of the
column, else the humanized column name (`published_at` is "Published at"). `#[rush(hide(form))]` leaves
a column out of the form. The `///` doc comment of a field is its hint. It is escaped like
every other value.

`Form::errors(&errors)` is not specific to `form_for`. It puts each message under its `.field(..)`
input (inside a `.fieldset(..)` too). It puts the form-wide `_base` messages above the fields. It also
puts there any message for a field that the form shows no input for. It prefixes such a message with its
name, so a 422 never hides the reason. On an edit page that you reach by `GET`, `form_for_record` shows
the record as stored. A query string never replaces its values.

### Repeated rows in one form

Give every row a numeric position. For example, the second cost can submit
`costs[1][label]` and `costs[1][amount]`. If someone removes the first row,
the remaining row keeps its position and its own errors.

```rust
# use onrush::prelude::*;
# fn example(conn: &Conn, index: usize) -> Result<()> {
let form = conn.form("/costs")
    .field(Field::text("label").in_row("costs", index).value_from(conn.input()))
    .field(Field::exact_decimal("amount").in_row("costs", index).value_from(conn.input()));

let mut errors = ValidationErrors::new();
for (index, row) in conn.input().rows("costs")? {
    let label = row.get("label").unwrap_or_default();
    let mut invalid = ValidationErrors::new();
    if label.trim().is_empty() {
        invalid.add("label", "Enter a description.");
    }
    errors.extend_row("costs", index, invalid);
}
let form = form.errors(&errors);
# let _ = form;
# Ok(())
# }
```

`rows` returns a map in numeric order. Each value is a `Params`, so repeated
checkboxes and `get_all` work as usual. An invalid position like `01` or `-1` gives a 400.
Use the position to match form fields only. Check stored row ids through the actor's
scope and save dependent writes [in one transaction](transactions.md#queries-and-actors-in-a-transaction).
`extend_row` keeps translation keys and puts a row-wide error under `costs[1][_base]`.
To stop at the first failed write, use
`tx.create_with(changes).await.map_err(|e| e.in_row("costs", index))?`.
This attaches validation errors to the row and propagates other errors unchanged.

### Grouping fields: `.fieldset(...)`

Group related fields inside a `<fieldset>`, with an optional `<legend>`. Pass a closure that builds a
`Fieldset` in the same way that you build the outer `Form`. Use `.field(...)` and `.html(...)`. They
chain:

```rust
use onrush::prelude::*;

# fn _example(session: Session) {
let form = Form::new("/orders")
    .csrf(session.csrf_token())
    .fieldset(|address| {
        address
            .legend("Shipping address")
            .field(Field::text("street").label("Street"))
            .field(Field::text("city").label("City"))
    })
    .submit("Place order");
# let _ = form;
# }
```

### Arbitrary markup: `.html(...)`

`.html(fragment)` appends an already-rendered HTML fragment where you call it in the chain. Examples are
help text, a `<hr>`, or the output of one of your own view helpers. Unlike `.field(...)`, **nothing here
is escaped**. It therefore takes a `SafeHtml`, not a string. Hand-written markup is
`.html(SafeHtml::from_trusted("<hr>"))`. This is a decision that you can grep for. Escape any dynamic
value yourself with `escape_html` before it goes inside `from_trusted`. A plain `&str` or `String` does
not compile. There is deliberately no `From<String>` for `SafeHtml`. The output of `Field::render` and
of the other builders already is a `SafeHtml`.

### URLs in builders

These items pass their URL through `onrush_view::sanitize_url`:

- `Form::new(action)` (and so `conn.form(action)`),
- the `hx-post` and `hx-get` that it emits,
- `SubmitRow::link(href, ..)`,
- the template function `form_open(action)`.

Relative URLs render as written. These are a path, `?q=1`, `#frag` and protocol-relative `//host`. The
schemes `http`, `https`, `mailto` and `tel` also render as written. Anything else renders as `#`:
`javascript:`, `js:`, `data:`, `vbscript:`, an unknown scheme, and any disguise of one by case,
whitespace, control characters or entities. The app logs a refusal at `warn` in development and at
`debug` elsewhere, so a stranger cannot fill a production log. It never panics. The policy is like the
link helpers of Phoenix, with a narrower allowlist. The function is called `sanitize_url`, not
`safe_url`. "Safe" means "already escaped" everywhere else in onrush (`| safe`, `SafeHtml`). This
function escapes nothing.

The refusal is load-bearing for `hx-*`. htmx 4 *evaluates* a request action that starts with `js:` or
`javascript:` as code. It also assigns an `HX-Redirect` value to `location.href`. The vendored
`htmx.min.js` shows this. An unfiltered URL in `hx-get`, `hx-post` or `hx-action` is therefore a script
sink, not only a link. Protocol-relative URLs are allowed, because they can only inherit `http` or
`https`. It is a scheme filter. It is not open-redirect protection: `https://evil.example` passes.

A hand-written `href`, `src` or `action` in a template can use the same filter. So can any `hx-*`
attribute that you build from data: `{{ url | sanitize_url }}`.

```jinja
<a href="{{ site.url | sanitize_url }}">{{ site.name }}</a>
<button hx-get="{{ item.endpoint | sanitize_url }}">Load</button>
```

The filter returns a plain string, not a safe value. Autoescape therefore still runs on its result.
`javascript:alert(1)` renders as `#`. `/a?b=1&c=2` still renders with `&amp;`. The filter checks the
scheme only. It does not escape, and it is not `| safe`. `form_open(action)` also keeps the CSRF token
out of a form whose action is on another origin. `Form` does the same, and it also leaves the token out
of `GET` forms.

## The `Field` builder

`Field` renders a label, the input and the validation errors in one call. Pass it straight to
[`Form::field`](#the-form-builder). This is the common path. You do not need `.render()` in application
code. `Field` also has its own `.render() -> SafeHtml`. Use it in the rarer case where you build HTML
fragments by hand (a `.html(...)` fragment, the [inline-HTML](#sending-html-without-a-template-file)
escape hatch):

```rust
use onrush::prelude::*;

# fn _example(params: std::collections::BTreeMap<String, String>, errors: ValidationErrors) {
// Text input
let _rendered: SafeHtml = Field::text("title")
    .label("Title")              // defaults to humanized field name ("Title")
    .value_from(&params)         // pre-fill from submitted params
    .errors(errors.get("title")) // Option<&[String]>
    .render();                   // -> SafeHtml — only needed outside a Form builder chain

// Other input kinds
let _ = Field::email("email");
let _ = Field::password("password");   // value is never echoed back
let _ = Field::number("count");
let _ = Field::decimal("price");       // <input type="number" step="any"> — for a #[rush(decimal)]
                                        // money column, add .step("0.01") and pre-fill with
                                        // onrush::orm::format_decimal
let _ = Field::textarea("body");
let _ = Field::checkbox("published");
let _ = Field::date("published_at");
let _ = Field::datetime_local("starts_at");  // <input type="datetime-local"> — pairs with
                                              // #[rush(datetime)]; pre-fill with
                                              // onrush::orm::format_datetime_local
let _ = Field::hidden("token").value("abc");
let _ = Field::select("role", [("admin", "Admin"), ("user", "User")]).value("user");
let _ = Field::file("avatar").accept("image/*");   // remember to set .multipart(true) on the Form
# }
```

These are the builder methods:
- `.label("Text")` is an explicit label. Without it, the builder humanizes the field name: `first_name` becomes `First name`.
- `.value("text")` pre-fills the value.
- `.value_from(&params)` pre-fills from a `&BTreeMap<String, String>` (the submitted form params).
- `.placeholder("…")` sets the placeholder text.
- `.required(true)` marks the field required. This is a client-side hint only. The server enforces it through the changeset.
- `.checked(true)` is for checkboxes.
- `.errors(opt_messages)` attaches validation messages. It renders them with the class `field--error`.
- `.step("any")` is for number inputs. `Field::decimal` uses `step="any"` automatically.
- `.accept("image/*")` is for file inputs. It filters the file picker of the browser. This is a UX hint only. The server must still validate the upload (see [File Uploads](https://github.com/onrush-rs/onrush/blob/main/docs/src/uploads.md)).

`Field` HTML-escapes every value that it interpolates. The rendered `SafeHtml` therefore prints with
plain `{{ field }}`. You need no `| safe`.

`Field::file` never echoes a value (browsers ignore values on file inputs). A re-rendered form cannot
fill it again. The user picks the file again, as in every framework.

`Field::checkbox` renders a hidden `<input type="hidden" name="…" value="false">` *before* the checkbox
(the Rails and Phoenix trick). An unchecked box then submits `false` and does not submit nothing. If a
user unchecks a checkbox on an edit form, the app persists `false`.

A hidden field renders with no label or errors:

```rust
use onrush::prelude::*;

let _html: SafeHtml = Field::hidden("_method").value("PUT").render();  // note: Form handles this automatically
```

## htmx

[htmx](https://htmx.org) is part of the default layout. It is for interactivity that is shaped like a
request. [Live Views & Pub/Sub](https://github.com/onrush-rs/onrush/blob/main/docs/src/live-views-pubsub.md#choosing-htmx-vs-live-views)
describes when to use htmx and when to use a live view. Write `hx-*` attributes directly in your HTML
templates:

```jinja
<button hx-post="/clicked" hx-swap="outerHTML">Click me</button>
<form hx-post="/posts" hx-target="#list"><!-- … --></form>
<div hx-get="/stats" hx-trigger="every 5s" hx-swap="innerHTML">loading…</div>
```

The `htmx` module (in the prelude) builds the surrounding pieces as `SafeHtml`s. They print with plain
`{{ x }}`:

| Item | Purpose |
|---|---|
| `htmx::script()` | The `<script>` tag loading htmx from the CDN, pinned to `htmx::HTMX_VERSION`. The default layout does **not** call it: the layout goes through `assets` and uses the vendored, self-hosted htmx |
| `htmx::script_from(HtmxSource)` | The script tag for a chosen source: `Cdn`, `CdnPinned("sha384-…")` (SRI), `SelfHosted("/static/htmx.min.js")`, or `None` |
| `htmx::flash_oob(kind, message)` | An out-of-band flash banner a fragment response can carry, so a message shows on a swap |

### The CSRF token is handled for you

A session-aware page puts `hx-headers` on `<body>`. Every htmx request therefore sends `X-CSRF-Token`.
This includes requests that are not `<form>` submissions and so carry no hidden `_csrf_token` field. Any
`hx-post`, `hx-put`, `hx-patch` or `hx-delete` on a plain element depends on this. Without it, the
browser pipeline rejects the request, because a `<button>` has no hidden field to send.

Two consequences are worth knowing:

- A page that the **session-less** `layout_template` renders (a cached or static page) has no token to
  inherit. A state-changing htmx request from such a page gives a 403. This is correct. A shared page
  must never bake in a token for each session.
- Suppose you load the `hx-compat` extension. Set `htmx.config.compat.useExplicitInheritace = true`.
  Otherwise compat switches htmx back to implicit inheritance. This changes which attribute spelling
  htmx looks for. onrush emits both spellings, so either mode works. But explicit is the better default
  for a new app.

This is already the default. The `htmx` of `Assets::default()` is
`HtmxChoice::SelfHosted("/static/vendor/htmx.min.js")`, and `rush new` scaffolds the file. It is a
stronger guarantee than the Subresource Integrity hash of a CDN. The hash only checks again on every
request. The vendored default fails the build outright. It needs no configuration. `rush assets vendor`
(see
[Vendoring remote assets](#vendoring-remote-assets-checksum-pinned-no-cdn-trust-at-request-time) above)
verifies the checksum again on every build and CI run. Trust the CDN instead only as an explicit opt-in:
`Assets::default().htmx_cdn()`.

> **htmx 4 is the default.** `HTMX_VERSION` pins `4.0.0`. This is the first stable 4.x release
> ([four.htmx.org](https://four.htmx.org)). Every `rush new` app gets it by default. The `latest`
> dist-tag of npm still resolves to the 2.x line, so the pins name the exact version and not a tag. Two
> behavioral defaults of htmx 4 differ from 1.x and 2.x. Know them before you write `hx-*` attributes:
>
> - **Attribute inheritance is opt-in.** `hx-confirm` on a parent no longer applies to its children,
>   unless you write `hx-confirm:inherited`.
> - **Non-2xx responses swap by default.** htmx now swaps the body of a 4xx or 5xx response into the
>   target. It does not ignore it. Suppose your error handler returns styled HTML that you do not want
>   swapped in. Set an explicit `hx-swap` policy (for example `hx-swap="none"` on error, handled
>   through `htmx:responseError`).
>
> To stay on the 2.x line, pin it yourself. Use `HtmxSource::CdnPinned` or `SelfHosted` at a version of
> your choice, instead of the default `htmx::script()`.

