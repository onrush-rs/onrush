//! Read literal translation calls without interpreting commented-out code as a message.
use super::{Messages, Result};
use minijinja::machinery::{self, Token};
use proc_macro2::{TokenStream, TokenTree};

fn literal<'a>(token: &'a Token<'_>) -> Option<&'a str> {
    match token {
        Token::Str(s) => Some(s),
        Token::String(s) => Some(s),
        _ => None,
    }
}

pub(super) fn template(file: &str, text: &str, messages: &mut Messages) -> Result<()> {
    machinery::parse(text, file, Default::default(), Default::default())
        .map_err(|e| format!("{file}: {e}"))?;
    let tokens = machinery::tokenize(text, false, Default::default(), Default::default())
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| format!("{file}: {e}"))?;
    for (i, (token, span)) in tokens.iter().enumerate() {
        if !matches!(token, Token::Ident("t"))
            || matches!(
                i.checked_sub(1).map(|p| &tokens[p].0),
                Some(Token::Dot | Token::Pipe)
            )
        {
            continue;
        }
        let [(Token::ParenOpen, _), (key, _), (sep, _), rest @ ..] = &tokens[i + 1..] else {
            continue;
        };
        let Some(id) = literal(key) else { continue };
        if !matches!(sep, Token::Comma | Token::ParenClose) {
            continue;
        }
        let default = if matches!(sep, Token::Comma) {
            rest.first().and_then(|(t, _)| literal(t))
        } else {
            None
        };
        let mut names = super::Names::new();
        if matches!(sep, Token::Comma) {
            let mut depth = 0;
            for pair in rest.windows(2) {
                match &pair[0].0 {
                    Token::ParenOpen | Token::BracketOpen | Token::BraceOpen => depth += 1,
                    Token::ParenClose if depth == 0 => break,
                    Token::ParenClose | Token::BracketClose | Token::BraceClose => depth -= 1,
                    Token::Ident(name) if depth == 0 && matches!(pair[1].0, Token::Assign) => {
                        names.insert(name.to_string());
                    }
                    _ => {}
                }
            }
        }
        messages.add(
            id,
            default,
            Some(names),
            format!("{file}:{}", span.start_line),
        )?;
    }
    Ok(())
}

fn string(token: &TokenTree) -> Option<String> {
    if let TokenTree::Literal(lit) = token {
        syn::parse_str::<syn::LitStr>(&lit.to_string())
            .ok()
            .map(|s| s.value())
    } else {
        None
    }
}

pub(super) fn rust(file: &str, text: &str, messages: &mut Messages) -> Result<()> {
    fn walk(file: &str, stream: TokenStream, messages: &mut Messages) -> Result<()> {
        let tokens: Vec<_> = stream.into_iter().collect();
        for (i, t) in tokens.iter().enumerate() {
            if let TokenTree::Group(g) = t {
                walk(file, g.stream(), messages)?;
            }
            let TokenTree::Ident(ident) = t else { continue };
            let method = (ident == "t" || ident == "t_with")
                && i > 0
                && matches!(&tokens[i-1],TokenTree::Punct(p) if p.as_char()=='.');
            let key = ident == "new"
                && i >= 3
                && matches!(&tokens[i-3],TokenTree::Ident(id) if id=="MessageKey");
            let args = match &tokens[i + 1..] {
                [TokenTree::Punct(p), TokenTree::Group(g), ..]
                    if ident == "t" && p.as_char() == '!' =>
                {
                    g
                }
                [TokenTree::Group(g), ..] if method || key => g,
                _ => continue,
            };
            let args: Vec<_> = args.stream().into_iter().collect();
            let Some(id) = args.first().and_then(string) else {
                continue;
            };
            if method && onrush_view::copy::english(&id).is_some() {
                continue;
            } // Built-in chrome uses snake_case.
            let default = args.get(2).and_then(string);
            let names = if method || key {
                None
            } else {
                Some(
                    args.windows(3)
                        .filter_map(|arg| match arg {
                            [
                                TokenTree::Punct(c),
                                TokenTree::Ident(name),
                                TokenTree::Punct(eq),
                            ] if c.as_char() == ',' && eq.as_char() == '=' => {
                                Some(name.to_string())
                            }
                            _ => None,
                        })
                        .collect(),
                )
            };
            messages.add(
                &id,
                default.as_deref(),
                names,
                format!("{file}:{}", ident.span().start().line),
            )?;
        }
        Ok(())
    }
    // A standalone Rust script may have a shebang. Keep the line numbering.
    let text = if text.starts_with("#!") && !text.starts_with("#![") {
        text.find('\n').map_or("", |i| &text[i..])
    } else {
        text
    };
    walk(
        file,
        text.parse().map_err(|e| format!("{file}: {e}"))?,
        messages,
    )
}

/// Only a whole, plain text node in a known presentation element can be rewritten.
/// Keep expressions, attribute values, raw blocks and script bodies out of the edits.
pub(super) fn scan(file: &str, text: &str, apply: bool) -> Result<String> {
    use regex::Regex;
    // A raw block can hold example HTML. Treat that file as review-only.
    let has_raw = Regex::new(r"\{%[-+]?\s*raw\b").unwrap().is_match(text);
    let html = masked_html(file, text)?;
    let tags=Regex::new(r#"(?is)<!--.*?-->|<(script|style|textarea|pre|code|svg)\b[^>]*>.*?</(?:script|style|textarea|pre|code|svg)\s*>|<(/?)([a-z][\w:-]*)(?:[^>"']|"[^"]*"|'[^']*')*>"#).unwrap();
    let mut result = String::new();
    let mut copied = 0;
    let mut last = 0;
    let mut open = None;
    let mut edits = 0;
    for tag in tags.captures_iter(&html) {
        let item = tag.get(0).unwrap();
        let data = &html[last..item.start()];
        let body = data.trim();
        let element = tag.get(3).map(|m| m.as_str());
        let closing = tag.get(2).is_some_and(|m| m.as_str() == "/");
        if body.chars().any(char::is_alphabetic) {
            let start = last + data.len() - data.trim_start().len();
            let line = text[..start].matches('\n').count() + 1;
            let safe = closing
                && open == element
                && matches!(
                    element,
                    Some(
                        "h1" | "h2"
                            | "h3"
                            | "h4"
                            | "p"
                            | "button"
                            | "summary"
                            | "span"
                            | "strong"
                            | "label"
                            | "a"
                            | "th"
                            | "legend"
                            | "small"
                            | "title"
                    )
                )
                && !body.contains(['@', '{', '}', '&', '<', '>', '\n', '\r'])
                && !body.starts_with(['.', '[', '*'])
                && !has_raw;
            if safe {
                let stem = std::path::Path::new(file)
                    .file_stem()
                    .unwrap()
                    .to_string_lossy();
                let slug: String = stem.chars().filter(char::is_ascii_alphanumeric).collect();
                use unicode_normalization::UnicodeNormalization;
                let normalized: String = body
                    .to_lowercase()
                    .replace('ł', "l")
                    .nfd()
                    .filter(char::is_ascii)
                    .collect();
                let words = normalized
                    .split(|c: char| !c.is_ascii_alphanumeric())
                    .filter(|s| !s.is_empty())
                    .take(4)
                    .collect::<Vec<_>>()
                    .join("-");
                let id = format!(
                    "ui-{slug}-{}-{}",
                    if words.is_empty() { "text" } else { &words },
                    &super::hash(body)[..6]
                );
                println!("{file}:{line}  {id}  {body}");
                if apply {
                    result.push_str(&text[copied..start]);
                    result.push_str(&format!(
                        "{{{{ t({id:?}, {}) }}}}",
                        serde_json::to_string(body).unwrap()
                    ));
                    copied = start + body.len();
                    edits += 1;
                }
            } else {
                println!("{file}:{line}  review  {}", body.replace('@', "").trim());
            }
        }
        last = item.end();
        open = if closing { None } else { element };
    }
    result.push_str(&text[copied..]);
    if edits > 0 {
        println!("{file}: wrapped {edits} labels");
    }
    Ok(result)
}

// Only consider literal template data. Keep byte positions for file and line reports.
fn masked_html(file: &str, text: &str) -> Result<String> {
    let mut masked = vec![b'@'; text.len()];
    for item in machinery::tokenize(text, false, Default::default(), Default::default()) {
        let (token, span) = item.map_err(|e| format!("{file}: {e}"))?;
        if let Token::TemplateData(s) = token {
            let start = span.start_offset as usize;
            if text.get(start..start + s.len()) == Some(s) {
                masked[start..start + s.len()].copy_from_slice(s.as_bytes());
            }
        }
    }
    String::from_utf8(masked).map_err(|e| e.to_string())
}

pub(super) fn audit(file: &str, text: &str) -> Result<Vec<String>> {
    use regex::Regex;
    let html = masked_html(file, text)?;
    let tags=Regex::new(r#"(?is)<!--.*?-->|<(?:script|style|svg|code|pre)\b[^>]*>.*?</(?:script|style|svg|code|pre)\s*>|<(?:[^<>"']|"[^"]*"|'[^']*')*>"#).unwrap();
    let attrs=Regex::new(r#"(?is)\s(placeholder|alt|title|aria-label|aria-description|hx-confirm)\s*=\s*(?:"([^"]*)"|'([^']*)')"#).unwrap();
    let mut findings = Vec::new();
    let mut note = |offset: usize, kind: &str, value: &str| {
        let label = value
            .replace('@', " ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if label.chars().any(char::is_alphabetic) {
            let at = offset + value.len()
                - value
                    .trim_start_matches(|c: char| c == '@' || c.is_whitespace())
                    .len();
            let line = text[..at].matches('\n').count() + 1;
            findings.push(format!("{file}:{line} {kind}: {label}"));
        }
    };
    let mut last = 0;
    for tag in tags.find_iter(&html) {
        note(last, "text", &html[last..tag.start()]);
        last = tag.end();
        if tag.as_str().starts_with("<!--")
            || tag.as_str().contains("</") && !tag.as_str().starts_with("</")
        {
            continue;
        }
        for capture in attrs.captures_iter(tag.as_str()) {
            let val = capture.get(2).or_else(|| capture.get(3)).unwrap();
            note(tag.start() + val.start(), &capture[1], val.as_str());
        }
    }
    note(last, "text", &html[last..]);
    Ok(findings)
}
