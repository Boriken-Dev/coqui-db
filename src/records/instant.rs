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

/// The instant a double of Unix seconds names, to the nearest microsecond, the seconds floored
/// so the microseconds count forward: -1.5 is 1969-12-31T23:59:58.5Z.
pub(crate) fn instant_of_seconds(seconds: f64) -> Option<Timestamp> {
    let whole = seconds.floor();
    let mut micros = ((seconds - whole) * 1e6).round();
    let mut whole = whole;
    if micros >= 1e6 {
        whole += 1.0;
        micros = 0.0;
    }
    if !whole.is_finite() || whole < i64::MIN as f64 || whole >= i64::MAX as f64 {
        return None;
    }
    Timestamp::from_unix(whole as i64, micros as u32 * 1000).ok()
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
}
