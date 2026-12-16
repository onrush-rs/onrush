//! Exact ordered arithmetic on a `Decimal` column that SQLite stores as `TEXT` (ADR 0012).
//!
//! SQLite has no decimal type, and Toasty stores a [`Decimal`] there as its canonical text
//! (`"-12.50"`). The database would sort that text, so `"10"` would come before `"2"`, and
//! `"1.5"` would differ from `"1.50"`. This module gives the raw-SQL renderer an exact
//! alternative that needs no storage change and no migration.
//!
//! # The key
//!
//! A decimal has at most 29 integer digits and at most 28 fraction digits. Pad the integer part
//! to 30 digits and the fraction to 30 digits. Cut each into three chunks of ten digits. Every
//! chunk fits an `i64`. Multiply each chunk by the sign (`-1` or `1`). Then the six integers,
//! compared as a tuple, order the values exactly: the same order as the numbers, whatever the
//! scale (`1.5` and `1.50` give the same key).
//!
//! * [`key_exprs`] writes the six SQL expressions for a column.
//! * [`key_params`] computes the same six integers for a bound value in Rust.
//! * A `SUM` is the sum of each of the six expressions. [`combine_sums`] adds the carries and
//!   builds the exact [`Decimal`], or refuses a total that a `Decimal` cannot hold.
//!
//! PostgreSQL has a native `numeric`, so none of this runs there.

use onrush_core::{Decimal, Error, Result};

/// The number of key chunks (three for the integer part, three for the fraction).
pub(crate) const CHUNKS: usize = 6;
/// Digits per chunk.
const WIDTH: usize = 10;
/// Digits of each padded half (`CHUNKS / 2 * WIDTH`).
const HALF: usize = 30;
const BASE: i128 = 10_000_000_000;

/// Thirty zeros, the padding of one half.
const ZEROS: &str = "000000000000000000000000000000";

/// The six SQL expressions that give the key of the `TEXT` decimal in column `col` (a quoted,
/// aliased column such as `t0."price"`). `NULL` in, `NULL` out: a comparison with a `NULL`
/// key matches nothing, as with any other column.
pub(crate) fn key_exprs(col: &str) -> [String; CHUNKS] {
    let body = format!("ltrim({col},'-')");
    let int = format!("substr({body},1,instr({body}||'.','.')-1)");
    let frac = format!("substr({body},instr({body}||'.','.')+1)");
    let int_padded = format!("substr('{ZEROS}'||{int},-{HALF})");
    let frac_padded = format!("substr({frac}||'{ZEROS}',1,{HALF})");
    let sign = format!("(CASE WHEN substr({col},1,1)='-' THEN -1 ELSE 1 END)");
    std::array::from_fn(|i| {
        let (half, start) = if i < CHUNKS / 2 {
            (&int_padded, i * WIDTH + 1)
        } else {
            (&frac_padded, (i - CHUNKS / 2) * WIDTH + 1)
        };
        format!("({sign}*CAST(substr({half},{start},{WIDTH}) AS INTEGER))")
    })
}

/// A SQL expression that is `1` when the text in `col` is not a plain decimal that the key can
/// read, else `0` (`NULL` for `NULL`). Toasty writes the canonical text (`-12.50`), but a row
/// written by another tool can hold `1e5`, `+5` or ` 5`. The key would read such a text as a
/// wrong number, so the aggregates count these rows and refuse to answer.
pub(crate) fn malformed_expr(col: &str) -> String {
    format!(
        "(CASE WHEN {col} = '' OR {col} = '-' OR {col} GLOB '*[^0-9.-]*' OR {col} GLOB '*.*.*' \
         OR {col} GLOB '?*-*' OR {col} GLOB '*.' OR {col} GLOB '.*' OR {col} GLOB '-.*' \
         THEN 1 ELSE 0 END)"
    )
}

/// The six key integers of `d`, the Rust twin of [`key_exprs`].
pub(crate) fn key_params(d: &Decimal) -> [i64; CHUNKS] {
    let text = d.abs().to_string();
    let (int, frac) = text.split_once('.').unwrap_or((text.as_str(), ""));
    let int = format!("{}{int}", &ZEROS[..HALF.saturating_sub(int.len())]);
    let frac = format!("{frac}{}", &ZEROS[..HALF.saturating_sub(frac.len())]);
    let sign: i64 = if d.is_sign_negative() { -1 } else { 1 };
    std::array::from_fn(|i| {
        let half = if i < CHUNKS / 2 { &int } else { &frac };
        let start = (i % (CHUNKS / 2)) * WIDTH;
        let chunk: i64 = half[start..start + WIDTH]
            .parse()
            .expect("ten ASCII digits fit an i64");
        sign * chunk
    })
}

/// The exact total of the six chunk sums (`SUM` of each [`key_exprs`] expression over the
/// rows). `None` when no row contributed (every sum is `NULL` upstream).
///
/// The chunks are signed, so the carry runs from the lowest chunk up. The total must fit a
/// [`Decimal`] (a 96-bit mantissa, 28 places). A larger total is an error, never a rounded value.
pub(crate) fn combine_sums(sums: [i128; CHUNKS]) -> Result<Decimal> {
    // Floor-carry from the last chunk to the first: each chunk below the top ends in 0..BASE.
    let mut chunks = sums;
    for i in (1..CHUNKS).rev() {
        let carry = chunks[i].div_euclid(BASE);
        chunks[i] = chunks[i].rem_euclid(BASE);
        chunks[i - 1] += carry;
    }
    // total = int + frac / 10^30, with `frac` in 0..10^30 and `int` signed (a floor).
    let int = chunks[0]
        .checked_mul(BASE * BASE)
        .and_then(|v| v.checked_add(chunks[1] * BASE + chunks[2]))
        .ok_or_else(too_big)?;
    let frac = chunks[3] * BASE * BASE + chunks[4] * BASE + chunks[5];
    let scale_30: i128 = 10_i128.pow(30);
    // Sign and magnitude.
    let (negative, int_mag, frac_mag) = if int < 0 && frac > 0 {
        (true, -int - 1, scale_30 - frac)
    } else if int < 0 {
        (true, -int, 0)
    } else {
        (false, int, frac)
    };
    // A fraction has at most 28 places: the last two of the 30 are zero.
    if frac_mag % 100 != 0 {
        return Err(too_big());
    }
    let mut digits = frac_mag / 100;
    let mut places: u32 = 28;
    while places > 0 && digits % 10 == 0 {
        digits /= 10;
        places -= 1;
    }
    let mantissa = int_mag
        .checked_mul(10_i128.pow(places))
        .and_then(|v| v.checked_add(digits))
        .ok_or_else(too_big)?;
    if mantissa >= 1_i128 << 96 {
        return Err(too_big());
    }
    let signed = if negative { -mantissa } else { mantissa };
    Decimal::try_from_i128_with_scale(signed, places).map_err(|_| too_big())
}

fn too_big() -> Error {
    Error::internal(
        "the sum of this `Decimal` column is outside the range of a `Decimal` (at most 28 \
         digits, about 7.9e28)",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> Decimal {
        s.parse().unwrap()
    }

    #[test]
    fn keys_order_like_the_numbers() {
        let values = [
            "-1000.5", "-10", "-2", "-1.50", "-0.05", "0", "0.05", "1.5", "2", "10", "1000.5",
        ];
        for pair in values.windows(2) {
            assert!(
                key_params(&d(pair[0])) < key_params(&d(pair[1])),
                "{} < {}",
                pair[0],
                pair[1]
            );
        }
    }

    #[test]
    fn scale_does_not_change_the_key() {
        assert_eq!(key_params(&d("1.5")), key_params(&d("1.500")));
        assert_eq!(key_params(&d("0")), key_params(&d("-0.00")));
        assert_eq!(key_params(&d("10")), key_params(&d("10.0000")));
    }

    #[test]
    fn extremes_fit_the_chunks() {
        let max = Decimal::MAX;
        let tiny = Decimal::new(1, 28);
        assert!(key_params(&tiny) < key_params(&max));
        assert!(key_params(&-max) < key_params(&-tiny));
    }

    fn sums_of(values: &[&str]) -> [i128; CHUNKS] {
        let mut sums = [0_i128; CHUNKS];
        for v in values {
            for (s, k) in sums.iter_mut().zip(key_params(&d(v))) {
                *s += i128::from(k);
            }
        }
        sums
    }

    #[test]
    fn sums_combine_exactly() {
        for values in [
            vec!["0.1", "0.2"],
            vec!["19.99", "5.01", "-3.50"],
            vec!["-0.10", "0.05"],
            vec!["-5", "2.5"],
            vec!["99999999999.9999999999", "0.0000000001"],
            vec!["-7.0000000000000000000000000001", "7"],
            vec!["1", "-1"],
            vec![
                "79228162514264337593543950335",
                "-79228162514264337593543950334",
            ],
        ] {
            let want = values.iter().map(|v| d(v)).sum::<Decimal>();
            assert_eq!(combine_sums(sums_of(&values)).unwrap(), want, "{values:?}");
        }
    }

    #[test]
    fn a_sum_past_the_range_is_an_error() {
        let max = Decimal::MAX.to_string();
        assert!(combine_sums(sums_of(&[&max, "1"])).is_err());
    }
}
