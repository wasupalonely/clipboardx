#!/usr/bin/env bash
# Builds the release binary and writes the Linux release artifacts to dist/:
#   clipboardx-<version>-x86_64-linux.tar.gz   binary + install.sh + README
#   clipboardx_<version>_amd64.deb             for Debian and Ubuntu
#
# CLIPBOARDX_BINARY=<path>  package this binary instead of building one
# DIST_DIR=<dir>            write the artifacts here instead of dist/
# DEB_MAINTAINER=<text>     the .deb's Maintainer field ("Name <email>")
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
    install -d -m 755 "$staging/$name"
    install -m 755 "$binary" "$staging/$name/clipboardx"
    install -m 755 "$repo_root/scripts/install.sh" "$staging/$name/install.sh"
    install -m 644 "$repo_root/README.md" "$staging/$name/README.md"
    install -m 644 "$repo_root/LICENSE" "$staging/$name/LICENSE"
    # Fixed owner and order, so the archive does not leak the builder's user name.
    tar --owner=0 --group=0 --numeric-owner --sort=name \
        -czf "$dist_dir/$name.tar.gz" -C "$staging" "$name"
    echo "$dist_dir/$name.tar.gz"
}

# Loaded with dlopen by the window (GL/EGL, X11, xkbcommon) or run (fc-match), so the
# linker cannot see them; dpkg would install the binary without them otherwise.
runtime_packages="libgcc-s1, libgl1, libegl1, libx11-6, libx11-xcb1, libxcb1, libxcursor1, libxi6, libxkbcommon0, libxkbcommon-x11-0, libxrender1, fontconfig"

# The newest glibc symbol version the binary uses: older systems cannot run it.
minimum_glibc() {
    objdump -T "$1" | grep -oE 'GLIBC_[0-9]+(\.[0-9]+)+' | sed 's/GLIBC_//' | sort -uV | tail -n 1
}

build_deb() {
    local binary="$1" root="$2/deb"
    local deb="$dist_dir/clipboardx_${version}_amd64.deb"
    local glibc
    glibc="$(minimum_glibc "$binary")"
    [[ -n "$glibc" ]] || die "cannot read the glibc version required by $binary"

    install -D -m 755 "$binary" "$root/usr/bin/clipboardx"
    install -D -m 644 "$repo_root/README.md" "$root/usr/share/doc/clipboardx/README.md"
    # Debian's machine-readable copyright format, with the license text inline.
    {
        echo "Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/"
        echo "Upstream-Name: clipboardx"
        echo ""
        echo "Files: *"
        echo "Copyright: $(sed -n 's/^Copyright (c) //p' "$repo_root/LICENSE")"
        echo "License: MIT"
        sed -n '/^Permission is hereby granted/,$p' "$repo_root/LICENSE" \
            | sed 's/^$/./; s/^/ /'
    } > "$root/usr/share/doc/clipboardx/copyright"
    chmod 644 "$root/usr/share/doc/clipboardx/copyright"
    install -d "$root/usr/lib/systemd/user" "$root/DEBIAN"
    cat > "$root/usr/lib/systemd/user/clipboardx.service" <<'EOF'
[Unit]
Description=clipboardx clipboard history daemon
PartOf=graphical-session.target
After=graphical-session.target

[Service]
ExecStart=/usr/bin/clipboardx daemon
Restart=on-failure
RestartSec=5

[Install]
WantedBy=graphical-session.target
EOF
    chmod 644 "$root/usr/lib/systemd/user/clipboardx.service"

    cat > "$root/DEBIAN/control" <<EOF
Package: clipboardx
Version: $version
Architecture: amd64
Maintainer: ${DEB_MAINTAINER:-clipboardx maintainers <noreply@localhost>}
Installed-Size: $(du -sk --exclude=DEBIAN "$root" | cut -f1)
Depends: libc6 (>= $glibc), $runtime_packages
Recommends: gnome-keyring | keepassxc
Section: utils
Priority: optional
Description: clipboard history for X11 with a fuzzy picker
 A daemon records what you copy, encrypted at rest, and a picker (window or
 terminal) finds and pastes it again. Needs an X11 session and a Secret
 Service provider such as GNOME Keyring for the encryption key.
EOF

    # Enabling for every user only creates links; each session starts the daemon at
    # its next login, so no running session is touched by the install.
    cat > "$root/DEBIAN/postinst" <<'EOF'
#!/bin/sh
set -e
if [ "$1" = "configure" ]; then
    systemctl --global enable clipboardx.service >/dev/null 2>&1 || true
fi
EOF
    cat > "$root/DEBIAN/prerm" <<'EOF'
#!/bin/sh
set -e
if [ "$1" = "remove" ]; then
    systemctl --global disable clipboardx.service >/dev/null 2>&1 || true
fi
EOF
    chmod 755 "$root/DEBIAN/postinst" "$root/DEBIAN/prerm"

    dpkg-deb --root-owner-group --build "$root" "$deb" > /dev/null
    echo "$deb"
}

binary="$(release_binary)"
mkdir -p "$dist_dir"
staging="$(mktemp -d)"
trap 'rm -rf "$staging"' EXIT

echo "wrote $(build_tarball "$binary" "$staging")"
echo "wrote $(build_deb "$binary" "$staging")"
