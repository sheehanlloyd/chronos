//! Run the chronos web UI against the mock backend:
//!
//! ```bash
//! cargo run -p chronos-server --example mock_ui [-- --port 8080]
//! ```
//!
//! Serves a simulated recorded run of `examples/loop_counter.c` so the M7 UI
//! can be demoed without a real debug session (before M5/M6 land).

use chronos_server::mock::MockBackend;

fn main() -> anyhow::Result<()> {
    // Minimal arg handling: `--port <n>` only, to avoid pulling clap into an
    // example. chronos-cli owns the real flag parsing.
    let mut port = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--port" => {
                let value = args
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("--port requires a value"))?;
                port = Some(value.parse::<u16>()?);
            }
            other => anyhow::bail!("unknown argument {other:?} (only --port <n> is supported)"),
        }
    }
    chronos_server::serve(MockBackend::new(), port)
}
