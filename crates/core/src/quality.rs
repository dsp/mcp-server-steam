//! Review quality: turning "N% positive of M reviews" into one number that
//! is fair to both small and large games.

use crate::model::ReviewSummary;

/// z-score of a two-sided 95% confidence interval. The conventional
/// choice; a wider interval would punish small games harder than their
/// ratings justify.
const WILSON_Z: f64 = 1.96;

/// Quality assumed when a game has no reviews at all. Missing data is
/// "unknown", so this sits in the middle instead of at the Wilson bound of
/// an empty sample, which would be zero.
pub const UNKNOWN_QUALITY: f64 = 0.5;

/// Wilson bound at and below which a game counts as badly received.
/// Steam labels games under 40% positive "Mostly Negative"; below that,
/// differences no longer matter for advice.
const QUALITY_FLOOR: f64 = 0.40;

/// Wilson bound at which quality saturates. 95% is "Overwhelmingly
/// Positive" territory; rewarding 98% over 96% would be ranking by noise.
const QUALITY_CEILING: f64 = 0.95;

/// Review count at which popularity saturates (10^5). Past a hundred
/// thousand reviews a game is simply "very widely played".
const POPULARITY_LOG10_CEILING: f64 = 5.0;

/// Lower bound of the Wilson score interval for the share of positive
/// reviews.
///
/// The raw share overrates small samples: 38 of 40 positive (95%) is far
/// weaker evidence than 73,600 of 80,000 (92%). The lower bound asks "how
/// good is this game at least, given how many people have spoken", which
/// is 0.84 for the former and 0.92 for the latter. Returns 0.0 for an
/// empty sample.
pub fn wilson_lower_bound(positive: u32, total: u32) -> f64 {
    if total == 0 {
        return 0.0;
    }
    let n = f64::from(total);
    let p = f64::from(positive.min(total)) / n;
    let z2 = WILSON_Z * WILSON_Z;
    let centre = p + z2 / (2.0 * n);
    let margin = WILSON_Z * ((p * (1.0 - p) + z2 / (4.0 * n)) / n).sqrt();
    ((centre - margin) / (1.0 + z2 / n)).clamp(0.0, 1.0)
}

/// Wilson lower bound of a review summary, `None` without reviews.
pub fn wilson(reviews: Option<&ReviewSummary>) -> Option<f64> {
    let reviews = reviews.filter(|r| r.total() > 0)?;
    Some(wilson_lower_bound(reviews.positive, reviews.total()))
}

/// Review quality in 0.0..=1.0: the Wilson bound stretched over the range
/// in which Steam games actually differ, or [`UNKNOWN_QUALITY`] without
/// reviews.
pub fn quality(reviews: Option<&ReviewSummary>) -> f64 {
    wilson(reviews).map_or(UNKNOWN_QUALITY, |bound| {
        ((bound - QUALITY_FLOOR) / (QUALITY_CEILING - QUALITY_FLOOR)).clamp(0.0, 1.0)
    })
}

/// Popularity in 0.0..=1.0 from the number of reviews, on a log scale:
/// 100 reviews is 0.4, 10,000 is 0.8, 100,000 or more is 1.0.
pub fn popularity(reviews: Option<&ReviewSummary>) -> f64 {
    let total = reviews.map_or(0, ReviewSummary::total);
    (f64::from(total).max(1.0).log10() / POPULARITY_LOG10_CEILING).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reviews(positive: u32, negative: u32) -> ReviewSummary {
        ReviewSummary {
            positive,
            negative,
            label: None,
        }
    }

    #[test]
    fn small_samples_rank_below_large_ones() {
        let small = wilson_lower_bound(38, 40);
        let large = wilson_lower_bound(73_600, 80_000);
        assert!((small - 0.835).abs() < 0.005, "{small}");
        assert!((large - 0.918).abs() < 0.005, "{large}");
        assert!(small < large);
    }

    #[test]
    fn bounds_are_safe_on_degenerate_input() {
        assert_eq!(wilson_lower_bound(0, 0), 0.0);
        assert_eq!(wilson_lower_bound(0, 10), 0.0);
        assert!(wilson_lower_bound(10, 10) < 1.0);
        // More positives than reviews cannot push the bound past 1.
        assert!(wilson_lower_bound(50, 10) <= 1.0);
        assert!(wilson_lower_bound(u32::MAX, u32::MAX) <= 1.0);
    }

    #[test]
    fn quality_is_neutral_without_reviews() {
        assert_eq!(quality(None), UNKNOWN_QUALITY);
        assert_eq!(quality(Some(&reviews(0, 0))), UNKNOWN_QUALITY);
        assert_eq!(quality(Some(&reviews(0, 500))), 0.0);
        assert_eq!(quality(Some(&reviews(99_000, 1_000))), 1.0);
        let good = quality(Some(&reviews(8_500, 1_500)));
        assert!(good > 0.75 && good < 0.85, "{good}");
    }

    #[test]
    fn popularity_is_logarithmic() {
        assert_eq!(popularity(None), 0.0);
        assert!((popularity(Some(&reviews(100, 0))) - 0.4).abs() < 1e-9);
        assert_eq!(popularity(Some(&reviews(500_000, 0))), 1.0);
    }
}
