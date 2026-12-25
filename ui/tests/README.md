# Browser check for the web UI

`ui_check.js` drives the real page in headless Chromium against the mock
backend. It is optional and not part of `cargo test`; run it after changing
`ui/dist/` or the server's HTTP behaviour.

It needs Node.js with the `playwright` package and a Chromium it can launch.

```bash
cargo build -p chronos-server --example mock_ui
node ui/tests/ui_check.js                          # prints ok/FAIL per check
node ui/tests/ui_check.js --screenshots /some/dir  # also saves screenshots
```

Set `CHRONOS_MOCK_UI=/path/to/mock_ui` to use a binary from somewhere else.
The script starts its own servers on free ports and stops them when done. It
exits 0 when every check passes.

What it checks:

- the page loads from the tokenized URL, shows the "MOCK DATA" badge, sets no
  cookie, and logs no console errors;
- a continue with no breakpoint reads "end of recording" (not a breakpoint),
  a reverse continue reads "start of history", a real hit reads
  "breakpoint N hit";
- gutter clicks add and remove a breakpoint;
- an update with an older sequence number is ignored, including a late answer
  to an old command that arrives after a newer state;
- after a drag the timeline thumb sits on the step the engine acknowledged,
  and after a refused seek it returns there;
- without a token (or with a wrong one) the page explains itself and shows no
  session data;
- a page from another origin cannot read the API, post commands, or open the
  WebSocket, even if it knows the token;
- controls for unsupported verbs are absent;
- a failed session shows the engine's message and no enabled control.

## Screenshots

`capture.js` takes the pictures in `docs/img/` from a server that is already
running (mock or live); `docs/img/README.md` has the exact commands. It is not
a test.
