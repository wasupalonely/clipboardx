#!/usr/bin/env bash
# Builds the release binary and writes the Linux release artifacts to dist/:
#   clipboardx-<version>-x86_64-linux.tar.gz   binary + install.sh + README
#
# CLIPBOARDX_BINARY=<path>  package this binary instead of building one
# DIST_DIR=<dir>            write the artifacts here instead of dist/
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
dist_dir="${DIST_DIR:-$repo_root/dist}"
version="$(sed -n 's/^version = "\(.*\)"$/\1/p' "$repo_root/Cargo.toml" | head -n 1)"
[[ -n "$version" ]] || { echo "package.sh: no version in Cargo.toml" >&2; exit 1; }

die() {
    echo "package.sh: $1" >&2
    exit 1
}

release_binary() {
    if [[ -n "${CLIPBOARDX_BINARY:-}" ]]; then
        [[ -f "$CLIPBOARDX_BINARY" ]] || die "binary not found: $CLIPBOARDX_BINARY"
        echo "$CLIPBOARDX_BINARY"
        return
    fi
    cargo build --release --locked --manifest-path "$repo_root/Cargo.toml" >&2
    echo "$repo_root/target/release/clipboardx"
}

build_tarball() {
    local binary="$1" staging="$2"
    local name="clipboardx-$version-x86_64-linux"
    mkdir -p "$staging/$name"
    install -m 755 "$binary" "$staging/$name/clipboardx"
    install -m 755 "$repo_root/scripts/install.sh" "$staging/$name/install.sh"
    install -m 644 "$repo_root/README.md" "$staging/$name/README.md"
    # Fixed owner and order, so the archive does not leak the builder's user name.
    tar --owner=0 --group=0 --numeric-owner --sort=name \
        -czf "$dist_dir/$name.tar.gz" -C "$staging" "$name"
    echo "$dist_dir/$name.tar.gz"
}

binary="$(release_binary)"
mkdir -p "$dist_dir"
staging="$(mktemp -d)"
trap 'rm -rf "$staging"' EXIT

echo "wrote $(build_tarball "$binary" "$staging")"
