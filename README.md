# clipboardx

A fast, private clipboard history for Linux (X11), written in Rust.

- Records every text and image you copy, deduplicated, newest first.
- Fuzzy search: typing `jsnfmt` finds `json format`.
- Detects the type of each entry and shows an icon: 📝 text, 📦 JSON, 🔗 URL, 🎨 color
  (with a swatch), 📁 path, 💻 code, 📷 image.
- History survives restarts, stored in a database only your user can read.

## Usage

```sh
cargo build --release

# 1. Start the daemon (keep it running; it records what you copy)
./target/release/clipboardx daemon

# 2. Open the picker from any terminal
./target/release/clipboardx
```

Search syntax (from the `nucleo` matcher): words separated by spaces must all match;
`^foo` matches at the start, `foo$` at the end, `'foo` requires the exact text, and `!foo`
excludes entries containing it. An all-lowercase query ignores case; any uppercase letter
makes it case-sensitive. Search looks at the first 1 KB of each entry.

In the picker: type to search, `↑`/`↓` (or `Ctrl+P`/`Ctrl+N`) to move, `Enter` to copy the
entry back to the clipboard, `Ctrl+U` to clear the search, `Esc` to quit. Then paste with `Ctrl+V`.

Images show up as `📷 image 1920×1080` (search for `image` to list them all). When one is
selected, the preview pane shows its thumbnail: as a real picture in terminals that support
the Kitty, Sixel or iTerm2 graphics protocols (Kitty, WezTerm, Konsole, foot, iTerm2…), and
as colored unicode half-blocks elsewhere, such as GNOME Terminal. `Enter` on an image copies
the image itself, ready to paste into any program that accepts pictures.

| Command | What it does |
|---|---|
| `clipboardx` / `clipboardx pick` | Open the history picker |
| `clipboardx daemon` | Watch the clipboard and record history |
| `clipboardx help` | Show usage |

### Open the picker with a keyboard shortcut (GNOME)

Settings → Keyboard → Keyboard Shortcuts → Custom Shortcuts → add one with the command:

```sh
gnome-terminal --title=clipboardx -- /path/to/clipboardx pick
```

## Configuration

Created on first run at `~/.config/clipboardx/config.toml`:

| Setting | Default | Allowed |
|---|---|---|
| `history.max_entries` | 100 | 1 – 10000 |
| `history.max_entry_size_kb` | 1024 | 1 – 10240 |
| `history.max_image_size_kb` | 5120 | 1 – 51200 |
| `daemon.watch_interval_ms` | 100 | 50 – 2000 |

Values outside the allowed range are adjusted to the nearest limit with a warning.
A misspelled setting stops the daemon with an error pointing at the line.

## Files

| Path | Contents |
|---|---|
| `~/.config/clipboardx/config.toml` | Settings |
| `~/.local/share/clipboardx/history.db` | History (permissions `0600`) |
| `~/.local/share/clipboardx/images/` | Copied images as PNG plus 256 px thumbnails (directory `0700`, files `0600`); removed with their entry |
| `$XDG_RUNTIME_DIR/clipboardx/daemon.sock` | Daemon socket (permissions `0600`) |

## Privacy

The history is stored in plain text, readable only by your user. Avoid copying passwords
while the daemon runs; secret detection and encryption are planned.
