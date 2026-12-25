# Chronos build and verification.
#
# `make verify` is the one command for a native AArch64 Linux machine. It is a
# fixed list of named lanes (VERIFY_LANES below); each lane is its own target,
# so a lane can be run alone, and CI runs them as separate steps.
#
# Every lane writes its full output to $(EVIDENCE_DIR)/<lane>.log as well as to
# the terminal. Nothing here records a result anywhere else: a lane passed only
# if you (or CI) ran it and it exited 0.
#
# On a machine that is not AArch64 Linux the workspace does not build. Use
# `make host-check` there; see docs/REPRODUCE.md.

SHELL := /bin/bash
.SHELLFLAGS := -o pipefail -ec
.NOTPARALLEL:

CARGO        ?= cargo
# Use the versions in Cargo.lock and fail if it would have to change.
LOCKED       := --locked
EVIDENCE_DIR ?= target/evidence

# Smoke-lane budget in seconds, e.g. `make fuzz-smoke DURATION=300`.
DURATION ?= 60

# ---- lane command lines -----------------------------------------------------
# One variable per lane. These are the lines to adjust when the tools' flags
# change (`cargo run -p chronos-fuzz -- --help`, `-p chronos-bench -- --help`).
FUZZ  := $(CARGO) run $(LOCKED) -p chronos-fuzz --
BENCH := $(CARGO) run $(LOCKED) --release -p chronos-bench --

# Generated programs are compiled and run. Does NOT record or replay.
SMOKE_CMD   := $(FUZZ) --lane smoke --duration $(DURATION)
# The curated seed list through the real recorder: record, observe, verify.
CURATED_CMD := $(FUZZ) --lane replay --curated
# Deliberately broken runs. Each mode passes only if the defect is caught.
KNOWN_BAD_SEEDS ?= 1,2,3
KNOWN_BAD_MODES ?= expected-mark observation replay
KNOWN_BAD_CMD   := $(FUZZ) --lane replay --seeds $(KNOWN_BAD_SEEDS) --known-bad
# Not part of `make verify`.
STRESS_CMD  := $(FUZZ) --lane replay --seed-range 0..2000
BENCH_CMD   := $(BENCH) --fixture long

# Crates that build and test on any Linux host with gcc (no ptrace needed).
HOST_PACKAGES := -p chronos-server -p chronos-tests -p chronos-fuzz -p chronos-bench

# ---- the required lanes -----------------------------------------------------
VERIFY_LANES := versions fmt clippy examples test fuzz-smoke replay-curated known-bad

.PHONY: all build examples fixtures clean verify print-verify-lanes \
        $(VERIFY_LANES) fuzz stress bench host-check

all: build

build:
	$(CARGO) build $(LOCKED) --workspace

examples:
	$(MAKE) -C examples

$(EVIDENCE_DIR):
	mkdir -p $(EVIDENCE_DIR)

# Kernel, compiler and toolchain versions of the machine the lanes run on.
versions: | $(EVIDENCE_DIR)
	bash scripts/versions.sh | tee $(EVIDENCE_DIR)/versions.txt

fmt: | $(EVIDENCE_DIR)
	$(CARGO) fmt --check 2>&1 | tee $(EVIDENCE_DIR)/fmt.log

clippy: | $(EVIDENCE_DIR)
	$(CARGO) clippy $(LOCKED) --all-targets --all-features -- -D warnings 2>&1 | tee $(EVIDENCE_DIR)/clippy.log

# Unit and integration tests of the whole workspace. The integration tests
# drive real processes and need the binaries in examples/build/.
test: examples | $(EVIDENCE_DIR)
	$(CARGO) test $(LOCKED) --workspace 2>&1 | tee $(EVIDENCE_DIR)/test.log

# Compile/run smoke lane. Checks the program generator and the C toolchain.
# It does not exercise record or replay and is not evidence about either.
fuzz-smoke: | $(EVIDENCE_DIR)
	$(SMOKE_CMD) 2>&1 | tee $(EVIDENCE_DIR)/fuzz-smoke.log

# Generated-program replay lane, curated seeds, through the real recorder.
replay-curated: | $(EVIDENCE_DIR)
	$(CURATED_CMD) 2>&1 | tee $(EVIDENCE_DIR)/replay-curated.log

# Self-tests of the replay lane: wrong observations and a disturbed replay
# have to be reported as failures, or this target fails.
known-bad: | $(EVIDENCE_DIR)
	for mode in $(KNOWN_BAD_MODES); do \
	  echo "==== known-bad: $$mode ===="; \
	  $(KNOWN_BAD_CMD) $$mode; \
	done 2>&1 | tee $(EVIDENCE_DIR)/known-bad.log

verify: $(VERIFY_LANES)
	@echo "make verify: lanes run: $(VERIFY_LANES)"
	@echo "make verify: logs in $(EVIDENCE_DIR)/"

# Lets CI check that its named steps are the same list.
print-verify-lanes:
	@echo $(VERIFY_LANES)

# Old name of the smoke lane.
fuzz: fuzz-smoke

# ---- not required: diagnostics and measurement ------------------------------
# Broader seed range through the replay lane. Slow; a diagnostic, not a gate.
stress: | $(EVIDENCE_DIR)
	$(STRESS_CMD) 2>&1 | tee $(EVIDENCE_DIR)/stress.log

# Benchmark harness. Numbers describe one machine; see docs/EVIDENCE.md.
bench: examples | $(EVIDENCE_DIR)
	$(BENCH_CMD) 2>&1 | tee $(EVIDENCE_DIR)/bench.log

# ---- any Linux host (x86-64 included) ---------------------------------------
# What can be checked without AArch64: the server and UI contract tests, the
# evidence tooling's own tests, a syntax check of the UI script, and that the
# workspace refuses to build for an unsupported target with the documented
# message. This says nothing about recording or replay.
host-check: | $(EVIDENCE_DIR)
	bash scripts/versions.sh | tee $(EVIDENCE_DIR)/versions.txt
	$(CARGO) fmt --check 2>&1 | tee $(EVIDENCE_DIR)/fmt.log
	$(CARGO) test $(LOCKED) $(HOST_PACKAGES) 2>&1 | tee $(EVIDENCE_DIR)/host-test.log
	node --check ui/dist/app.js 2>&1 | tee $(EVIDENCE_DIR)/ui-syntax.log
	bash scripts/check_unsupported_target.sh 2>&1 | tee $(EVIDENCE_DIR)/unsupported-target.log

# Rebuild examples and refresh the committed DWARF fixture binaries
# in tests/fixtures/ (see tests/fixtures/README.md).
fixtures:
	bash scripts/regen_fixtures.sh

clean:
	$(CARGO) clean
	rm -rf examples/build
