//! Record and replay: checkpoints, execution points, generic-timer recording, and
//! reverse execution.
//!
//! # Responsibilities
//! - Model a totally-ordered [`ExecutionPoint`] over a recorded run ([`point`]).
//! - Record a target single-stepped from `main`, checkpointing periodically and
//!   capturing generic-timer reads, and reconstruct any earlier point by replay
//!   ([`Recorder`]).
//! - Decode generic-timer `MRS` reads for recording/injection ([`mrs`]).
//!
//! # Invariants
//! - Checkpoints are real forked processes and are reaped when the [`Recorder`] is
//!   dropped; none are leaked.
//! - Replay re-injects recorded timer values at the same execution point, so a
//!   replayed run observes the same nondeterministic values as the original.

#![warn(missing_docs)]

pub mod error;
pub mod mrs;
pub mod point;
pub mod recorder;

pub use error::{RecordError, Result};
pub use mrs::{scan, TimerRead};
pub use point::ExecutionPoint;
pub use recorder::Recorder;
