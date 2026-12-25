# Reproducing Chronos

How to build Chronos and run its checks. Chronos builds and runs on Linux on
AArch64; on a Mac or an x86-64 machine, use a Linux ARM64 virtual machine as
described below.

## What you need

Inside the ARM64 Linux system:

- `gcc` and `make`, to build the C programs in `examples/`
  (`sudo apt-get install gcc make` on Ubuntu).
- `rustup`. The toolchain is pinned in `rust-toolchain.toml` (Rust 1.97.0
  with clippy and rustfmt) and is installed the first time `cargo` runs in
  the checkout. Dependencies come from the committed `Cargo.lock`.
- For `chronos ui`: a browser. For the optional gdb cross-check in
  [EVIDENCE.md](EVIDENCE.md): `gdb` and `python3`. For `make host-check` and
  the browser tests in `ui/tests/`: `node`.

Chronos starts the program it debugs and traces that child, which the
default Linux settings allow (`kernel.yama.ptrace_scope` 0 or 1) without
root. In a container, add the `SYS_PTRACE` capability:
`docker run --cap-add=SYS_PTRACE ...`.

## Native ARM64 Linux

```sh
git clone https://github.com/sheehanlloyd/chronos.git
cd chronos
make examples
cargo build --locked
make verify            # logs in target/evidence/
```

Then try the session in the [README](../README.md#going-backwards).

## In a QEMU virtual machine (x86-64 host)

This is the setup Chronos is tested in: Ubuntu 24.04 ARM64 (kernel 6.8,
gcc 13.3.0, glibc 2.39) under `qemu-system-aarch64` 8.2 with software
emulation, 4 CPUs and 6 GB of memory.

1. Install QEMU's AArch64 system emulator and UEFI firmware on the host
   (Debian/Ubuntu packages `qemu-system-arm`, `qemu-efi-aarch64`,
   `qemu-utils`).
2. Download an Ubuntu 24.04 ARM64 cloud image, create a disk backed by it
   (`qemu-img create -f qcow2 -F qcow2 -b <image> disk.qcow2 20G`) and
   prepare a cloud-init seed image with your ssh key.
3. Boot it:

   ```sh
   qemu-system-aarch64 -M virt -cpu max -smp 4 -m 6G -accel tcg,thread=multi \
     -bios /usr/share/qemu-efi-aarch64/QEMU_EFI.fd \
     -drive if=virtio,format=qcow2,file=disk.qcow2 \
     -drive if=virtio,format=raw,file=seed.iso,readonly=on \
     -netdev user,id=n0,hostfwd=tcp:127.0.0.1:2222-:22 \
     -device virtio-net-pci,netdev=n0 -display none
   ```

4. `ssh -p 2222 <user>@127.0.0.1`, install `gcc`, `make` and rustup in the
   guest, clone the repository there and follow the native steps.

To save time, build on the host and run in the guest: install the
`aarch64-unknown-linux-gnu` Rust target and the `gcc-aarch64-linux-gnu`
cross linker, run `cargo build --target aarch64-unknown-linux-gnu` and
`cargo test --no-run --target aarch64-unknown-linux-gnu`, share the checkout
into the guest at the same path, build `examples/` in the guest, and run the
cross-built `chronos` and test executables there.

Chronos needs an AArch64 kernel's ptrace, so it runs under full-system
emulation (`qemu-system-aarch64`), not under user-mode `qemu-aarch64`.

On an Apple Silicon Mac, use an ARM64 Linux virtual machine (for example
UTM, Lima or Multipass with Ubuntu 24.04) and follow the native steps inside
it; `uname -sm` there prints `Linux aarch64`.

To use `chronos ui` from the host's browser, forward the port, for example
`ssh -L 47821:127.0.0.1:47821 <vm>`, and open the printed URL unchanged.

## What `make verify` runs

Each lane is a make target of its own and writes its log to
`target/evidence/`.

- `versions`: kernel, rustc, cargo, gcc and glibc versions of the machine.
- `fmt`, `clippy`: formatting check; lints with warnings as errors.
- `examples`: builds the C programs.
- `test`: `cargo test --locked --workspace`, unit tests and the integration
  tests that drive real processes.
- `fuzz-smoke`: generated C programs are compiled and run for 60 seconds.
- `replay-curated`: generated programs with known expected values are
  recorded, inspected and verified at every step.
- `known-bad`: the same lane with deliberate defects; it passes when each
  defect is reported.

`make stress` runs the replay lane over a wider seed range and `make bench`
runs the benchmark. `make host-check` runs on any Linux host with gcc: the
formatting check, the `chronos-server` tests against the mock backend, the
test tooling's own tests, a syntax check of `ui/dist/app.js`, and a check of
the build message for other targets.

## Expected runtimes

Measured in the QEMU guest above. Software emulation runs guest code
roughly 10 to 20 times slower than the host runs its own:

- first boot of the guest: a few minutes;
- building Rust inside the guest: tens of minutes;
- the strict replay tests (`chronos-record`, `replay_fidelity`): about 6
  minutes;
- the observation tests (`chronos-tests`, `b2_obs_state_engine`): about 10
  minutes.

The numbers behind these are in [EVIDENCE.md](EVIDENCE.md).
