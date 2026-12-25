#!/usr/bin/env python3
"""Record a terminal session and draw the recording as a GIF.

    python3 scripts/term_clip.py record <cast.json> -- <command that opens a shell>
    python3 scripts/term_clip.py render <cast.json> <out.gif>

"record" runs the command in a pseudo-terminal, waits for a `$ ` prompt and
types the session from the README one key at a time. Every chunk of bytes
the terminal receives is written to <cast.json> with its arrival time.
"render" replays those bytes through a small terminal emulator and draws one
frame per chunk. The text in the picture is the recorded bytes; the script
has no copy of the expected output. Gaps longer than MAX_GAP seconds are
shown as MAX_GAP.

Needs Pillow and the DejaVu Sans Mono font. See docs/img/README.md.
"""
import base64
import json
import os
import pty
import re
import select
import struct
import sys
import termios
import time
import fcntl

COLS, ROWS = 88, 27
SHELL_PROMPT = b"$ "
REPL_PROMPT = b"(chronos-rr) "
START = "target/debug/chronos replay examples/build/loop_counter 2>/dev/null"
COMMANDS = [
    "break loop_counter.c:7",
    "reverse-continue",
    "print counter",
    "reverse-continue",
    "print counter",
    "reverse-step",
    "step",
    "print i",
]
KEY_DELAY = 0.045  # seconds between keys
READ_PAUSE = 0.9  # seconds a result stays on screen before the next command
MAX_GAP = 1.2

FONT = "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf"
FONT_PX = 14
LINE_PX = 19
PAD = 12
BG = (13, 17, 23)
FG = (201, 209, 217)
CURSOR = (139, 148, 158)


def record(cast_path, argv):
    pid, fd = pty.fork()
    if pid == 0:
        os.environ["TERM"] = "xterm"
        os.execvp(argv[0], argv)
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", ROWS, COLS, 0, 0))
    t0 = time.monotonic()
    events = []
    seen = bytearray()

    def pump(seconds):
        end = time.monotonic() + seconds
        while True:
            left = end - time.monotonic()
            if left <= 0:
                return
            if select.select([fd], [], [], left)[0]:
                try:
                    data = os.read(fd, 4096)
                except OSError:
                    return
                if not data:
                    return
                events.append([round(time.monotonic() - t0, 4), base64.b64encode(data).decode()])
                seen.extend(data)

    def wait_for(prompt, timeout=300):
        end = time.monotonic() + timeout
        while prompt not in seen:
            if time.monotonic() > end:
                sys.exit(f"timed out waiting for {prompt!r}; last bytes: {bytes(seen[-200:])!r}")
            pump(0.05)
        pump(0.3)

    def type_line(line, prompt):
        for ch in line:
            os.write(fd, ch.encode())
            pump(KEY_DELAY)
        pump(0.25)
        del seen[:]
        os.write(fd, b"\r")
        wait_for(prompt)
        pump(READ_PAUSE)

    wait_for(SHELL_PROMPT)
    del events[:]  # the picture starts at the first shell prompt
    events.append([round(time.monotonic() - t0, 4), base64.b64encode(SHELL_PROMPT).decode()])
    pump(0.6)
    type_line(START, REPL_PROMPT)
    for line in COMMANDS:
        type_line(line, REPL_PROMPT)
    pump(1.5)
    os.write(fd, b"quit\r")
    time.sleep(1)
    os.close(fd)
    with open(cast_path, "w") as f:
        json.dump({"cols": COLS, "rows": ROWS, "events": events}, f)
    print(f"{len(events)} chunks, {events[-1][0] - events[0][0]:.1f} s -> {cast_path}")


class Screen:
    """Enough of a VT100 for a shell prompt and a line editor."""

    TOKEN = re.compile(rb"\x1b\[([0-9;?]*)([A-Za-z])|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[()][A-Z0-9]|\x1b[=>]")

    def __init__(self, cols):
        self.cols = cols
        self.lines = [[]]
        self.row = 0
        self.col = 0

    def line(self):
        while self.row >= len(self.lines):
            self.lines.append([])
        return self.lines[self.row]

    def put(self, ch):
        if self.col >= self.cols:
            self.row += 1
            self.col = 0
        ln = self.line()
        while len(ln) < self.col:
            ln.append(" ")
        if self.col < len(ln):
            ln[self.col] = ch
        else:
            ln.append(ch)
        self.col += 1

    def csi(self, args, cmd):
        n = int(args) if args.isdigit() else 1
        if cmd == "K":
            ln = self.line()
            if args in ("", "0"):
                del ln[self.col :]
            elif args == "2":
                del ln[:]
        elif cmd == "C":
            self.col = min(self.cols - 1, self.col + n)
        elif cmd == "D":
            self.col = max(0, self.col - n)
        elif cmd == "G":
            self.col = max(0, n - 1)
        elif cmd == "A":
            self.row = max(0, self.row - n)
        elif cmd == "B":
            self.row += n
        elif cmd == "J":
            del self.line()[self.col :]
            del self.lines[self.row + 1 :]
        elif cmd in "mhl":
            pass  # colours and modes: not drawn
        else:
            sys.exit(f"unhandled escape sequence CSI {args!r} {cmd!r}")

    def feed(self, data):
        i = 0
        while i < len(data):
            b = data[i]
            if b == 0x1B:
                m = self.TOKEN.match(data, i)
                if not m:
                    sys.exit(f"unhandled escape sequence at {data[i:i + 12]!r}")
                if m.group(2):
                    self.csi(m.group(1).decode(), m.group(2).decode())
                i = m.end()
                continue
            if b == 0x0D:
                self.col = 0
            elif b == 0x0A:
                self.row += 1
                self.line()
            elif b == 0x08:
                self.col = max(0, self.col - 1)
            elif b == 0x07:
                pass
            elif b >= 0x20:
                j = i + 1
                while j < len(data) and data[j] >= 0x80 and (data[j] & 0xC0) == 0x80:
                    j += 1
                self.put(data[i:j].decode("utf-8", "replace"))
                i = j
                continue
            i += 1


def render(cast_path, out_path):
    from PIL import Image, ImageDraw, ImageFont

    cast = json.load(open(cast_path))
    cols, rows = cast["cols"], cast["rows"]
    font = ImageFont.truetype(FONT, FONT_PX)
    cell = font.getlength("M")
    width = int(round(cols * cell + 2 * PAD))
    height = rows * LINE_PX + 2 * PAD

    # Chunks that arrive within 30 ms of each other share a frame.
    groups = []
    for t, data in cast["events"]:
        data = base64.b64decode(data)
        if groups and t - groups[-1][0] < 0.03:
            groups[-1][1] += data
        else:
            groups.append([t, bytearray(data)])

    screen = Screen(cols)
    frames, durations = [], []
    for n, (t, data) in enumerate(groups):
        screen.feed(bytes(data))
        img = Image.new("RGB", (width, height), BG)
        draw = ImageDraw.Draw(img)
        top = max(0, len(screen.lines) - rows)
        for r, ln in enumerate(screen.lines[top:]):
            draw.text((PAD, PAD + r * LINE_PX), "".join(ln), font=font, fill=FG)
        x = PAD + screen.col * cell
        y = PAD + (screen.row - top) * LINE_PX
        draw.rectangle([x, y + 1, x + cell - 1, y + LINE_PX - 3], fill=CURSOR)
        frames.append(img)
        gap = groups[n + 1][0] - t if n + 1 < len(groups) else 3.0
        durations.append(int(max(0.03, min(gap, MAX_GAP if n + 1 < len(groups) else 3.0)) * 1000))

    palette = frames[-1].quantize(colors=32, dither=Image.Dither.NONE)
    frames = [f.quantize(palette=palette, dither=Image.Dither.NONE) for f in frames]
    frames[0].save(out_path, save_all=True, append_images=frames[1:], duration=durations, loop=0, optimize=False)
    print(f"{len(frames)} frames, {sum(durations) / 1000:.1f} s, {width}x{height} -> {out_path} ({os.path.getsize(out_path)} bytes)")


if __name__ == "__main__":
    a = sys.argv[1:]
    if len(a) >= 4 and a[0] == "record" and a[2] == "--":
        record(a[1], a[3:])
    elif len(a) == 3 and a[0] == "render":
        render(a[1], a[2])
    else:
        sys.exit(__doc__)
