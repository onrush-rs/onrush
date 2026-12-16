//! The value of `#[rush(default = ..)]`: a literal that the column takes when a create does not
//! send it. The derive reads the written type and refuses a literal that does not fit it, so a
//! wrong default is a compile error at the literal and never a failed create.

use syn::parse::ParseStream;
use syn::{Lit, LitStr, Type};

/// A default literal, resolved against the field type.
#[derive(Clone, Debug)]
pub(crate) enum Literal {
    Bool(bool),
    /// An integer column: already inside the range of its Rust type.
    Int(i64),
    /// An `f64` column: the text of a number.
    Number(String),
    Text(String),
    /// A `Decimal` column: canonical decimal text.
    Decimal(String),
}

/// What the written type of a field accepts as a default.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Bool,
    Int {
        min: i128,
        max: i128,
        name: &'static str,
    },
    Float,
    Text,
    Decimal,
}

fn kind_of(ty: &Type) -> Option<Kind> {
    let Type::Path(tp) = ty else { return None };
    let seg = tp.path.segments.last()?;
    if seg.ident == "Option"
        && let syn::PathArguments::AngleBracketed(args) = &seg.arguments
        && let Some(syn::GenericArgument::Type(inner)) = args.args.first()
    {
        return kind_of(inner);
    }
    match seg.ident.to_string().as_str() {
        "bool" => Some(Kind::Bool),
        "String" => Some(Kind::Text),
        "Decimal" => Some(Kind::Decimal),
        "f64" => Some(Kind::Float),
        "i64" => Some(Kind::Int {
            min: i64::MIN.into(),
            max: i64::MAX.into(),
            name: "i64",
        }),
        _ => None,
    }
}

const UNSUPPORTED: &str = "#[rush(default = ..)] needs a field written as `bool`, `i64`, `f64`, \
`String` or `Decimal` (or `Option` of one of them): the derive reads the written type, so a type \
alias is refused. A `Uuid` has no default, because the engine mints it";

/// Parse the value of `default = ..` for a field of type `ty`.
pub(crate) fn parse(input: ParseStream, ty: &Type) -> syn::Result<Literal> {
    let Some(kind) = kind_of(ty) else {
        return Err(syn::Error::new(input.span(), UNSUPPORTED));
    };
    match kind {
        Kind::Bool => {
            let lit: syn::LitBool = input.parse().map_err(|e| {
                syn::Error::new(
                    e.span(),
                    "a `bool` field takes `default = true` or `default = false`",
                )
            })?;
            Ok(Literal::Bool(lit.value))
        }
        Kind::Text => {
            let lit: LitStr = input.parse().map_err(|e| {
                syn::Error::new(
                    e.span(),
                    "a text field takes a string literal: `default = \"draft\"`",
                )
            })?;
            Ok(Literal::Text(lit.value()))
        }
        Kind::Decimal => match crate::bound::parse(input, true)? {
            crate::bound::Bound::Decimal(text) => Ok(Literal::Decimal(text)),
            crate::bound::Bound::Whole(n) => Ok(Literal::Decimal(n.to_string())),
        },
        Kind::Int { min, max, name } => {
            let lit: Lit = input.parse()?;
            let Lit::Int(int) = &lit else {
                return Err(syn::Error::new(
                    lit_span(&lit),
                    format!("an `{name}` field takes a whole number: `default = 0`"),
                ));
            };
            let value: i128 = int.base10_digits().parse().map_err(|_| {
                syn::Error::new(
                    int.span(),
                    format!("`{}` does not fit in an `{name}`", int.base10_digits()),
                )
            })?;
            if value < min || value > max {
                return Err(syn::Error::new(
                    int.span(),
                    format!("`{value}` is outside the range of `{name}` ({min} to {max})"),
                ));
            }
            Ok(Literal::Int(value as i64))
        }
        Kind::Float => {
            let lit: Lit = input.parse()?;
            let text = match &lit {
                Lit::Int(i) => i.base10_digits().to_string(),
                Lit::Float(f) => f.base10_digits().to_string(),
                other => {
                    return Err(syn::Error::new(
                        lit_span(other),
                        "a float field takes a number: `default = 1.5`",
                    ));
                }
            };
            match text.parse::<f64>() {
                Ok(n) if n.is_finite() => Ok(Literal::Number(text)),
                _ => Err(syn::Error::new(
                    lit_span(&lit),
                    format!("`{text}` is not a finite number"),
                )),
            }
        }
    }
}

fn lit_span(lit: &Lit) -> proc_macro2::Span {
    syn::spanned::Spanned::span(lit)
}

/// Exactly `places` decimal places: pad with zeros. `None` when the text has more places than
/// `places` (after dropping trailing zeros).
pub(crate) fn pad_to_scale(text: &str, places: u32) -> Option<String> {
    let places = places as usize;
    let (whole, frac) = text.split_once('.').unwrap_or((text, ""));
    let used = frac.trim_end_matches('0').len();
    if used > places {
        return None;
    }
    if places == 0 {
        return Some(whole.to_string());
    }
    let mut frac = frac[..used].to_string();
    while frac.len() < places {
        frac.push('0');
    }
    Some(format!("{whole}.{frac}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pads_and_refuses_places() {
        assert_eq!(pad_to_scale("2.5", 2).as_deref(), Some("2.50"));
        assert_eq!(pad_to_scale("2", 2).as_deref(), Some("2.00"));
        assert_eq!(pad_to_scale("2.500", 2).as_deref(), Some("2.50"));
        assert_eq!(pad_to_scale("2.501", 2), None);
        assert_eq!(pad_to_scale("-0.5", 0), None);
        assert_eq!(pad_to_scale("7", 0).as_deref(), Some("7"));
        assert_eq!(pad_to_scale("7.0", 0).as_deref(), Some("7"));
    }
}
