//! The pieces of the `chronos` command-line program.
//!
//! The binary (`src/main.rs`) parses arguments and calls into these modules.
//! They are a library so that integration tests can drive the same code the
//! program runs: [`ui::RecorderBackend`] is the live backend of `chronos ui`,
//! and [`session::Session`] is what both it and the `chronos replay` REPL are
//! built on.

pub mod diag;
pub mod format;
pub mod repl;
pub mod replay;
pub mod session;
pub mod trace;
pub mod ui;
