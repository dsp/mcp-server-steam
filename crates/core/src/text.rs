//! Small formatting helpers for the factual sentences the engine emits.
//!
//! Every sentence the engine writes is read by a model and repeated to a
//! person, so numbers are formatted the way a person would write them
//! ("80,000 reviews", "19.99 USD", "14 months") rather than as raw values.

use crate::model::UnixSeconds;

/// Seconds in one day.
pub(crate) const DAY: i64 = 86_400;

/// Formats minor units as a decimal amount followed by the currency code.
///
/// Steam reports every currency in hundredths, including ones without
/// minor units in daily use, so dividing by 100 is always right. The code
/// follows the amount because symbols are ambiguous ("$" is USD, CAD, AUD).
pub(crate) fn money(cents: u64, currency: &str) -> String {
    format!("{}.{:02} {currency}", cents / 100, cents % 100)
}

/// Formats a count with thousands separators.
pub(crate) fn count(value: u32) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// Converts a ratio in 0.0..=1.0 to a whole percentage.
pub(crate) fn percent(ratio: f64) -> u8 {
    if ratio.is_nan() {
        return 0;
    }
    (ratio.clamp(0.0, 1.0) * 100.0).round() as u8
}

/// Joins names for a sentence: "A, B, C".
pub(crate) fn list<S: AsRef<str>>(names: &[S]) -> String {
    names
        .iter()
        .map(AsRef::as_ref)
        .collect::<Vec<_>>()
        .join(", ")
}

/// A quantity with its unit, pluralised: "1 hour", "1.5 hours", "75 days".
///
/// Every sentence that names a count goes through this, so that nothing
/// reads "1 hours".
pub(crate) fn plural(value: f64, unit: &str) -> String {
    if value == 1.0 {
        format!("1 {unit}")
    } else {
        format!("{value} {unit}s")
    }
}

/// Playtime for a sentence: "1 hour", "1.7 hours", "4,000 hours" is not
/// attempted; fractional hours keep their one decimal.
pub(crate) fn hours(value: f64) -> String {
    plural(value, "hour")
}

/// Describes a span of time in the largest unit that reads naturally.
pub(crate) fn span(seconds: i64) -> String {
    let days = seconds.max(0) / DAY;
    let (value, unit) = match days {
        0..=13 => (days, "day"),
        14..=59 => (days / 7, "week"),
        60..=729 => (days / 30, "month"),
        _ => (days / 365, "year"),
    };
    let plural = if value == 1 { "" } else { "s" };
    format!("{value} {unit}{plural}")
}

/// How long ago something was fetched, for "store data from 3 days ago":
/// hours up to two days, then the units of [`span`].
pub(crate) fn age(seconds: i64) -> String {
    const HOUR: i64 = 3_600;
    let seconds = seconds.max(0);
    if seconds < HOUR {
        "less than an hour".to_owned()
    } else if seconds < 2 * DAY {
        let hours = seconds / HOUR;
        format!("{hours} hour{}", if hours == 1 { "" } else { "s" })
    } else {
        span(seconds)
    }
}

/// Formats an instant as a UTC calendar date, `YYYY-MM-DD`.
pub(crate) fn date(at: UnixSeconds) -> Option<String> {
    let timestamp = jiff::Timestamp::from_second(at).ok()?;
    Some(utc_date(timestamp).to_string())
}

/// The UTC calendar date of an instant.
pub(crate) fn utc_date(timestamp: jiff::Timestamp) -> jiff::civil::Date {
    timestamp.to_zoned_datetime(jiff::tz::TimeZone::UTC).date()
}

/// Clamps a float to 0..=100 and rounds it to a score.
pub(crate) fn score(value: f64) -> u8 {
    if value.is_nan() {
        return 0;
    }
    value.clamp(0.0, 100.0).round() as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn money_keeps_two_decimals() {
        assert_eq!(money(1999, "USD"), "19.99 USD");
        assert_eq!(money(500, "EUR"), "5.00 EUR");
        assert_eq!(money(0, "USD"), "0.00 USD");
    }

    #[test]
    fn counts_get_thousands_separators() {
        assert_eq!(count(0), "0");
        assert_eq!(count(999), "999");
        assert_eq!(count(1_000), "1,000");
        assert_eq!(count(80_000), "80,000");
        assert_eq!(count(1_234_567), "1,234,567");
    }

    #[test]
    fn spans_use_natural_units() {
        assert_eq!(span(DAY), "1 day");
        assert_eq!(span(10 * DAY), "10 days");
        assert_eq!(span(21 * DAY), "3 weeks");
        assert_eq!(span(400 * DAY), "13 months");
        assert_eq!(span(800 * DAY), "2 years");
        assert_eq!(span(-5), "0 days");
    }

    #[test]
    fn ages_start_in_hours() {
        assert_eq!(age(10), "less than an hour");
        assert_eq!(age(3_600), "1 hour");
        assert_eq!(age(20 * 3_600), "20 hours");
        assert_eq!(age(3 * DAY), "3 days");
        assert_eq!(age(-1), "less than an hour");
    }

    #[test]
    fn dates_are_utc() {
        assert_eq!(date(0).as_deref(), Some("1970-01-01"));
        assert_eq!(date(1_800_000_000).as_deref(), Some("2027-01-15"));
    }

    #[test]
    fn scores_are_clamped() {
        assert_eq!(score(-3.0), 0);
        assert_eq!(score(250.0), 100);
        assert_eq!(score(f64::NAN), 0);
        assert_eq!(score(49.5), 50);
    }
}
