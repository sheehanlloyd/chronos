//! Execution points.
//!
//! An execution point is the number of instructions single-stepped since the start
//! of the recording (from `main`). This is equivalent to the `(checkpoint_id,
//! steps_since_checkpoint)` pair in the specification — a global step ordinal is
//! just that pair flattened — and it is totally ordered, which is all the reverse
//! operations need. A production system would use `perf_event_open` hardware
//! instruction counters to avoid single-stepping; that tradeoff is discussed in
//! `docs/REPLAY.md`.

use std::cmp::Ordering;

/// A totally-ordered position in the recorded execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ExecutionPoint(pub u64);

impl ExecutionPoint {
    /// The step ordinal.
    pub fn step(self) -> u64 {
        self.0
    }

    /// The point one instruction earlier, saturating at the start.
    pub fn prev(self) -> ExecutionPoint {
        ExecutionPoint(self.0.saturating_sub(1))
    }
}

impl PartialOrd for ExecutionPoint {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ExecutionPoint {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.cmp(&other.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn total_ordering_and_prev() {
        assert!(ExecutionPoint(1) < ExecutionPoint(2));
        assert_eq!(ExecutionPoint(5).prev(), ExecutionPoint(4));
        assert_eq!(ExecutionPoint(0).prev(), ExecutionPoint(0));
        let mut v = [ExecutionPoint(3), ExecutionPoint(1), ExecutionPoint(2)];
        v.sort();
        assert_eq!(v, [ExecutionPoint(1), ExecutionPoint(2), ExecutionPoint(3)]);
    }
}
