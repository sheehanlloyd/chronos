//! Recording options, budgets, cancellation, statistics and the test-only fault
//! plan.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// A shareable cancellation flag for long engine operations.
///
/// Clone it, hand the clone to another thread, and call [`CancelToken::cancel`]
/// there. Recording and every replay loop check the flag before each instruction
/// and stop with [`crate::RecordError::Cancelled`]. The operation that reports the
/// cancellation also clears the flag, so the next operation runs normally.
#[derive(Clone, Debug, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    /// A fresh, un-cancelled token.
    pub fn new() -> CancelToken {
        CancelToken::default()
    }

    /// Ask the operation using this token to stop.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    /// Whether a cancellation is pending.
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    /// Withdraw a cancellation that no operation has reported yet. A request
    /// sent while nothing was running would otherwise stop the next operation.
    pub fn reset(&self) {
        self.0.store(false, Ordering::SeqCst);
    }

    /// Clear a pending cancellation, returning whether one was pending.
    pub(crate) fn take(&self) -> bool {
        self.0.swap(false, Ordering::SeqCst)
    }
}

/// Limits and tuning for one recording.
#[derive(Clone, Debug)]
pub struct RecordOptions {
    /// Take a checkpoint every this many instructions (and always at step 0).
    /// Must be at least 1.
    pub checkpoint_interval: u64,
    /// Keep at most this many checkpoints (each is a stopped process). Must be at
    /// least 1. Once the cap is reached no further checkpoints are taken: a seek
    /// past the last checkpoint replays from it, so its cost grows with the
    /// distance from that checkpoint.
    pub max_checkpoints: usize,
    /// Give up with [`crate::RecordError::StepBudgetExceeded`] if the target runs
    /// more than this many instructions before the stop location or exit.
    pub max_steps: u64,
    /// Optional wall-clock limit for the recording itself.
    pub deadline: Option<Duration>,
    /// Memory budget, in bytes, for keeping the complete first-run
    /// [`crate::Observation`] of every step. Steps recorded after the budget is
    /// used up keep only a digest (plus PC, SP and frame pointer).
    pub observation_budget_bytes: usize,
    /// Cancels the recording, and later the session's seeks and verification.
    pub cancel: CancelToken,
    /// Test-only faults to apply while recording.
    #[doc(hidden)]
    pub faults: Vec<FaultPlan>,
}

impl Default for RecordOptions {
    fn default() -> Self {
        RecordOptions {
            checkpoint_interval: 64,
            max_checkpoints: 1024,
            max_steps: 5_000_000,
            deadline: None,
            observation_budget_bytes: 64 << 20,
            cancel: CancelToken::new(),
            faults: Vec::new(),
        }
    }
}

/// How first-run observations are kept for this recording.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObservationMode {
    /// Every live step has its complete observation.
    Full,
    /// Only steps below `full_steps` have a complete observation; later steps have
    /// a digest only.
    Prefix {
        /// Number of leading steps with a complete observation.
        full_steps: u64,
    },
}

/// Facts about a finished recording.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordStats {
    /// The final recorded step.
    pub total_steps: u64,
    /// Checkpoints currently held.
    pub checkpoints: usize,
    /// Whether a checkpoint was due but skipped because the cap was reached.
    pub checkpoint_cap_reached: bool,
    /// Generic-timer reads recorded for re-injection.
    pub timer_reads: usize,
    /// Recorded steps that were system-call instructions.
    pub syscall_steps: usize,
    /// How first-run observations are kept.
    pub observation_mode: ObservationMode,
    /// Bytes held by the per-step trace and observations.
    pub trace_bytes: usize,
}

/// A deliberate failure for tests. Not part of the supported API.
///
/// Replay steps are numbered like recorded steps: replay step `K` is the
/// execution of the instruction that takes the target from point `K - 1` to
/// point `K`.
#[doc(hidden)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FaultPlan {
    /// Kill the replay process just before it would execute replay step `step`,
    /// so that step ends in termination instead of a completed instruction.
    KillReplayAt {
        /// The replay step.
        step: u64,
    },
    /// Make replay step `step` report a signal stop instead of a completed step.
    InterruptReplayAt {
        /// The replay step.
        step: u64,
    },
    /// After replay step `step` completes, XOR `xor` into general register `reg`
    /// (0..=30) of the replay process itself. Unlike
    /// [`FaultPlan::PerturbRegister`] this changes the real replayed state, so
    /// the damage carries forward into every later step of that replay.
    CorruptReplayAt {
        /// The replay step.
        step: u64,
        /// General register index, 0..=30.
        reg: usize,
        /// Bits to flip.
        xor: u64,
    },
    /// When a replay process reaches point `step` (by completing replay step
    /// `step`, or by being cloned from a checkpoint taken at `step`), XOR `xor`
    /// into the byte at `addr` in that process. This is real damage to the
    /// replayed memory. Memory is not part of the observed state, so a seek to
    /// `step` still succeeds and the position is published with the wrong
    /// byte; the damage is only noticed by the engine if it later reaches a
    /// register.
    CorruptMemoryAt {
        /// The execution point.
        step: u64,
        /// Address of the byte in the target.
        addr: u64,
        /// Bits to flip.
        xor: u8,
    },
    /// Make every state read at point `step` fail.
    FailReadAt {
        /// The execution point.
        step: u64,
    },
    /// XOR `xor` into general register `reg` (0..=30) of the state observed at
    /// point `step`. With `attempts: Some(m)` only the first `m` acquisitions at
    /// that point are perturbed (an intermittent mismatch); with `None` every one
    /// is (a persistently wrong state). One acquisition is one state read by a
    /// seek, `observe` or one verification attempt.
    PerturbRegister {
        /// The execution point.
        step: u64,
        /// General register index, 0..=30.
        reg: usize,
        /// Bits to flip.
        xor: u64,
        /// How many acquisitions to perturb; `None` for all.
        attempts: Option<u32>,
    },
    /// Fail the checkpoint at `step`: while recording, taking it fails; afterwards,
    /// cloning a replay process from it fails.
    FailCheckpointAt {
        /// The checkpoint's step.
        step: u64,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reset_withdraws_a_pending_cancellation() {
        let token = CancelToken::new();
        let other = token.clone();
        other.cancel();
        assert!(token.is_cancelled());
        token.reset();
        assert!(!other.is_cancelled());
        assert!(!token.take());
        token.reset(); // nothing pending: no effect
        assert!(!token.is_cancelled());
    }
}
