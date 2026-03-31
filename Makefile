.PHONY: all examples build fmt clippy test verify clean fuzz fixtures

# Fuzzing budget in seconds, e.g. `make fuzz DURATION=300`.
DURATION ?= 60

all: build

build:
	cargo build --workspace

examples:
	$(MAKE) -C examples

fmt:
	cargo fmt --check

clippy:
	cargo clippy --all-targets --all-features -- -D warnings

test:
	cargo test --workspace

# Bounded fuzz run (never an unbounded loop): generates seeded C
# programs, compiles them like examples/, and checks them via the
# current oracle. Report includes reproducing seeds on failure.
fuzz:
	cargo run -p chronos-fuzz -- --duration $(DURATION)

# Rebuild examples and refresh the committed DWARF fixture binaries
# in tests/fixtures/ (see tests/fixtures/README.md).
fixtures:
	bash scripts/regen_fixtures.sh

verify: fmt clippy examples test fuzz

clean:
	cargo clean
	rm -rf examples/build
