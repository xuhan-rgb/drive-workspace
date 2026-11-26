# Drive Workspace

A fast, lightweight native Linux desktop client for Google Drive built with **Rust** and **GTK 3**.

## Visual Overview

### 1. Desktop UI Layout

```text
┌──────────────────────────────────────────────────────────────────────────────────┐
│ [Drive] Drive Workspace (My Drive · 12 项)                 [ 👤 user@gmail.com ] │
├────────────────────┬─────────────────────────────────────────────────────────────┤
│ [  + 新建  ]       │ [<][>][^][↻] ( My Drive > Docs )       [↓][🗑]       [ 🔍 ] │
│                    ├─────────────────────────────────────────────────────────────┤
│ 🖴 My Drive     >  │ ━━━━━━━━━━━━ (3px overlay loading bar when syncing)         │
│                    │ 名称                           类型     修改时间        大小 │
│ 👥 与我共享         │ ─────────────────────────────────────────────────────────── │
│ 🕒 最近使用         │ 📁 Research                   文件夹   今天 11:20       — ⋮ │
│ ★  已加星标         │ 📦 demo.zip                   压缩包   今天 11:31 3.9 MiB ⋮ │
│ 🗑 回收站           │ 📝 notes.md                   Markdown 02-18 20:06 12 KiB ⋮ │
│                    │ 🖼 diagram.png                图片     02-12 09:15 1.4 MiB ⋮ │
│ 🔄 传输列表   [ 2 ] │                                                             │
│                    │   (Switch to "传输列表" for: 正在上传 | 正在下载 | 传输完成)    │
│ ────────────────── │   (Switch to "回收站" for: 30天横幅 | 还原 | 彻底删除 | 清空)   │
│ ▓▓▓▓░░░░░░░░░░░░░░ │                                                             │
│ 已用 3.2 GB / 15 GB├─────────────────────────────────────────────────────────────┤
│                    │ ⠋ 共 12 项 · 已选 1 项 (3.9 MiB)                             │
└────────────────────┴─────────────────────────────────────────────────────────────┘
```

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
