# Drive Workspace

A fast, lightweight native Linux desktop client for Google Drive built with **Rust** and **GTK 3**.

## Visual Overview

### 1. Desktop UI Layout

![Drive Workspace Desktop UI Preview](assets/ui-preview.png)

> Editable vector source: [`assets/ui-preview.svg`](assets/ui-preview.svg) — modify the SVG code directly and re-export PNG via headless Chrome (`google-chrome --headless --force-device-scale-factor=2 --window-size=960,560 --default-background-color=00000000 --screenshot=assets/ui-preview.png file://$PWD/assets/ui-preview.svg`).

### 2. Concurrency & System Architecture

```mermaid
flowchart TB
    subgraph UI["GTK 3 Main Thread (src/main.rs)"]
        Sidebar["Sidebar & Transfer Badges"]
        List["File List / Trash / Transfer Center"]
        Clipboard["Drag & Drop + Ctrl+C / X / V"]
        CacheMem["In-Memory Dir Cache + Disk Snapshot"]
    end

    subgraph Lanes["Decoupled Background Workers"]
        NavLane["Navigation Lane\n(Cancellable + Seq Guard + Prefetch)"]
        TransferLane["Multi-Task Transfer Center\n(Concurrent Uploads & Downloads)"]
        FileOpLane["Lightweight File Ops\n(Create / Rename / Copy / Move / Trash)"]
        PreviewLane["Cancellable Preview\n(Image / Text / Markdown / PDF)"]
    end

    subgraph Core["Drive Core & Acceleration"]
        DriveAPI["Drive API v3 Client (src/drive.rs)\nShared HTTP Pool + Tokio Runtime"]
        Limiter["Adaptive Limiter (src/parallel.rs)\nDynamic Concurrency + 429/403 Backoff"]
        BlobCache["SHA-256 Content Cache\n(src/content_cache.rs)"]
        Auth["Auth Layer (src/system_drive.rs)\nGNOME Online Accounts (D-Bus) / Desktop OAuth"]
    end

    Sidebar --> NavLane
    List --> FileOpLane
    List --> PreviewLane
    Clipboard --> TransferLane
    Clipboard --> FileOpLane

    NavLane <--> CacheMem
    NavLane --> DriveAPI
    TransferLane --> Limiter --> DriveAPI
    TransferLane <--> BlobCache
    PreviewLane <--> BlobCache
    PreviewLane --> DriveAPI
    FileOpLane --> DriveAPI
    DriveAPI --> Auth
```

### 3. Zero-Lag Navigation & Background Sync

```mermaid
sequenceDiagram
    participant U as User
    participant UI as GTK UI
    participant C as Dir Cache (RAM / Disk)
    participant API as Google Drive API v3

    U->>UI: Click folder or sidebar view
    UI->>UI: Update highlight & breadcrumbs (0 ms)
    UI->>C: Lookup directory cache
    alt Cache Hit
        C-->>UI: Render cached entries immediately
        opt Cache age >= 15s
            UI->>UI: Show 3px top progress bar
            UI->>API: Silent background revalidate
            API-->>UI: Fresh listing (preserve scroll & selection)
        end
    else Cache Miss
        UI->>UI: Show 3px top progress bar
        UI->>API: Cancellable list request
        API-->>UI: Render entries & prefetch 20 subfolders
    end
```

---

## Features

- **Fast Browsing & Caching**: Disk + in-memory directory cache with background revalidation, batch subfolder prefetching, and pre-warmed sidebar views (`My Drive`, `Shared with me`, `Recent`, `Starred`, `Trash`).
- **Concurrent Transfer Center**: Multi-task parallel uploads and downloads with adaptive rate-limit admission control, per-task progress bars, ETA, individual cancellation, and completed history (`正在上传` / `正在下载` / `传输完成`).
- **Non-Blocking Workflows**: Browse directories, preview files, rename, create folders, copy/move, or delete items while uploads and downloads run in the background.
- **Native Desktop Integration**:
  - Supports GNOME Online Accounts (GOA) or standalone Desktop OAuth (`client.json`).
  - Drag-and-drop upload/download and clipboard `Ctrl+C` / `Ctrl+X` / `Ctrl+V` (both local-to-cloud upload and cloud-to-cloud copy/move).
  - Non-modal file chooser dialogs that avoid blocking or covering the main window.
  - Built-in previews for images, text/code/Markdown, and system PDF viewer launch, backed by an in-memory SHA-256 content cache.
- **Full Trash Management**: Displays `trashedTime`, supports Restore, Delete Forever, and Empty Trash with automatic storage quota refresh.
- **Adaptive UI**: Resizable sidebar (`GtkPaned`), folder-first sorting, tabular numerals, hover row redraw optimization, and GTK light/dark theme compatibility.

## Folder sync (同步盘)

Open a Drive subfolder, click **同步盘** in the sidebar, choose a dedicated local directory and confirm the account and both paths. One folder pair is supported. The app checks that pair on startup and every 60 seconds while running, deferring checks during other transfers. Use the same sidebar button to check now, pause, resume, review conflicts or unlink. Unlinking leaves both copies intact.

- New ordinary files and directories are copied in either direction. An edit propagates only when the other copy still matches the last common version.
- A one-sided deletion, conflicting edits, duplicate Drive names or a replaced Drive ID require manual review. Renames may appear as a new path and a missing old path. Resolve conflicts by making both copies identical or removing both intentionally.
- Hidden names, editor backups ending in `~`, symlinks, special files, other filesystems, Google-native documents and remote files without a SHA-256 checksum are skipped.
- The account, folder identifiers, local path and last common versions are stored in `$XDG_CONFIG_HOME/drive-workspace/sync.json` (normally `~/.config/drive-workspace/sync.json`). This file contains no OAuth token. Uploads stage a private snapshot, so the temporary filesystem needs space for the largest changed file.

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

## Build, Install & Packaging

```bash
# Run unit tests
PKG_CONFIG=/usr/bin/pkg-config cargo test

# Build release binary
PKG_CONFIG=/usr/bin/pkg-config cargo build --release

# Install binary, icon, and .desktop launcher into ~/.local
bash install.sh

# Build a Debian/Ubuntu .deb package
bash build-deb.sh
sudo apt install ./dist/drive-workspace_0.1.0_amd64.deb
```

## Project Structure

```text
drive-workspace/
├── build.rs              # Optional build-time OAuth client embedding via env var
├── build-deb.sh          # Build standalone Debian/Ubuntu .deb package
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
