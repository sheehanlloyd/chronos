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
//! - A step is a completed instruction or an error; the step counter never
//!   advances past a signal, a process-creation event or any other stop.
//! - A position is published only after replay reached it and its registers were
//!   checked against the first run; a failed move leaves the previous position.
//! - Every process the engine creates (checkpoints, replay candidates, the live
//!   target) is a direct child of the debugger and is killed and reaped when its
//!   handle is dropped; none are leaked or left as zombies.
//! - Replay re-injects recorded timer values at the same execution point.
//!
//! `docs/ENGINE_CONTRACT.md` is the precise statement of what the engine promises.

#![warn(missing_docs)]

pub mod error;
pub mod mrs;
pub mod observe;
pub mod options;
pub mod point;
pub mod recorder;

pub use chronos_core::BreakpointId;
pub use error::{RecordError, Result, UnsupportedEvent};
pub use mrs::{scan, TimerRead};
pub use observe::{
    BoundaryClass, FidelityReport, Mismatch, Observation, VerifyMode, VerifyOptions,
};
pub use options::{CancelToken, FaultPlan, ObservationMode, RecordOptions, RecordStats};
pub use point::ExecutionPoint;
pub use recorder::{
    BreakpointInfo, ContinueOutcome, Position, Recorder, RecordingEnd, SessionProcesses,
    StepOutcome,
};
