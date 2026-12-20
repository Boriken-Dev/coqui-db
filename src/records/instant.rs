// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Instants in a column: a `TimeSpec`'s seconds and nanoseconds, and a `Timestamp` to the
//! microsecond, PostgreSQL's `timestamptz` or SQLite's integer of microseconds.

#![cfg_attr(
    not(any(feature = "sqlite", feature = "postgres")),
    allow(dead_code, reason = "only a store writes an instant")
)]

use guatiao::Timestamp;

/// `at` floored to its microsecond, toward the past: what a
/// [`Timestamp`](super::ColumnKind::Timestamp) column keeps when `at` is written. One
/// nanosecond before 1970 is kept as 1969-12-31T23:59:59.999999Z.
#[must_use]
pub fn floor_microseconds(at: Timestamp) -> Timestamp {
    Timestamp::from_unix(at.seconds(), at.nanoseconds() - at.nanoseconds() % 1_000).unwrap_or(at)
}

/// The instants a column keeps on every store: every one a guatiao `Timestamp` holds.
pub(crate) const INSTANTS: &str = "0000-01-01T00:00:00Z to 9999-12-31T23:59:59.999999999Z";

const NANOS_PER_SECOND: i64 = 1_000_000_000;
const MICROS_PER_SECOND: i64 = 1_000_000;

/// The instant `nanoseconds` after 1970-01-01T00:00:00Z.
pub(crate) fn instant_of(nanoseconds: i64) -> Option<Timestamp> {
    let below = u32::try_from(nanoseconds.rem_euclid(NANOS_PER_SECOND)).ok()?;
    Timestamp::from_unix(nanoseconds.div_euclid(NANOS_PER_SECOND), below).ok()
}

/// The instant a double of Unix seconds names, to the nearest microsecond, a tie going to the
/// even microsecond (as PostgreSQL's `to_timestamp` breaks a tie, though it is inexact elsewhere);
/// the seconds floored so the microseconds count forward: -1.5 is 1969-12-31T23:59:58.5Z.
pub(crate) fn instant_of_seconds(seconds: f64) -> Option<Timestamp> {
    let micros = nearest_micros(seconds)?;
    let per_second = i128::from(MICROS_PER_SECOND);
    let whole = i64::try_from(micros.div_euclid(per_second)).ok()?;
    let sub = u32::try_from(micros.rem_euclid(per_second)).ok()?;
    Timestamp::from_unix(whole, sub * 1_000).ok()
}

/// The whole number of microseconds nearest `seconds`, a tie to the even one, computed exactly:
/// the double is `mantissa * 2^exponent`, so its microseconds are an integer product shifted.
/// `None` when it is not finite or 2^63 seconds or more from 1970.
fn nearest_micros(seconds: f64) -> Option<i128> {
    if !seconds.is_finite() || seconds.abs() >= 9_223_372_036_854_775_808.0 {
        return None;
    }
    let bits = seconds.to_bits();
    let biased = i32::try_from((bits >> 52) & 0x7ff).ok()?;
    let fraction = bits & ((1 << 52) - 1);
    let (mantissa, exponent) = match biased {
        0 => (fraction, -1074),
        _ => (fraction | 1 << 52, biased - 1075),
    };
    // Below 2^73: a 53-bit mantissa times 10^6.
    let scaled = u128::from(mantissa) * 1_000_000;
    let magnitude = match u32::try_from(exponent) {
        // Under 2^63 seconds the exponent is at most 10, so this stays below 2^83.
        Ok(left) => scaled << left,
        Err(_) => match exponent.unsigned_abs() {
            // Below a quarter of a microsecond.
            shift if shift >= 100 => 0,
            shift => {
                let quotient = scaled >> shift;
                let rest = scaled & ((1 << shift) - 1);
                let half = 1 << (shift - 1);
                if rest > half || (rest == half && quotient & 1 == 1) {
                    quotient + 1
                } else {
                    quotient
                }
            }
        },
    };
    let magnitude = i128::try_from(magnitude).ok()?;
    Some(if seconds.is_sign_negative() {
        -magnitude
    } else {
        magnitude
    })
}

/// The instant a `TimeSpec` keeps as `seconds` since 1970-01-01T00:00:00Z and `nanoseconds`
/// after them, 0 to 999 999 999.
pub(crate) fn timespec_instant(seconds: i64, nanoseconds: i64) -> Option<Timestamp> {
    Timestamp::from_unix(seconds, u32::try_from(nanoseconds).ok()?).ok()
}

/// The date and time of `at` as `YYYY-MM-DD` and `HH:MM:SS`, in UTC.
fn date_and_time(at: Timestamp) -> (String, String) {
    // A Timestamp writes `YYYY-MM-DDTHH:MM:SS`, then any fraction and `Z`.
    let text = at.to_string();
    (text[..10].to_owned(), text[11..19].to_owned())
}

/// The microseconds since 1970-01-01T00:00:00Z of `at` floored to its microsecond: what a
/// SQLite `Timestamp` column keeps.
pub(crate) fn micros_of(at: Timestamp) -> i64 {
    at.seconds() * MICROS_PER_SECOND + i64::from(at.nanoseconds() / 1_000)
}

/// The microseconds since 1970 of the first and the last instant a `Timestamp` column keeps,
/// 0000-01-01T00:00:00Z and 9999-12-31T23:59:59.999999Z.
pub(crate) const MICROS: (i64, i64) = (-62_167_219_200_000_000, 253_402_300_799_999_999);

/// The text PostgreSQL reads as `at` floored to its microsecond, in UTC. PostgreSQL has no year
/// 0 and writes it 1 BC.
pub(crate) fn postgres_text(at: Timestamp) -> String {
    let (date, time) = date_and_time(at);
    let micros = at.nanoseconds() / 1_000;
    match date.strip_prefix("0000") {
        Some(rest) => format!("0001{rest} {time}.{micros:06}+00 BC"),
        None => format!("{date} {time}.{micros:06}+00"),
    }
}

/// The SQL PostgreSQL reads a `timestamptz` column `quoted` with: its microseconds since
/// 1970-01-01T00:00:00Z, exact, since `extract` answers a numeric.
pub(crate) fn postgres_micros(quoted: &str) -> String {
    format!("(extract(epoch FROM {quoted}) * 1000000)::int8")
}

/// The instant `micros` after 1970-01-01T00:00:00Z.
pub(crate) fn micros_instant(micros: i64) -> Option<Timestamp> {
    let sub = u32::try_from(micros.rem_euclid(MICROS_PER_SECOND)).ok()?;
    Timestamp::from_unix(micros.div_euclid(MICROS_PER_SECOND), sub * 1_000).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(seconds: i64, nanoseconds: u32) -> Timestamp {
        Timestamp::from_unix(seconds, nanoseconds).unwrap()
    }

    #[test]
    fn a_timestamp_floors_to_its_microsecond_toward_the_past() {
        assert_eq!(
            floor_microseconds(at(43_200, 999_999_900)),
            at(43_200, 999_999_000)
        );
        assert_eq!(floor_microseconds(at(-1, 999_999_999)), at(-1, 999_999_000));
        assert_eq!(floor_microseconds(at(7, 5_000)), at(7, 5_000));
    }

    #[test]
    fn a_timestamp_keeps_the_microseconds_of_every_instant() {
        let first = at(-62_167_219_200, 0);
        let last = at(253_402_300_799, 999_999_999);
        assert_eq!((micros_of(first), micros_of(last)), MICROS);
        assert_eq!(micros_instant(MICROS.0), Some(first));
        assert_eq!(micros_instant(MICROS.1), Some(floor_microseconds(last)));
        assert_eq!(micros_of(at(-1, 999_999_999)), -1);
        assert_eq!(micros_instant(MICROS.1 + 1), None);
    }

    #[test]
    fn postgres_text_writes_year_0_as_1_bc() {
        assert_eq!(
            postgres_text(at(-62_167_219_200, 1_999)),
            "0001-01-01 00:00:00.000001+00 BC"
        );
        assert_eq!(
            postgres_text(at(1_766_000_000, 123_456_789)),
            "2025-12-17 19:33:20.123456+00"
        );
        assert_eq!(micros_instant(-1_500_000), Some(at(-2, 500_000_000)));
        assert_eq!(micros_instant(i64::MAX), None);
    }

    #[test]
    fn a_double_of_unix_seconds_reads_to_its_microsecond() {
        assert_eq!(
            instant_of_seconds(-2.0 + 999_999.0 / 1e6),
            Some(at(-2, 999_999_000))
        );
        assert_eq!(instant_of_seconds(-1.5), Some(at(-2, 500_000_000)));
        assert_eq!(instant_of_seconds(f64::NAN), None);
        assert_eq!(instant_of(-1_500_000_000), Some(at(-2, 500_000_000)));
        assert_eq!(timespec_instant(-2, 500_000_000), Some(at(-2, 500_000_000)));
        assert_eq!(timespec_instant(0, 1_000_000_000), None);
        assert_eq!(timespec_instant(0, -1), None);
    }

    /// The microseconds nearest `seconds`, a tie to the even one, from the double's exact decimal
    /// expansion, which `{:.1100}` writes in full for every double.
    fn nearest_by_decimal(seconds: f64) -> Option<Timestamp> {
        let text = format!("{:.1100}", seconds.abs());
        let (whole, fraction) = text.split_once('.').unwrap();
        let (six, rest) = fraction.split_at(6);
        let mut micros: i128 = format!("{whole}{six}").parse().unwrap();
        let rest = rest.trim_end_matches('0');
        let above_half = match rest.strip_prefix('5') {
            Some("") => micros % 2 == 1,
            Some(_) => true,
            None => rest.as_bytes().first().is_some_and(|digit| *digit > b'5'),
        };
        if above_half {
            micros += 1;
        }
        if seconds.is_sign_negative() {
            micros = -micros;
        }
        let whole = i64::try_from(micros.div_euclid(1_000_000)).ok()?;
        let sub = u32::try_from(micros.rem_euclid(1_000_000)).unwrap();
        Timestamp::from_unix(whole, sub * 1_000).ok()
    }

    #[test]
    fn a_double_near_half_a_microsecond_reads_to_the_nearest_one() {
        let micros: Vec<u32> = [0, 1, 2, 3, 499_999, 500_000, 765_432, 999_998, 999_999]
            .into_iter()
            .chain((0..1_000_000).step_by(7_919))
            .collect();
        let mut checked = 0;
        for whole in [-8191, -4097, -1000, -2, -1, 0, 1, 7, 1234, 4096, 8191] {
            for &micro in &micros {
                let half = f64::from(whole) + (f64::from(micro) + 0.5) / 1e6;
                let mut below = half;
                let mut above = half;
                for _ in 0..4 {
                    for seconds in [below, above] {
                        assert_eq!(
                            instant_of_seconds(seconds),
                            nearest_by_decimal(seconds),
                            "{seconds:.30}"
                        );
                        checked += 1;
                    }
                    below = below.next_down();
                    above = above.next_up();
                }
            }
        }
        assert_eq!(checked, 11 * micros.len() * 8);
    }

    #[test]
    fn an_exact_tie_goes_to_the_even_microsecond() {
        // A double sits exactly between two microseconds only at an odd multiple of 1/128 s.
        for (seconds, expected) in [
            (1.0 / 128.0, at(0, 7_812_000)),
            (3.0 / 128.0, at(0, 23_438_000)),
            (-1.0 / 128.0, at(-1, 992_188_000)),
            (-3.0 / 128.0, at(-1, 976_562_000)),
            (-8191.0 - 1.0 / 128.0, at(-8192, 992_188_000)),
            (1_766_000_000.007_812_5, at(1_766_000_000, 7_812_000)),
            (1_766_000_000.0 + 3.0 / 128.0, at(1_766_000_000, 23_438_000)),
            (-1.5 - 1.0 / 128.0, at(-2, 492_188_000)),
        ] {
            assert_eq!(instant_of_seconds(seconds), Some(expected), "{seconds}");
            assert_eq!(nearest_by_decimal(seconds), Some(expected), "{seconds}");
        }
    }

    #[test]
    fn a_double_reads_exactly_across_the_instants_a_record_keeps() {
        for seconds in [
            -62_167_219_200.0,
            -62_135_596_800.0,
            -1e-300,
            5e-324,
            0.000_000_5,
            1_734_567_890.0 + 0.123_456_7,
            253_402_300_799.0 + 0.999_97,
        ] {
            let read = instant_of_seconds(seconds);
            assert!(read.is_some(), "{seconds}");
            assert_eq!(read, nearest_by_decimal(seconds), "{seconds}");
        }
        assert_eq!(instant_of_seconds(-0.0), Some(at(0, 0)));
        assert_eq!(instant_of_seconds(1e-300), Some(at(0, 0)));
        for refused in [
            253_402_300_800.0,
            -62_167_219_200.5,
            1e300,
            -1e300,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NAN,
        ] {
            assert_eq!(instant_of_seconds(refused), None, "{refused}");
        }
    }
}
