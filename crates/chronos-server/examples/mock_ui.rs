//! Run the chronos web UI against the mock backend:
//!
//! ```bash
//! cargo run -p chronos-server --example mock_ui [-- --port 8080]
//! ```
//!
//! Serves a simulated recorded run of `examples/loop_counter.c` so the UI can
//! be worked on without a real debug session. The page shows a "MOCK DATA"
//! badge. Open the URL that is printed: it carries the session token.
//!
//! Extra switches for exercising the UI:
//!
//! - `--fail <message>`: serve a session that failed to start.
//! - `--disable <verb>` (repeatable): do not offer that verb, e.g.
//!   `--disable finish`.

use chronos_server::mock::MockBackend;
use chronos_server::Verb;

fn main() -> anyhow::Result<()> {
    // Minimal arg handling, to avoid pulling clap into an example.
    // chronos-cli owns the real flag parsing.
    let mut port = None;
    let mut failure = None;
    let mut disabled = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = |flag: &str| {
            args.next()
                .ok_or_else(|| anyhow::anyhow!("{flag} requires a value"))
        };
        match arg.as_str() {
            "--port" => port = Some(value("--port")?.parse::<u16>()?),
            "--fail" => failure = Some(value("--fail")?),
            "--disable" => {
                let name = value("--disable")?;
                let verb = Verb::parse(&name)
                    .ok_or_else(|| anyhow::anyhow!("unknown verb {name:?}"))?;
                disabled.push(verb);
            }
            other => anyhow::bail!(
                "unknown argument {other:?} (supported: --port <n>, --fail <message>, --disable <verb>)"
            ),
        }
    }
    let backend = match failure {
        Some(message) => MockBackend::failed(message),
        None => MockBackend::new(),
    }
    .without_verbs(&disabled);
    chronos_server::serve(backend, port)
}
