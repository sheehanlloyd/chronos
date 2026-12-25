#!/usr/bin/env bash
# Check that building the workspace for a target other than AArch64 Linux
# fails, and fails with the message that tells the user what to do.
#
# Run on a host that is NOT AArch64 Linux (the CI workflow has it on x86-64). On AArch64
# Linux there is nothing to check, and the script says so and exits 0.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

if [ "$(uname -s)" = Linux ] && [ "$(uname -m)" = aarch64 ]; then
    echo "SKIPPED: this host is AArch64 Linux, where the workspace is meant to build"
    exit 0
fi

log=$(mktemp)
trap 'rm -f "$log"' EXIT

if cargo build --locked --workspace >"$log" 2>&1; then
    echo "FAIL: the workspace built on $(uname -sm); the unsupported-target guard is gone" >&2
    exit 1
fi

want_1="Chronos needs Linux on AArch64 (ARM64) and cannot be built for this target"
want_2="see the Linux ARM64 VM section of README.md"
for want in "$want_1" "$want_2"; do
    if ! grep -qF "$want" "$log"; then
        echo "FAIL: the build failed, but not with the expected message:" >&2
        echo "  missing: $want" >&2
        tail -n 20 "$log" >&2
        exit 1
    fi
done

# The message points at a README section; make sure that section is there.
if ! grep -qE '^## .*Linux ARM64 VM' README.md; then
    echo "FAIL: README.md has no 'Linux ARM64 VM' section for the message to point to" >&2
    exit 1
fi

echo "ok: on $(uname -sm) the workspace build is refused with:"
grep -F "$want_1" "$log" | head -n 1
