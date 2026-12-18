#!/usr/bin/env bash
# Installs clipboardx for the current user, without root: the binary goes to
# ~/.local/bin and a systemd user service starts the daemon with the desktop session.
#
#   ./install.sh               install, or upgrade an existing install
#   ./install.sh --uninstall   remove the binary and the service; history and
#                              settings stay in ~/.local/share/clipboardx and
#                              ~/.config/clipboardx
set -euo pipefail

package_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
bin_dir="$HOME/.local/bin"
binary="$bin_dir/clipboardx"
unit_dir="$HOME/.config/systemd/user"
unit="$unit_dir/clipboardx.service"
service="clipboardx.service"

die() {
    echo "install.sh: $1" >&2
    exit 1
}

write_unit() {
    mkdir -p "$unit_dir"
    # %h is the user's home: the unit keeps working if the home directory moves.
    cat > "$unit" <<'EOF'
[Unit]
Description=clipboardx clipboard history daemon
PartOf=graphical-session.target
After=graphical-session.target

[Service]
ExecStart=%h/.local/bin/clipboardx daemon
Restart=on-failure
RestartSec=5

[Install]
WantedBy=graphical-session.target
EOF
}

warn_about_environment() {
    case ":$PATH:" in
        *":$bin_dir:"*) ;;
        *) echo "note: $bin_dir is not on your PATH; add it to run 'clipboardx' from a terminal." ;;
    esac
    if [[ "${XDG_SESSION_TYPE:-}" == "wayland" ]]; then
        echo "note: clipboardx needs an X11 session; under Wayland the shortcut and paste do not work."
    fi
}

install() {
    [[ -f "$package_dir/clipboardx" ]] || die "clipboardx binary not found next to install.sh"

    mkdir -p "$bin_dir"
    # Copied to a temporary name and renamed, so a running daemon keeps its old binary
    # until it restarts instead of seeing a half-written file.
    cp "$package_dir/clipboardx" "$binary.new"
    chmod 755 "$binary.new"
    mv -f "$binary.new" "$binary"
    write_unit

    systemctl --user daemon-reload
    systemctl --user enable "$service"
    # restart also starts it when it was not running, and picks up an upgrade.
    systemctl --user restart "$service"

    echo "clipboardx installed: $binary"
    echo "The daemon is running; press Super+Shift+V to open the picker."
    warn_about_environment
}

uninstall() {
    # Files go first and systemd failures are only reported, so an unreachable user
    # bus (an ssh session, for example) never leaves half of clipboardx behind.
    rm -f "$binary"
    if [[ -f "$unit" ]]; then
        systemctl --user disable --now "$service" \
            || echo "note: could not stop the service; it stops at your next logout." >&2
        rm -f "$unit"
        systemctl --user daemon-reload || true
    fi
    echo "clipboardx removed; your history and settings were kept in"
    echo "  ~/.local/share/clipboardx and ~/.config/clipboardx"
}

case "${1:-}" in
    "") install ;;
    --uninstall) uninstall ;;
    *) die "unknown option: $1 (use --uninstall to remove clipboardx)" ;;
esac
