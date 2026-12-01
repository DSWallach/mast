//! The cheapest candidate whose score is within a margin of the best one.
//! Pure: it knows nothing of the ledger or the router, and compares bounds only
//! in the unit it is given.

use super::{ModelKey, ModelTier};
use std::cmp::Ordering;

/// Fewest observations a candidate needs before it can be chosen.
pub(crate) const MIN_N: u32 = 5;
/// Default margin, in percentage points of a 0-100 success bound.
pub(crate) const MARGIN_PP: f64 = 5.0;
/// Two-sided 95% normal quantile.
const Z: f64 = 1.96;

/// A candidate's score interval. For Worker and Verifier these are Wilson
/// bounds in percent; a caller scoring another unit passes a margin in that unit.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Scored {
    pub key: ModelKey,
    pub lower_bound: f64,
    pub upper_bound: f64,
    pub n: u32,
}

/// Estimated cost of one task in millionths of USD.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Cost(pub i64);

/// What ranks a candidate that has no price: its tier, then tokens per task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TierTokens {
    pub tier: ModelTier,
    pub tokens: u64,
}

/// Wilson score interval for `successes` of `n`, as percentages. No observations
/// give `(0, 0)`, which is never eligible.
pub(crate) fn wilson_bounds(successes: f64, n: f64) -> (f64, f64) {
    if n <= 0.0 {
        return (0.0, 0.0);
    }
    let p = (successes / n).clamp(0.0, 1.0);
    let z2 = Z * Z;
    let denominator = 1.0 + z2 / n;
    let centre = p + z2 / (2.0 * n);
    let spread = Z * (p * (1.0 - p) / n + z2 / (4.0 * n * n)).sqrt();
    let lower = ((centre - spread) / denominator * 100.0).clamp(0.0, 100.0);
    let upper = ((centre + spread) / denominator * 100.0).clamp(0.0, 100.0);
    (lower, upper)
}

/// Among candidates with at least [`MIN_N`] observations, those whose lower bound
/// is within `margin` of the best lower bound are eligible; the cheapest wins.
/// A candidate without a price ranks after every priced one, then by lower tier
/// and fewer tokens. Remaining ties go to the lower [`ModelKey`], so input order
/// never matters.
pub(crate) fn cheapest_within_margin<'a>(
    candidates: &'a [Scored],
    margin: f64,
    price: &dyn Fn(&ModelKey) -> Option<Cost>,
    fallback: &dyn Fn(&ModelKey) -> TierTokens,
) -> Option<&'a Scored> {
    let enough = || candidates.iter().filter(|c| c.n >= MIN_N);
    let best = enough().map(|c| c.lower_bound).fold(f64::NAN, f64::max);
    if best.is_nan() {
        return None;
    }
    enough()
        .filter(|c| c.lower_bound >= best - margin - 1e-9)
        .min_by(|a, b| rank(a, b, price, fallback))
}

fn rank(
    a: &Scored,
    b: &Scored,
    price: &dyn Fn(&ModelKey) -> Option<Cost>,
    fallback: &dyn Fn(&ModelKey) -> TierTokens,
) -> Ordering {
    let by_price = match (price(&a.key), price(&b.key)) {
        (Some(x), Some(y)) => x.cmp(&y),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => {
            let (x, y) = (fallback(&a.key), fallback(&b.key));
            x.tier.cmp(&y.tier).then(x.tokens.cmp(&y.tokens))
        }
    };
    by_price.then_with(|| a.key.cmp(&b.key))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scored(model: &str, lower: f64, n: u32) -> Scored {
        Scored {
            key: ModelKey::new("claude", model),
            lower_bound: lower,
            upper_bound: lower + 10.0,
            n,
        }
    }

    fn prices(table: &'static [(&'static str, i64)]) -> impl Fn(&ModelKey) -> Option<Cost> {
        move |key| {
            table
                .iter()
                .find(|(model, _)| *model == key.model)
                .map(|(_, cost)| Cost(*cost))
        }
    }

    fn flat(_: &ModelKey) -> TierTokens {
        TierTokens {
            tier: ModelTier::Medium,
            tokens: 0,
        }
    }

    fn pick<'a>(
        candidates: &'a [Scored],
        price: &dyn Fn(&ModelKey) -> Option<Cost>,
    ) -> Option<&'a str> {
        cheapest_within_margin(candidates, MARGIN_PP, price, &flat).map(|c| c.key.model.as_str())
    }

    #[test]
    fn ignores_candidates_below_min_n() {
        let price = prices(&[("cheap", 1), ("dear", 9)]);
        assert_eq!(pick(&[], &price), None);
        assert_eq!(pick(&[scored("cheap", 90.0, MIN_N - 1)], &price), None);
        let candidates = [scored("cheap", 99.0, MIN_N - 1), scored("dear", 60.0, MIN_N)];
        assert_eq!(pick(&candidates, &price), Some("dear"));
    }

    #[test]
    fn margin_boundary_and_tie_break() {
        let price = prices(&[("best", 9), ("edge", 5), ("out", 1), ("twin_a", 3), ("twin_b", 3)]);
        let at_edge = [scored("best", 80.0, 20), scored("edge", 75.0, 20)];
        assert_eq!(pick(&at_edge, &price), Some("edge"));
        let outside = [scored("best", 80.0, 20), scored("out", 74.99, 20)];
        assert_eq!(pick(&outside, &price), Some("best"));
        let mut twins = vec![scored("twin_b", 80.0, 20), scored("twin_a", 80.0, 20)];
        assert_eq!(pick(&twins, &price), Some("twin_a"));
        twins.reverse();
        assert_eq!(pick(&twins, &price), Some("twin_a"));
    }

    #[test]
    fn unpriced_candidates_fall_back_by_tier_then_tokens() {
        let price = prices(&[("priced", 100)]);
        let fallback = |key: &ModelKey| match key.model.as_str() {
            "small" => TierTokens { tier: ModelTier::Small, tokens: 900 },
            "medium_lean" => TierTokens { tier: ModelTier::Medium, tokens: 100 },
            _ => TierTokens { tier: ModelTier::Medium, tokens: 500 },
        };
        let candidates = [
            scored("medium_lean", 80.0, 20),
            scored("small", 80.0, 20),
            scored("medium_heavy", 80.0, 20),
            scored("priced", 80.0, 20),
        ];
        let chosen = |list: &[Scored]| {
            cheapest_within_margin(list, MARGIN_PP, &price, &fallback).map(|c| c.key.model.clone())
        };
        assert_eq!(chosen(&candidates).as_deref(), Some("priced"));
        assert_eq!(chosen(&candidates[..3]).as_deref(), Some("small"));
        assert_eq!(chosen(&[candidates[0].clone(), candidates[2].clone()]).as_deref(), Some("medium_lean"));
    }

    #[test]
    fn wilson_bounds_known_values() {
        assert_eq!(wilson_bounds(0.0, 0.0), (0.0, 0.0));
        let (lower, upper) = wilson_bounds(10.0, 10.0);
        assert!((lower - 72.2).abs() < 0.1 && (upper - 100.0).abs() < 1e-9);
        let (lower, upper) = wilson_bounds(10.0, 20.0);
        assert!((lower - 29.9).abs() < 0.1 && (upper - 70.1).abs() < 0.1);
        for (s, n) in [(0.0, 7.0), (3.0, 7.0), (7.0, 7.0), (1.0, 100.0)] {
            let (lower, upper) = wilson_bounds(s, n);
            assert!(lower <= upper);
        }
    }
}
