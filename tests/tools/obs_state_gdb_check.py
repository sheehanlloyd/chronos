"""Cross-check tests/fixtures/obs_state.expect.json against GDB.

This is an independent look at the observation fixture: GDB, not
Chronos, stops at every named point of examples/obs_state.c and at every
obs_probe_* symbol, and what it reads is compared with the table. It
also single-steps from main to the "end" point and reports how many
instructions that takes, which says where checkpoint boundaries fall.

Run it on AArch64 Linux from the repository root, after building the
examples:

    make -C examples
    gdb -q -batch -x tests/tools/obs_state_gdb_check.py

The script prints one line per check and ends with "RESULT: OK" or
"RESULT: FAILED"; GDB's exit status is 0 only for OK. Set
OBS_COUNT_STEPS=0 to skip the single-step count.
"""

import json
import os

import gdb

ROOT = os.getcwd()
BINARY = os.path.join(ROOT, "examples", "build", "obs_state")
SOURCE = os.path.join(ROOT, "examples", "obs_state.c")
TABLE = os.path.join(ROOT, "tests", "fixtures", "obs_state.expect.json")

failures = []


def check(what, expected, actual):
    ok = expected == actual
    print("%s %s: expected %s, got %s" % ("ok  " if ok else "FAIL", what, expected, actual))
    if not ok:
        failures.append(what)


def scan_points(path):
    """Lines carrying a POINT marker after a statement, like the Rust scanner."""
    found = {}
    with open(path) as handle:
        for number, line in enumerate(handle, start=1):
            pos = line.find("/* POINT:")
            if pos < 0 or ";" not in line[:pos]:
                continue
            name = line[pos + len("/* POINT:"):].split("*/")[0].strip()
            found[name] = number
    return found


def value_text(expr):
    value = gdb.parse_and_eval(expr)
    return str(int(value))


def main():
    with open(TABLE) as handle:
        table = json.load(handle)
    lines = scan_points(SOURCE)

    gdb.execute("set pagination off")
    gdb.execute("set confirm off")
    gdb.execute("set disable-randomization on")
    gdb.execute("file " + BINARY)

    by_number = {}
    for point in table["points"]:
        bp = gdb.Breakpoint("obs_state.c:%d" % lines[point["name"]])
        by_number[bp.number] = ("point", point)
    for sym in table["symbol_points"]:
        bp = gdb.Breakpoint("*" + sym["symbol"])
        by_number[bp.number] = ("symbol", sym)

    hits = {}
    seen_symbols = set()
    gdb.execute("run > /dev/null")
    while True:
        try:
            pc = int(gdb.parse_and_eval("$pc"))
        except gdb.error:
            break  # the program has exited
        here = None
        for bp in gdb.breakpoints():
            if bp.number not in by_number or bp.hit_count == 0:
                continue
            for loc in bp.locations:
                if loc.address == pc:
                    here = by_number[bp.number]
        if here is None:
            print("FAIL stopped at unexpected pc %#x" % pc)
            failures.append("unexpected stop")
            break
        kind, entry = here
        if kind == "point":
            name = entry["name"]
            index = hits.get(name, 0)
            hits[name] = index + 1
            if index >= len(entry["hits"]):
                check("%s arrival count" % name, len(entry["hits"]), index + 1)
            else:
                for expr, expected in sorted(entry["hits"][index].get("vars", {}).items()):
                    check("%s hit %d %s" % (name, index + 1, expr), expected, value_text(expr))
        else:
            name = entry["symbol"]
            seen_symbols.add(name)
            for reg, expected in sorted(entry.get("regs", {}).items()):
                actual = int(gdb.parse_and_eval("$" + reg)) & 0xFFFFFFFFFFFFFFFF
                check("%s %s" % (name, reg), hex(expected), hex(actual))
            cpsr = int(gdb.parse_and_eval("$cpsr"))
            flags = entry.get("nzcv", {})
            for flag, bit in (("n", 31), ("z", 30), ("c", 29), ("v", 28)):
                check("%s flag %s" % (name, flag), bool(flags[flag]), bool((cpsr >> bit) & 1))
        gdb.execute("continue")

    for point in table["points"]:
        check("%s arrivals" % point["name"], len(point["hits"]), hits.get(point["name"], 0))
    for sym in table["symbol_points"]:
        check("%s reached" % sym["symbol"], True, sym["symbol"] in seen_symbols)

    if os.environ.get("OBS_COUNT_STEPS", "1") != "0":
        count_steps(table, lines)

    print("RESULT: %s" % ("FAILED" if failures else "OK"))
    gdb.execute("quit %d" % (1 if failures else 0))


def count_steps(table, lines):
    """Single-step from main's breakpoint to the first arrival at each point."""
    gdb.execute("delete")
    gdb.Breakpoint("main")
    gdb.execute("run > /dev/null")
    wanted = {}
    for point in table["points"]:
        sal_list = gdb.decode_line("obs_state.c:%d" % lines[point["name"]])[1]
        for sal in sal_list:
            wanted.setdefault(sal.pc, point["name"])
    for sym in table["symbol_points"]:
        address = int(gdb.parse_and_eval("(unsigned long)&" + sym["symbol"]))
        wanted.setdefault(address, sym["symbol"])
    gdb.execute("delete")
    end = table["record_until"]
    steps = 0
    first = {}
    while steps < 2000000:
        pc = int(gdb.parse_and_eval("$pc"))
        name = wanted.get(pc)
        if name is not None and name not in first:
            first[name] = steps
            if name == end:
                break
        gdb.execute("stepi", to_string=True)
        steps += 1
    for name, at in sorted(first.items(), key=lambda item: item[1]):
        print("step %7d (checkpoint %5d + %2d at interval 64): first arrival at %s"
              % (at, at // 64, at % 64, name))
    print("steps from main to %s: %d" % (end, steps))
    gdb.execute("kill")


main()
