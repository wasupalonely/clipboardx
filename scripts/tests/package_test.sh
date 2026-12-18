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
# A real ELF, so the .deb's minimum libc version can be read from its symbols.
cp /usr/bin/true "$fake_binary"
chmod 755 "$fake_binary"

CLIPBOARDX_BINARY="$fake_binary" DIST_DIR="$scratch/dist" \
    bash "$repo_root/scripts/package.sh" > "$scratch/out.txt"

tarball="$scratch/dist/clipboardx-$version-x86_64-linux.tar.gz"
echo "case: the tarball holds the binary, the installer and the README"
if [[ -f "$tarball" ]]; then
    listing="$(tar -tzf "$tarball" | sort)"
    expected="$(printf '%s\n' \
        "clipboardx-$version-x86_64-linux/" \
        "clipboardx-$version-x86_64-linux/LICENSE" \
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

echo "case: the .deb installs the binary and a user service and declares its libraries"
deb="$scratch/dist/clipboardx_${version}_amd64.deb"
if [[ -f "$deb" ]]; then
    contents="$(dpkg-deb -c "$deb" | awk '{print $1, $6}')"
    for expected in \
        "-rwxr-xr-x ./usr/bin/clipboardx" \
        "-rw-r--r-- ./usr/lib/systemd/user/clipboardx.service" \
        "-rw-r--r-- ./usr/share/doc/clipboardx/README.md" \
        "-rw-r--r-- ./usr/share/doc/clipboardx/copyright"; do
        grep -qxF -- "$expected" <<< "$contents" || fail "deb lacks '$expected':
$contents"
    done
    dpkg-deb -c "$deb" | awk '{print $2}' | grep -qvx "root/root" \
        && fail "deb files are not owned by root"
    control="$(dpkg-deb -f "$deb")"
    for field in "Package: clipboardx" "Version: $version" "Architecture: amd64" \
        "Recommends: gnome-keyring | keepassxc"; do
        grep -qxF "$field" <<< "$control" || fail "control lacks '$field'"
    done
    depends="$(dpkg-deb -f "$deb" Depends)"
    grep -qE '^libc6 \(>= 2\.[0-9]+\)' <<< "$depends" || fail "Depends lacks a versioned libc6: $depends"
    for library in libgcc-s1 libgl1 libegl1 libx11-6 libx11-xcb1 libxcb1 libxcursor1 \
        libxi6 libxkbcommon0 libxkbcommon-x11-0 libxrender1 fontconfig; do
        grep -qE "(^|, )$library(,|$)" <<< "$depends" || fail "Depends lacks $library"
    done
    mkdir "$scratch/deb"
    dpkg-deb -R "$deb" "$scratch/deb"
    grep -qxF "ExecStart=/usr/bin/clipboardx daemon" "$scratch/deb/usr/lib/systemd/user/clipboardx.service" \
        || fail "service does not start /usr/bin/clipboardx"
    for script in postinst prerm; do
        [[ -x "$scratch/deb/DEBIAN/$script" ]] || fail "$script is missing or not executable"
    done
    grep -qF "systemctl --global enable clipboardx.service" "$scratch/deb/DEBIAN/postinst" \
        || fail "postinst does not enable the user service"
    grep -qF "systemctl --global disable clipboardx.service" "$scratch/deb/DEBIAN/prerm" \
        || fail "prerm does not disable the user service"
    grep -qF "$deb" "$scratch/out.txt" || fail "output does not name the .deb"
else
    fail "missing $deb"
fi

if ((failures > 0)); then
    echo "$failures assertion(s) failed" >&2
    exit 1
fi
echo "all package tests passed"
