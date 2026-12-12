#!/bin/bash
set -euo pipefail

adl_macos_root="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

adl_rust_target() {
    case "$1" in
        arm64) echo aarch64-apple-darwin ;;
        x86_64) echo x86_64-apple-darwin ;;
        *) echo "Unsupported macOS helper architecture: $1" >&2; return 2 ;;
    esac
}

# adl_build_rust <arm64|x86_64> <cargo-target-directory> [binary]
# Builds one release binary of the Rust crate for the requested architecture.
adl_build_rust() {
    local target binary="${3:-adl-macos-ax-helper}"
    target="$(adl_rust_target "$1")"
    MACOSX_DEPLOYMENT_TARGET=14.0 cargo build --locked --release \
        --manifest-path "$adl_macos_root/rust/Cargo.toml" --target "$target" --target-dir "$2" --bin "$binary"
}

# adl_build_helper <arm64|x86_64> <helper-path> <cargo-target-directory>
# The helper is a single Rust executable; the output path and the cargo target
# directory are the same ones the Swift build used.
adl_build_helper() {
    local arch="$1" output="$2" rust_build="$3" target
    target="$(adl_rust_target "$arch")"
    adl_build_rust "$arch" "$rust_build"
    mkdir -p "$(dirname "$output")"
    cp "$rust_build/$target/release/adl-macos-ax-helper" "$output"
    chmod 755 "$output"
}

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
    if [[ $# != 3 ]]; then
        echo "Usage: $0 <arm64|x86_64> <helper-path> <cargo-target-directory>" >&2
        exit 2
    fi
    adl_build_helper "$@"
fi
