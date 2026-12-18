# clipboardx

A fast, private clipboard history for Linux (X11), written in Rust.

- Records every text and image you copy, deduplicated, newest first.
- Fuzzy search: typing `jsnfmt` finds `json format`.
- Detects the type of each entry and shows an icon: 📝 text, 📦 JSON, 🔗 URL, 🎨 color
  (with a swatch), 📁 path, 💻 code, 📷 image, 🔑 secret.
- Secrets (API keys, tokens, private keys, password manager copies) stay only in memory
  and expire after 30 seconds.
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
| `secrets.ttl_seconds` | 30 | 5 – 600 |

Values outside the allowed range are adjusted to the nearest limit with a warning.
A misspelled setting stops the daemon with an error pointing at the line.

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
| `~/.local/share/clipboardx/history.db` | History (permissions `0600`) |
| `~/.local/share/clipboardx/images/` | Copied images as PNG plus 256 px thumbnails (directory `0700`, files `0600`); removed with their entry |
| `$XDG_RUNTIME_DIR/clipboardx/daemon.sock` | Daemon socket (permissions `0600`) |

## Privacy

The history is stored in plain text, readable only by your user. Secrets are never stored
(see [Secrets](#secrets)), but a password without a recognizable shape copied from a
program that does not set the password manager hint is recorded like any other text.
Encryption at rest is planned.
