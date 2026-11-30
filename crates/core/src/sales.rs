//! Steam's seasonal sales: what is known, and estimates of what is not.
//!
//! Valve announces sale dates to developers months ahead but there is no
//! public API for them. This module therefore keeps two things apart:
//!
//! - a **table of sales that are on record** ([`KNOWN_SALES`]), used as
//!   they happened;
//! - a **rule per season** that extrapolates every other year, always
//!   flagged as an estimate and always with an uncertainty margin.
//!
//! | Sale   | Rule                                   | Length  | Margin  |
//! |--------|----------------------------------------|---------|---------|
//! | Spring | first Thursday on or after 13 March    | 7 days  | 3 days  |
//! | Summer | last Thursday of June                  | 14 days | 3 days  |
//! | Autumn | first Monday on or after 28 September  | 7 days  | 7 days  |
//! | Winter | third Thursday of December             | 14 days | 4 days  |
//!
//! Sales start and end at 10:00 Pacific time. The Spring, Summer and
//! Winter rules reproduce every recorded start; the Winter Sale has ended
//! between 14 and 18 days after it began, which is what its margin
//! covers. The Autumn Sale ran in late November until 2024 and moved to
//! the turn of September to October in 2025, so its rule rests on a
//! single year and carries the widest margin. The unit tests check each
//! rule against the table, not against itself.
//!
//! # What the margin means
//!
//! Around an estimated edge nobody can say whether the sale is on. For
//! `margin` days on either side of an estimated start the sale "may or
//! may not have started" ([`SalePhase::Starting`]), and likewise around
//! the estimated end ([`SalePhase::Ending`]). Callers must not read
//! "today is inside an estimated window" as "the sale price is here":
//! only a discount that is actually visible says that.

use jiff::civil::{Date, Weekday};
use jiff::{Timestamp, ToSpan};

use crate::model::UnixSeconds;
use crate::output::UpcomingSale;
use crate::text::{self, DAY};

/// Local hour at which Steam sales start and end, Pacific time.
const SALE_HOUR_PACIFIC: i64 = 10;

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

    /// Length the rule assumes, in days. Spring and Autumn have run for
    /// one week, Summer and Winter for at least two.
    fn length_days(self) -> i32 {
        match self {
            Season::Spring | Season::Autumn => 7,
            Season::Summer | Season::Winter => 14,
        }
    }

    /// How many days an estimated edge of this sale may be off by.
    ///
    /// Spring and Summer have been exact for years; three days guard
    /// against a shifted week. Winter starts have been exact but its end
    /// has varied by four days. Autumn has one year of history at its new
    /// place in the calendar, so a full week either way is assumed.
    pub fn margin_days(self) -> u32 {
        match self {
            Season::Spring | Season::Summer => 3,
            Season::Winter => 4,
            Season::Autumn => 7,
        }
    }

    /// First day of this sale in `year` by the rule.
    fn rule_start(self, year: i16) -> Option<Date> {
        match self {
            Season::Spring => on_or_after(Date::new(year, 3, 13).ok()?, Weekday::Thursday),
            Season::Summer => Date::new(year, 6, 1)
                .ok()?
                .nth_weekday_of_month(-1, Weekday::Thursday)
                .ok(),
            Season::Autumn => on_or_after(Date::new(year, 9, 28).ok()?, Weekday::Monday),
            Season::Winter => Date::new(year, 12, 1)
                .ok()?
                .nth_weekday_of_month(3, Weekday::Thursday)
                .ok(),
        }
    }
}

fn on_or_after(date: Date, weekday: Weekday) -> Option<Date> {
    let wait = date.weekday().until(weekday);
    date.checked_add(i32::from(wait).days()).ok()
}

/// A sale on record: season, the year it started, and its first and last
/// day as `(month, day)`. A last day earlier in the calendar than the
/// first lies in the following year.
type KnownSale = (Season, i16, (i8, i8), (i8, i8));

/// Seasonal sales as they actually ran. Add a row when Valve announces or
/// runs another one; rows take precedence over the rules.
pub const KNOWN_SALES: &[KnownSale] = &[
    (Season::Winter, 2023, (12, 21), (1, 4)),
    (Season::Spring, 2024, (3, 14), (3, 21)),
    (Season::Summer, 2024, (6, 27), (7, 11)),
    (Season::Autumn, 2024, (11, 27), (12, 4)),
    (Season::Winter, 2024, (12, 19), (1, 2)),
    (Season::Spring, 2025, (3, 13), (3, 20)),
    (Season::Summer, 2025, (6, 26), (7, 10)),
    (Season::Autumn, 2025, (9, 29), (10, 6)),
    (Season::Winter, 2025, (12, 18), (1, 5)),
];

/// First year for which the Autumn rule is meant: the year the sale moved
/// from late November to the turn of September to October.
pub const AUTUMN_RULE_SINCE: i16 = 2025;

/// The dates of one seasonal sale, known or estimated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SaleWindow {
    pub season: Season,
    /// Day the sale starts, at 10:00 Pacific.
    pub start: Date,
    /// Day the sale ends, at 10:00 Pacific.
    pub end: Date,
    /// False when the dates are on record rather than extrapolated.
    pub is_estimate: bool,
}

impl SaleWindow {
    /// The window of `season` starting in `year`: the recorded one when
    /// there is a record, otherwise the rule's estimate. `None` when the
    /// year is outside the calendar's range.
    pub fn of(season: Season, year: i16) -> Option<SaleWindow> {
        SaleWindow::known(season, year).or_else(|| SaleWindow::by_rule(season, year))
    }

    /// The recorded window, if this sale is in [`KNOWN_SALES`].
    pub fn known(season: Season, year: i16) -> Option<SaleWindow> {
        let (_, _, first, last) = KNOWN_SALES
            .iter()
            .find(|(s, y, _, _)| *s == season && *y == year)?;
        let start = Date::new(year, first.0, first.1).ok()?;
        let end_year = if last < first {
            year.checked_add(1)?
        } else {
            year
        };
        Some(SaleWindow {
            season,
            start,
            end: Date::new(end_year, last.0, last.1).ok()?,
            is_estimate: false,
        })
    }

    /// The rule's estimate, whether or not the sale is on record.
    pub fn by_rule(season: Season, year: i16) -> Option<SaleWindow> {
        let start = season.rule_start(year)?;
        let end = start.checked_add(season.length_days().days()).ok()?;
        Some(SaleWindow {
            season,
            start,
            end,
            is_estimate: true,
        })
    }

    /// Days either edge may be off by: zero for a recorded sale.
    pub fn margin_days(&self) -> u32 {
        if self.is_estimate {
            self.season.margin_days()
        } else {
            0
        }
    }

    /// The instant the sale starts: 10:00 Pacific on the first day.
    pub fn starts_at(&self) -> Option<UnixSeconds> {
        sale_instant(self.start)
    }

    /// The instant the sale ends: 10:00 Pacific on the last day.
    pub fn ends_at(&self) -> Option<UnixSeconds> {
        sale_instant(self.end)
    }

    /// Where `now` stands relative to this window, or `None` when it is
    /// outside the window even allowing for the margin.
    fn phase(&self, now: UnixSeconds) -> Option<SalePhase> {
        let (start, end) = (self.starts_at()?, self.ends_at()?);
        let margin = i64::from(self.margin_days()) * DAY;
        if now < start - margin || now >= end + margin {
            return None;
        }
        // Keep the inward uncertainty bands from swallowing the middle of a
        // short sale (Autumn's 7-day margin equals its 7-day length), while
        // preserving the full outer uncertainty margin on both sides.
        let inner = margin.min(((end - start) - DAY).max(0) / 2);
        if now < start + inner {
            Some(SalePhase::Starting)
        } else if now >= end - inner {
            Some(SalePhase::Ending)
        } else {
            Some(SalePhase::Running)
        }
    }
}

/// Hours Pacific time is behind UTC on a calendar day: 7 during daylight
/// saving time (second Sunday of March to first Sunday of November), 8
/// otherwise. Computed from the rule so that no time zone database is
/// needed at run time.
fn pacific_utc_offset_hours(day: Date) -> Option<i64> {
    let first = |month| Date::new(day.year(), month, 1).ok();
    let dst_start = first(3)?.nth_weekday_of_month(2, Weekday::Sunday).ok()?;
    let dst_end = first(11)?.nth_weekday_of_month(1, Weekday::Sunday).ok()?;
    Some(if dst_start <= day && day < dst_end {
        7
    } else {
        8
    })
}

/// 10:00 Pacific on a calendar day, as unix seconds.
fn sale_instant(day: Date) -> Option<UnixSeconds> {
    let midnight = day
        .to_zoned_datetime(jiff::tz::TimeZone::UTC)
        .ok()?
        .timestamp()
        .as_second();
    let hour_utc = SALE_HOUR_PACIFIC + pacific_utc_offset_hours(day)?;
    midnight.checked_add(hour_utc * 3600)
}

/// How sure we are that a sale is running right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SalePhase {
    /// Within the margin of an estimated start: it may or may not have
    /// begun. Never used for a recorded sale.
    Starting,
    /// Well inside the window.
    Running,
    /// Within the margin of an estimated end: it may already be over.
    /// Never used for a recorded sale.
    Ending,
}

/// A seasonal sale that is, or by the estimate may be, running now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveSale {
    /// E.g. "Steam Summer Sale".
    pub name: String,
    /// First day, `YYYY-MM-DD`; estimated when `is_estimate`.
    pub estimated_start: String,
    /// Last day, `YYYY-MM-DD`; estimated when `is_estimate`.
    pub estimated_end: String,
    /// False when the dates are on record.
    pub is_estimate: bool,
    /// Days either date may be off by; zero for a recorded sale.
    pub margin_days: u32,
    pub phase: SalePhase,
    /// Whole days until the (estimated) end; zero once it has passed.
    pub days_left: u32,
}

impl ActiveSale {
    /// True when the sale has, as far as anyone can tell, begun: a
    /// discount that is going to appear would be visible by now.
    pub fn has_started(&self) -> bool {
        self.phase != SalePhase::Starting
    }

    /// One honest sentence about the sale.
    pub fn describe(&self) -> String {
        let (name, start, end) = (&self.name, &self.estimated_start, &self.estimated_end);
        if !self.is_estimate {
            return format!("The {name} is running ({start} to {end}).");
        }
        let margin = days(self.margin_days);
        match self.phase {
            SalePhase::Starting => format!(
                "The {name} is estimated to start around {start}, give or take {margin}; the date is extrapolated from previous years, so it may or may not have started."
            ),
            SalePhase::Running => format!(
                "Today falls inside the estimated {name} window ({start} to {end}); the dates are extrapolated from previous years and may be off by {margin}."
            ),
            SalePhase::Ending => format!(
                "The {name} is estimated to end around {end}, give or take {margin}; the date is extrapolated from previous years, so it may already be over."
            ),
        }
    }
}

/// "1 day" or "4 days".
fn days(count: u32) -> String {
    text::plural(f64::from(count), "day")
}

/// Where today stands in the sale calendar.
#[derive(Debug, Clone, PartialEq)]
pub struct SaleOutlook {
    /// Set when a sale is running, or may be running within the margin of
    /// an estimated window.
    pub active: Option<ActiveSale>,
    /// The next sale whose (estimated) start lies ahead.
    pub next: Option<UpcomingSale>,
}

/// Windows of all sales in the years around `year`, in calendar order.
fn windows_around(year: i16) -> Vec<SaleWindow> {
    let mut windows: Vec<SaleWindow> = (year.saturating_sub(1)..=year.saturating_add(1))
        .flat_map(|y| {
            Season::ALL
                .into_iter()
                .filter_map(move |s| SaleWindow::of(s, y))
        })
        .collect();
    windows.sort_by_key(|window| window.start);
    windows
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
        .find_map(|w| Some((w, w.phase(now)?)))
        .map(|(w, phase)| ActiveSale {
            name: w.season.sale_name().to_owned(),
            estimated_start: w.start.to_string(),
            estimated_end: w.end.to_string(),
            is_estimate: w.is_estimate,
            margin_days: w.margin_days(),
            phase,
            days_left: days_between(today, w.end),
        });
    let next = windows
        .iter()
        .find(|w| w.starts_at().is_some_and(|start| start > now))
        .map(|w| UpcomingSale {
            name: w.season.sale_name().to_owned(),
            estimated_start: w.start.to_string(),
            days_until: days_between(today, w.start),
            is_estimate: w.is_estimate,
        });
    SaleOutlook { active, next }
}

/// The next seasonal sale whose (estimated) start lies ahead.
pub fn next_major_sale(now: UnixSeconds) -> Option<UpcomingSale> {
    outlook(now).next
}

/// One honest sentence about an upcoming sale.
pub fn describe_upcoming(sale: &UpcomingSale) -> String {
    let when = match sale.days_until {
        0 => "today".to_owned(),
        count => format!("in {}", days(count)),
    };
    if sale.is_estimate {
        format!(
            "The {} is estimated to start around {} ({when}); the date is extrapolated from previous years, not announced.",
            sale.name, sale.estimated_start
        )
    } else {
        format!(
            "The {} starts on {} ({when}).",
            sale.name, sale.estimated_start
        )
    }
}

fn days_between(from: Date, to: Date) -> u32 {
    from.until(to)
        .map_or(0, |span| span.get_days().max(0) as u32)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use jiff::civil::date;
    use jiff::tz::TimeZone;

    /// An instant given as a UTC wall-clock time.
    fn utc(year: i16, month: i8, day: i8, hour: i8) -> UnixSeconds {
        date(year, month, day)
            .at(hour, 0, 0, 0)
            .to_zoned_datetime(TimeZone::UTC)
            .unwrap()
            .timestamp()
            .as_second()
    }

    fn at(year: i16, month: i8, day: i8) -> UnixSeconds {
        utc(year, month, day, 0)
    }

    /// The sales as they really ran, written out independently of
    /// [`KNOWN_SALES`] so that a typo in the table is caught.
    fn history() -> Vec<(Season, i16, Date, Date)> {
        vec![
            (Season::Winter, 2023, date(2023, 12, 21), date(2024, 1, 4)),
            (Season::Spring, 2024, date(2024, 3, 14), date(2024, 3, 21)),
            (Season::Summer, 2024, date(2024, 6, 27), date(2024, 7, 11)),
            (Season::Autumn, 2024, date(2024, 11, 27), date(2024, 12, 4)),
            (Season::Winter, 2024, date(2024, 12, 19), date(2025, 1, 2)),
            (Season::Spring, 2025, date(2025, 3, 13), date(2025, 3, 20)),
            (Season::Summer, 2025, date(2025, 6, 26), date(2025, 7, 10)),
            (Season::Autumn, 2025, date(2025, 9, 29), date(2025, 10, 6)),
            (Season::Winter, 2025, date(2025, 12, 18), date(2026, 1, 5)),
        ]
    }

    fn days_apart(a: Date, b: Date) -> u32 {
        a.until(b).unwrap().get_days().unsigned_abs()
    }

    #[test]
    fn recorded_sales_are_returned_as_they_ran() {
        assert_eq!(history().len(), KNOWN_SALES.len());
        for (season, year, start, end) in history() {
            let window = SaleWindow::of(season, year).unwrap();
            assert_eq!(
                (window.start, window.end, window.is_estimate),
                (start, end, false),
                "{season:?} {year}"
            );
            assert_eq!(window.margin_days(), 0);
        }
        // Anything not on record is an estimate with a margin.
        let future = SaleWindow::of(Season::Summer, 2031).unwrap();
        assert!(future.is_estimate && future.margin_days() > 0);
    }

    #[test]
    fn the_rules_reproduce_real_starts_and_ends_within_their_margin() {
        for (season, year, start, end) in history() {
            if season == Season::Autumn && year < AUTUMN_RULE_SINCE {
                continue;
            }
            let rule = SaleWindow::by_rule(season, year).unwrap();
            let margin = season.margin_days();
            assert!(
                days_apart(rule.start, start) <= margin,
                "{season:?} {year}: rule starts {}, really started {start}",
                rule.start
            );
            assert!(
                days_apart(rule.end, end) <= margin,
                "{season:?} {year}: rule ends {}, really ended {end}",
                rule.end
            );
        }
    }

    #[test]
    fn spring_summer_and_winter_starts_are_reproduced_exactly() {
        for (season, year, start, _) in history() {
            if season != Season::Autumn {
                let rule = SaleWindow::by_rule(season, year).unwrap();
                assert_eq!(rule.start, start, "{season:?} {year}");
            }
        }
        // Spring and Summer ends too; only Winter's length has varied.
        for (season, year, _, end) in history() {
            if matches!(season, Season::Spring | Season::Summer) {
                assert_eq!(SaleWindow::by_rule(season, year).unwrap().end, end);
            }
        }
    }

    #[test]
    fn the_autumn_rule_matches_the_sale_since_it_moved() {
        let rule = SaleWindow::by_rule(Season::Autumn, 2025).unwrap();
        assert_eq!(
            (rule.start, rule.end),
            (date(2025, 9, 29), date(2025, 10, 6))
        );
        // Before the move the sale ran in late November; the rule does
        // not claim to describe those years, the table does.
        let old = SaleWindow::of(Season::Autumn, 2024).unwrap();
        assert_eq!(old.start, date(2024, 11, 27));
        assert!(
            days_apart(
                SaleWindow::by_rule(Season::Autumn, 2024).unwrap().start,
                old.start
            ) > 30
        );
        for year in 2026..=2036 {
            let autumn = SaleWindow::by_rule(Season::Autumn, year).unwrap();
            assert_eq!(autumn.start.weekday(), Weekday::Monday);
            assert!(date(year, 9, 28) <= autumn.start && autumn.start <= date(year, 10, 4));
        }
    }

    #[test]
    fn sales_start_and_end_at_ten_pacific() {
        // Daylight saving time: 10:00 PDT is 17:00 UTC.
        let summer = SaleWindow::of(Season::Summer, 2025).unwrap();
        assert_eq!(summer.starts_at(), Some(utc(2025, 6, 26, 17)));
        assert_eq!(summer.ends_at(), Some(utc(2025, 7, 10, 17)));
        let spring = SaleWindow::of(Season::Spring, 2025).unwrap();
        assert_eq!(spring.starts_at(), Some(utc(2025, 3, 13, 17)));
        // Standard time: 10:00 PST is 18:00 UTC.
        let winter = SaleWindow::of(Season::Winter, 2025).unwrap();
        assert_eq!(winter.starts_at(), Some(utc(2025, 12, 18, 18)));
        assert_eq!(winter.ends_at(), Some(utc(2026, 1, 5, 18)));
        assert_eq!(pacific_utc_offset_hours(date(2025, 3, 8)), Some(8));
        assert_eq!(pacific_utc_offset_hours(date(2025, 3, 9)), Some(7));
        assert_eq!(pacific_utc_offset_hours(date(2025, 11, 1)), Some(7));
        assert_eq!(pacific_utc_offset_hours(date(2025, 11, 2)), Some(8));
    }

    #[test]
    fn a_recorded_sale_is_active_exactly_while_it_ran() {
        // Autumn 2025: 29 September to 6 October, 10:00 Pacific (17:00 UTC).
        assert!(outlook(utc(2025, 9, 29, 16)).active.is_none());
        let running = outlook(utc(2025, 9, 30, 20)).active.unwrap();
        assert_eq!(running.name, "Steam Autumn Sale");
        assert_eq!(running.phase, SalePhase::Running);
        assert!(!running.is_estimate && running.has_started());
        assert_eq!(
            running.describe(),
            "The Steam Autumn Sale is running (2025-09-29 to 2025-10-06)."
        );
        assert!(outlook(utc(2025, 10, 6, 16)).active.is_some());
        assert!(outlook(utc(2025, 10, 6, 17)).active.is_none());
        assert!(outlook(utc(2025, 10, 8, 12)).active.is_none());
        // Winter 2025 ran until 5 January, four days longer than usual.
        let winter = outlook(utc(2026, 1, 3, 12)).active.unwrap();
        assert_eq!(winter.estimated_end, "2026-01-05");
        assert_eq!(winter.days_left, 2);
        // A recorded Winter Sale spans New Year.
        let earlier = outlook(at(2024, 1, 2)).active.unwrap();
        assert_eq!(earlier.estimated_start, "2023-12-21");
        assert_eq!(earlier.estimated_end, "2024-01-04");
    }

    #[test]
    fn next_sale_is_the_first_not_yet_started() {
        let next = next_major_sale(at(2026, 11, 29)).unwrap();
        assert_eq!(next.name, "Steam Winter Sale");
        assert_eq!(next.estimated_start, "2026-12-17");
        assert_eq!(next.days_until, 18);
        assert!(next.is_estimate);
        // A sale on record is not called an estimate.
        let recorded = next_major_sale(at(2025, 9, 1)).unwrap();
        assert_eq!(
            (recorded.estimated_start.as_str(), recorded.is_estimate),
            ("2025-09-29", false)
        );
        assert_eq!(
            describe_upcoming(&recorded),
            "The Steam Autumn Sale starts on 2025-09-29 (in 28 days)."
        );
    }

    #[test]
    fn the_calendar_wraps_into_the_next_year() {
        let now = outlook(utc(2026, 12, 30, 12));
        assert_eq!(now.active.unwrap().name, "Steam Winter Sale");
        let next = now.next.unwrap();
        assert_eq!(next.name, "Steam Spring Sale");
        assert_eq!(next.estimated_start, "2027-03-18");
        // Well after the estimated end and its margin, nothing is active.
        let january = outlook(utc(2027, 1, 10, 12));
        assert!(january.active.is_none());
        assert_eq!(january.next.unwrap().estimated_start, "2027-03-18");
    }

    #[test]
    fn an_estimated_window_has_uncertain_edges() {
        // Winter 2026 by the rule: 17 to 31 December, margin four days.
        let phase = |now| outlook(now).active.map(|sale| sale.phase);
        assert_eq!(phase(utc(2026, 12, 13, 17)), None);
        assert_eq!(phase(utc(2026, 12, 13, 19)), Some(SalePhase::Starting));
        // The day before, the hour after and days after the estimated
        // start are all the same uncertain state: nothing flips at the
        // estimated instant.
        assert_eq!(phase(utc(2026, 12, 16, 12)), Some(SalePhase::Starting));
        assert_eq!(phase(utc(2026, 12, 17, 1)), Some(SalePhase::Starting));
        assert_eq!(phase(utc(2026, 12, 17, 19)), Some(SalePhase::Starting));
        assert_eq!(phase(utc(2026, 12, 21, 17)), Some(SalePhase::Starting));
        assert_eq!(phase(utc(2026, 12, 21, 19)), Some(SalePhase::Running));
        assert_eq!(phase(utc(2026, 12, 27, 17)), Some(SalePhase::Running));
        assert_eq!(phase(utc(2026, 12, 27, 19)), Some(SalePhase::Ending));
        assert_eq!(phase(utc(2027, 1, 2, 12)), Some(SalePhase::Ending));
        assert_eq!(phase(utc(2027, 1, 4, 19)), None);

        let starting = outlook(utc(2026, 12, 16, 12));
        let active = starting.active.unwrap();
        assert!(active.is_estimate && !active.has_started());
        assert_eq!(active.margin_days, 4);
        assert!(active.describe().contains("may or may not have started"));
        // Until the estimated start it is still the next sale.
        let next = starting.next.unwrap();
        assert_eq!(
            (next.name.as_str(), next.days_until),
            ("Steam Winter Sale", 1)
        );
        // Afterwards the next one is Spring.
        assert_eq!(
            outlook(utc(2026, 12, 17, 19)).next.unwrap().name,
            "Steam Spring Sale"
        );
    }

    #[test]
    fn today_inside_an_estimated_window_is_reported_as_an_estimate() {
        let outlook = outlook(at(2026, 7, 1));
        let active = outlook.active.unwrap();
        assert_eq!(active.name, "Steam Summer Sale");
        assert_eq!(active.estimated_start, "2026-06-25");
        assert_eq!(active.estimated_end, "2026-07-09");
        assert_eq!(active.days_left, 8);
        assert_eq!(active.phase, SalePhase::Running);
        assert!(active.describe().contains("estimated"));
        assert!(active.describe().contains("may be off by 3 days"));
        assert_eq!(outlook.next.unwrap().name, "Steam Autumn Sale");
        let ending = super::outlook(at(2026, 7, 8)).active.unwrap();
        assert_eq!(ending.phase, SalePhase::Ending);
        assert!(ending.describe().contains("may already be over"));
    }

    #[test]
    fn wording_says_estimate() {
        let next = next_major_sale(at(2026, 12, 16)).unwrap();
        let sentence = describe_upcoming(&next);
        assert!(sentence.contains("estimated") && sentence.contains("(in 1 day)"));
        let today = next_major_sale(utc(2026, 12, 17, 1)).unwrap();
        assert!(describe_upcoming(&today).contains("(today)"));
    }

    #[test]
    fn absurd_instants_do_not_panic() {
        for now in [i64::MIN, i64::MAX, -62_167_219_200, 253_402_300_799, 0] {
            let _ = outlook(now);
        }
    }

    #[test]
    fn estimated_autumn_sale_has_a_running_phase() {
        // Autumn 2026 by the rule: 28 September to 5 October (7 days, 7-day margin).
        // The middle day must be Running (`has_started() == true`), not stuck in Starting.
        let mid = outlook(utc(2026, 10, 2, 12))
            .active
            .expect("mid-Autumn 2026");
        assert_eq!(mid.name, "Steam Autumn Sale");
        assert_eq!(mid.phase, SalePhase::Running);
        assert!(mid.has_started());
        // Outer uncertainty margins still hold on both sides.
        assert_eq!(
            outlook(utc(2026, 9, 22, 12)).active.map(|s| s.phase),
            Some(SalePhase::Starting)
        );
        assert_eq!(
            outlook(utc(2026, 10, 10, 12)).active.map(|s| s.phase),
            Some(SalePhase::Ending)
        );
    }
}
