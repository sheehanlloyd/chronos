# chronos web UI

`ui/dist/` **is the source** of the frontend: hand-written vanilla HTML, CSS
and JavaScript with zero dependencies, zero npm, and zero build step. There is
nothing to regenerate — edit the files in `ui/dist/` directly and rebuild the
Rust crate.

- `dist/index.html` — page structure: toolbar, source panel, stack /
  variables / registers sidebar, execution-timeline scrubber.
- `dist/style.css` — dark systems-tool theme; palette documented at the top.
- `dist/app.js` — API client (`docs/UI_API.md`), rendering, WebSocket state
  push handling, and the timeline scrubber (drag left = reverse seek).
- `tests/` — optional headless-browser check against the mock backend; see
  `tests/README.md`.

The files are embedded into `chronos-server` with rust-embed
(`#[folder = "../../ui/dist"]`), so a release build yields one self-contained
binary and a fresh clone needs no extra tooling. In debug builds rust-embed
reads the files from disk on every request, which makes frontend iteration
instant:

```bash
cargo run -p chronos-server --example mock_ui     # open the printed URL, edit ui/dist/*, reload
```

The printed URL ends in `?token=...`. The page reads the session token from
there and sends it with every API call; without it the page shows a notice
and loads nothing. The token is never stored in a cookie.

How the page stays in step with the engine:

- Every state from the server has a sequence number. The page applies a state
  only if it is newer than the one on screen, and uses stack / variable /
  register data only if it was read from that same state.
- While the timeline is dragged the thumb follows the pointer; once the drag
  settles it shows the step the engine acknowledged.
- Controls come from `/api/capabilities`: a verb the backend does not offer
  has no button and no shortcut. The mock backend is always labelled
  "MOCK DATA".

The server binds 127.0.0.1 only; the page references only same-origin assets
(`style.css`, `app.js`) and opens a WebSocket back to `location.host`.
