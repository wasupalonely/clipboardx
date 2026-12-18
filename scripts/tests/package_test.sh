#!/usr/bin/env bash
# Tests scripts/package.sh with a stand-in binary (CLIPBOARDX_BINARY), writing into a
# temporary output directory, so no build runs and nothing in the repository changes.
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
scratch="$(mktemp -d)"
trap 'rm -rf "$scratch"' EXIT
failures=0

fail() {
    echo "FAIL: $1" >&2
    failures=$((failures + 1))
}

version="$(sed -n 's/^version = "\(.*\)"$/\1/p' "$repo_root/Cargo.toml" | head -n 1)"
fake_binary="$scratch/clipboardx"
printf '#!/bin/sh\necho fake clipboardx\n' > "$fake_binary"
chmod 755 "$fake_binary"

CLIPBOARDX_BINARY="$fake_binary" DIST_DIR="$scratch/dist" \
    bash "$repo_root/scripts/package.sh" > "$scratch/out.txt"

tarball="$scratch/dist/clipboardx-$version-x86_64-linux.tar.gz"
echo "case: the tarball holds the binary, the installer and the README"
if [[ -f "$tarball" ]]; then
    listing="$(tar -tzf "$tarball" | sort)"
    expected="$(printf '%s\n' \
        "clipboardx-$version-x86_64-linux/" \
        "clipboardx-$version-x86_64-linux/README.md" \
        "clipboardx-$version-x86_64-linux/clipboardx" \
        "clipboardx-$version-x86_64-linux/install.sh" | sort)"
    [[ "$listing" == "$expected" ]] || fail "unexpected tarball contents:
$listing"
    mkdir "$scratch/extracted"
    tar -xzf "$tarball" -C "$scratch/extracted"
    for executable in clipboardx install.sh; do
        [[ -x "$scratch/extracted/clipboardx-$version-x86_64-linux/$executable" ]] \
            || fail "$executable is not executable in the tarball"
    done
else
    fail "missing $tarball"
fi

echo "case: the output names what was written"
grep -qF "$tarball" "$scratch/out.txt" || fail "output does not name the tarball"

echo "case: a missing binary is reported"
if CLIPBOARDX_BINARY="$scratch/nope" DIST_DIR="$scratch/dist2" \
    bash "$repo_root/scripts/package.sh" > /dev/null 2> "$scratch/err.txt"; then
    fail "packaging a missing binary should fail"
fi
grep -qF "binary not found: $scratch/nope" "$scratch/err.txt" || fail "unclear missing-binary error"

if ((failures > 0)); then
    echo "$failures assertion(s) failed" >&2
    exit 1
fi
echo "all package tests passed"
