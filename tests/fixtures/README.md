# Committed DWARF fixtures

Prebuilt aarch64 binaries used by the DWARF unit tests (line lookup,
type resolution, expression evaluation, multi-CU handling), committed so
the tests do not depend on the host gcc version. Access them from tests
via `chronos_tests::dwarf_fixture("<name>")`.

| Fixture | Source |
|---|---|
| `loop_counter` | `examples/loop_counter.c` |
| `recursion` | `examples/recursion.c` |
| `multi_cu` | `examples/multi_cu_a.c` + `examples/multi_cu_b.c` |
| `use_after_free` | `examples/use_after_free.c` |

## Regeneration

On an aarch64 Linux host:

```
make fixtures        # or: scripts/regen_fixtures.sh
```

This rebuilds `examples/` with the standard flags
(`-g -O0 -fno-omit-frame-pointer -mbranch-protection=none -Wall`) and
copies the binaries listed above into this directory. Commit the updated
binaries together with any source change that motivated them.
