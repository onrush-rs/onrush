//! Parse the same enum choices for action inputs (`InputEnum`) and forms (`FormValue`).
//!
//! ```ignore
//! #[derive(onrush::InputEnum)]
//! pub enum Priority {
//!     Low,
//!     #[rush(rename = "urgent")]
//!     High,
//! }
//! ```
//!
//! The derive emits the inherent `as_str()` and `Display` (both give the wire name), `impl InputEnum` (the wire names, in order) `impl InputType`, `impl ReadValue` and `impl PutValue`. The input
//! derive turns `InputType::CHOICES` into a `one_of` rule, so the cast, the JSON Schema `enum`
//! and the form `<select>` need no code of their own.

use proc_macro2::TokenStream as TokenStream2;
use quote::quote;
use syn::{Data, DeriveInput, Fields};

/// `HighPriority` becomes `high_priority`; an acronym run stays one word (`HTTPCode` becomes
/// `http_code`).
pub fn snake_case(name: &str) -> String {
    let chars: Vec<char> = name.chars().collect();
    let mut out = String::new();
    for (i, c) in chars.iter().enumerate() {
        if c.is_uppercase() {
            let prev_lower =
                i > 0 && (chars[i - 1].is_lowercase() || chars[i - 1].is_ascii_digit());
            let acronym_end = i > 0
                && chars[i - 1].is_uppercase()
                && chars.get(i + 1).is_some_and(|n| n.is_lowercase());
            if prev_lower || acronym_end {
                out.push('_');
            }
            out.extend(c.to_lowercase());
        } else {
            out.push(*c);
        }
    }
    out
}

fn variants(input: &DeriveInput, derive: &str) -> syn::Result<(Vec<String>, Vec<syn::Ident>)> {
    let name = &input.ident;
    if !input.generics.params.is_empty() || input.generics.where_clause.is_some() {
        return Err(syn::Error::new_spanned(
            &input.generics,
            "an input enum is a concrete `'static` enum: it cannot have generics or lifetimes",
        ));
    }
    let data = match &input.data {
        Data::Enum(e) => e,
        Data::Struct(s) => {
            return Err(syn::Error::new_spanned(
                s.struct_token,
                match derive {
                    "FormValue" => {
                        "`FormValue` derives on a fieldless enum. For a form struct derive `FromParams`."
                    }
                    _ => {
                        "`InputEnum` derives on a fieldless enum; for a struct of arguments derive `ActionInput`"
                    }
                },
            ));
        }
        Data::Union(u) => {
            return Err(syn::Error::new_spanned(
                u.union_token,
                format!("`{derive}` derives on a fieldless enum"),
            ));
        }
    };
    if input.attrs.iter().any(|a| a.path().is_ident("rush")) {
        return Err(syn::Error::new_spanned(
            input.attrs.iter().find(|a| a.path().is_ident("rush")),
            "`#[rush(..)]` has no option on an input enum itself; `#[rush(rename = \"..\")]` goes \
             on a variant",
        ));
    }
    if data.variants.is_empty() {
        return Err(syn::Error::new_spanned(
            name,
            "an input enum needs at least one variant; an empty enum has no value to choose",
        ));
    }

    let mut wires: Vec<String> = Vec::new();
    let mut idents = Vec::new();
    for variant in &data.variants {
        if !matches!(variant.fields, Fields::Unit) {
            return Err(syn::Error::new_spanned(
                &variant.fields,
                format!(
                    "variant `{}` carries data: an input enum is fieldless, because a client sends \
                     one name and nothing else. Use a unit variant, and put the extra value in \
                     its own input field",
                    variant.ident
                ),
            ));
        }
        let mut wire = snake_case(&variant.ident.to_string());
        for attr in variant.attrs.iter().filter(|a| a.path().is_ident("rush")) {
            attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("rename") {
                    let lit: syn::LitStr = meta.value()?.parse()?;
                    let value = lit.value();
                    if value.is_empty() || value.trim() != value {
                        return Err(syn::Error::new(
                            lit.span(),
                            "a wire name is not empty and has no leading or trailing space: the \
                             cast trims input, so such a name could never match",
                        ));
                    }
                    wire = value;
                    Ok(())
                } else {
                    Err(meta.error(
                        "unknown #[rush(..)] attribute on an input enum variant; the only option \
                         is `rename = \"wire_name\"`",
                    ))
                }
            })?;
        }
        if let Some(prev) = wires.iter().position(|w| *w == wire) {
            return Err(syn::Error::new_spanned(
                &variant.ident,
                format!(
                    "wire name \"{wire}\" repeats variant `{}`: each variant needs its own name \
                     (use `#[rush(rename = \"..\")]`)",
                    data.variants[prev].ident
                ),
            ));
        }
        wires.push(wire);
        idents.push(variant.ident.clone());
    }

    Ok((wires, idents))
}

// Share the spelling and duplicate checks with action arguments. A form-only
// enum does not need the database traits or a Display implementation.
pub fn form_value(input: DeriveInput, web: TokenStream2) -> syn::Result<TokenStream2> {
    let name = &input.ident;
    let (wires, idents) = variants(&input, "FormValue")?;
    Ok(quote! {
        impl #web::FormValue for #name {
            fn parse_value(value: &str) -> #web::FormResult<Self> {
                match value {
                    #(#wires => ::core::result::Result::Ok(Self::#idents),)*
                    _ => ::core::result::Result::Err(#web::FormFields::invalid_choice()),
                }
            }
        }
    })
}

pub fn expand(input: DeriveInput, orm: TokenStream2) -> syn::Result<TokenStream2> {
    let name = &input.ident;
    let (wires, idents) = variants(&input, "InputEnum")?;
    Ok(quote! {
        impl #name {
            /// The wire name of this variant (`as_str` of `Priority::High` is `"urgent"` after
            /// `#[rush(rename = "urgent")]`). The same text as `InputEnum::wire_name`, with no
            /// trait import.
            pub fn as_str(&self) -> &'static str {
                <#name as #orm::InputEnum>::wire_name(self)
            }
        }

        impl ::std::fmt::Display for #name {
            fn fmt(&self, f: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                f.write_str(<#name as #orm::InputEnum>::wire_name(self))
            }
        }

        impl #orm::InputEnum for #name {
            const VARIANTS: &'static [&'static str] = &[#(#wires),*];

            fn wire_name(&self) -> &'static str {
                match self {
                    #(Self::#idents => #wires,)*
                }
            }

            fn from_wire(name: &str) -> ::std::option::Option<Self> {
                match name {
                    #(#wires => ::std::option::Option::Some(Self::#idents),)*
                    _ => ::std::option::Option::None,
                }
            }
        }

        impl #orm::ReadValue for #name {
            type Inner = #name;

            fn read(value: &#orm::Value) -> ::std::option::Option<#name> {
                match value {
                    #orm::Value::Text(t) => <#name as #orm::InputEnum>::from_wire(t.trim()),
                    _ => ::std::option::Option::None,
                }
            }
        }

        impl #orm::PutValue<#name> for #name {
            fn into_value(self) -> #orm::Value {
                #orm::Value::Text(<#name as #orm::InputEnum>::wire_name(&self).to_string())
            }
        }

        impl #orm::input::InputType for #name {
            const FIELD_TYPE: #orm::FieldType = #orm::FieldType::Text;
            const CHOICES: &'static [&'static str] = <#name as #orm::InputEnum>::VARIANTS;

            fn read(cs: &#orm::RawChangeset, name: &str) -> Self {
                // The engine checked the `one_of` rule before it reads, so the name is known.
                let wire = cs.text(name).unwrap_or_default();
                match <#name as #orm::InputEnum>::from_wire(wire) {
                    ::std::option::Option::Some(v) => v,
                    ::std::option::Option::None => ::std::panic!(
                        "input field `{}`: `{}` is not a variant of `{}` (a validate hook \
                         wrote a name that the enum does not have)",
                        name,
                        wire,
                        ::std::stringify!(#name),
                    ),
                }
            }

            fn to_param(&self) -> ::std::option::Option<::std::string::String> {
                ::std::option::Option::Some(
                    <#name as #orm::InputEnum>::wire_name(self).to_string(),
                )
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::snake_case;

    #[test]
    fn form_choices_reject_ambiguous_names_and_data() {
        for (source, message) in [
            ("struct Form;", "FromParams"),
            ("enum Choice { Other(String) }", "carries data"),
            (
                r#"enum Choice { Next, #[rush(rename = "next")] More }"#,
                "repeats variant",
            ),
        ] {
            let input = syn::parse_str(source).unwrap();
            let error = super::form_value(input, quote::quote!(web)).unwrap_err();
            assert!(error.to_string().contains(message), "{error}");
        }
    }

    #[test]
    fn snake_cases_variant_names() {
        for (given, want) in [
            ("Low", "low"),
            ("HighPriority", "high_priority"),
            ("HTTPCode", "http_code"),
            ("Tier2", "tier2"),
            ("Tier2Plus", "tier2_plus"),
            ("A", "a"),
        ] {
            assert_eq!(snake_case(given), want);
        }
    }
}
