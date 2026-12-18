#!/usr/bin/env bash
# Tests scripts/install.sh against a throwaway HOME and a fake systemctl, so nothing
# on the machine running the tests is installed, started or removed.
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
failures=0

fail() {
    echo "FAIL: $1" >&2
    failures=$((failures + 1))
}

assert_file() { [[ -f "$1" ]] || fail "expected file $1"; }
assert_no_file() { [[ ! -e "$1" ]] || fail "expected $1 to be gone"; }
assert_contains() { grep -qF -- "$2" "$1" || fail "expected '$2' in $1"; }
assert_not_contains() { ! grep -qF -- "$2" "$1" || fail "did not expect '$2' in $1"; }

# A package directory laid out like the tarball, with a stand-in binary.
make_package() {
    local package_dir="$1"
    mkdir -p "$package_dir"
    cp "$repo_root/scripts/install.sh" "$package_dir/install.sh"
    printf '#!/bin/sh\necho fake clipboardx\n' > "$package_dir/clipboardx"
    chmod 755 "$package_dir/clipboardx"
}

# A systemctl that only records its arguments, one call per line.
make_fake_systemctl() {
    local bin_dir="$1" log="$2"
    mkdir -p "$bin_dir"
    cat > "$bin_dir/systemctl" <<EOF
#!/bin/sh
echo "\$*" >> "$log"
EOF
    chmod 755 "$bin_dir/systemctl"
}

run_case() {
    local name="$1"
    shift
    scratch="$(mktemp -d)"
    export HOME="$scratch/home"
    mkdir -p "$HOME"
    log="$scratch/systemctl.log"
    : > "$log"
    make_fake_systemctl "$scratch/bin" "$log"
    make_package "$scratch/package"
    PATH="$scratch/bin:/usr/bin:/bin"
    export PATH
    echo "case: $name"
    "$@"
    rm -rf "$scratch"
}

installs_binary_and_unit_then_starts_the_service() {
    bash "$scratch/package/install.sh" > "$scratch/out.txt"

    local binary="$HOME/.local/bin/clipboardx"
    local unit="$HOME/.config/systemd/user/clipboardx.service"
    assert_file "$binary"
    [[ -x "$binary" ]] || fail "binary is not executable"
    assert_file "$unit"
    assert_contains "$unit" "ExecStart=%h/.local/bin/clipboardx daemon"
    assert_contains "$unit" "WantedBy=graphical-session.target"
    assert_contains "$log" "--user daemon-reload"
    assert_contains "$log" "--user enable clipboardx.service"
    assert_contains "$log" "--user restart clipboardx.service"
    assert_contains "$scratch/out.txt" "clipboardx installed"
}

warns_when_the_bin_directory_is_not_on_path() {
    bash "$scratch/package/install.sh" > "$scratch/out.txt"

    assert_contains "$scratch/out.txt" "$HOME/.local/bin is not on your PATH"
}

warns_about_wayland_sessions() {
    XDG_SESSION_TYPE=wayland bash "$scratch/package/install.sh" > "$scratch/out.txt"

    assert_contains "$scratch/out.txt" "needs an X11 session"
}

reinstalling_replaces_the_binary() {
    bash "$scratch/package/install.sh" > /dev/null
    printf '#!/bin/sh\necho newer\n' > "$scratch/package/clipboardx"

    bash "$scratch/package/install.sh" > /dev/null

    assert_contains "$HOME/.local/bin/clipboardx" "echo newer"
}

uninstall_removes_binary_and_unit_but_keeps_history_and_config() {
    bash "$scratch/package/install.sh" > /dev/null
    mkdir -p "$HOME/.local/share/clipboardx" "$HOME/.config/clipboardx"
    echo history > "$HOME/.local/share/clipboardx/history.db"
    echo config > "$HOME/.config/clipboardx/config.toml"
    : > "$log"

    bash "$scratch/package/install.sh" --uninstall > "$scratch/out.txt"

    assert_no_file "$HOME/.local/bin/clipboardx"
    assert_no_file "$HOME/.config/systemd/user/clipboardx.service"
    assert_contains "$log" "--user disable --now clipboardx.service"
    assert_contains "$log" "--user daemon-reload"
    assert_file "$HOME/.local/share/clipboardx/history.db"
    assert_file "$HOME/.config/clipboardx/config.toml"
    assert_contains "$scratch/out.txt" "history and settings were kept"
}

uninstall_still_removes_the_binary_when_systemd_is_unreachable() {
    bash "$scratch/package/install.sh" > /dev/null
    printf '#!/bin/sh\nexit 1\n' > "$scratch/bin/systemctl"

    bash "$scratch/package/install.sh" --uninstall > /dev/null 2>&1 || true

    assert_no_file "$HOME/.local/bin/clipboardx"
    assert_no_file "$HOME/.config/systemd/user/clipboardx.service"
}

uninstalling_twice_is_not_an_error() {
    bash "$scratch/package/install.sh" --uninstall > /dev/null
}

unknown_option_is_refused() {
    if bash "$scratch/package/install.sh" --bogus > /dev/null 2> "$scratch/err.txt"; then
        fail "--bogus should fail"
    fi
    assert_contains "$scratch/err.txt" "unknown option: --bogus"
    assert_no_file "$HOME/.local/bin/clipboardx"
    assert_not_contains "$log" "enable"
}

missing_binary_is_refused_before_installing_anything() {
    rm "$scratch/package/clipboardx"

    if bash "$scratch/package/install.sh" > /dev/null 2> "$scratch/err.txt"; then
        fail "install without a binary should fail"
    fi
    assert_contains "$scratch/err.txt" "clipboardx binary not found next to install.sh"
    assert_no_file "$HOME/.config/systemd/user/clipboardx.service"
}

run_case "installs binary and unit, then starts the service" installs_binary_and_unit_then_starts_the_service
run_case "warns when ~/.local/bin is not on PATH" warns_when_the_bin_directory_is_not_on_path
run_case "warns about Wayland sessions" warns_about_wayland_sessions
run_case "reinstalling replaces the binary" reinstalling_replaces_the_binary
run_case "uninstall keeps history and config" uninstall_removes_binary_and_unit_but_keeps_history_and_config
run_case "uninstall without systemd removes the binary" uninstall_still_removes_the_binary_when_systemd_is_unreachable
run_case "uninstalling twice is not an error" uninstalling_twice_is_not_an_error
run_case "unknown option is refused" unknown_option_is_refused
run_case "missing binary is refused" missing_binary_is_refused_before_installing_anything

if ((failures > 0)); then
    echo "$failures assertion(s) failed" >&2
    exit 1
fi
echo "all install tests passed"
