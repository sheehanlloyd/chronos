//! The fixed budgets of a run and the seeded choice of seek targets.

use serde::Serialize;

/// Whether anything else was deliberately running during the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Only the measured recorder runs.
    Clean,
    /// Other recorders run at the same time as load.
    Stress,
}

impl Mode {
    /// Lower-case name.
    pub fn name(self) -> &'static str {
        match self {
            Mode::Clean => "clean",
            Mode::Stress => "stress",
        }
    }
}

/// Everything that is fixed before a run starts. Stored verbatim in the
/// report so a run can be repeated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Budgets {
    /// Seed for the choice of seek targets.
    pub seed: u64,
    /// How many times the whole measurement is repeated (each repetition
    /// records the fixture afresh).
    pub iterations: u32,
    /// Seek targets per iteration.
    pub seek_samples: u32,
    /// Upper bound on reverse-continue samples per breakpoint kind and
    /// iteration.
    pub reverse_samples: u32,
    /// Steps between checkpoints, when overriding the engine default.
    pub checkpoint_interval: Option<u64>,
    /// Clean or stress.
    pub mode: Mode,
    /// Number of recorders running at once: 1 in clean mode, the
    /// measured one plus the load in stress mode.
    pub concurrency: u32,
}

impl Budgets {
    /// Check the budgets for contradictions.
    pub fn validate(&self) -> Result<(), String> {
        if self.iterations == 0 {
            return Err("iterations must be at least 1".into());
        }
        match self.mode {
            Mode::Clean if self.concurrency != 1 => {
                Err("clean mode runs exactly one recorder; use --mode stress for more".into())
            }
            Mode::Stress if self.concurrency < 2 => {
                Err("stress mode needs --concurrency of at least 2".into())
            }
            _ => Ok(()),
        }
    }
}

/// SplitMix64, the same generator the fuzzer uses, kept local so target
/// selection cannot change underneath stored reports.
#[derive(Debug, Clone)]
struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

/// The steps to seek to: `count` pseudo-random steps in `0..=total_steps`,
/// fully determined by `seed`, `total_steps` and `count`.
pub fn seek_targets(seed: u64, total_steps: u64, count: u32) -> Vec<u64> {
    let mut rng = SplitMix64(seed);
    (0..count)
        .map(|_| match total_steps.checked_add(1) {
            Some(span) => rng.next_u64() % span,
            None => rng.next_u64(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn budgets(mode: Mode, concurrency: u32) -> Budgets {
        Budgets {
            seed: 1,
            iterations: 3,
            seek_samples: 10,
            reverse_samples: 5,
            checkpoint_interval: None,
            mode,
            concurrency,
        }
    }

    #[test]
    fn targets_are_reproducible_and_in_range() {
        let a = seek_targets(7, 1000, 64);
        assert_eq!(a, seek_targets(7, 1000, 64));
        assert_ne!(a, seek_targets(8, 1000, 64));
        assert_eq!(a.len(), 64);
        assert!(a.iter().all(|t| *t <= 1000));
        // A longer list starts with the shorter one.
        assert_eq!(seek_targets(7, 1000, 8), a[..8]);
        // Pinned, so stored reports stay comparable.
        assert_eq!(seek_targets(1, 1000, 3), PINNED_SEED_1);
    }

    const PINNED_SEED_1: [u64; 3] = [240, 448, 638];

    #[test]
    #[ignore = "prints the values for PINNED_SEED_1"]
    fn print_pinned() {
        println!("{:?}", seek_targets(1, 1000, 3));
    }

    #[test]
    fn degenerate_recordings_still_get_valid_targets() {
        assert_eq!(seek_targets(3, 0, 4), [0, 0, 0, 0]);
        assert!(seek_targets(3, 1, 50).iter().all(|t| *t <= 1));
        assert_eq!(seek_targets(3, u64::MAX, 2).len(), 2);
        assert!(seek_targets(3, 10, 0).is_empty());
    }

    #[test]
    fn mode_and_concurrency_must_agree() {
        assert!(budgets(Mode::Clean, 1).validate().is_ok());
        assert!(budgets(Mode::Clean, 2).validate().is_err());
        assert!(budgets(Mode::Stress, 1).validate().is_err());
        assert!(budgets(Mode::Stress, 4).validate().is_ok());
        let mut b = budgets(Mode::Clean, 1);
        b.iterations = 0;
        assert!(b.validate().is_err());
    }
}
