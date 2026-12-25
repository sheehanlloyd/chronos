#!/usr/bin/env python3
"""Draw the figures in the README from the raw files under evidence/.

    python3 scripts/plot_results.py            # writes docs/img/*.svg and *.gif

Needs matplotlib; the animation also needs ffmpeg on PATH.
"""
import csv
import json
import pathlib
import shutil
import subprocess
import sys
import tempfile

import matplotlib

matplotlib.use("Agg")
import matplotlib.pyplot as plt

ROOT = pathlib.Path(__file__).resolve().parent.parent
OUT = ROOT / "docs" / "img"

BLUE = "#257de0"
ORANGE = "#f47230"
INK = "#191919"
MUTED = "#666666"
GRID = "#e6e6e6"

plt.rcParams.update(
    {
        "font.family": "DejaVu Sans",
        "font.size": 10,
        "text.color": INK,
        "axes.labelcolor": MUTED,
        "axes.edgecolor": GRID,
        "xtick.color": MUTED,
        "ytick.color": MUTED,
        "axes.spines.top": False,
        "axes.spines.right": False,
        "svg.fonttype": "none",
        "svg.hashsalt": "chronos",
    }
)


def bench(name):
    d = ROOT / "evidence" / "bench" / name
    summary = json.loads((d / "summary.json").read_text())
    with open(d / "samples.csv") as f:
        rows = list(csv.DictReader(f))
    return summary, rows


def find(obj, key):
    """First value stored under `key` anywhere in a nested JSON object."""
    if isinstance(obj, dict):
        if key in obj:
            return obj[key]
        for v in obj.values():
            r = find(v, key)
            if r is not None:
                return r
    elif isinstance(obj, list):
        for v in obj:
            r = find(v, key)
            if r is not None:
                return r
    return None


def seek_cost():
    """Seek time against how far the target is from the checkpoint before it."""
    summary, rows = bench("bench_long-clean")
    interval = find(summary, "checkpoint_interval")
    if interval is None:
        sys.exit("bench_long-clean/summary.json has no checkpoint_interval")
    xs, ys = [], []
    for r in rows:
        if r["metric"] == "seek" and r["target"]:
            xs.append(int(r["target"]) % int(interval))
            ys.append(int(r["value"]) / 1e6)
    steps = next(int(r["value"]) for r in rows if r["metric"] == "total_steps")

    fig, ax = plt.subplots(figsize=(7.2, 3.6))
    ax.scatter(xs, ys, s=28, color=BLUE, edgecolor="white", linewidth=0.8, zorder=3)
    ax.set_xlim(0, int(interval))
    ax.set_ylim(0, None)
    ax.set_xlabel("instructions replayed from the nearest earlier checkpoint")
    ax.set_ylabel("seek time (ms)")
    ax.grid(axis="y", color=GRID, linewidth=0.8)
    ax.set_title(
        "Seek cost follows the distance from a checkpoint, not the length of the run",
        loc="left",
        fontsize=11,
        pad=12,
    )
    fig.text(
        0.012,
        0.012,
        f"{len(xs)} seeks to random positions in a {steps:,}-instruction recording, "
        f"checkpoint every {interval} instructions.\n"
        "Ubuntu 24.04 ARM64 guest under QEMU. Data: evidence/bench/bench_long-clean/samples.csv",
        fontsize=8,
        color=MUTED,
        va="bottom",
    )
    fig.tight_layout(rect=(0, 0.1, 1, 1))
    fig.savefig(OUT / "seek-cost.svg", facecolor="white", metadata={"Date": None})
    plt.close(fig)


def reverse_animation(total, interval, start, target):
    """One reverse-continue: jump back to a checkpoint, then replay forward.

    The positions are the ones from the loop_counter session in the README.
    """
    if shutil.which("ffmpeg") is None:
        print("ffmpeg not found; skipping the animation")
        return
    cp = target - target % interval
    lo, hi = cp - interval, cp + interval
    # Frames: hold at start, jump to the checkpoint, replay to the target, hold.
    positions = [None] * 6 + [cp] * 5 + list(range(cp, target + 1)) + [target] * 12

    tmp = pathlib.Path(tempfile.mkdtemp())
    for n, pos in enumerate(positions):
        fig, ax = plt.subplots(figsize=(7.2, 2.45), dpi=110)
        ax.set_xlim(lo - 6, hi + 30)
        ax.set_ylim(-1.95, 1.6)
        ax.axis("off")
        ax.plot([lo, hi + 14], [0, 0], color=GRID, linewidth=6, solid_capstyle="round")
        ax.text(hi + 16, 0, f"… {start}", va="center", fontsize=9, color=MUTED)
        for c in (lo, cp, hi):
            ax.plot([c, c], [-0.28, 0.28], color=MUTED, linewidth=1.5)
            ax.text(c, -0.75, f"checkpoint\nstep {c}", ha="center", va="top", fontsize=8, color=MUTED)
        ax.plot(target, 0, marker="o", markersize=9, color="white", markeredgecolor=ORANGE, markeredgewidth=2)
        ax.text(target, 0.55, f"breakpoint\nstep {target}", ha="center", va="bottom", fontsize=8, color=INK)
        if pos is None:
            label = f"reverse-continue from step {start}"
        else:
            ax.plot([cp, pos], [0, 0], color=BLUE, linewidth=6, solid_capstyle="round")
            ax.plot(pos, 0, marker="o", markersize=7, color=BLUE)
            if pos == cp and n < 11:
                label = f"restore the checkpoint at step {cp}"
            elif pos < target:
                label = f"replay forward: step {pos}"
            else:
                label = f"stopped at step {target}, {target - cp} instructions replayed"
        ax.text(lo - 6, 1.45, label, fontsize=10, color=INK, va="top")
        ax.text(
            lo - 6, -1.95, "Diagram. Step numbers from the loop_counter session in the README.",
            fontsize=7.5, color=MUTED, va="bottom",
        )
        fig.savefig(tmp / f"f{n:03d}.png", facecolor="white")
        plt.close(fig)

    out = OUT / "reverse-continue.gif"
    subprocess.run(
        [
            "ffmpeg", "-y", "-loglevel", "error", "-framerate", "8",
            "-i", str(tmp / "f%03d.png"),
            "-vf", "split[a][b];[a]palettegen=max_colors=32[p];[b][p]paletteuse=dither=none",
            str(out),
        ],
        check=True,
    )
    shutil.rmtree(tmp)


if __name__ == "__main__":
    OUT.mkdir(parents=True, exist_ok=True)
    seek_cost()
    # loop_counter: recording length, default checkpoint interval, and the first
    # reverse-continue of the README session.
    reverse_animation(total=3674, interval=64, start=3674, target=996)
    print(f"wrote figures to {OUT.relative_to(ROOT)}")
