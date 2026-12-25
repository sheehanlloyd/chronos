//! Order statistics over raw samples.
//!
//! Percentiles use the nearest-rank definition: the p-th percentile of n
//! samples is the value at rank `ceil(p / 100 * n)` in sorted order
//! (rank 1 is the smallest). It always returns a value that was actually
//! measured and never interpolates between two samples.

use serde::Serialize;

/// The nearest-rank percentile of `samples` (`0 < p <= 100`).
///
/// Returns `None` for an empty slice or a `p` outside that range. The
/// input does not need to be sorted.
pub fn percentile(samples: &[u64], p: f64) -> Option<u64> {
    if samples.is_empty() || !(p > 0.0 && p <= 100.0) {
        return None;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    Some(sorted[nearest_rank(sorted.len(), p) - 1])
}

/// The 1-based nearest rank for percentile `p` among `n` samples.
fn nearest_rank(n: usize, p: f64) -> usize {
    let rank = (p / 100.0 * n as f64).ceil() as usize;
    rank.clamp(1, n)
}

/// Summary of one metric's samples.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Distribution {
    /// Number of samples.
    pub count: usize,
    /// Smallest sample.
    pub min: u64,
    /// Median (nearest rank).
    pub p50: u64,
    /// 95th percentile (nearest rank).
    pub p95: u64,
    /// Largest sample.
    pub max: u64,
    /// Arithmetic mean.
    pub mean: f64,
}

/// Summarise `samples`; `None` when there are none.
pub fn summarize(samples: &[u64]) -> Option<Distribution> {
    if samples.is_empty() {
        return None;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let n = sorted.len();
    let sum: u128 = sorted.iter().map(|v| u128::from(*v)).sum();
    Some(Distribution {
        count: n,
        min: sorted[0],
        p50: sorted[nearest_rank(n, 50.0) - 1],
        p95: sorted[nearest_rank(n, 95.0) - 1],
        max: sorted[n - 1],
        mean: sum as f64 / n as f64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_input_has_no_statistics() {
        assert_eq!(percentile(&[], 50.0), None);
        assert_eq!(summarize(&[]), None);
    }

    #[test]
    fn out_of_range_percentiles_are_rejected() {
        assert_eq!(percentile(&[1, 2, 3], 0.0), None);
        assert_eq!(percentile(&[1, 2, 3], -5.0), None);
        assert_eq!(percentile(&[1, 2, 3], 100.1), None);
        assert_eq!(percentile(&[1, 2, 3], f64::NAN), None);
    }

    #[test]
    fn a_single_sample_is_every_percentile() {
        for p in [1.0, 50.0, 95.0, 100.0] {
            assert_eq!(percentile(&[42], p), Some(42));
        }
    }

    #[test]
    fn nearest_rank_on_one_to_one_hundred() {
        let samples: Vec<u64> = (1..=100).rev().collect();
        assert_eq!(percentile(&samples, 50.0), Some(50));
        assert_eq!(percentile(&samples, 95.0), Some(95));
        assert_eq!(percentile(&samples, 100.0), Some(100));
        assert_eq!(percentile(&samples, 1.0), Some(1));
        assert_eq!(percentile(&samples, 0.5), Some(1));
    }

    #[test]
    fn nearest_rank_on_small_sets_matches_the_textbook_example() {
        // Ranks: ceil(0.5 * 5) = 3, ceil(0.95 * 5) = 5, ceil(0.25 * 5) = 2.
        let samples = [15, 20, 35, 40, 50];
        assert_eq!(percentile(&samples, 50.0), Some(35));
        assert_eq!(percentile(&samples, 95.0), Some(50));
        assert_eq!(percentile(&samples, 25.0), Some(20));
        // Even count: the median is the lower of the two middle values.
        assert_eq!(percentile(&[1, 2, 3, 4], 50.0), Some(2));
    }

    #[test]
    fn percentiles_are_always_measured_values_and_ordered() {
        let samples = [7, 3, 9, 1, 1, 8, 2, 100, 4];
        let d = summarize(&samples).unwrap();
        assert!(samples.contains(&d.p50) && samples.contains(&d.p95));
        assert!(d.min <= d.p50 && d.p50 <= d.p95 && d.p95 <= d.max);
        assert_eq!((d.count, d.min, d.max), (9, 1, 100));
        assert_eq!(d.p50, 4);
        assert_eq!(d.p95, 100);
        assert!((d.mean - 15.0).abs() < 1e-9);
    }

    #[test]
    fn mean_does_not_overflow_on_large_samples() {
        let d = summarize(&[u64::MAX, u64::MAX]).unwrap();
        assert!((d.mean - u64::MAX as f64).abs() < 1e4);
    }
}
