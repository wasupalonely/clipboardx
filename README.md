# clipboardx

A fast, private clipboard history for Linux (X11), written in Rust.

- Records every text and image you copy, deduplicated, newest first.
- Fuzzy search: typing `jsnfmt` finds `json format`.
- Detects the type of each entry and shows an icon: 📝 text, 📦 JSON, 🔗 URL, 🎨 color
  (with a swatch), 📁 path, 💻 code, 📷 image, 🔑 secret.
- Secrets (API keys, tokens, private keys, password manager copies) stay only in memory
  and expire after 30 seconds.
- History survives restarts, stored in a database only your user can read.

## Install

Requirements:
- Linux on x86_64 with glibc 2.35 or newer (Ubuntu 22.04, Debian 12 or later).
- An **X11 session**. Under Wayland the shortcut and paste do not work; on GNOME, pick
  "Ubuntu on Xorg" (or "GNOME on Xorg") on the login screen.
- A Secret Service provider for the encryption key, such as GNOME Keyring (already
  running on GNOME) or KeePassXC with its Secret Service integration turned on.

Download the files from the project's releases page and use **one** of the two ways.

**Debian or Ubuntu (.deb):**

```sh
sudo apt install ./clipboardx_<version>_amd64.deb
```

The daemon starts at your next login. To start it now:
`systemctl --user start clipboardx`. After an upgrade, restart it with
`systemctl --user restart clipboardx`. To remove it:
`systemctl --user stop clipboardx && sudo apt remove clipboardx`.

**Any distribution, without root (tarball):**

```sh
tar -xzf clipboardx-<version>-x86_64-linux.tar.gz
cd clipboardx-<version>-x86_64-linux
./install.sh
```

This puts the binary in `~/.local/bin` and starts the daemon now and at every login
(systemd user service). Run `./install.sh` again from a newer tarball to upgrade, and
`./install.sh --uninstall` to remove it.

Starting at login relies on your desktop activating systemd's
`graphical-session.target`, as GNOME and KDE Plasma do. With a bare window manager
(started with `startx`, for example), run `clipboardx daemon &` from your session's
startup file instead.

Either way, removing clipboardx keeps your history and settings in
`~/.local/share/clipboardx` and `~/.config/clipboardx`; delete those folders to erase them.

Once installed, press `Super+Shift+V` to open the picker.

### Build from source

```sh
cargo build --release
bash scripts/package.sh   # optional: writes the tarball and the .deb to dist/
```

## Usage

```sh
# 1. Start the daemon (keep it running; it records what you copy). Installed
#    copies run it for you as a systemd user service.
clipboardx daemon

# 2. Open the picker: in a small window, or inside the current terminal
clipboardx gui
clipboardx
```

The window (`clipboardx gui`) opens centered on the monitor under the mouse pointer,
without borders and above other windows. It closes after a choice, with `Esc`, or as soon
as you click elsewhere. It works like the terminal picker: same search, same keys, and a
click selects a row while a double click pastes it. Kinds show as small colored tags
instead of the terminal's emoji.

Search syntax (from the `nucleo` matcher): words separated by spaces must all match;
`^foo` matches at the start, `foo$` at the end, `'foo` requires the exact text, and `!foo`
excludes entries containing it. An all-lowercase query ignores case; any uppercase letter
makes it case-sensitive. Search looks at the first 1 KB of each entry.

In the picker: type to search, `↑`/`↓` (or `Ctrl+P`/`Ctrl+N`) to move, `Enter` to copy the
entry and paste it, `Alt+Enter` to only copy it, `Ctrl+U` to clear the search, `Ctrl+T` to
pin or unpin the entry, `Esc` to quit. All of these keys can be changed (see [Keys](#keys)).

`Tab` opens the actions of the selected entry. `Enter` applies the action and pastes the
result, `Alt+Enter` only copies it, and `Esc` goes back to the list. Which actions you see
depends on the entry:

| Entry | Actions |
|---|---|
| URL | cURL GET, cURL POST with a JSON body |
| JSON | format, minify (key order and numbers are kept) |
| any text | trim spaces, UPPERCASE, lowercase, base64 encode, base64 decode |

Images and secrets have no actions. If an action fails (for example, the text is not
valid base64), the picker says why and the clipboard is left as it was. The result is
added to the history like any other copy.

Pinned entries (marked `•`) are listed first and never removed: `history.max_entries`
counts only the entries that are not pinned. Secrets cannot be pinned, because they are
never stored.

### How `Enter` pastes

`Enter` puts the entry on the clipboard and then pastes it into the window you were using
before you opened the picker: once the picker's window closes and that window has the focus
again, the daemon types `Ctrl+V` there (`Ctrl+Shift+V` in terminals such as kitty, GNOME
Terminal or xterm), using the X server's XTEST extension.

- X11 cannot tell whether the focus is in a text field, so the shortcut is always typed.
  Where `Ctrl+V` does nothing, the entry simply stays on the clipboard. Where it means
  something else (a file manager pastes files with it), use `Alt+Enter` instead.
- If the focus does not leave the picker's window within 1.5 seconds, for example
  because you ran the picker inside a terminal that stays open, nothing is pasted.
- `Alt+Enter` and not `Shift+Enter`: most terminals send the same key for `Enter` and
  `Shift+Enter`.

Images show up as `📷 image 1920×1080` (search for `image` to list them all). When one is
selected, the preview pane shows its thumbnail: as a real picture in terminals that support
the Kitty, Sixel or iTerm2 graphics protocols (Kitty, WezTerm, Konsole, foot, iTerm2…), and
as colored unicode half-blocks elsewhere, such as GNOME Terminal. `Enter` on an image copies
the image itself, ready to paste into any program that accepts pictures.

| Command | What it does |
|---|---|
| `clipboardx` / `clipboardx pick` | Open the history picker in the terminal |
| `clipboardx gui` | Open the history picker in a small window |
| `clipboardx daemon` | Watch the clipboard and record history |
| `clipboardx help` | Show usage |

### Start the daemon automatically (systemd)

The .deb and `install.sh` set this up for you. When running a binary you built
yourself, save this as `~/.config/systemd/user/clipboardx.service`, with the path to your
binary:

```ini
[Unit]
Description=clipboardx clipboard history daemon
PartOf=graphical-session.target
After=graphical-session.target

[Service]
ExecStart=/path/to/clipboardx daemon
Restart=on-failure
RestartSec=5

[Install]
WantedBy=graphical-session.target
```

Then run `systemctl --user enable --now clipboardx`. Its log is in
`journalctl --user -u clipboardx`; after rebuilding, run `systemctl --user restart clipboardx`.

### Open the picker with a keyboard shortcut

While the daemon runs, `Super+Shift+V` opens the picker window from any program. The
daemon registers the key itself, so it works on any X11 desktop without setting it up
there. Change it or turn it off with `keys.open_picker` (see [Keys](#keys)); if another
program already uses the key, the daemon log says so and everything else keeps working.

To use your desktop's own shortcuts instead (for example to open the terminal picker),
set `open_picker = ""` and add a custom shortcut there with one of these commands. On
GNOME: Settings → Keyboard → Keyboard Shortcuts → Custom Shortcuts.

```sh
/path/to/clipboardx gui
gnome-terminal --title=clipboardx -- /path/to/clipboardx pick
kitty --class clipboardx --title clipboardx /path/to/clipboardx pick
```

Use absolute paths: shortcuts do not always see the `PATH` of your shell. `Super+V` is
already taken by GNOME's notification list.

## Configuration

Created on first run at `~/.config/clipboardx/config.toml`:

| Setting | Default | Allowed |
|---|---|---|
| `history.max_entries` | 100 | 1 – 10000 |
| `history.max_entry_size_kb` | 1024 | 1 – 10240 |
| `history.max_image_size_kb` | 5120 | 1 – 51200 |
| `daemon.watch_interval_ms` | 100 | 50 – 2000 |
| `secrets.ttl_seconds` | 30 | 5 – 600 |

Values outside the allowed range are adjusted to the nearest limit with a warning.
A misspelled setting stops the daemon with an error pointing at the line.

### Privacy

Three `[history]` settings keep things out of the history:

```toml
[history]
ignore_apps = ["keepassxc"]         # WM_CLASS of the focused window when copying
ignore_patterns = ['^\d{16}$']      # regular expressions; matching texts are skipped
store_images = false                # do not store copied images (default true)
```

`ignore_apps` compares either WM_CLASS name of the window that has the focus when the
copy happens, in any case; `xprop WM_CLASS` and a click on a window shows them. It
applies to every copy made there, also an entry picked from the history while that app
has the focus, which then stays where it was in the list. `ignore_patterns` match
anywhere in the text (use `^` and `$` for the whole text); an invalid pattern stops the
daemon with an error naming it. Skipped copies are logged without their text.

### Appearance

The `[appearance]` section sets the look of the picker window; nothing is read from
any terminal's configuration:

```toml
[appearance]
theme = "terminal"        # dark (default), light or terminal
font = "JetBrains Mono"   # an installed family, or a file such as "~/fonts/Iosevka.ttf"
font_size = 15            # 8 to 40
monospace = true          # optional; the terminal theme already is
width = 720               # pixels, 320 to 3000
height = 460              # pixels, 200 to 2000

[appearance.colors]       # each optional, #rrggbb or #rgb
background = "#0c0c0c"
text = "#d0d0d0"
muted = "#808080"         # ages, counts and the help line
accent = "#ffaf00"        # the search text
selection = "#1f3a1f"     # the highlighted row
border = "#303030"
```

Font families are looked up with fontconfig (`fc-match`). A font that is not installed
or cannot be read is reported in the window, which then uses the built-in font. An
unknown theme or a malformed color stops the daemon with an error naming the setting;
the pickers still open with the default look and say why.

### Keys

`open_picker` is the global hotkey that opens the picker window (default
`Super+Shift+V`; `""` turns it off). It needs `Ctrl`, `Alt` or `Super`, except `F1`–`F12`,
so it never takes plain typing away from other programs.

The rest of the `[keys]` section sets what each key does in the picker, in the window and in the
terminal alike. Each setting takes one key or a list, and an empty list `[]` leaves a
command without a key:

```toml
[keys]
open_picker = "Super+Shift+V"
paste = "Enter"
copy_only = "Alt+Enter"
up = ["Up", "Ctrl+P"]
down = ["Down", "Ctrl+N"]
clear_search = "Ctrl+U"
close = ["Esc", "Ctrl+C"]
pin = "Ctrl+T"
actions = "Tab"
```

Write keys as `Modifier+...+Key`, with the modifiers `Ctrl`, `Alt` and `Shift` and the
keys `a`–`z`, `0`–`9`, `Enter`, `Esc`, `Tab`, `Space`, `Backspace`, `Delete`, `Insert`,
`Home`, `End`, `PageUp`, `PageDown`, `Up`, `Down`, `Left`, `Right` and `F1`–`F12`.
Letters, digits and `Space` need `Ctrl`, because without it they type into the search.
The same key cannot do two things. Most terminals cannot tell `Shift+Enter` from `Enter`;
the window can. An invalid key stops the daemon with an error naming the setting; the
pickers still open, with the default keys, and say why.

## Secrets

Some copies are treated as secrets:

- **Token patterns** found anywhere in the copied text: AWS access key ids
  (`AKIA…`/`ASIA…`), PEM private keys (`-----BEGIN … PRIVATE KEY-----`), JWTs, GitHub
  tokens (`ghp_`, `gho_`, `ghu_`, `ghs_`, `ghr_`, `github_pat_`), Slack tokens
  (`xoxa-`, `xoxb-`, `xoxp-`, `xoxr-`, `xoxs-`) and `sk-…` API keys.
- **Password manager hint**: KeePassXC and other password managers mark what they copy
  with the clipboard target `x-kde-passwordManagerHint: secret`; clipboardx honors it.

A secret is never written to disk: it lives only in the daemon's memory, and if the same
text was stored earlier it is deleted from the database. The daemon log and the picker
only show a mask (`•••••••• secret`) and the time left. After `secrets.ttl_seconds`
(default 30) the secret is removed from the history, and if the clipboard still holds it
the clipboard is cleared. Copying it again, including from the picker, restarts its time.

## Files

| Path | Contents |
|---|---|
| `~/.config/clipboardx/config.toml` | Settings |
| `~/.local/share/clipboardx/history.db` | Encrypted history (permissions `0600`) |
| `~/.local/share/clipboardx/images/` | Copied images and 256 px thumbnails, encrypted (directory `0700`, files `0600`); removed with their entry |
| `$XDG_RUNTIME_DIR/clipboardx/daemon.sock` | Daemon socket (permissions `0600`) |

## Encryption

The history is encrypted at rest with XChaCha20-Poly1305 and a random 256-bit key.

**What is encrypted:** the text of every entry, and both files of every image (the full
PNG and its thumbnail). Image files are named after a keyed hash, and the database stores
a keyed hash instead of a plain fingerprint, so neither reveals what you copied.

**What is not encrypted (metadata):** whether an entry is text or an image, when it was
copied, the order of the entries, and an image's width, height and file size.

**Where the key lives:** in your system keyring (Secret Service: GNOME Keyring, shown in
the "Passwords and Keys" / "Contraseñas y claves" app) under the service `clipboardx`,
account `history-encryption-key`. It is never written to a file. The daemon creates it
the first time it starts and checks that the keyring really kept it before using it.
The picker never needs the key: it asks the daemon for thumbnails over the socket.

**Upgrading:** a history from an older clipboardx is encrypted automatically the first
time the new daemon starts. If anything fails during that step the old history is left
exactly as it was. The old unencrypted files are deleted, not overwritten, so their
bytes can remain in free disk space until the filesystem reuses it (full-disk encryption
covers that case).

**If the keyring is unavailable** (not running, or locked and not unlocked) the daemon
refuses to start and says so; it never falls back to an unencrypted history.

**If the key is deleted** from the keyring, the history cannot be read anymore and the
daemon refuses to start instead of creating a new key over it. To start over, stop the
daemon and delete the history directory (`~/.local/share/clipboardx/`); a new key is used
from then on.

## Privacy

The history is readable only by your user and encrypted at rest (see
[Encryption](#encryption)); while the daemon runs, it is decrypted in its memory. Secrets
are never stored (see [Secrets](#secrets)), but a password without a recognizable shape
copied from a program that does not set the password manager hint is recorded like any
other text.

## License

MIT, see [LICENSE](LICENSE).
