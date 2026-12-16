//! The value of `min = ..` / `max = ..`: a whole number, or an exact decimal on a `Decimal`
//! field. The derive reads the text of the literal and never goes through `f64`.

use std::cmp::Ordering;

use syn::parse::ParseStream;
use syn::{Lit, LitStr};

/// The most digits (before and after the point, together) that a bound may have. A `Decimal`
/// holds 28 places and a 96-bit mantissa: 28 digits always fit.
const MAX_DIGITS: usize = 28;

/// A parsed bound.
pub(crate) enum Bound {
    /// A whole number, for an integer or float field.
    Whole(i64),
    /// An exact decimal text such as `"0.01"` or `"-5"`, for a `Decimal` field.
    Decimal(String),
}

/// Parse the value of `min`/`max`. `decimal` says that the field is a `Decimal`.
///
/// Accepted spellings: `5`, `-5`, `0.01`, `-0.5`, `"999.99"`. An exponent is refused.
pub(crate) fn parse(input: ParseStream, decimal: bool) -> syn::Result<Bound> {
    let (text, span) = if input.peek(LitStr) {
        let lit: LitStr = input.parse()?;
        (lit.value().trim().to_string(), lit.span())
    } else {
        let lit: Lit = input.parse()?;
        let text = match &lit {
            Lit::Int(i) => i.base10_digits().to_string(),
            Lit::Float(f) => f.base10_digits().to_string(),
            other => {
                return Err(syn::Error::new(
                    other.span(),
                    "a bound is a number: `min = 5`, or on a `Decimal` field `min = 0.01` or \
                     `min = \"0.01\"`",
                ));
            }
        };
        (text, lit.span())
    };
    let Some((negative, whole, frac)) = split(&text) else {
        return Err(syn::Error::new(
            span,
            format!(
                "`{text}` is not a plain decimal number: write digits with an optional sign and \
                 one point (no exponent), such as `0.01` or `\"999.99\"`"
            ),
        ));
    };
    let significant = whole.trim_start_matches('0').len() + frac.len();
    if significant > MAX_DIGITS || frac.len() > MAX_DIGITS {
        return Err(syn::Error::new(
            span,
            format!(
                "`{text}` has too many digits: a `Decimal` bound has at most {MAX_DIGITS} places and {MAX_DIGITS} digits, not counting leading zeros"
            ),
        ));
    }
    if decimal {
        return Ok(Bound::Decimal(canonical(negative, whole, frac)));
    }
    if !frac.is_empty() {
        return Err(syn::Error::new(
            span,
            format!(
                "`{text}` has a fraction, but this field is not a `Decimal`: an integer or float \
                 field takes a whole-number bound. Use a `Decimal` field for a fractional bound"
            ),
        ));
    }
    text.parse::<i64>()
        .map(Bound::Whole)
        .map_err(|_| syn::Error::new(span, format!("`{text}` does not fit in an `i64`")))
}

/// Split `text` into `(negative, whole digits, fraction digits)`. `None` when it is not
/// `[-]digits[.digits]`.
fn split(text: &str) -> Option<(bool, &str, &str)> {
    let (negative, body) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let (whole, frac) = match body.split_once('.') {
        Some((w, f)) => (w, f),
        None => (body, ""),
    };
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    let fraction_ok = body.find('.').is_none() || !frac.is_empty();
    (!whole.is_empty() && digits(whole) && digits(frac) && fraction_ok)
        .then_some((negative, whole, frac))
}

/// The canonical text: no leading zeros, no `-0`, the fraction as written.
fn canonical(negative: bool, whole: &str, frac: &str) -> String {
    let whole = whole.trim_start_matches('0');
    let whole = if whole.is_empty() { "0" } else { whole };
    let zero = whole == "0" && frac.bytes().all(|b| b == b'0');
    let sign = if negative && !zero { "-" } else { "" };
    if frac.is_empty() {
        format!("{sign}{whole}")
    } else {
        format!("{sign}{whole}.{frac}")
    }
}

/// Compare two canonical decimal texts exactly.
pub(crate) fn compare(a: &str, b: &str) -> Ordering {
    fn parts(t: &str) -> (bool, &str, &str) {
        split(t).unwrap_or((false, "0", ""))
    }
    let (an, aw, af) = parts(a);
    let (bn, bw, bf) = parts(b);
    let magnitude = |w1: &str, f1: &str, w2: &str, f2: &str| {
        let (w1, w2) = (w1.trim_start_matches('0'), w2.trim_start_matches('0'));
        w1.len()
            .cmp(&w2.len())
            .then_with(|| w1.cmp(w2))
            .then_with(|| {
                let width = f1.len().max(f2.len());
                let pad = |f: &str| format!("{f:0<width$}");
                pad(f1).cmp(&pad(f2))
            })
    };
    let zero = |w: &str, f: &str| w.bytes().all(|b| b == b'0') && f.bytes().all(|b| b == b'0');
    let (an, bn) = (an && !zero(aw, af), bn && !zero(bw, bf));
    match (an, bn) {
        (false, true) => Ordering::Greater,
        (true, false) => Ordering::Less,
        (false, false) => magnitude(aw, af, bw, bf),
        (true, true) => magnitude(bw, bf, aw, af),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_exactly() {
        assert_eq!(compare("0.01", "0.1"), Ordering::Less);
        assert_eq!(compare("-0.5", "-0.05"), Ordering::Less);
        assert_eq!(compare("999.99", "999.990"), Ordering::Equal);
        assert_eq!(
            compare("10", "9.999999999999999999999999999"),
            Ordering::Greater
        );
        assert_eq!(compare("-1", "0"), Ordering::Less);
        assert_eq!(compare("0", "-0.0"), Ordering::Equal);
    }

    #[test]
    fn canonical_text() {
        assert_eq!(canonical(false, "007", "50"), "7.50");
        assert_eq!(canonical(true, "0", "00"), "0.00");
        assert_eq!(canonical(true, "0", "5"), "-0.5");
    }
}
