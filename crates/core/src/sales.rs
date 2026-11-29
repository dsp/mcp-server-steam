//! Estimates of Steam's seasonal sales.
//!
//! Valve announces sale dates to developers months ahead but there is no
//! public API for them. The four seasonal sales have, however, followed a
//! stable calendar for years, so the next one can be extrapolated:
//!
//! | Sale   | Rule used here                              | Length  |
//! |--------|---------------------------------------------|---------|
//! | Spring | first Thursday on or after 13 March         | 7 days  |
//! | Summer | last Thursday of June                       | 14 days |
//! | Autumn | first Thursday on or after 28 September     | 7 days  |
//! | Winter | third Thursday of December                  | 14 days |
//!
//! The Spring, Summer and Winter rules reproduce every start date from
//! 2023 through 2025. The Autumn Sale moved from late November to the
//! turn of September to October in 2025, so its rule rests on very little
//! history and may be off by a few days.
//!
//! Everything here is therefore an *estimate* and is labelled as one:
//! [`UpcomingSale::is_estimate`] is always set, and the sentences this
//! module writes say "estimated". Dates are UTC calendar dates; sales
//! start at 10:00 Pacific, which is the same UTC day.

use jiff::civil::{Date, Weekday};
use jiff::{Timestamp, ToSpan};

use crate::model::UnixSeconds;
use crate::output::UpcomingSale;
use crate::text;

/// One of the four seasonal sales.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Season {
    Spring,
    Summer,
    Autumn,
    Winter,
}

impl Season {
    pub const ALL: [Season; 4] = [
        Season::Spring,
        Season::Summer,
        Season::Autumn,
        Season::Winter,
    ];

    /// The sale's public name.
    pub fn sale_name(self) -> &'static str {
        match self {
            Season::Spring => "Steam Spring Sale",
            Season::Summer => "Steam Summer Sale",
            Season::Autumn => "Steam Autumn Sale",
            Season::Winter => "Steam Winter Sale",
        }
    }

    /// Typical length in days. Spring and Autumn have run for one week,
    /// Summer and Winter for two.
    fn length_days(self) -> i32 {
        match self {
            Season::Spring | Season::Autumn => 7,
            Season::Summer | Season::Winter => 14,
        }
    }

    /// Estimated first day of this sale in `year`.
    fn start(self, year: i16) -> Option<Date> {
        match self {
            Season::Spring => thursday_on_or_after(Date::new(year, 3, 13).ok()?),
            Season::Summer => Date::new(year, 6, 1)
                .ok()?
                .nth_weekday_of_month(-1, Weekday::Thursday)
                .ok(),
            Season::Autumn => thursday_on_or_after(Date::new(year, 9, 28).ok()?),
            Season::Winter => Date::new(year, 12, 1)
                .ok()?
                .nth_weekday_of_month(3, Weekday::Thursday)
                .ok(),
        }
    }
}

fn thursday_on_or_after(date: Date) -> Option<Date> {
    let wait = date.weekday().until(Weekday::Thursday);
    date.checked_add(i32::from(wait).days()).ok()
}

/// The estimated dates of one seasonal sale.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SaleWindow {
    pub season: Season,
    /// First day of the sale.
    pub start: Date,
    /// Day the sale ends.
    pub end: Date,
}

impl SaleWindow {
    /// The estimated window of `season` in `year`, or `None` when the
    /// year is outside the calendar's range.
    pub fn estimate(season: Season, year: i16) -> Option<SaleWindow> {
        let start = season.start(year)?;
        let end = start.checked_add(season.length_days().days()).ok()?;
        Some(SaleWindow { season, start, end })
    }

    fn contains(&self, day: Date) -> bool {
        self.start <= day && day <= self.end
    }
}

/// A seasonal sale that, by the calendar, should be running today.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveSale {
    /// E.g. "Steam Summer Sale".
    pub name: String,
    /// Estimated first day, `YYYY-MM-DD`.
    pub estimated_start: String,
    /// Estimated last day, `YYYY-MM-DD`.
    pub estimated_end: String,
    pub days_left: u32,
}

impl ActiveSale {
    /// One honest sentence about the sale.
    pub fn describe(&self) -> String {
        format!(
            "Today falls inside the estimated {} window ({} to {}); the dates are extrapolated from previous years.",
            self.name, self.estimated_start, self.estimated_end
        )
    }
}

/// Where today stands in the sale calendar.
#[derive(Debug, Clone, PartialEq)]
pub struct SaleOutlook {
    /// Set when today falls inside an estimated sale window.
    pub active: Option<ActiveSale>,
    /// The next sale that has not started yet.
    pub next: Option<UpcomingSale>,
}

/// Estimated windows of all sales in the years around `year`, in order.
fn windows_around(year: i16) -> Vec<SaleWindow> {
    (year.saturating_sub(1)..=year.saturating_add(1))
        .flat_map(|y| {
            Season::ALL
                .into_iter()
                .filter_map(move |s| SaleWindow::estimate(s, y))
        })
        .collect()
}

/// Looks up the sale calendar for the instant `now`.
pub fn outlook(now: UnixSeconds) -> SaleOutlook {
    let Ok(timestamp) = Timestamp::from_second(now) else {
        return SaleOutlook {
            active: None,
            next: None,
        };
    };
    let today = text::utc_date(timestamp);
    let windows = windows_around(today.year());
    let active = windows
        .iter()
        .find(|w| w.contains(today))
        .map(|w| ActiveSale {
            name: w.season.sale_name().to_owned(),
            estimated_start: w.start.to_string(),
            estimated_end: w.end.to_string(),
            days_left: days_between(today, w.end),
        });
    let next = windows
        .iter()
        .find(|w| w.start > today)
        .map(|w| UpcomingSale {
            name: w.season.sale_name().to_owned(),
            estimated_start: w.start.to_string(),
            days_until: days_between(today, w.start),
            is_estimate: true,
        });
    SaleOutlook { active, next }
}

/// The next seasonal sale that has not started yet.
pub fn next_major_sale(now: UnixSeconds) -> Option<UpcomingSale> {
    outlook(now).next
}

/// One honest sentence about an upcoming sale.
pub fn describe_upcoming(sale: &UpcomingSale) -> String {
    let days = if sale.days_until == 1 { "day" } else { "days" };
    format!(
        "The {} is estimated to start around {} (in {} {days}); the date is extrapolated from previous years, not announced.",
        sale.name, sale.estimated_start, sale.days_until
    )
}

fn days_between(from: Date, to: Date) -> u32 {
    from.until(to)
        .map_or(0, |span| span.get_days().max(0) as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil::date;
    use jiff::tz::TimeZone;

    fn at(year: i16, month: i8, day: i8) -> UnixSeconds {
        date(year, month, day)
            .to_zoned_datetime(TimeZone::UTC)
            .expect("valid date")
            .timestamp()
            .as_second()
    }

    fn start(season: Season, year: i16) -> Date {
        SaleWindow::estimate(season, year).expect("in range").start
    }

    #[test]
    fn rules_reproduce_past_sales() {
        assert_eq!(start(Season::Spring, 2023), date(2023, 3, 16));
        assert_eq!(start(Season::Spring, 2024), date(2024, 3, 14));
        assert_eq!(start(Season::Spring, 2025), date(2025, 3, 13));
        assert_eq!(start(Season::Summer, 2023), date(2023, 6, 29));
        assert_eq!(start(Season::Summer, 2024), date(2024, 6, 27));
        assert_eq!(start(Season::Summer, 2025), date(2025, 6, 26));
        assert_eq!(start(Season::Winter, 2023), date(2023, 12, 21));
        assert_eq!(start(Season::Winter, 2024), date(2024, 12, 19));
        assert_eq!(start(Season::Winter, 2025), date(2025, 12, 18));
    }

    #[test]
    fn autumn_sits_at_the_turn_of_september() {
        for year in 2025..=2035 {
            let autumn = start(Season::Autumn, year);
            assert_eq!(autumn.weekday(), Weekday::Thursday);
            let earliest = date(year, 9, 28);
            let latest = date(year, 10, 4);
            assert!(earliest <= autumn && autumn <= latest, "{autumn}");
        }
    }

    #[test]
    fn next_sale_is_the_first_not_yet_started() {
        let next = next_major_sale(at(2026, 11, 29)).expect("a sale");
        assert_eq!(next.name, "Steam Winter Sale");
        assert_eq!(next.estimated_start, "2026-12-17");
        assert_eq!(next.days_until, 18);
        assert!(next.is_estimate);
    }

    #[test]
    fn the_calendar_wraps_into_the_next_year() {
        let next = next_major_sale(at(2026, 12, 20)).expect("a sale");
        assert_eq!(next.name, "Steam Spring Sale");
        assert_eq!(next.estimated_start, "2027-03-18");
    }

    #[test]
    fn today_inside_a_window_is_reported() {
        let outlook = outlook(at(2026, 7, 1));
        let active = outlook.active.expect("summer sale");
        assert_eq!(active.name, "Steam Summer Sale");
        assert_eq!(active.estimated_start, "2026-06-25");
        assert_eq!(active.estimated_end, "2026-07-09");
        assert_eq!(active.days_left, 8);
        assert!(active.describe().contains("estimated"));
        assert_eq!(outlook.next.expect("next").name, "Steam Autumn Sale");
    }

    #[test]
    fn a_winter_sale_spans_new_year() {
        let active = outlook(at(2024, 1, 2)).active.expect("winter sale");
        assert_eq!(active.estimated_start, "2023-12-21");
        assert_eq!(active.estimated_end, "2024-01-04");
    }

    #[test]
    fn start_and_end_days_are_inside() {
        assert!(outlook(at(2026, 12, 17)).active.is_some());
        assert!(outlook(at(2026, 12, 31)).active.is_some());
        assert!(outlook(at(2026, 12, 16)).active.is_none());
        assert_eq!(outlook(at(2026, 12, 16)).next.expect("next").days_until, 1);
    }

    #[test]
    fn wording_says_estimate() {
        let next = next_major_sale(at(2026, 12, 16)).expect("a sale");
        let sentence = describe_upcoming(&next);
        assert!(sentence.contains("estimated") && sentence.contains("in 1 day)"));
    }

    #[test]
    fn absurd_instants_do_not_panic() {
        for now in [i64::MIN, i64::MAX, -62_167_219_200, 253_402_300_799, 0] {
            let _ = outlook(now);
        }
    }
}
