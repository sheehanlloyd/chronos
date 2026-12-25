# Pictures

`live-` and `terminal-` files are recordings of real sessions. The other two
are drawn: `seek-cost.svg` from measured data, `reverse-continue.gif` as a
diagram.

The sessions ran a debug build of commit `f3e1412` in an Ubuntu 24.04 ARM64
virtual machine under QEMU software emulation on an x86_64 host.

## Web UI (`live-`)

`chronos ui` ran in the guest. Headless Chromium (Playwright) ran on the host
and reached the guest's loopback port through an ssh local forward of the
same port number, driven by `ui/tests/capture.js` with real pointer and
keyboard input. Each command below started from a new `chronos ui` process.

Guest, in the repository root:

```sh
chronos ui examples/build/loop_counter --port 47811 | cat    # standard output on a pipe
chronos ui examples/build/clock_reader --port 47812 | cat    # for live-refused-target.png
```

Host:

```sh
ssh -L 47811:127.0.0.1:47811 <guest>     # likewise 47812
node ui/tests/capture.js session 'http://127.0.0.1:47811/?token=<token>' docs/img live
node ui/tests/capture.js video   'http://127.0.0.1:47811/?token=<token>' docs/img/live-reverse-demo.webm
node ui/tests/capture.js failed  'http://127.0.0.1:47812/?token=<token>' docs/img/live-refused-target.png
ffmpeg -ss 4.6 -i docs/img/live-reverse-demo.webm -vf "fps=8,scale=880:-1:flags=lanczos,split[a][b];[a]palettegen=max_colors=96:stats_mode=diff[p];[b][p]paletteuse=dither=bayer:bayer_scale=5:diff_mode=rectangle" docs/img/live-reverse-demo.gif
```

| File | What it shows |
|---|---|
| `live-end-of-recording.png` | A new session: stopped at the final recorded point (step 3674 of 3674, `examples/loop_counter.c:12`), stop reason "end of recording", `counter` = 4950. |
| `live-breakpoint-hit.png` | After clicking the gutter of line 7 and pressing `r` (reverse continue): "breakpoint 1 hit" at step 996, pc `0xaaaaaaaa076c`, `counter` = 4851, `i` = 99, with the breakpoint's 100 recorded hits marked on the timeline. |
| `live-reverse-seek.png` | After a second `r` (step 986) and a drag of the timeline thumb back to one ninth of the track: step 408, line 7, `counter` = 780, `i` = 40. |
| `live-refused-target.png` | `clock_reader` calls `clock_gettime`, which the engine refuses to record: the session is FAILED and the banner shows the engine's message. |
| `live-reverse-demo.webm` | Screen recording (1120x720, 25 s) of a second run of the same steps with pauses between them, then three steps forward (`→`) to step 420. The yellow dot is drawn by `capture.js` at the pointer position. The first 5 s show the page while the program is being recorded. |
| `live-reverse-demo.gif` | The same recording from 4.6 s on, 880 px wide, 8 frames a second (21 s). |

The pictures are 1400x900 at device scale factor 2.

## Terminal (`terminal-`)

`scripts/term_clip.py record` opens a shell in the guest through `ssh -tt`
in a pseudo-terminal 88 columns wide, types the session of the main README
key by key, and writes every chunk of bytes the terminal received, with its
arrival time, to `terminal-reverse.cast.json`. `render` replays those bytes
through a small terminal emulator and draws one frame per chunk (DejaVu Sans
Mono). In the guest, `target/debug/chronos` was a symbolic link to the
cross-built `target/aarch64-unknown-linux-gnu/debug/chronos`.

```sh
python3 scripts/term_clip.py record docs/img/terminal-reverse.cast.json -- \
  ssh -tt <guest> "cd <repository> && PS1='\$ ' exec bash --norc --noprofile"
python3 scripts/term_clip.py render docs/img/terminal-reverse.cast.json docs/img/terminal-reverse.gif
```

| File | What it shows |
|---|---|
| `terminal-reverse.gif` | `chronos replay examples/build/loop_counter` at a terminal: breakpoint on line 7, two reverse continues with `print counter` (4851, 4753), `reverse-step`, `step`, `print i` (98). Standard error is sent to `/dev/null` in the typed command. Key timing is as recorded, except that waits longer than 1.2 s (the 7 s of recording the program) are shown as 1.2 s. |
| `terminal-reverse.cast.json` | The recorded bytes (base64) and their times. |

Standard output is a terminal in this session, so the C library writes the
program's `counter = 4950` line during the recording, which is 4379
instructions long. With standard output on a pipe, as in the web UI session
and the text in the main README, it is 3674.

## Drawn from data

```sh
python3 scripts/plot_results.py
```

| File | What it shows |
|---|---|
| `seek-cost.svg` | Seek time against the number of instructions replayed from the nearest earlier checkpoint, one dot per seek sample in `evidence/bench/bench_long-clean/samples.csv`. |
| `reverse-continue.gif` | A diagram of one reverse-continue: restore the checkpoint at step 960, replay to the breakpoint at step 996. The step numbers are those of the README session; the animation itself is drawn, with no timing data behind it. |
