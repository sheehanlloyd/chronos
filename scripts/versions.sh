#!/usr/bin/env bash
# Print the versions that matter for reproducing a run: kernel, architecture,
# Rust toolchain, C compiler, C library, and the commit being built.
# Used by `make versions` / `make verify` and by the CI workflow, which is set up to keep
# the output as an artifact next to the lane logs. Prints "unknown" rather than failing when
# a tool is missing, so it can run on any host.
set -u

first_line() { "$@" 2>/dev/null | head -n 1 || true; }
or_unknown() { local v; v=$(cat); echo "${v:-unknown}"; }

echo "date-utc : $(date -u +%Y-%m-%dT%H:%M:%SZ)"
echo "commit   : $(git rev-parse HEAD 2>/dev/null | or_unknown)"
if [ -n "$(git status --porcelain 2>/dev/null)" ]; then
    echo "tree     : has uncommitted changes"
else
    echo "tree     : clean"
fi
echo "uname    : $(uname -a)"
echo "rustc    : $(first_line rustc --version | or_unknown)"
echo "cargo    : $(first_line cargo --version | or_unknown)"
echo "gcc      : $(first_line gcc --version | or_unknown)"
echo "glibc    : $(first_line ldd --version | or_unknown)"
echo "make     : $(first_line make --version | or_unknown)"
echo "node     : $(first_line node --version | or_unknown)"
echo "cpu      : $(grep -m1 -E '^(model name|CPU part|Hardware)' /proc/cpuinfo 2>/dev/null | or_unknown)"
echo "ptrace_scope : $(cat /proc/sys/kernel/yama/ptrace_scope 2>/dev/null | or_unknown)"
