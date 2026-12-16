# ADR 0068: A live view knows the locale of its page

Status: accepted (0.39).

## Context

Run 11 built a Polish clinic app. A live view could not know the language of its viewer. The `Socket` had no locale, and template `t()` reads `locale` from the render context, so a live part printed English with no warning. The author passed `conn.locale().tag()` through the signed params of `conn.live`.

## Decisions

1. **The container carries the tag.** `conn.live` writes the tag of `conn.locale()` in `data-rush-locale`. The tag must be ASCII letters, digits, `-` or `_` (at most 35 bytes). Any other value is dropped.
2. **The signature covers it.** The text that the HMAC (or the session grant) covers is the params JSON, then NUL and the tag. Without a locale it is the params JSON, so a container rendered by 0.38 still verifies. A container with a locale and no params still gets a signature, over an empty params text and the tag.
3. **The join frame echoes it.** `Incoming::Join` has the optional `locale`. The client script reads `data-rush-locale` and sends it. A join whose tag does not match the signature is refused with 4403, as for edited params. A join with no tag has no locale: English.
4. **The socket resolves it again.** At join, the server runs the resolver of the app (`ErrorPages::locale`) on a request for `/?locale=<tag>`. That signal comes first in every resolver of onrush, so the socket and the page use the same catalogue. We did not keep the `ErrorLocale` of the page: it is a closure that cannot cross the socket. On the first paint (`conn.live`), the view gets the shared `ErrorLocale` of the request itself (`Conn::locale_shared`).
5. **`Socket::locale()`** returns the `ErrorLocale`. `render_template` of a live view adds `locale` (the tag) to a map context, unless the view sets one. The value goes through a tokio task-local that `LiveSession` and the socket loop set around `mount`, `handle_event`, `handle_info` and `render`. So a template that a callback renders (a stream item) gets the tag too. A task-local follows the task across an `.await` and is never visible to another task, as a thread-local would be. `LiveView::render` has no access to the socket, so it cannot take the value any other way.
6. **`conn.t` reads two key spaces.** A key of `copy::COPY` is a built-in text. Any other key is looked up as an app message by its full Fluent id. We did not look up a built-in key in the app catalogue first: that would log a miss for each built-in text. The built-in keys are `snake_case`, so an app id with a hyphen never meets one. The derived pages keep the built-in lookup only (`t_builtin`).

## Consequences

- No change for an app that does not install a locale resolver: the view gets English.
- A cached page (ISR) that holds a live container keeps the tag of the request that filled the cache. Render cached pages anonymously and with one locale, or leave the live part out.
- The tag in the container is public, as the params are. It is a display language, not a secret.
