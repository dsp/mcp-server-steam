//! Library statistics, listings and recent activity.
//!
//! Everything here is a pure function of the owned-games list. Orderings
//! are total: ties are broken by name, then by app id, so the same library
//! always yields the same page.

use std::cmp::Ordering;

use crate::model::{OwnedGame, UnixSeconds};
use crate::output::{
    LibraryEntry, LibraryPage, LibraryQuery, LibrarySort, LibraryStats, LibraryStatus,
    RecentActivity,
};
use crate::text::DAY;

/// Playtime under which an owned game still counts as backlog.
///
/// Two hours is Steam's own refund window: the point up to which Valve
/// considers a purchase "not really tried". A game below it has been
/// sampled at most, so it is still something to recommend playing.
pub const BACKLOG_MAX_MINUTES: u32 = 120;

/// Largest page a listing returns, whatever the caller asks for. A model
/// rarely benefits from more rows at once, and each row costs tokens.
pub const MAX_PAGE_SIZE: usize = 500;

/// Steam's "recent" window: the trailing two weeks.
pub const RECENT_WINDOW_SECONDS: i64 = 14 * DAY;

/// How many drifted-away-from games [`recent_activity`] lists.
const PREVIOUSLY_ACTIVE_LIMIT: usize = 10;

/// True when the game was never launched or barely played.
pub fn is_backlog(game: &OwnedGame) -> bool {
    game.playtime_minutes < BACKLOG_MAX_MINUTES
}

/// True when the game was played inside Steam's two-week window, judged by
/// either the recent-playtime counter or the last launch.
pub fn played_recently(game: &OwnedGame, now: UnixSeconds) -> bool {
    game.playtime_2weeks_minutes > 0
        || game
            .last_played
            .is_some_and(|at| now.saturating_sub(at) < RECENT_WINDOW_SECONDS)
}

/// Total order used everywhere a list of games needs a stable tie-break.
pub fn by_name_then_id(a: &OwnedGame, b: &OwnedGame) -> Ordering {
    a.name
        .to_lowercase()
        .cmp(&b.name.to_lowercase())
        .then_with(|| a.app_id.cmp(&b.app_id))
}

/// Computes the headline numbers of a library.
pub fn stats(owned: &[OwnedGame]) -> LibraryStats {
    let total_minutes: u64 = owned.iter().map(|g| u64::from(g.playtime_minutes)).sum();
    let mut played: Vec<u32> = owned
        .iter()
        .map(|g| g.playtime_minutes)
        .filter(|minutes| *minutes > 0)
        .collect();
    played.sort_unstable_by(|a, b| b.cmp(a));
    let top10: u64 = played.iter().take(10).map(|m| u64::from(*m)).sum();
    let count = |predicate: fn(&OwnedGame) -> bool| owned.iter().filter(|g| predicate(g)).count();

    LibraryStats {
        total_games: owned.len() as u32,
        played_games: played.len() as u32,
        unplayed_games: count(|g| g.playtime_minutes == 0) as u32,
        barely_played_games: count(|g| g.is_played() && is_backlog(g)) as u32,
        total_hours: hours_of(total_minutes),
        hours_last_2_weeks: hours_of(sum_minutes(owned, |g| g.playtime_2weeks_minutes)),
        games_played_last_2_weeks: count(|g| g.playtime_2weeks_minutes > 0) as u32,
        median_played_hours: median_hours(&played),
        top10_hours_share: share(top10, total_minutes),
        deck_hours: hours_of(sum_minutes(owned, |g| g.playtime_deck_minutes)),
    }
}

fn sum_minutes(owned: &[OwnedGame], field: fn(&OwnedGame) -> u32) -> u64 {
    owned.iter().map(|g| u64::from(field(g))).sum()
}

/// Minutes to hours with one decimal, for sums that exceed `u32`.
fn hours_of(minutes: u64) -> f64 {
    (minutes as f64 / 6.0).round() / 10.0
}

/// Median of playtimes sorted in either direction, in hours.
fn median_hours(sorted_minutes: &[u32]) -> f64 {
    let len = sorted_minutes.len();
    if len == 0 {
        return 0.0;
    }
    let middle = if len % 2 == 1 {
        u64::from(sorted_minutes[len / 2])
    } else {
        (u64::from(sorted_minutes[len / 2 - 1]) + u64::from(sorted_minutes[len / 2])) / 2
    };
    hours_of(middle)
}

fn share(part: u64, whole: u64) -> f64 {
    if whole == 0 {
        return 0.0;
    }
    ((part as f64 / whole as f64) * 1000.0).round() / 1000.0
}

/// Applies a listing query: filter, sort, then page.
pub fn page(owned: &[OwnedGame], query: &LibraryQuery) -> LibraryPage {
    let needle = query
        .name_contains
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_lowercase);
    let mut matching: Vec<&OwnedGame> = owned
        .iter()
        .filter(|g| matches_status(g, query.status))
        .filter(|g| within_hours(g, query.min_hours, query.max_hours))
        .filter(|g| {
            needle
                .as_ref()
                .is_none_or(|n| g.name.to_lowercase().contains(n))
        })
        .collect();
    matching.sort_by(|a, b| compare(a, b, query.sort));

    let total = matching.len();
    let limit = query.limit.min(MAX_PAGE_SIZE);
    let items: Vec<LibraryEntry> = matching
        .into_iter()
        .skip(query.offset)
        .take(limit)
        .map(LibraryEntry::from)
        .collect();
    let end = query.offset.saturating_add(items.len());
    LibraryPage {
        next_offset: (!items.is_empty() && end < total).then_some(end),
        items,
        total_matching: total as u32,
    }
}

fn matches_status(game: &OwnedGame, status: LibraryStatus) -> bool {
    match status {
        LibraryStatus::All => true,
        LibraryStatus::Played => game.is_played(),
        LibraryStatus::Unplayed => !game.is_played(),
        LibraryStatus::Recent => game.playtime_2weeks_minutes > 0,
        LibraryStatus::Backlog => is_backlog(game),
    }
}

/// Inclusive hour bounds. A bound that is not a number is ignored, so a
/// malformed request filters nothing rather than everything.
fn within_hours(game: &OwnedGame, min: Option<f64>, max: Option<f64>) -> bool {
    let played = game.playtime_hours();
    let above = min.filter(|m| !m.is_nan()).is_none_or(|m| played >= m);
    let below = max.filter(|m| !m.is_nan()).is_none_or(|m| played <= m);
    above && below
}

fn compare(a: &OwnedGame, b: &OwnedGame, sort: LibrarySort) -> Ordering {
    let primary = match sort {
        LibrarySort::Playtime => b.playtime_minutes.cmp(&a.playtime_minutes),
        LibrarySort::RecentPlaytime => b
            .playtime_2weeks_minutes
            .cmp(&a.playtime_2weeks_minutes)
            .then_with(|| b.playtime_minutes.cmp(&a.playtime_minutes)),
        // `None` sorts below every `Some`, so never-played games come last.
        LibrarySort::LastPlayed => b.last_played.cmp(&a.last_played),
        LibrarySort::Name => Ordering::Equal,
    };
    primary.then_with(|| by_name_then_id(a, b))
}

/// The `limit` most played games, for a quick impression of a library.
pub fn top_games(owned: &[OwnedGame], limit: usize) -> Vec<LibraryEntry> {
    let mut played: Vec<&OwnedGame> = owned.iter().filter(|g| g.is_played()).collect();
    played.sort_by(|a, b| compare(a, b, LibrarySort::Playtime));
    played
        .into_iter()
        .take(limit)
        .map(LibraryEntry::from)
        .collect()
}

/// What the user played in the trailing two weeks, and what they played
/// most recently before that.
pub fn recent_activity(owned: &[OwnedGame], now: UnixSeconds) -> RecentActivity {
    let mut recent: Vec<&OwnedGame> = owned
        .iter()
        .filter(|g| g.playtime_2weeks_minutes > 0)
        .collect();
    recent.sort_by(|a, b| compare(a, b, LibrarySort::RecentPlaytime));

    let mut earlier: Vec<&OwnedGame> = owned
        .iter()
        .filter(|g| g.last_played.is_some() && !played_recently(g, now))
        .collect();
    earlier.sort_by(|a, b| compare(a, b, LibrarySort::LastPlayed));

    RecentActivity {
        hours_last_2_weeks: hours_of(sum_minutes(owned, |g| g.playtime_2weeks_minutes)),
        games: recent.into_iter().map(LibraryEntry::from).collect(),
        previously_active: earlier
            .into_iter()
            .take(PREVIOUSLY_ACTIVE_LIMIT)
            .map(LibraryEntry::from)
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::owned;

    const NOW: UnixSeconds = 1_800_000_000;

    fn game(id: u32, name: &str, minutes: u32, recent: u32, last: Option<i64>) -> OwnedGame {
        OwnedGame {
            playtime_2weeks_minutes: recent,
            last_played: last,
            ..owned(id, name, minutes)
        }
    }

    fn library() -> Vec<OwnedGame> {
        vec![
            game(1, "Alpha", 6_000, 120, Some(NOW - DAY)),
            game(2, "beta", 60, 0, Some(NOW - 40 * DAY)),
            game(3, "Gamma", 0, 0, None),
            game(4, "Delta", 600, 0, Some(NOW - 400 * DAY)),
            game(5, "Epsilon", 600, 30, Some(NOW - 2 * DAY)),
            game(6, "Zeta", 0, 0, None),
        ]
    }

    fn names(page: &LibraryPage) -> Vec<&str> {
        page.items.iter().map(|e| e.name.as_str()).collect()
    }

    #[test]
    fn stats_summarize_the_library() {
        let stats = stats(&library());
        assert_eq!(stats.total_games, 6);
        assert_eq!(stats.played_games, 4);
        assert_eq!(stats.unplayed_games, 2);
        assert_eq!(stats.barely_played_games, 1);
        assert_eq!(stats.total_hours, 121.0);
        assert_eq!(stats.hours_last_2_weeks, 2.5);
        assert_eq!(stats.games_played_last_2_weeks, 2);
        assert_eq!(stats.median_played_hours, 10.0);
        assert_eq!(stats.top10_hours_share, 1.0);
    }

    #[test]
    fn stats_of_an_empty_library_are_zero() {
        let stats = stats(&[]);
        assert_eq!(stats.total_games, 0);
        assert_eq!(stats.median_played_hours, 0.0);
        assert_eq!(stats.top10_hours_share, 0.0);
    }

    #[test]
    fn top10_share_reflects_concentration() {
        let mut games: Vec<OwnedGame> = (1..=20).map(|i| owned(i, "g", 60)).collect();
        games[0].playtime_minutes = 60 * 81;
        // 81 h in one game, 19 h spread over nineteen others: the top ten
        // hold 81 + 9 of 100 hours.
        assert_eq!(stats(&games).top10_hours_share, 0.9);
    }

    #[test]
    fn default_query_sorts_by_playtime_with_stable_ties() {
        let page = page(&library(), &LibraryQuery::default());
        assert_eq!(
            names(&page),
            ["Alpha", "Delta", "Epsilon", "beta", "Gamma", "Zeta"]
        );
        assert_eq!(page.total_matching, 6);
        assert_eq!(page.next_offset, None);
    }

    #[test]
    fn backlog_is_unplayed_or_under_two_hours() {
        let query = LibraryQuery {
            status: LibraryStatus::Backlog,
            sort: LibrarySort::Name,
            ..LibraryQuery::default()
        };
        assert_eq!(names(&page(&library(), &query)), ["beta", "Gamma", "Zeta"]);
        assert!(is_backlog(&owned(1, "x", 119)));
        assert!(!is_backlog(&owned(1, "x", 120)));
    }

    #[test]
    fn filters_combine() {
        let query = LibraryQuery {
            status: LibraryStatus::Played,
            name_contains: Some("  A ".into()),
            min_hours: Some(1.0),
            max_hours: Some(50.0),
            ..LibraryQuery::default()
        };
        // Alpha has 100 h (over the maximum); Gamma and Zeta are unplayed.
        assert_eq!(names(&page(&library(), &query)), ["Delta", "beta"]);
    }

    #[test]
    fn nan_bounds_filter_nothing() {
        let query = LibraryQuery {
            min_hours: Some(f64::NAN),
            max_hours: Some(f64::NAN),
            ..LibraryQuery::default()
        };
        assert_eq!(page(&library(), &query).total_matching, 6);
    }

    #[test]
    fn sorts_by_last_played_and_recent_playtime() {
        let by_last = LibraryQuery {
            sort: LibrarySort::LastPlayed,
            ..LibraryQuery::default()
        };
        assert_eq!(
            names(&page(&library(), &by_last)),
            ["Alpha", "Epsilon", "beta", "Delta", "Gamma", "Zeta"]
        );
        let by_recent = LibraryQuery {
            status: LibraryStatus::Recent,
            sort: LibrarySort::RecentPlaytime,
            ..LibraryQuery::default()
        };
        assert_eq!(names(&page(&library(), &by_recent)), ["Alpha", "Epsilon"]);
    }

    #[test]
    fn paging_walks_the_whole_list_once() {
        let mut query = LibraryQuery {
            limit: 4,
            ..LibraryQuery::default()
        };
        let first = page(&library(), &query);
        assert_eq!(first.items.len(), 4);
        assert_eq!(first.next_offset, Some(4));
        query.offset = 4;
        let second = page(&library(), &query);
        assert_eq!(names(&second), ["Gamma", "Zeta"]);
        assert_eq!(second.next_offset, None);
        query.offset = 99;
        let beyond = page(&library(), &query);
        assert!(beyond.items.is_empty());
        assert_eq!(beyond.total_matching, 6);
        assert_eq!(beyond.next_offset, None);
    }

    #[test]
    fn a_zero_limit_only_counts() {
        let query = LibraryQuery {
            limit: 0,
            ..LibraryQuery::default()
        };
        let counted = page(&library(), &query);
        assert!(counted.items.is_empty());
        assert_eq!(counted.total_matching, 6);
    }

    #[test]
    fn recent_activity_separates_now_from_before() {
        let activity = recent_activity(&library(), NOW);
        let recent: Vec<&str> = activity.games.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(recent, ["Alpha", "Epsilon"]);
        assert_eq!(activity.hours_last_2_weeks, 2.5);
        let before: Vec<&str> = activity
            .previously_active
            .iter()
            .map(|e| e.name.as_str())
            .collect();
        assert_eq!(before, ["beta", "Delta"]);
    }

    #[test]
    fn top_games_skip_unplayed() {
        let top = top_games(&library(), 3);
        let names: Vec<&str> = top.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["Alpha", "Delta", "Epsilon"]);
        assert!(top_games(&[], 3).is_empty());
    }
}
