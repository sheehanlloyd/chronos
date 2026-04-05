//! Structured tracing setup (SPEC §4). Chronos's dominant failure mode is silent
//! wrongness in ptrace work, so tracing is initialised before any debugger action.
//!
//! Verbosity is controlled by `CHRONOS_LOG` (an `env_logger`/`tracing`-style
//! filter, e.g. `CHRONOS_LOG=chronos::ptrace=debug`) or the `--trace` flag, which
//! raises the default to `debug`. All output goes to stderr so it never pollutes
//! the traced program's stdout.

use tracing_subscriber::{fmt, prelude::*, EnvFilter};

/// Initialise the global tracing subscriber. `trace` reflects the `--trace` flag.
/// Idempotent: a second call is a no-op (so tests can call it freely).
pub fn init(trace: bool) {
    let default = if trace { "debug" } else { "warn,chronos=info" };
    let filter = EnvFilter::try_from_env("CHRONOS_LOG").unwrap_or_else(|_| EnvFilter::new(default));
    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(
            fmt::layer()
                .with_writer(std::io::stderr)
                .with_target(true)
                .with_ansi(false),
        )
        .try_init();
}
