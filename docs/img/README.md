# Screenshots

Every file here says in its name whether it shows a real session (`live-`) or
simulated data (`mock-`). The mock backend always shows a "MOCK DATA" badge
next to the logo; the live pictures have none.

All were taken at commit `39bba7a` with headless Chromium (Playwright,
1400x900, device scale factor 2) by `ui/tests/capture.js`.

## Live backend

The `live-` files show `chronos ui` debugging a real process. They were
captured from an **emulated ARM64 guest**: Chronos ran in an AArch64 Ubuntu
24.04 virtual machine under QEMU software emulation (no hardware
virtualisation), not on AArch64 hardware. The browser ran on the x86_64 host
and reached the guest's loopback port through an ssh local forward of the same
port number, so the server still saw `Host: 127.0.0.1:<port>`. The server was
not bound to anything but loopback.

Guest, in the repository root (debug build of the commit above):

```sh
chronos ui examples/build/loop_counter --port 47811
chronos ui examples/build/clock_reader --port 47812    # for live-refused-target.png
```

Host:

```sh
ssh -L 47811:127.0.0.1:47811 <guest>     # likewise 47812
node ui/tests/capture.js session 'http://127.0.0.1:47811/?token=<token>' docs/img live --video
node ui/tests/capture.js failed  'http://127.0.0.1:47812/?token=<token>' docs/img/live-refused-target.png
```

| File | What it shows |
|---|---|
| `live-end-of-recording.png` | A new session: stopped at the final recorded point (step 3678 of 3678, `examples/loop_counter.c:12`), stop reason "end of recording", `counter` = 4950. |
| `live-reverse-seek.png` | After one click on the timeline at one ninth of its length: step 409, line 7, `counter` = 780, `i` = 40. |
| `live-breakpoint-hit.png` | After clicking the gutter of line 7 and pressing `r` (reverse continue): "breakpoint 1 hit" at step 406, pc `0xaaaaaaaa076c`, with the breakpoint's 100 recorded hits marked on the timeline. |
| `live-refused-target.png` | `clock_reader` calls `clock_gettime`, which the engine refuses to record: the session is FAILED and the banner shows the engine's message. |
| `live-reverse-demo.webm` | Screen recording (1120x720, about 0.5 MB) of the same session as the three pictures above, followed by three more reverse continues and two forward continues. |

## Mock backend

```sh
cargo run -p chronos-server --example mock_ui -- --port 47813
node ui/tests/capture.js session 'http://127.0.0.1:47813/?token=<token>' <dir> mock
```

| File | What it shows |
|---|---|
| `mock-breakpoint-hit.png` | The simulated session of the mock backend (x86_64 host, no process is being debugged), with the MOCK DATA badge, stopped on a breakpoint on line 7. |
