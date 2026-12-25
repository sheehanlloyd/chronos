# Reproducing Chronos

How to build Chronos and repeat its checks yourself, what you need, and which
configurations have actually been run. If a statement here is not backed by a
run listed under [Tested configurations](#tested-configurations), it says so.

Chronos targets **Linux on AArch64 only**.

- x86-64 is rejected at build time: `cargo build` stops with "Chronos needs
  Linux on AArch64 (ARM64) and cannot be built for this target".
- macOS on Apple Silicon is AArch64 but not Linux, and is rejected the same
  way. Use a Linux ARM64 virtual machine on it.

## Prerequisites

Inside the AArch64 Linux system (machine, VM or container):

| Need | Notes |
|---|---|
| Linux on AArch64, glibc | Developed and tested on kernel 6.8 (Ubuntu 24.04). Older kernels are untested. |
| `gcc`, `make` | To build the C fixtures in `examples/`. On Ubuntu: `sudo apt-get install gcc make`. |
| `rustup` | The toolchain is pinned in `rust-toolchain.toml` (Rust 1.97.0 with clippy and rustfmt); rustup installs it the first time `cargo` runs in the checkout. |
| ptrace on your own child processes | The default. See below. |
| `curl`, a browser | Only for `chronos ui`. |
| `gdb`, `python3` | Only for the optional independent cross-check in [EVIDENCE.md](EVIDENCE.md). |
| `node` | Only for `make host-check` and the optional browser tests in `ui/tests/`. |

Dependencies are taken from the committed `Cargo.lock`; the Makefile and CI
pass `--locked` to every cargo command, so a build fails rather than picking
different versions.

### ptrace

Chronos starts the program it debugs and traces that child. This needs no root
and no change to the machine:

- Yama `kernel.yama.ptrace_scope` 0 or 1 (1 is the Ubuntu default) allows a
  process to trace its own children. Check with
  `cat /proc/sys/kernel/yama/ptrace_scope`. The emulated guest in the table
  below has 1.
- Do not disable host protections to run Chronos. If ptrace is refused,
  Chronos prints what it found and where to look.
- In a container, ptrace is a requirement of the container, not of the host:
  the container needs the `SYS_PTRACE` capability, for example
  `docker run --cap-add=SYS_PTRACE ...`. Running Chronos in a container is
  not tested by this project.

## Option A: an ARM64 Linux machine or cloud instance

Any AArch64 Linux machine: an ARM server or cloud instance, an ARM laptop
running Linux, a single-board computer with a 64-bit OS.

```sh
git clone https://github.com/sheehanlloyd/chronos.git
cd chronos
make examples
cargo build --locked
make verify            # all required lanes; logs in target/evidence/
```

Then the session in the [README](../README.md#try-it-start-in-replay-mode).

Status: the native-hardware run of this branch is **NOT RUN yet** (see the
table below). GitHub's hosted `ubuntu-24.04-arm` runner is this kind of
machine, and the CI workflow runs `make verify`'s lanes there.

## Option B: Apple Silicon Mac

macOS itself is not supported. Run an ARM64 Linux virtual machine and work
inside it. The Mac's CPU is AArch64, so such a VM uses hardware
virtualisation rather than emulation. Mainstream ways to get one are UTM, Lima,
Multipass and Parallels, with an Ubuntu 24.04 ARM64 image. **None of these
has been tested by this project**; any of them should do as long as the guest
is ARM64 Linux (check with `uname -sm`, which must print `Linux aarch64`).

Inside the VM, install the prerequisites and follow Option A. To use
`chronos ui` from the Mac's browser, forward the port into the VM, e.g.
`ssh -L 47821:127.0.0.1:47821 <vm>`, and open the printed URL unchanged; the
server only accepts requests addressed to `127.0.0.1` or `localhost`.

## Option C: x86-64 host, full-system emulation

An x86-64 machine cannot run AArch64 code directly, so the whole ARM64 system
is emulated with `qemu-system-aarch64` (software emulation, "TCG"). Expect
guest code to run very roughly 10 to 20 times slower than native. This is the
setup that produced all of this branch's evidence so far. In outline:

1. Install QEMU's AArch64 system emulator and UEFI firmware on the host
   (Debian/Ubuntu packages `qemu-system-arm`, `qemu-efi-aarch64`,
   `qemu-utils`).
2. Download an Ubuntu 24.04 ARM64 cloud image and create a disk backed by it
   (`qemu-img create -f qcow2 -F qcow2 -b <image> disk.qcow2 20G`). Prepare
   a cloud-init seed image with your ssh key.
3. Boot it, for example:

   ```sh
   qemu-system-aarch64 -M virt -cpu max -smp 4 -m 6G -accel tcg,thread=multi \
     -bios /usr/share/qemu-efi-aarch64/QEMU_EFI.fd \
     -drive if=virtio,format=qcow2,file=disk.qcow2 \
     -drive if=virtio,format=raw,file=seed.iso,readonly=on \
     -netdev user,id=n0,hostfwd=tcp:127.0.0.1:2222-:22 \
     -device virtio-net-pci,netdev=n0 -display none
   ```

   The first boot takes a few minutes under emulation.
4. `ssh -p 2222 <user>@127.0.0.1`, install `gcc make` and rustup in the
   guest, clone the repository there and follow Option A. Building Rust
   inside an emulated guest is slow (expect tens of minutes).

A faster variant, and the one used for this branch, keeps the Rust build on
the x86-64 host: install the `aarch64-unknown-linux-gnu` Rust target and an
AArch64 cross linker (`gcc-aarch64-linux-gnu`), build with
`cargo build --target aarch64-unknown-linux-gnu` and
`cargo test --no-run --target aarch64-unknown-linux-gnu`, share the checkout
into the guest at the same path, build `examples/` in the guest with its own
gcc, and run the cross-built test executables and `chronos` there. Note what
this variant does not cover: it does not run `make verify` itself, because
the guest has no Rust toolchain; it runs the same cargo test executables and
tool binaries that the lanes run.

User-mode emulation (`qemu-aarch64` running a single binary on an x86-64
kernel) is not a substitute: Chronos needs an AArch64 kernel's ptrace.

## Checks that run on any Linux host

```sh
make host-check
```

runs, without ptrace or AArch64: the formatting check; the tests of
`chronos-server` (HTTP/WebSocket contract against the mock backend),
`chronos-tests`, `chronos-fuzz` and `chronos-bench` (the evidence tooling's
own tests); a syntax check of `ui/dist/app.js`; and a check that building
the workspace is refused with the documented message. It records and replays
nothing and is not evidence about the debugger.

## If you cannot run it

- The screen recording [img/live-reverse-demo.webm](img/live-reverse-demo.webm)
  and the screenshots in [img/](img/README.md) show a real session (captured
  from the emulated guest described below).
- [EVIDENCE.md](EVIDENCE.md) describes each check and what it does and does
  not look at.
- CI keeps each run's lane logs and `versions.txt` as downloadable artifacts.

## Tested configurations

Only configurations that were actually run are listed. "All tests" means
every cargo test executable of the workspace (`cargo test --workspace`,
including doc tests). Which commit each run belongs to and how it ended is in
[RELEASE_NOTES.md](RELEASE_NOTES.md#what-was-run-for-this-draft); lane
results and numbers are in [EVIDENCE.md](EVIDENCE.md).

| Configuration | What was run | Result |
|---|---|---|
| **Emulated ARM64 guest.** Ubuntu 24.04 ARM64, kernel 6.8.0-155-generic, glibc 2.39, gcc 13.3.0, `ptrace_scope` 1, under QEMU 8.2.2 full-system software emulation (TCG, `-cpu max`, 4 CPUs, 6 GB) on an x86-64 host. Rust 1.97.0 on the host, cross-compiled to `aarch64-unknown-linux-gnu` (the variant under Option C). **Not ARM64 hardware.** | This branch: all tests; the README sessions (`chronos replay`, `chronos ui`, the refusals); the screenshots and clip in `docs/img/`; a fresh-clone build and partial test run. | See [RELEASE_NOTES.md](RELEASE_NOTES.md#what-was-run-for-this-draft) and [EVIDENCE.md](EVIDENCE.md) |
| **x86-64 Linux host** of that guest: Ubuntu 24.04, gcc 13.3.0, glibc 2.39, Rust 1.97.0, node 22. | `make host-check` | See [RELEASE_NOTES.md](RELEASE_NOTES.md#what-was-run-for-this-draft) |
| **GitHub-hosted `ubuntu-24.04-arm` runner** (native ARM64), commit `e91fbd7` (the state before this branch's rework). | `make verify` as it was at that commit. | The CI job reported success. Its logs can no longer be retrieved, and the kernel, compiler and toolchain versions of that run were not captured independently. |
| **Native ARM64 hardware, this branch.** | **NOT RUN yet on native hardware for this branch.** | None. The first CI run of this branch on `ubuntu-24.04-arm` will be recorded in [EVIDENCE.md](EVIDENCE.md) and in the pull request, with its artifacts. |

Not tested at all: kernels other than 6.8; distributions other than Ubuntu
24.04; compilers other than gcc 13.3; musl; containers; any VM product on
Apple Silicon; real ARM64 hardware for this branch.

What emulation can and cannot show: an instruction-accurate emulator executes
the same instructions and the guest kernel is a real AArch64 Linux kernel, so
ptrace, single-stepping and `clone` behave as that kernel implements them.
What it cannot show is anything that depends on real hardware: single-step
timing, cache behaviour (Chronos patches code only through the kernel, which
is responsible for cache maintenance), pointer-authentication behaviour of a
specific CPU, or performance. Timings measured under emulation do not
transfer to hardware.
