#!/usr/bin/env bash
# Regenerate the committed DWARF fixture binaries in tests/fixtures/.
#
# DWARF unit tests run against these prebuilt binaries so they do not
# depend on the host's gcc version. After changing an example source or
# bumping the fixture set, rerun this script (or `make fixtures`) and
# commit the updated binaries together with the sources they were built
# from. Must be run on aarch64 Linux — the fixtures are aarch64 ELFs.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
FIXTURE_DIR="$ROOT/tests/fixtures"

# The DWARF test subjects (SPEC §6: line lookup, type resolution,
# expression evaluation, multi-CU handling).
FIXTURES=(loop_counter recursion multi_cu use_after_free)

if [[ "$(uname -m)" != "aarch64" ]]; then
    echo "error: fixtures must be regenerated on aarch64 (this host: $(uname -m))" >&2
    exit 1
fi

echo "==> rebuilding examples"
make -C "$ROOT/examples"

mkdir -p "$FIXTURE_DIR"
for name in "${FIXTURES[@]}"; do
    src="$ROOT/examples/build/$name"
    if [[ ! -f "$src" ]]; then
        echo "error: $src missing after examples build" >&2
        exit 1
    fi
    cp -f "$src" "$FIXTURE_DIR/$name"
    echo "==> copied $name -> tests/fixtures/$name"
done

echo "==> done. Review with: git status tests/fixtures"
