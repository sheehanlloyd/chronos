#!/usr/bin/env bash
# Install exactly the Rust toolchain named in rust-toolchain.toml and check
# that it is the one in use. For CI; on a developer machine rustup does the
# same thing by itself the first time cargo runs in this directory.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

version=$(sed -n 's/^channel *= *"\(.*\)"/\1/p' rust-toolchain.toml)
if [ -z "$version" ]; then
    echo "could not read the channel from rust-toolchain.toml" >&2
    exit 1
fi

if ! command -v rustup >/dev/null 2>&1; then
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs |
        sh -s -- -y --profile minimal --default-toolchain none
    export PATH="$HOME/.cargo/bin:$PATH"
    if [ -n "${GITHUB_PATH:-}" ]; then
        echo "$HOME/.cargo/bin" >>"$GITHUB_PATH"
    fi
fi

rustup toolchain install "$version" --profile minimal \
    --component clippy --component rustfmt --no-self-update

actual=$(rustc --version | cut -d' ' -f2)
if [ "$actual" != "$version" ]; then
    echo "rustc is $actual but rust-toolchain.toml pins $version" >&2
    exit 1
fi
echo "rust toolchain: $(rustc --version)"
