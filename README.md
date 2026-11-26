# Drive Workspace

A fast, lightweight native Linux desktop client for Google Drive built with Rust and GTK 3.

## Features

- **Fast Browsing & Caching**: Disk + in-memory directory cache with background revalidation, batch subfolder prefetching, and pre-warmed sidebar views (`My Drive`, `Shared with me`, `Recent`, `Starred`, `Trash`).
- **Concurrent Transfer Center**: Multi-task parallel uploads and downloads with adaptive rate-limit admission control, per-task progress bars, ETA, individual cancellation, and completed history (`Uploading` / `Downloading` / `Completed`).
- **Non-Blocking Workflows**: Browse directories, preview files, rename, create folders, copy/move, or delete items while uploads and downloads run in the background.
- **Native Desktop Integration**:
  - Supports GNOME Online Accounts (GOA) or standalone Desktop OAuth (`client.json`).
  - Drag-and-drop upload/download and clipboard `Ctrl+C` / `Ctrl+X` / `Ctrl+V` (both local-to-cloud upload and cloud-to-cloud copy/move).
  - Non-modal file chooser dialogs that avoid blocking or covering the main window.
  - Built-in previews for images, text/code/Markdown, and system PDF viewer launch, backed by an in-memory SHA-256 content cache.
- **Full Trash Management**: Displays `trashedTime`, supports Restore, Delete Forever, and Empty Trash with storage quota refresh.
- **Adaptive UI**: Resizable sidebar (`GtkPaned`), folder-first sorting, tabular numerals, hover row redraw optimization, and GTK light/dark theme compatibility.

## Keyboard Shortcuts

| Shortcut | Action |
| --- | --- |
| `Ctrl+F` | Filter current directory |
| `F5` / `Ctrl+R` | Refresh current directory |
| `Alt+←` / `Alt+→` (or Mouse 8/9) | Back / Forward history |
| `Backspace` / `Alt+↑` | Go to parent folder |
| `Space` | Preview selected file |
| `F2` | Rename selected item |
| `Ctrl+Shift+N` | Create new folder |
| `Ctrl+U` | Upload file |
| `Ctrl+C` / `Ctrl+X` / `Ctrl+V` | Copy / Cut / Paste (local files or cloud items) |
| `Delete` | Move to Trash (or Delete Forever in Trash view) |
| `Esc` | Close search / cancel preview / clear selection |

## Requirements

- Linux with GTK 3 development headers (`libgtk-3-dev`) and `pkg-config`
- Rust / Cargo 1.90 or newer
- Either a configured Google account in GNOME Online Accounts (with Files enabled) or a Google Desktop OAuth `client.json`

## Build & Test

```bash
# Run unit tests
PKG_CONFIG=/usr/bin/pkg-config cargo test

# Build release binary
PKG_CONFIG=/usr/bin/pkg-config cargo build --release
```

To install the binary, icon, and `.desktop` launcher into `~/.local`:

```bash
bash install.sh
```

## Project Structure

```text
drive-workspace/
├── build.rs              # Optional build-time OAuth client embedding via env var
├── install.sh            # Build and install binary, icon, and desktop entry to ~/.local
├── Cargo.toml            # Crate dependencies (GTK 3, reqwest, tokio, rayon, rustix)
├── Cargo.lock            # Locked dependency versions
└── src/
    ├── main.rs           # GTK 3 UI, navigation, transfer center, clipboard, shortcuts
    ├── drive.rs          # Google Drive API v3 client, pooled HTTP/runtime, batch ops
    ├── system_drive.rs   # GNOME Online Accounts (D-Bus) & GVfs fallback
    ├── parallel.rs       # Adaptive concurrency limiter with 429/403 backoff
    └── content_cache.rs  # Process-local SHA-256 verified blob cache
```

## Privacy & Credentials

- No OAuth secrets, tokens, or personal account data are stored in this repository.
- Runtime credentials and caches are stored exclusively under user XDG directories (`~/.config/drive-workspace/` and `~/.cache/drive-workspace/`).
