//! Benchmark harness for Chronos.
//!
//! This crate is the measurement plumbing: what is measured, how samples
//! are summarised, what a report looks like and which facts about the
//! machine go with it. The engine is driven through the seam in
//! [`chronos_tests::engine`], so everything here can be exercised with a
//! scripted engine.
//!
//! What a run measures (see [`runner`]):
//!
//! - wall time of recording and the resulting steps per second;
//! - latency of seeking to a fixed, seeded set of steps;
//! - latency of reverse-continue to a sparse and to a dense breakpoint;
//! - how many checkpoint processes are retained, their summed resident
//!   memory, and the debugger's own peak resident memory;
//! - whether any process is left behind after the session is closed.
//!
//! What a report is (see [`report`]): one CSV row per raw sample plus a
//! JSON summary with the exact command line, the fixed budgets, the run
//! mode (`clean` or `stress`) and a description of the host.
//!
//! The harness produces numbers; it does not judge them. Nothing in this
//! crate or its output is a performance claim.

#![warn(missing_docs)]

pub mod fixture;
pub mod meta;
pub mod plan;
pub mod procfs;
pub mod report;
pub mod runner;
pub mod stats;

/// Version of the Rust compiler this crate was built with.
pub const RUSTC_VERSION: &str = env!("CHRONOS_RUSTC_VERSION");
