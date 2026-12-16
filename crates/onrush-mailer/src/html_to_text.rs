//! Best-effort HTML -> plain-text for the auto text/plain alternative.

/// Convert rendered HTML into a readable plain-text approximation for the
/// `text/plain` alternative. Not a faithful renderer — it drops non-content elements
/// (`head`/`style`/`script`/comments), turns block tags into line breaks, surfaces
/// link URLs, decodes common entities, and collapses whitespace.
pub(crate) fn html_to_text(html: &str) -> String {
    let mut out = String::new();
    let mut rest = html;
    // (index into `out` where the current <a>'s text began, its href)
    let mut pending_link: Option<(usize, String)> = None;

    while let Some(lt) = rest.find('<') {
        push_text(&mut out, &rest[..lt]);
        let after_lt = &rest[lt..];

        if after_lt.starts_with("<!--") {
            match after_lt.find("-->") {
                Some(end) => {
                    rest = &after_lt[end + 3..];
                    continue;
                }
                None => break,
            }
        }

        let Some(gt) = after_lt.find('>') else {
            push_text(&mut out, after_lt);
            return normalize(out);
        };
        let raw_tag = &after_lt[1..gt];
        rest = &after_lt[gt + 1..];

        let (closing, name) = parse_tag_name(raw_tag);
        match name.as_str() {
            "style" | "script" | "head" | "title" if !closing => {
                rest = skip_element(rest, &name);
            }
            "br" => out.push('\n'),
            "a" if !closing => {
                if let Some(href) = extract_href(raw_tag) {
                    pending_link = Some((out.len(), href));
                }
            }
            "a" if closing => {
                if let Some((start, href)) = pending_link.take() {
                    let text = out[start..].trim();
                    if !href.is_empty() && text != href {
                        out.push_str(&format!(" ({href})"));
                    }
                }
            }
            n if is_block(n) => ensure_newline(&mut out),
            _ => {}
        }
    }
    push_text(&mut out, rest);
    normalize(out)
}

/// Split `<... >` inner text into `(is_closing, lowercased_element_name)`.
fn parse_tag_name(raw: &str) -> (bool, String) {
    let raw = raw.trim();
    let (closing, rest) = match raw.strip_prefix('/') {
        Some(r) => (true, r.trim_start()),
        None => (false, raw),
    };
    let name = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_lowercase();
    (closing, name)
}

fn is_block(name: &str) -> bool {
    matches!(
        name,
        "p" | "div"
            | "tr"
            | "table"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "li"
            | "ul"
            | "ol"
            | "section"
            | "header"
            | "footer"
            | "article"
            | "nav"
            | "blockquote"
    )
}

/// Return the slice after the closing `</name>` (case-insensitive), or "" if absent.
fn skip_element<'a>(rest: &'a str, name: &str) -> &'a str {
    let needle = format!("</{name}");
    match rest.to_ascii_lowercase().find(&needle) {
        Some(pos) => {
            let after = &rest[pos..];
            match after.find('>') {
                Some(g) => &after[g + 1..],
                None => "",
            }
        }
        None => "",
    }
}

/// Extract the `href` attribute value from a raw `<a …>` tag body.
fn extract_href(raw_tag: &str) -> Option<String> {
    let lower = raw_tag.to_ascii_lowercase();
    let at = lower.find("href")?;
    let after = &raw_tag[at + 4..];
    let after = after.trim_start();
    let after = after.strip_prefix('=')?.trim_start();
    let (quote, body) = match after.chars().next()? {
        q @ ('"' | '\'') => (Some(q), &after[1..]),
        _ => (None, after),
    };
    let end = match quote {
        Some(q) => body.find(q).unwrap_or(body.len()),
        None => body.find(|c: char| c.is_whitespace()).unwrap_or(body.len()),
    };
    Some(body[..end].to_string())
}

/// Append decoded, whitespace-collapsed text to `out`.
fn push_text(out: &mut String, raw: &str) {
    if raw.is_empty() {
        return;
    }
    let decoded = decode_entities(raw);
    let mut last_ws = out.is_empty() || out.ends_with([' ', '\n']);
    for ch in decoded.chars() {
        if ch.is_whitespace() {
            if !last_ws {
                out.push(' ');
                last_ws = true;
            }
        } else {
            out.push(ch);
            last_ws = false;
        }
    }
}

/// Trim trailing spaces and mark a block boundary with a newline.
///
/// Unconditionally pushes `\n` (unless `out` is still empty) rather than only when
/// `out` doesn't already end with one: block dispatch fires on *both* the opening and
/// closing tag of an element, so two adjacent boundaries (e.g. `</p><p>`) must each
/// contribute a newline to produce the blank line that separates paragraphs. Runs of
/// 3+ newlines this (or raw source whitespace) can create are squeezed back down to a
/// single blank line by `normalize`.
fn ensure_newline(out: &mut String) {
    while out.ends_with(' ') {
        out.pop();
    }
    if !out.is_empty() {
        out.push('\n');
    }
}

fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp..];
        if let Some(semi) = after.find(';').filter(|&i| i <= 12)
            && let Some(ch) = decode_one(&after[1..semi])
        {
            out.push(ch);
            rest = &after[semi + 1..];
            continue;
        }
        out.push('&');
        rest = &after[1..];
    }
    out.push_str(rest);
    out
}

fn decode_one(entity: &str) -> Option<char> {
    match entity {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        "nbsp" => Some(' '),
        _ => {
            if let Some(hex) = entity
                .strip_prefix("#x")
                .or_else(|| entity.strip_prefix("#X"))
            {
                u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)
            } else if let Some(dec) = entity.strip_prefix('#') {
                dec.parse::<u32>().ok().and_then(char::from_u32)
            } else {
                None
            }
        }
    }
}

/// Trim per-line trailing space, squeeze runs of blank lines to one, trim ends.
fn normalize(text: String) -> String {
    let mut result = String::with_capacity(text.len());
    let mut blank_run = 0usize;
    for line in text.split('\n') {
        let line = line.trim_end();
        if line.is_empty() {
            blank_run += 1;
            if blank_run == 1 {
                result.push('\n');
            }
        } else {
            blank_run = 0;
            result.push_str(line);
            result.push('\n');
        }
    }
    result.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::html_to_text;

    #[test]
    fn strips_head_style_script_and_comments() {
        let html = "<head><style>.a{color:red}</style></head>\
                    <body><!-- hi --><p>Visible</p><script>x=1</script></body>";
        let text = html_to_text(html);
        assert!(text.contains("Visible"));
        assert!(!text.contains("color:red"));
        assert!(!text.contains("x=1"));
        assert!(!text.contains("hi"));
    }

    #[test]
    fn block_tags_become_newlines() {
        let text = html_to_text("<p>One</p><p>Two</p>");
        assert_eq!(text, "One\n\nTwo");
    }

    #[test]
    fn links_surface_their_url() {
        let text = html_to_text("<a href=\"https://x.com/go\">Click</a>");
        assert_eq!(text, "Click (https://x.com/go)");
    }

    #[test]
    fn link_text_equal_to_url_is_not_duplicated() {
        let text = html_to_text("<a href=\"https://x.com\">https://x.com</a>");
        assert_eq!(text, "https://x.com");
    }

    #[test]
    fn decodes_common_entities() {
        let text = html_to_text("A &amp; B &lt;tag&gt; &#39;q&#39; &#x2f;");
        assert_eq!(text, "A & B <tag> 'q' /");
    }

    #[test]
    fn collapses_whitespace_and_blank_lines() {
        let text = html_to_text("<p>a\n\n   b</p>\n\n\n<p>c</p>");
        assert_eq!(text, "a b\n\nc");
    }
}
