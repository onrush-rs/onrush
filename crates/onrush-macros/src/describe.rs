//! Schema metadata for `#[derive(Resource)]`: the doc comments on the struct and its
//! fields become `description`s in the generated `ResourceSchema`, and the schema
//! values themselves are emitted through the (`const`) constructors rather than
//! struct literals, so the schema types can grow new metadata without breaking the
//! expansion (they are `#[non_exhaustive]`).

use std::collections::HashMap;

use proc_macro2::TokenStream as TokenStream2;
use quote::quote;
use syn::{Attribute, Data, DeriveInput, Fields, Meta};

/// The summary of an item's `///` doc comment: its first paragraph (up to the first blank
/// line, the rustdoc summary convention), lines joined with a space. A code fence or a
/// heading also ends it (a leading heading is skipped as a title). `None` when there is no
/// (non-blank) doc.
///
/// Only the first paragraph is published: the rest of a doc comment is usually
/// maintainer-facing detail (examples, caveats, links), and these descriptions reach
/// public edges.
///
/// `#[doc(hidden)]` on the item opts it out: the doc stays a source comment and no
/// `description` is published. Only literal doc strings are read, so a
/// `#[doc = include_str!(..)]` contributes nothing.
pub fn doc_text(attrs: &[Attribute]) -> Option<String> {
    if attrs.iter().any(is_doc_hidden) {
        return None;
    }
    let mut lines: Vec<String> = Vec::new();
    'attrs: for attr in attrs {
        if !attr.path().is_ident("doc") {
            continue;
        }
        let Meta::NameValue(nv) = &attr.meta else {
            continue;
        };
        let syn::Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Str(s),
            ..
        }) = &nv.value
        else {
            continue;
        };
        // A `#[doc = "..."]` value may itself span lines (`/** */` comments), and an empty
        // `///` line is a paragraph break (`"".lines()` yields nothing, so test emptiness).
        let value = s.value();
        let mut parts: Vec<&str> = value.lines().collect();
        // A `/** */` block written Javadoc-style (` * text` on every line) reaches the
        // macro with its stars: strip that column, as rustdoc does, so a ` *` line is the
        // blank line it reads as.
        let starred = parts.len() > 1
            && parts
                .iter()
                .map(|l| l.trim())
                .filter(|l| !l.is_empty())
                .all(|l| l.starts_with('*'));
        if parts.is_empty() {
            parts.push("");
        }
        for line in parts {
            let mut line = line.trim();
            if starred {
                line = line.strip_prefix('*').unwrap_or(line).trim();
            }
            // A code block is never prose, even straight after the summary's last line.
            if line.starts_with("```") || line.starts_with("~~~") {
                break 'attrs;
            }
            // A heading is a block of its own: a leading one is a title, not the summary,
            // and one after text ends the summary. So does a setext underline (`===`/`---`).
            if is_atx_heading(line) {
                if lines.is_empty() {
                    continue;
                }
                break 'attrs;
            }
            if !lines.is_empty() && is_setext_underline(line) {
                break 'attrs;
            }
            if line.is_empty() {
                if lines.is_empty() {
                    continue;
                }
                break 'attrs;
            }
            lines.push(line.to_string());
        }
    }
    (!lines.is_empty()).then(|| lines.join(" "))
}

/// `# Title` … `###### Title` (a markdown ATX heading), not `#hashtag`.
fn is_atx_heading(line: &str) -> bool {
    let hashes = line.bytes().take_while(|&b| b == b'#').count();
    (1..=6).contains(&hashes) && line[hashes..].chars().next().is_none_or(|c| c == ' ')
}

/// A line of only `=` or only `-` (a setext heading underline, or a rule after text).
fn is_setext_underline(line: &str) -> bool {
    !line.is_empty() && (line.bytes().all(|b| b == b'=') || line.bytes().all(|b| b == b'-'))
}

/// `#[doc(hidden)]` (alone or among other `doc(..)` flags).
fn is_doc_hidden(attr: &Attribute) -> bool {
    if !attr.path().is_ident("doc") {
        return false;
    }
    let Meta::List(list) = &attr.meta else {
        return false;
    };
    let mut hidden = false;
    let _ = list.parse_nested_meta(|meta| {
        if meta.path.is_ident("hidden") {
            hidden = true;
        }
        // Skip any `= value` / `(..)` payload of other flags.
        if meta.input.peek(syn::Token![=]) {
            let _: syn::Expr = meta.value()?.parse()?;
        } else if meta.input.peek(syn::token::Paren) {
            let _content;
            syn::parenthesized!(_content in meta.input);
        }
        Ok(())
    });
    hidden
}

/// The doc comments of a struct's named fields, by field name (raw `r#` prefix removed).
pub fn field_docs(input: &DeriveInput) -> HashMap<String, String> {
    let mut out = HashMap::new();
    if let Data::Struct(s) = &input.data
        && let Fields::Named(named) = &s.fields
    {
        for f in &named.named {
            if let (Some(ident), Some(doc)) = (&f.ident, doc_text(&f.attrs)) {
                out.insert(ident.to_string().trim_start_matches("r#").to_string(), doc);
            }
        }
    }
    out
}

/// `.with_description("…")` when there is a doc, otherwise nothing.
pub fn with_description(doc: Option<&str>) -> TokenStream2 {
    match doc {
        Some(d) => quote!(.with_description(#d)),
        None => quote!(),
    }
}

/// `FieldSpec::new(name, ty, &[constraints])` + the field's doc.
pub fn field_spec(
    orm: &TokenStream2,
    name: &str,
    field_type: TokenStream2,
    constraints: &[TokenStream2],
    doc: Option<&str>,
    title: Option<&str>,
    choices: Option<&TokenStream2>,
) -> TokenStream2 {
    let desc = with_description(doc);
    let title = title.map(|t| quote!(.with_title(#t)));
    let choices = choices.map(|c| quote!(.with_choices(#c)));
    quote! {
        #orm::FieldSpec::new(#name, #field_type, &[#(#constraints),*]) #desc #title #choices
    }
}

/// `ActionSpec::new(...)` for one operation.
pub fn action_spec(
    orm: &TokenStream2,
    name: &str,
    kind: TokenStream2,
    accepts: &[&String],
    member: bool,
    returns: TokenStream2,
    mutating: bool,
) -> TokenStream2 {
    quote! {
        #orm::ActionSpec::new(#name, #orm::ActionKind::#kind, &[#(#accepts),*], #member, #orm::Returns::#returns, #mutating)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn docs(src: &str) -> Option<String> {
        let input: DeriveInput = syn::parse_str(src).unwrap();
        doc_text(&input.attrs)
    }

    #[test]
    fn only_the_first_paragraph_is_published() {
        let got = docs("/// One line,\n/// still the summary.\n///\n/// MORE detail.\nstruct S;");
        assert_eq!(got.as_deref(), Some("One line, still the summary."));
    }

    #[test]
    fn leading_blank_lines_are_skipped_and_blank_docs_are_none() {
        assert_eq!(docs("///\n/// Hi\nstruct S;").as_deref(), Some("Hi"));
        assert_eq!(docs("///\n///\nstruct S;"), None);
        assert_eq!(docs("struct S;"), None);
    }

    #[test]
    fn a_block_doc_stops_at_its_first_blank_line() {
        assert_eq!(
            docs("/** Summary\n\n   detail */\nstruct S;").as_deref(),
            Some("Summary")
        );
    }

    #[test]
    fn a_code_fence_right_after_the_summary_is_not_published() {
        let got = docs("/// Creates a post:\n/// ```\n/// let key = SECRET;\n/// ```\nstruct S;");
        assert_eq!(got.as_deref(), Some("Creates a post:"));
        assert_eq!(docs("/// ```\n/// code\n/// ```\nstruct S;"), None);
        assert_eq!(docs("/// ~~~\n/// code\n/// ~~~\nstruct S;"), None);
    }

    #[test]
    fn a_javadoc_style_block_is_cut_at_its_star_only_line() {
        let src =
            "/**\n * Summary line,\n * continued.\n *\n * DETAIL never published.\n */\nstruct S;";
        assert_eq!(docs(src).as_deref(), Some("Summary line, continued."));
    }

    #[test]
    fn headings_are_blocks_of_their_own() {
        // A leading heading is a title; the summary is the paragraph under it.
        assert_eq!(
            docs("/// # Post\n/// A blog post.\n///\n/// MORE\nstruct S;").as_deref(),
            Some("A blog post.")
        );
        // A heading after text ends the summary.
        assert_eq!(
            docs("/// A blog post.\n/// # Examples\n/// MORE\nstruct S;").as_deref(),
            Some("A blog post.")
        );
        // A setext underline ends it too, keeping the heading text.
        assert_eq!(
            docs("/// A blog post\n/// ===========\n/// MORE\nstruct S;").as_deref(),
            Some("A blog post")
        );
        // `#tag` is not a heading.
        assert_eq!(docs("/// #tag one\nstruct S;").as_deref(), Some("#tag one"));
    }

    #[test]
    fn doc_attributes_and_crlf_read_like_doc_comments() {
        let src = "#[doc = \" First,\"]\n#[doc = \" second.\"]\n#[doc = \"\"]\n#[doc = \" MORE\"]\nstruct S;";
        assert_eq!(docs(src).as_deref(), Some("First, second."));
        let crlf = "#[doc = \" One,\\r\\n two.\\r\\n\\r\\n MORE\"]\nstruct S;";
        assert_eq!(docs(crlf).as_deref(), Some("One, two."));
    }

    #[test]
    fn doc_hidden_opts_out() {
        assert_eq!(docs("/// Hi\n#[doc(hidden)]\nstruct S;"), None);
    }
}
