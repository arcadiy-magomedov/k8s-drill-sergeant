#!/usr/bin/env bash
set -euo pipefail

if [ ! -f "$HOME/.cargo/env" ]; then
    printf 'Rust is missing in WSL. Install it with rustup, then rerun this launcher.\n' >&2
    exit 1
fi

. "$HOME/.cargo/env"
export PATH="$HOME/.cargo/bin:$HOME/.local/bin:$PATH"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/.cache/k8s-drill-sergeant/target}"
exec cargo run --quiet --locked --release -- "$@"
