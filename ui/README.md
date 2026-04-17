# chronos web UI

`ui/dist/` **is the source** of the frontend: hand-written vanilla HTML, CSS
and JavaScript with zero dependencies, zero npm, and zero build step. There is
nothing to regenerate — edit the files in `ui/dist/` directly and rebuild the
Rust crate.

- `dist/index.html` — page structure: toolbar, source panel, stack /
  variables / registers sidebar, execution-timeline scrubber.
- `dist/style.css` — dark systems-tool theme; palette documented at the top.
- `dist/app.js` — API client (`docs/UI_API.md`), rendering, WebSocket state
  push handling, and the optimistic timeline scrubber (drag left = reverse
  seek).

The files are embedded into `chronos-server` with rust-embed
(`#[folder = "../../ui/dist"]`), so a release build yields one self-contained
binary and a fresh clone needs no extra tooling. In debug builds rust-embed
reads the files from disk on every request, which makes frontend iteration
instant:

```bash
cargo run -p chronos-server --example mock_ui     # then edit ui/dist/* and reload
```

The server binds 127.0.0.1 only; the page references only same-origin assets
(`style.css`, `app.js`) and opens a WebSocket back to `location.host`.
