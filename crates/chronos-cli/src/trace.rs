//! Structured tracing setup. Chronos's dominant failure mode is silent
//! wrongness in ptrace work, so tracing is initialised before any debugger action.
//!
//! By default only warnings and errors are printed, so a session's output is
//! what the commands print. `-v` adds the informational events (target
//! launched, recording complete, verification finished) and `--trace` raises
//! everything to `debug`. `CHRONOS_LOG`, when set, replaces the default with an
//! `env_logger`/`tracing`-style filter, e.g. `CHRONOS_LOG=chronos=info` or
//! `CHRONOS_LOG=chronos::wait=debug`. All output goes to stderr so it never
//! pollutes the traced program's stdout.

use tracing_subscriber::{fmt, prelude::*, EnvFilter};

/// How much the binary logs when `CHRONOS_LOG` is not set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verbosity {
    /// Warnings and errors.
    Quiet,
    /// Also Chronos's informational events (`-v`).
    Info,
    /// Everything at debug level (`--trace`).
    Debug,
}

impl Verbosity {
    /// The level the `-v` and `--trace` flags ask for; `--trace` wins.
    pub fn from_flags(verbose: bool, trace: bool) -> Verbosity {
        match (trace, verbose) {
            (true, _) => Verbosity::Debug,
            (false, true) => Verbosity::Info,
            (false, false) => Verbosity::Quiet,
        }
    }

    /// The filter directives for this level.
    pub fn directives(self) -> &'static str {
        match self {
            Verbosity::Quiet => "warn",
            Verbosity::Info => "warn,chronos=info",
            Verbosity::Debug => "debug",
        }
    }
}

/// Initialise the global tracing subscriber.
/// Idempotent: a second call is a no-op (so tests can call it freely).
pub fn init(verbosity: Verbosity) {
    let filter = EnvFilter::try_from_env("CHRONOS_LOG")
        .unwrap_or_else(|_| EnvFilter::new(verbosity.directives()));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_is_quiet_and_the_flags_raise_it() {
        assert_eq!(Verbosity::from_flags(false, false), Verbosity::Quiet);
        assert_eq!(Verbosity::from_flags(true, false), Verbosity::Info);
        assert_eq!(Verbosity::from_flags(false, true), Verbosity::Debug);
        assert_eq!(Verbosity::from_flags(true, true), Verbosity::Debug);
        assert_eq!(Verbosity::Quiet.directives(), "warn");
        assert!(Verbosity::Info.directives().contains("chronos=info"));
    }
}
