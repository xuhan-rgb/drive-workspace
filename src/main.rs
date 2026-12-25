use gtk::prelude::*;
use gtk::{
    gio, glib, Application, ApplicationWindow, Button, CssProvider, FileChooserAction,
    FileChooserDialog, HeaderBar, Label, ListStore, Orientation, ResponseType, ScrolledWindow,
    Stack, TreeView, TreeViewColumn,
};
mod content_cache;
mod dir_cache;
mod drive;
mod parallel;
mod system_drive;
mod sync_ui;
use std::cell::{Cell, RefCell};
use std::error::Error;
use std::io;
use std::path::PathBuf;

use std::rc::Rc;
use std::sync::mpsc::{self, Sender};
use std::thread;
use std::time::Duration;

type JobResult<T> = Result<T, Box<dyn Error>>;

const APP_NAME: &str = "Drive Workspace";
type Folder = Vec<(String, String)>;
fn row_batch(start: usize, total: usize) -> std::ops::Range<usize> {
    start..(start + 128).min(total)
}

fn can_append_rows(
    old: &[Entry],
    new: &[Entry],
    cursor: usize,
    old_query: &str,
    query: &str,
) -> bool {
    !old.is_empty() && cursor == old.len() && old_query == query && new.starts_with(old)
}

fn parent_id(folder: &Folder) -> &str {
    folder.last().map(|f| f.0.as_str()).unwrap_or("root")
}
const NAME: u32 = 0;
const KIND: u32 = 1;
const SIZE: u32 = 2;
const IS_DIRECTORY: u32 = 3;
const ID: u32 = 4;
const MIME: u32 = 5;
const ICON: u32 = 6;
const RAW_SIZE: u32 = 7;
const MODIFIED: u32 = 8;
const RAW_MODIFIED: u32 = 9;
const CHECKSUM: u32 = 10;
const DRIVE_WEB: &str = "https://drive.google.com/drive/my-drive";

fn displayed_error(message: &str) -> &str {
    if is_quota_error(message) {
        return "Google Drive API 达到请求上限。请稍后刷新，或先打开网页版。";
    }
    message
}

fn is_quota_error(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    message.contains("ratelimitexceeded")
        || message.contains("rate_limit_exceeded")
        || message.contains("defaultperminuteperproject")
}

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct Entry {
    #[serde(default)]
    checksum: Option<String>,
    id: String,
    mime: String,
    name: String,
    size: i64,
    #[serde(default)]
    modified: i64,
    is_dir: bool,
}

fn keep_completed_bar(transfer: bool, success: bool) -> bool {
    transfer && success
}
fn download_fraction(bytes: u64, total: u64) -> f64 {
    if total == 0 {
        0.0
    } else {
        (bytes as f64 / total as f64).min(1.)
    }
}

fn display_size(bytes: i64) -> String {
    match bytes {
        ..0 => "—".to_owned(),
        0..1024 => format!("{bytes} B"),
        1024..1_048_576 => format!("{:.1} KiB", bytes as f64 / 1024.0),
        1_048_576..1_073_741_824 => format!("{:.1} MiB", bytes as f64 / 1_048_576.0),
        _ => format!("{:.1} GiB", bytes as f64 / 1_073_741_824.0),
    }
}

fn display_storage_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    const TB: f64 = 1024.0 * 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= TB {
        let v = b / TB;
        if (v - v.round()).abs() < 0.01 {
            format!("{} TB", v.round() as u64)
        } else {
            format!("{v:.2} TB")
        }
    } else if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn display_modified_with_now(unix_secs: i64, now: Option<&glib::DateTime>) -> String {
    if unix_secs <= 0 {
        return "—".to_owned();
    }
    let Ok(dt) = glib::DateTime::from_unix_local(unix_secs) else {
        return "—".to_owned();
    };
    if let Some(now) = now {
        if dt.year() == now.year() && dt.day_of_year() == now.day_of_year() {
            return dt
                .format("今天 %H:%M")
                .map(|s| s.to_string())
                .unwrap_or_else(|_| "—".to_owned());
        }
        if dt.year() == now.year() {
            return dt
                .format("%m-%d %H:%M")
                .map(|s| s.to_string())
                .unwrap_or_else(|_| "—".to_owned());
        }
    }
    dt.format("%Y-%m-%d")
        .map(|s| s.to_string())
        .unwrap_or_else(|_| "—".to_owned())
}

#[derive(Default)]
struct NavHistory {
    entries: Vec<Folder>,
    cursor: Option<usize>,
}

impl NavHistory {
    fn push(&mut self, folder: Folder) {
        if let Some(idx) = self.cursor {
            if self.entries.get(idx) == Some(&folder) {
                return;
            }
            self.entries.truncate(idx + 1);
        }
        self.entries.push(folder);
        if self.entries.len() > 100 {
            self.entries.remove(0);
        }
        self.cursor = Some(self.entries.len() - 1);
    }

    fn replace_current(&mut self, folder: Folder) {
        if let Some(idx) = self.cursor {
            if let Some(slot) = self.entries.get_mut(idx) {
                *slot = folder;
                return;
            }
        }
        self.push(folder);
    }

    fn can_back(&self) -> bool {
        self.cursor.is_some_and(|i| i > 0)
    }

    fn can_forward(&self) -> bool {
        self.cursor
            .is_some_and(|i| i + 1 < self.entries.len())
    }

    fn back(&mut self) -> Option<Folder> {
        let idx = self.cursor?;
        if idx == 0 {
            return None;
        }
        self.cursor = Some(idx - 1);
        self.entries.get(idx - 1).cloned()
    }

    fn forward(&mut self) -> Option<Folder> {
        let idx = self.cursor?;
        if idx + 1 >= self.entries.len() {
            return None;
        }
        self.cursor = Some(idx + 1);
        self.entries.get(idx + 1).cloned()
    }
}

fn compare_dir_first(
    a_dir: bool,
    b_dir: bool,
    ascending: bool,
    value_cmp: std::cmp::Ordering,
) -> std::cmp::Ordering {
    if a_dir != b_dir {
        let dir_first = b_dir.cmp(&a_dir);
        return if ascending {
            dir_first
        } else {
            dir_first.reverse()
        };
    }
    value_cmp
}

enum Event {
    Accounts(Result<Vec<String>, String>),
    Directory(Folder, Vec<Entry>),
    Progress(u64, Duration),
    UploadSize(u64),
    DownloadPreparing,
    DownloadFile { saved: u64, total: Option<u64> },
    UploadCount(usize, usize),
    Complete(String),
    Trashed(String, String),
    Failed(String),
}

#[derive(Clone, Copy)]
enum NoticeKind {
    Info,
    Success,
    Warning,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TransferKind {
    Upload,
    Download,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TransferStatus {
    Running,
    Completed,
    Cancelled,
    Failed,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TransferTab {
    Uploading,
    Downloading,
    Finished,
}

struct TransferItem {
    id: u64,
    kind: TransferKind,
    title: String,
    is_dir: bool,
    size_text: String,
    detail: String,
    finished_date: Option<String>,
    fraction: f64,
    pulsing: bool,
    status: TransferStatus,
    local_path: Option<PathBuf>,
    cancel: Option<gio::Cancellable>,
    row: Option<gtk::Box>,
    row_bar: Option<gtk::ProgressBar>,
    row_detail: Option<Label>,
}

fn transfer_counts(items: &[TransferItem]) -> (usize, usize, usize) {
    let mut uploading = 0;
    let mut downloading = 0;
    let mut finished = 0;
    for item in items {
        match (item.status, item.kind) {
            (TransferStatus::Running, TransferKind::Upload) => uploading += 1,
            (TransferStatus::Running, TransferKind::Download) => downloading += 1,
            _ => finished += 1,
        }
    }
    (uploading, downloading, finished)
}

fn transfer_matches_tab(item: &TransferItem, tab: TransferTab) -> bool {
    match tab {
        TransferTab::Uploading => {
            item.status == TransferStatus::Running && item.kind == TransferKind::Upload
        }
        TransferTab::Downloading => {
            item.status == TransferStatus::Running && item.kind == TransferKind::Download
        }
        TransferTab::Finished => item.status != TransferStatus::Running,
    }
}

fn clear_finished_transfers(items: &mut Vec<TransferItem>) -> usize {
    let before = items.len();
    items.retain(|i| i.status == TransferStatus::Running);
    before - items.len()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CloudClipboardOp {
    Copy,
    Cut,
}

#[derive(Clone)]
struct CloudClipboard {
    op: CloudClipboardOp,
    source_folder_id: String,
    items: Vec<(String, String, bool)>,
}

fn parse_clipboard_file_uris(raw: &str) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('#')
            || matches!(trimmed, "copy" | "cut")
        {
            continue;
        }
        if let Ok(url) = reqwest::Url::parse(trimmed) {
            if url.scheme() == "file" {
                if let Ok(path) = url.to_file_path() {
                    paths.push(path);
                }
            }
        }
    }
    paths
}

fn read_system_clipboard_files() -> Vec<PathBuf> {
    let Some(display) = gtk::gdk::Display::default() else {
        return Vec::new();
    };
    let Some(cb) = gtk::Clipboard::default(&display) else {
        return Vec::new();
    };
    for mime in ["x-special/gnome-copied-files", "text/uri-list"] {
        let atom = gtk::gdk::Atom::intern(mime);
        if let Some(sel) = cb.wait_for_contents(&atom) {
            let bytes = sel.data();
            if let Ok(text) = std::str::from_utf8(&bytes) {
                let paths: Vec<PathBuf> = parse_clipboard_file_uris(text)
                    .into_iter()
                    .filter(|p| p.symlink_metadata().is_ok())
                    .collect();
                if !paths.is_empty() {
                    return paths;
                }
            }
        }
    }
    Vec::new()
}

struct Ui {
    sync: sync_ui::Control,
    window: ApplicationWindow,
    header: HeaderBar,
    sidebar: gtk::Box,
    nav_buttons: Vec<(&'static str, Button)>,
    mydrive_arrow: gtk::Image,
    mydrive_revealer: gtk::Revealer,
    mydrive_subfolders: gtk::Box,
    mydrive_root: RefCell<Option<(String, String)>>,
    toolbar: gtk::Box,
    breadcrumb_scroll: ScrolledWindow,
    breadcrumb_box: gtk::Box,
    notice_revealer: gtk::Revealer,
    notice_box: gtk::Box,
    notice_icon: gtk::Image,
    notice_label: Label,
    notice_seq: Cell<u64>,
    search_bar: gtk::SearchBar,
    search_entry: gtk::SearchEntry,
    search_seq: Cell<u64>,
    login: Button,
    login_label: Label,
    back_btn: Button,
    forward_btn: Button,
    up: Button,
    ctx_download_btn: Button,
    ctx_restore_btn: Button,
    ctx_trash_btn: Button,
    trash_banner: gtk::Box,
    empty_trash_btn: Button,
    modified_col: TreeViewColumn,
    spinner: gtk::Spinner,
    spinner_count: Cell<u32>,
    nav_progress: gtk::ProgressBar,
    nav_progress_count: Cell<u32>,
    storage_box: gtk::Box,
    storage_bar: gtk::ProgressBar,
    storage_label: Label,
    download_bar: gtk::ProgressBar,
    cancel_button: Button,
    transfer_cancel: RefCell<Option<gio::Cancellable>>,
    transfer_badge: Label,
    transfer_tab: Cell<TransferTab>,
    transfer_tab_btns: Vec<(TransferTab, Button, Label)>,
    transfer_list_box: gtk::Box,
    transfer_section: Label,
    transfer_count: Label,
    transfer_empty: Label,
    transfer_clear_btn: Button,
    transfers: RefCell<Vec<TransferItem>>,
    transfer_seq: Cell<u64>,
    nav_cancel: RefCell<Option<gio::Cancellable>>,
    nav_seq: Cell<u64>,
    nav_history: RefCell<NavHistory>,
    preview_cancel: RefCell<Option<gio::Cancellable>>,
    preview_in_flight: RefCell<Option<String>>,
    last_download_dir: RefCell<Option<PathBuf>>,
    cloud_clipboard: RefCell<Option<CloudClipboard>>,
    content_stack: Stack,
    empty_icon: gtk::Image,
    empty_title: Label,
    empty_desc: Label,
    tree_scroll: ScrolledWindow,
    tree: TreeView,
    model: ListStore,
    status: Label,
    folder: RefCell<Folder>,
    current_entries: RefCell<Vec<Entry>>,
    model_generation: Cell<u64>,
    model_cursor: Cell<usize>,
    model_query: RefCell<String>,
    dir_cache: RefCell<dir_cache::DirCache>,
    cached_accounts: RefCell<Option<Result<Vec<String>, ()>>>,
    item_count: Cell<usize>,
    busy: Cell<bool>,
    active_ops: Cell<u32>,
    logging_in: Cell<bool>,
}

impl Ui {
    fn begin_spinner(&self) {
        let count = self.spinner_count.get().saturating_add(1);
        self.spinner_count.set(count);
        if count == 1 {
            self.spinner.start();
        }
    }

    fn end_spinner(&self) {
        let count = self.spinner_count.get().saturating_sub(1);
        self.spinner_count.set(count);
        if count == 0 {
            self.spinner.stop();
        }
    }

    fn begin_nav_progress(self: &Rc<Self>) {
        let count = self.nav_progress_count.get().saturating_add(1);
        self.nav_progress_count.set(count);
        if count == 1 {
            self.nav_progress.set_fraction(0.0);
            self.nav_progress.show();
            let ui = Rc::downgrade(self);
            glib::timeout_add_local(Duration::from_millis(65), move || {
                let Some(ui) = ui.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                if ui.nav_progress_count.get() == 0 {
                    return glib::ControlFlow::Break;
                }
                ui.nav_progress.pulse();
                glib::ControlFlow::Continue
            });
        }
    }

    fn end_nav_progress(&self) {
        let count = self.nav_progress_count.get().saturating_sub(1);
        self.nav_progress_count.set(count);
        if count == 0 {
            self.nav_progress.hide();
        }
    }

    fn notify(self: &Rc<Self>, kind: NoticeKind, message: &str) {
        self.status.set_text(message);
        self.notice_label.set_text(message);
        let ctx = self.notice_box.style_context();
        ctx.remove_class("dw-notice-info");
        ctx.remove_class("dw-notice-success");
        ctx.remove_class("dw-notice-warning");
        let (class, icon) = match kind {
            NoticeKind::Info => ("dw-notice-info", "dialog-information-symbolic"),
            NoticeKind::Success => ("dw-notice-success", "emblem-ok-symbolic"),
            NoticeKind::Warning => ("dw-notice-warning", "dialog-warning-symbolic"),
        };
        ctx.add_class(class);
        self.notice_icon
            .set_from_icon_name(Some(icon), gtk::IconSize::Button);
        self.notice_revealer.set_reveal_child(true);

        let seq = self.notice_seq.get().wrapping_add(1);
        self.notice_seq.set(seq);
        let ui = Rc::downgrade(self);
        glib::timeout_add_local_once(Duration::from_secs(6), move || {
            if let Some(ui) = ui.upgrade() {
                if ui.notice_seq.get() == seq {
                    ui.notice_revealer.set_reveal_child(false);
                }
            }
        });
    }

    fn refresh_storage_quota(self: &Rc<Self>) {
        let hint = self.folder.borrow().first().map(|(id, _)| id.clone());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        thread::spawn(move || {
            if let Ok(quota) = drive::storage_quota(hint.as_deref()) {
                let _ = tx.send(quota);
            }
        });
        let ui = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            if let Some(quota) = rx.recv().await {
                if let Some(ui) = ui.upgrade() {
                    let text = if let Some(limit) = quota.limit.filter(|&l| l > 0) {
                        let frac = (quota.usage as f64 / limit as f64).clamp(0.0, 1.0);
                        ui.storage_bar.set_fraction(frac.max(0.015));
                        ui.storage_bar.show();
                        let ctx = ui.storage_bar.style_context();
                        ctx.remove_class("dw-storage-warn");
                        ctx.remove_class("dw-storage-full");
                        if frac >= 0.95 {
                            ctx.add_class("dw-storage-full");
                        } else if frac >= 0.80 {
                            ctx.add_class("dw-storage-warn");
                        }
                        format!(
                            "已用 {}，共 {}",
                            display_storage_size(quota.usage),
                            display_storage_size(limit)
                        )
                    } else {
                        ui.storage_bar.hide();
                        format!("已用 {}", display_storage_size(quota.usage))
                    };
                    ui.storage_label.set_text(&text);
                    ui.storage_label.show();
                    ui.storage_box.set_tooltip_text(Some(&format!(
                        "云端硬盘：{}\n回收站：{}",
                        display_storage_size(quota.usage_in_drive),
                        display_storage_size(quota.usage_in_trash)
                    )));
                    ui.storage_box.show();
                }
            }
        });
    }

    fn update_sidebar_active(&self, folder: &Folder) {
        let active_key = folder
            .first()
            .map(|(id, _)| id.as_str())
            .filter(|id| id.starts_with("view:"))
            .unwrap_or("mydrive");
        for (key, btn) in &self.nav_buttons {
            let ctx = btn.style_context();
            if *key == active_key {
                ctx.add_class("dw-nav-active");
            } else {
                ctx.remove_class("dw-nav-active");
            }
        }
    }

    fn is_trash_view(&self) -> bool {
        parent_id(&self.folder.borrow()) == "view:trash"
    }

    fn has_active_transfers(&self) -> bool {
        self.transfers
            .borrow()
            .iter()
            .any(|t| t.status == TransferStatus::Running)
    }

    fn update_transfer_badges(&self) {
        let items = self.transfers.borrow();
        let (up, dl, done) = transfer_counts(&items);
        let active = up + dl;
        if active > 0 {
            self.transfer_badge.set_text(&active.to_string());
            self.transfer_badge.show();
        } else {
            self.transfer_badge.hide();
        }
        for (tab, _, badge) in &self.transfer_tab_btns {
            let n = match tab {
                TransferTab::Uploading => up,
                TransferTab::Downloading => dl,
                TransferTab::Finished => done,
            };
            if n > 0 {
                badge.set_text(&n.to_string());
                badge.show();
            } else {
                badge.hide();
            }
        }
        self.transfer_clear_btn.set_sensitive(done > 0);
        if active > 0 {
            self.status
                .set_text(&format!("{active} 个传输任务进行中 · 点击左侧「传输列表」查看"));
        }
    }

    fn show_transfers_view(self: &Rc<Self>, requested_tab: Option<TransferTab>) {
        let tab = if let Some(t) = requested_tab {
            t
        } else {
            let items = self.transfers.borrow();
            let (up, dl, _) = transfer_counts(&items);
            if dl > 0 {
                TransferTab::Downloading
            } else if up > 0 {
                TransferTab::Uploading
            } else {
                self.transfer_tab.get()
            }
        };
        self.transfer_tab.set(tab);
        for (t, btn, _) in &self.transfer_tab_btns {
            let ctx = btn.style_context();
            if *t == tab {
                ctx.add_class("dw-transfer-tab-active");
            } else {
                ctx.remove_class("dw-transfer-tab-active");
            }
        }
        let view_folder = vec![("view:transfers".into(), "传输列表".into())];
        self.update_sidebar_active(&view_folder);
        self.rebuild_breadcrumbs(&view_folder);
        self.header.set_subtitle(Some("传输列表"));
        self.trash_banner.hide();
        self.content_stack.set_visible_child_name("transfers");
        self.sync_transfer_list();
        self.update_transfer_badges();
    }

    fn sync_transfer_list(self: &Rc<Self>) {
        let tab = self.transfer_tab.get();
        let mut items = self.transfers.borrow_mut();
        self.transfer_section.set_text(match tab {
            TransferTab::Uploading => "正在上传",
            TransferTab::Downloading => "正在下载",
            TransferTab::Finished => "传输完成",
        });
        // Remove obsolete rows before inserting at their final positions.
        for item in items.iter_mut() {
            if !transfer_matches_tab(item, tab) {
                if let Some(row) = item.row.take() {
                    self.transfer_list_box.remove(&row);
                    item.row_bar = None;
                    item.row_detail = None;
                }
            }
        }
        let mut shown = 0;
        for item in items.iter_mut().rev() {
            if !transfer_matches_tab(item, tab) {
                continue;
            }
            shown += 1;
            if item.row.is_some() {
                continue;
            }
            let row = gtk::Box::new(Orientation::Horizontal, 12);
            row.style_context().add_class("dw-transfer-row");

            // Col 1: Icon + File Name
            let name_col = gtk::Box::new(Orientation::Horizontal, 10);
            let (key, svg, fallback) = if item.is_dir {
                ("folder", FOLDER_ICON_SVG, "folder-symbolic")
            } else {
                ("generic", GENERIC_FILE_ICON_SVG, "text-x-generic-symbolic")
            };
            let icon = cached_svg_icon(key, svg)
                .map(|pb| gtk::Image::from_pixbuf(Some(&pb)))
                .unwrap_or_else(|| gtk::Image::from_icon_name(Some(fallback), gtk::IconSize::Menu));
            let title_lbl = Label::new(Some(&item.title));
            title_lbl.style_context().add_class("dw-transfer-title");
            title_lbl.set_xalign(0.0);
            title_lbl.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            name_col.pack_start(&icon, false, false, 0);
            name_col.pack_start(&title_lbl, true, true, 0);
            row.pack_start(&name_col, true, true, 0);

            // Col 2: Size
            let size_lbl = Label::new(Some(&item.size_text));
            size_lbl.style_context().add_class("dw-transfer-detail");
            size_lbl.set_xalign(0.0);
            size_lbl.set_size_request(96, -1);
            row.pack_start(&size_lbl, false, false, 0);

            // Col 3: Status / Progress + Date
            let status_col = gtk::Box::new(Orientation::Vertical, 4);
            status_col.set_valign(gtk::Align::Center);
            status_col.set_size_request(230, -1);
            if item.status == TransferStatus::Running {
                let bar = gtk::ProgressBar::new();
                bar.style_context().add_class("dw-transfer-bar");
                bar.set_pulse_step(0.15);
                if item.pulsing {
                    bar.pulse();
                } else {
                    bar.set_fraction(item.fraction.clamp(0.0, 1.0));
                }
                let detail_lbl = Label::new(Some(&item.detail));
                detail_lbl.style_context().add_class("dw-transfer-detail");
                detail_lbl.set_xalign(0.0);
                detail_lbl.set_ellipsize(gtk::pango::EllipsizeMode::End);
                status_col.pack_start(&bar, false, false, 0);
                status_col.pack_start(&detail_lbl, false, false, 0);
                item.row_bar = Some(bar);
                item.row_detail = Some(detail_lbl);
            } else {
                let st_line = gtk::Box::new(Orientation::Horizontal, 6);
                let st_icon_name = match (item.status, item.kind) {
                    (TransferStatus::Completed, TransferKind::Download) => "go-down-symbolic",
                    (TransferStatus::Completed, TransferKind::Upload) => "go-up-symbolic",
                    (TransferStatus::Cancelled, _) => "process-stop-symbolic",
                    _ => "dialog-warning-symbolic",
                };
                let st_icon = gtk::Image::from_icon_name(Some(st_icon_name), gtk::IconSize::Menu);
                st_icon.style_context().add_class(match item.status {
                    TransferStatus::Completed => "dw-transfer-ok-icon",
                    TransferStatus::Failed => "dw-transfer-err-icon",
                    _ => "dw-menu-icon",
                });
                let st_text = match (item.status, item.kind) {
                    (TransferStatus::Completed, TransferKind::Download) => "下载完成",
                    (TransferStatus::Completed, TransferKind::Upload) => "上传完成",
                    (TransferStatus::Cancelled, _) => "已取消",
                    _ => item.detail.as_str(),
                };
                let st_lbl = Label::new(Some(st_text));
                st_lbl.style_context().add_class("dw-transfer-detail");
                st_lbl.set_xalign(0.0);
                st_lbl.set_ellipsize(gtk::pango::EllipsizeMode::End);
                st_line.pack_start(&st_icon, false, false, 0);
                st_line.pack_start(&st_lbl, false, false, 0);
                if let Some(date) = &item.finished_date {
                    let date_lbl = Label::new(Some(date));
                    date_lbl.style_context().add_class("dw-transfer-detail");
                    date_lbl.set_margin_start(10);
                    st_line.pack_start(&date_lbl, false, false, 0);
                }
                status_col.pack_start(&st_line, false, false, 0);
                item.row_detail = Some(st_lbl);
            }
            row.pack_start(&status_col, false, false, 0);

            // Col 4: Operations
            let ops_col = gtk::Box::new(Orientation::Horizontal, 4);
            ops_col.set_size_request(84, -1);
            ops_col.set_valign(gtk::Align::Center);
            let task_id = item.id;
            if item.status == TransferStatus::Running {
                if let Some(cancel) = item.cancel.clone() {
                    let cancel_btn = Button::from_icon_name(
                        Some("process-stop-symbolic"),
                        gtk::IconSize::Menu,
                    );
                    cancel_btn.set_relief(gtk::ReliefStyle::None);
                    cancel_btn.set_tooltip_text(Some("取消此传输任务"));
                    cancel_btn.connect_clicked(glib::clone!(@weak self as ui => move |btn| {
                        cancel.cancel();
                        btn.set_sensitive(false);
                        if let Some(t) = ui.transfers.borrow_mut().iter_mut().find(|t| t.id == task_id) {
                            t.detail = "正在取消…".into();
                            if let Some(lbl) = &t.row_detail {
                                lbl.set_text(&t.detail);
                            }
                        };
                    }));
                    ops_col.pack_start(&cancel_btn, false, false, 0);
                }
            } else {
                if item.status == TransferStatus::Completed && item.kind == TransferKind::Download {
                    if let Some(path) = item.local_path.clone() {
                        let open_btn = Button::from_icon_name(
                            Some("edit-find-symbolic"),
                            gtk::IconSize::Menu,
                        );
                        open_btn.set_relief(gtk::ReliefStyle::None);
                        open_btn.set_tooltip_text(Some("打开所在位置并选中"));
                        open_btn.connect_clicked(glib::clone!(@weak self as ui => move |_| {
                            if let Err(e) = reveal_in_file_manager(&path) {
                                ui.notify(NoticeKind::Warning, &format!("无法打开所在位置：{e}"));
                            }
                        }));
                        ops_col.pack_start(&open_btn, false, false, 0);
                    }
                }
                let remove_btn = Button::from_icon_name(
                    Some("edit-clear-symbolic"),
                    gtk::IconSize::Menu,
                );
                remove_btn.set_relief(gtk::ReliefStyle::None);
                remove_btn.set_tooltip_text(Some("清除此条记录"));
                remove_btn.connect_clicked(glib::clone!(@weak self as ui => move |_| {
                    ui.transfers.borrow_mut().retain(|t| {
                        if t.id != task_id {
                            return true;
                        }
                        if let Some(row) = &t.row {
                            ui.transfer_list_box.remove(row);
                        }
                        false
                    });
                    ui.sync_transfer_list();
                    ui.update_transfer_badges();
                }));
                ops_col.pack_start(&remove_btn, false, false, 0);
            }
            row.pack_start(&ops_col, false, false, 0);

            self.transfer_list_box.pack_start(&row, false, false, 0);
            self.transfer_list_box.reorder_child(&row, shown - 1);
            row.show_all();
            item.row = Some(row);
        }

        self.transfer_count.set_text(&format!("共 {shown} 个"));
        self.transfer_empty.set_text(match tab {
            TransferTab::Uploading => "暂无正在上传的任务",
            TransferTab::Downloading => "暂无正在下载的任务",
            TransferTab::Finished => "暂无已完成的传输记录",
        });
        self.transfer_empty.set_visible(shown == 0);
    }

    fn spawn_transfer_task(
        self: &Rc<Self>,
        kind: TransferKind,
        title: String,
        is_dir: bool,
        size_text: String,
        local_path: Option<PathBuf>,
        cancel: gio::Cancellable,
        action: impl FnOnce(Sender<Event>) -> JobResult<Event> + Send + 'static,
    ) {
        let task_id = self.transfer_seq.get().wrapping_add(1);
        self.transfer_seq.set(task_id);
        let initial_detail = match kind {
            TransferKind::Upload => "正在统计上传文件…",
            TransferKind::Download => "正在准备下载…",
        };
        self.transfers.borrow_mut().push(TransferItem {
            id: task_id,
            kind,
            title: title.clone(),
            is_dir,
            size_text,
            detail: initial_detail.into(),
            finished_date: None,
            fraction: 0.0,
            pulsing: true,
            status: TransferStatus::Running,
            local_path,
            cancel: Some(cancel.clone()),
            row: None,
            row_bar: None,
            row_detail: None,
        });
        self.begin_spinner();
        self.update_transfer_badges();
        if self.content_stack.visible_child_name().as_deref() == Some("transfers") {
            self.sync_transfer_list();
        }
        self.notify(
            NoticeKind::Info,
            &format!(
                "已加入{}列表：{title}",
                match kind {
                    TransferKind::Upload => "上传",
                    TransferKind::Download => "下载",
                }
            ),
        );

        let (async_tx, mut async_rx) = tokio::sync::mpsc::unbounded_channel::<Event>();
        let (mpsc_tx, mpsc_rx) = mpsc::channel::<Event>();
        thread::spawn(move || {
            for ev in mpsc_rx {
                if async_tx.send(ev).is_err() {
                    break;
                }
            }
        });
        thread::spawn(move || {
            let event =
                action(mpsc_tx.clone()).unwrap_or_else(|error| Event::Failed(error.to_string()));
            let _ = mpsc_tx.send(event);
        });

        let ui = Rc::clone(self);
        let mut downloading: Option<(u64, Option<u64>)> = None;
        let mut counts = String::new();
        let mut metrics = String::new();
        let mut total_bytes = None;
        let mut file_count = (0usize, 0usize);
        let mut measured = (0u64, Duration::ZERO);

        let update_item = move |ui: &Rc<Ui>, frac: Option<f64>, pulsing: bool, detail: String| {
            if let Some(item) = ui
                .transfers
                .borrow_mut()
                .iter_mut()
                .find(|t| t.id == task_id)
            {
                item.pulsing = pulsing;
                if let Some(f) = frac {
                    item.fraction = f;
                }
                item.detail = detail;
                if let Some(bar) = &item.row_bar {
                    if pulsing {
                        bar.pulse();
                    } else if let Some(f) = frac {
                        bar.set_fraction(f.clamp(0.0, 1.0));
                    }
                }
                if let Some(lbl) = &item.row_detail {
                    lbl.set_text(&item.detail);
                }
            }
        };

        glib::MainContext::default().spawn_local(async move {
            while let Some(mut event) = async_rx.recv().await {
                while matches!(event, Event::Progress(..)) {
                    match async_rx.try_recv() {
                        Ok(next @ Event::Progress(..)) => event = next,
                        Ok(other) => {
                            event = other;
                            break;
                        }
                        Err(_) => break,
                    }
                }
                match event {
                    Event::DownloadPreparing => {
                        update_item(&ui, None, true, "正在统计目录和文件大小…".into());
                        continue;
                    }
                    Event::DownloadFile { saved, total } => {
                        downloading = Some((saved, total));
                        let frac = total.map(|t| download_fraction(saved, t));
                        let detail = match total {
                            Some(t) => format!(
                                "已下载 {} / {}",
                                display_size(saved as i64),
                                display_size(t as i64)
                            ),
                            None => format!("已下载 {}", display_size(saved as i64)),
                        };
                        update_item(&ui, frac, total.is_none(), detail);
                        continue;
                    }
                    Event::UploadSize(size) => {
                        total_bytes = Some(size);
                        update_item(&ui, Some(0.0), false, "准备上传…".into());
                        continue;
                    }
                    Event::UploadCount(done, total) => {
                        file_count = (done, total);
                        counts = format!("已上传 {done} / {total} 个文件");
                    }
                    Event::Progress(bytes, elapsed) => {
                        if let Some((saved, total)) = downloading {
                            let cur = saved.saturating_add(bytes);
                            let rate = cur as f64 / elapsed.as_secs_f64().max(0.001) / 1048576.;
                            let frac = total.map(|t| download_fraction(cur, t));
                            let detail = match total {
                                Some(t) => format!(
                                    "已下载 {} / {} · {rate:.2} MiB/s",
                                    display_size(cur as i64),
                                    display_size(t as i64)
                                ),
                                None => format!(
                                    "已下载 {} · {rate:.2} MiB/s",
                                    display_size(cur as i64)
                                ),
                            };
                            update_item(&ui, frac, total.is_none(), detail);
                            continue;
                        }
                        measured = (bytes, elapsed);
                        let rate = bytes as f64 / elapsed.as_secs_f64().max(0.001) / 1048576.;
                        metrics = format!("{} · {rate:.2} MiB/s", display_size(bytes as i64));
                    }
                    _ => {}
                }
                if matches!(event, Event::Progress(..) | Event::UploadCount(..)) {
                    let frac = total_bytes.map(|t| download_fraction(measured.0, t));
                    let mut parts = vec![counts.clone(), metrics.clone()];
                    if let Some(size) = total_bytes {
                        if cancel.is_cancelled() {
                            parts.push("正在取消…".into());
                        } else if file_count.0 < file_count.1 {
                            parts.push(eta_label(
                                size,
                                measured.0,
                                file_count.1,
                                file_count.0,
                                measured.1,
                            ));
                        }
                    }
                    let detail = parts
                        .into_iter()
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join(" · ");
                    update_item(&ui, frac, false, detail);
                    continue;
                }

                // Terminal event
                ui.end_spinner();
                let was_cancelled = cancel.is_cancelled();
                let (final_status, final_detail) = match event {
                    Event::Directory(folder, entries) => {
                        let key = parent_id(&folder).to_owned();
                        ui.dir_cache
                            .borrow_mut()
                            .insert(key.clone(), (std::time::Instant::now(), entries.clone()));
                        if ui.content_stack.visible_child_name().as_deref() != Some("transfers")
                            && parent_id(&ui.folder.borrow()) == key
                        {
                            ui.show_directory(folder, entries, true);
                        }
                        if was_cancelled {
                            (TransferStatus::Cancelled, "传输已取消".into())
                        } else {
                            let summary = if !counts.is_empty() && !metrics.is_empty() {
                                format!("{counts} · {metrics}")
                            } else {
                                "上传完成".into()
                            };
                            (TransferStatus::Completed, summary)
                        }
                    }
                    Event::Complete(message) => {
                        if was_cancelled {
                            (TransferStatus::Cancelled, "传输已取消".into())
                        } else {
                            (TransferStatus::Completed, message)
                        }
                    }
                    Event::Failed(_) if was_cancelled => {
                        (TransferStatus::Cancelled, "传输已取消".into())
                    }
                    Event::Failed(message) => {
                        let msg = displayed_error(&message).to_owned();
                        ui.notify(NoticeKind::Warning, &format!("{title}：{msg}"));
                        (TransferStatus::Failed, msg)
                    }
                    _ => (TransferStatus::Completed, "已完成".into()),
                };

                if let Some(item) = ui
                    .transfers
                    .borrow_mut()
                    .iter_mut()
                    .find(|t| t.id == task_id)
                {
                    if let Some(row) = item.row.take() {
                        ui.transfer_list_box.remove(&row);
                        item.row_bar = None;
                        item.row_detail = None;
                    }
                    item.status = final_status;
                    item.pulsing = false;
                    item.fraction = if final_status == TransferStatus::Completed {
                        1.0
                    } else {
                        0.0
                    };
                    item.detail = final_detail.clone();
                    item.finished_date = glib::DateTime::now_local()
                        .ok()
                        .and_then(|dt| dt.format("%Y-%m-%d").ok())
                        .map(|s| s.to_string());
                    item.cancel = None;
                }
                if final_status == TransferStatus::Completed {
                    ui.notify(NoticeKind::Success, &format!("{title}：{final_detail}"));
                }
                if ui.content_stack.visible_child_name().as_deref() == Some("transfers") {
                    ui.sync_transfer_list();
                }
                ui.update_transfer_badges();
                if !ui.has_active_transfers() {
                    ui.update_actions();
                }
                break;
            }
        });
    }

    fn job(
        self: &Rc<Self>,
        status: &'static str,
        action: impl FnOnce(Sender<Event>) -> JobResult<Event> + Send + 'static,
    ) {
        self.run_job(status, false, action);
    }

    // Lightweight file operations (create/rename/trash/copy/move) run independently
    // of long-running uploads/downloads so the user can keep organizing files during transfers.
    fn run_file_op(
        self: &Rc<Self>,
        status: &'static str,
        action: impl FnOnce(Sender<Event>) -> JobResult<Event> + Send + 'static,
    ) {
        self.active_ops.set(self.active_ops.get().saturating_add(1));
        self.begin_spinner();
        self.begin_nav_progress();
        if !self.busy.get() {
            self.status.set_text(status);
        }

        let (async_tx, mut async_rx) = tokio::sync::mpsc::unbounded_channel::<Event>();
        let (mpsc_tx, mpsc_rx) = mpsc::channel::<Event>();
        thread::spawn(move || {
            for ev in mpsc_rx {
                if async_tx.send(ev).is_err() {
                    break;
                }
            }
        });
        thread::spawn(move || {
            let event =
                action(mpsc_tx.clone()).unwrap_or_else(|error| Event::Failed(error.to_string()));
            let _ = mpsc_tx.send(event);
        });

        let ui = Rc::clone(self);
        glib::MainContext::default().spawn_local(async move {
            while let Some(event) = async_rx.recv().await {
                if let Event::Trashed(id, name) = event {
                    ui.remove_model_entry(&id);
                    let key = parent_id(&ui.folder.borrow()).to_owned();
                    ui.dir_cache.borrow_mut().remove(&key);
                    if !ui.busy.get() {
                        ui.status.set_text(&format!("已移到回收站：{name}"));
                    }
                    continue;
                }
                ui.active_ops.set(ui.active_ops.get().saturating_sub(1));
                ui.end_spinner();
                ui.end_nav_progress();
                match event {
                    Event::Directory(folder, entries) => {
                        let key = parent_id(&folder).to_owned();
                        ui.dir_cache
                            .borrow_mut()
                            .insert(key.clone(), (std::time::Instant::now(), entries.clone()));
                        if parent_id(&ui.folder.borrow()) == key {
                            ui.show_directory(folder, entries, true);
                        }
                        if key == "view:trash" {
                            ui.refresh_storage_quota();
                        }
                    }
                    Event::Complete(message) => {
                        if ui.is_trash_view() {
                            ui.refresh_storage_quota();
                        }
                        if ui.busy.get() {
                            ui.notify(NoticeKind::Success, &message);
                        } else {
                            ui.status.set_text(&message);
                        }
                    }
                    Event::Failed(message) => {
                        ui.notify(NoticeKind::Warning, displayed_error(&message));
                    }
                    _ => {}
                }
                ui.update_actions();
                break;
            }
        });
    }

    fn run_job(
        self: &Rc<Self>,
        status: &'static str,
        is_transfer: bool,
        action: impl FnOnce(Sender<Event>) -> JobResult<Event> + Send + 'static,
    ) {
        if self.busy.replace(true) {
            return;
        }
        if self.logging_in.get() {
            self.login.set_sensitive(false);
        }
        if is_transfer {
            self.download_bar.set_fraction(0.0);
            self.download_bar.set_text(Some("准备中…"));
            self.download_bar.show();
        }
        self.begin_spinner();
        self.status.set_text(status);
        self.update_actions();

        let (async_tx, mut async_rx) = tokio::sync::mpsc::unbounded_channel::<Event>();
        let (mpsc_tx, mpsc_rx) = mpsc::channel::<Event>();
        thread::spawn(move || {
            for ev in mpsc_rx {
                if async_tx.send(ev).is_err() {
                    break;
                }
            }
        });
        thread::spawn(move || {
            let event =
                action(mpsc_tx.clone()).unwrap_or_else(|error| Event::Failed(error.to_string()));
            let _ = mpsc_tx.send(event);
        });

        let ui = Rc::clone(self);
        let pulsing = Rc::new(Cell::new(false));
        let start_pulse = {
            let ui = Rc::clone(self);
            let pulsing = Rc::clone(&pulsing);
            move || {
                if !pulsing.replace(true) {
                    let ui = Rc::downgrade(&ui);
                    let pulsing = Rc::clone(&pulsing);
                    glib::timeout_add_local(Duration::from_millis(90), move || {
                        if !pulsing.get() {
                            return glib::ControlFlow::Break;
                        }
                        if let Some(ui) = ui.upgrade() {
                            ui.download_bar.pulse();
                            glib::ControlFlow::Continue
                        } else {
                            pulsing.set(false);
                            glib::ControlFlow::Break
                        }
                    });
                }
            }
        };

        let mut downloading: Option<(u64, Option<u64>)> = None;
        let mut counts = String::new();
        let mut metrics = String::new();
        let mut total_bytes = None;
        let mut file_count = (0, 0);
        let mut measured = (0, Duration::ZERO);

        glib::MainContext::default().spawn_local(async move {
            while let Some(mut event) = async_rx.recv().await {
                // Coalesce bursty Progress events so rapid multi-stream updates never lag GTK.
                while matches!(event, Event::Progress(..)) {
                    match async_rx.try_recv() {
                        Ok(next @ Event::Progress(..)) => event = next,
                        Ok(other) => {
                            // Apply the latest Progress first, then process `other`.
                            if let (Some((saved, total)), Event::Progress(bytes, elapsed)) =
                                (downloading, &event)
                            {
                                ui.display_download(saved.saturating_add(*bytes), total, *elapsed);
                            }
                            event = other;
                            break;
                        }
                        Err(_) => break,
                    }
                }
                if let Event::Accounts(res) = event {
                    ui.cached_accounts.replace(Some(res.map_err(|_| ())));
                    ui.refresh_account();
                    continue;
                }

                if matches!(
                    event,
                    Event::DownloadFile { .. } | Event::DownloadPreparing | Event::Progress(..)
                ) && ui
                    .transfer_cancel
                    .borrow()
                    .as_ref()
                    .is_some_and(|c| c.is_cancelled())
                {
                    continue;
                }

                if matches!(event, Event::DownloadPreparing) {
                    ui.download_bar.show();
                    ui.download_bar.set_text(Some("准备下载"));
                    ui.status.set_text("正在统计目录和文件大小…");
                    start_pulse();
                    continue;
                }
                if let Event::DownloadFile { saved, total } = event {
                    downloading = Some((saved, total));
                    ui.download_bar.show();
                    if total.is_some() {
                        pulsing.set(false);
                    } else {
                        start_pulse();
                    }
                    ui.display_download(saved, total, Duration::ZERO);
                    continue;
                }
                if let (Some((saved, total)), Event::Progress(bytes, elapsed)) =
                    (downloading, &event)
                {
                    ui.display_download(saved.saturating_add(*bytes), total, *elapsed);
                    continue;
                }
                match event {
                    Event::UploadSize(size) => {
                        total_bytes = Some(size);
                        ui.download_bar.show();
                        ui.download_bar.set_text(Some("上传中"));
                        continue;
                    }
                    Event::UploadCount(done, total) => {
                        file_count = (done, total);
                        counts = format!("已上传 {done} / {total} 个文件");
                    }
                    Event::Progress(bytes, elapsed) => {
                        measured = (bytes, elapsed);
                        if let Some(total) = total_bytes {
                            let fraction = download_fraction(bytes, total);
                            ui.download_bar.set_fraction(fraction);
                            ui.download_bar
                                .set_text(Some(&format!("上传 {:.0}%", (100. * fraction).floor())));
                        }
                        let rate = bytes as f64 / elapsed.as_secs_f64().max(0.001) / 1048576.;
                        metrics = format!("{} · {rate:.2} MiB/s", display_size(bytes as i64));
                    }
                    _ => {}
                }
                if matches!(event, Event::Progress(..) | Event::UploadCount(..)) {
                    let mut parts = vec![counts.clone(), metrics.clone()];
                    if let Some(size) = total_bytes {
                        if ui
                            .transfer_cancel
                            .borrow()
                            .as_ref()
                            .is_some_and(|c| c.is_cancelled())
                        {
                            parts.push("正在取消…".into());
                        } else if file_count.0 < file_count.1 {
                            parts.push(eta_label(
                                size,
                                measured.0,
                                file_count.1,
                                file_count.0,
                                measured.1,
                            ));
                        }
                    }
                    ui.status.set_text(
                        &parts
                            .into_iter()
                            .filter(|s| !s.is_empty())
                            .collect::<Vec<_>>()
                            .join(" · "),
                    );
                    continue;
                }
                if let Event::Trashed(id, name) = event {
                    ui.remove_model_entry(&id);
                    let key = parent_id(&ui.folder.borrow()).to_owned();
                    ui.dir_cache.borrow_mut().remove(&key);
                    ui.status.set_text(&format!("已移到回收站：{name}"));
                    continue;
                }

                pulsing.set(false);
                let cancelled = ui
                    .transfer_cancel
                    .borrow_mut()
                    .take()
                    .is_some_and(|c| c.is_cancelled());
                let had_transfer = downloading.is_some() || total_bytes.is_some();
                if keep_completed_bar(
                    had_transfer,
                    !cancelled && !matches!(event, Event::Failed(_)),
                ) {
                    ui.download_bar.set_fraction(1.);
                    ui.download_bar.set_text(Some("100%"));
                    ui.download_bar.show();
                } else if cancelled {
                    ui.download_bar.set_fraction(0.);
                    ui.download_bar.set_text(Some("已取消"));
                    ui.download_bar.show();
                } else if is_transfer {
                    ui.download_bar.set_fraction(0.);
                    ui.download_bar.set_text(Some("等待传输"));
                    ui.download_bar.hide();
                }
                ui.cancel_button.hide();
                ui.busy.set(false);
                ui.end_spinner();
                ui.login.set_sensitive(true);
                let was_login = ui.logging_in.replace(false);
                match event {
                    Event::Directory(folder, entries) => {
                        let key = parent_id(&folder).to_owned();
                        ui.dir_cache
                            .borrow_mut()
                            .insert(key.clone(), (std::time::Instant::now(), entries.clone()));
                        if parent_id(&ui.folder.borrow()) == key || ui.folder.borrow().is_empty() {
                            ui.show_directory(folder, entries, false);
                        }
                        if !counts.is_empty() {
                            ui.status.set_text(&format!(
                                "{}{} · {metrics}",
                                if cancelled { "已取消 · " } else { "" },
                                counts
                            ));
                        }
                    }
                    Event::Accounts(_) | Event::Trashed(_, _) => unreachable!(),
                    Event::Complete(message) => {
                        if message.contains("已自动跳过") {
                            ui.notify(NoticeKind::Success, &message);
                        } else {
                            ui.status.set_text(&message);
                        }
                    }
                    Event::Failed(_) if cancelled => ui.notify(NoticeKind::Info, "传输已取消。"),
                    Event::Failed(message) => {
                        ui.status.set_text(if was_login {
                            "登录或读取账号失败"
                        } else {
                            "操作失败"
                        });
                        let dialog = gtk::MessageDialog::new(
                            Some(&ui.window),
                            gtk::DialogFlags::MODAL,
                            gtk::MessageType::Error,
                            gtk::ButtonsType::Close,
                            "Google Drive 操作失败",
                        );
                        dialog.set_secondary_text(Some(displayed_error(&message)));
                        if is_quota_error(&message) {
                            dialog.add_button("打开网页版", ResponseType::Other(1));
                            dialog.set_default_response(ResponseType::Close);
                        }
                        let status = ui.status.clone();
                        dialog.connect_response(move |dialog, response| {
                            if response == ResponseType::Other(1) {
                                if let Err(error) = gio::AppInfo::launch_default_for_uri(
                                    DRIVE_WEB,
                                    gio::AppLaunchContext::NONE,
                                ) {
                                    status.set_text(&format!("无法打开浏览器：{error}"));
                                }
                            }
                            dialog.close();
                        });
                        dialog.show();
                    }
                    Event::Progress(..)
                    | Event::DownloadPreparing
                    | Event::DownloadFile { .. }
                    | Event::UploadSize(_)
                    | Event::UploadCount(_, _) => {
                        unreachable!()
                    }
                }
                ui.refresh_account();
                ui.update_actions();
                break;
            }
        });
    }

    fn is_system_connected(&self) -> bool {
        self.cached_accounts
            .borrow()
            .as_ref()
            .is_some_and(|r| r.as_ref().is_ok_and(|roots| !roots.is_empty()))
    }

    fn refresh_account(&self) -> bool {
        let (label, hint, connected) = if drive::uses_system_account() {
            match self.cached_accounts.borrow().as_ref() {
                Some(Ok(roots)) if !roots.is_empty() => {
                    let folder = self.folder.borrow();
                    let name = account_name(roots, folder.first().map(|(id, _)| id.as_str()));
                    (
                        name.clone(),
                        format!("已连接 · {name}。点击管理系统在线账号"),
                        true,
                    )
                }
                Some(Ok(_)) => ("登录 Google".into(), "连接 Google 云端硬盘".into(), false),
                Some(Err(())) => (
                    "检查账号".into(),
                    "暂时无法读取系统在线账号，点击重试".into(),
                    false,
                ),
                None => ("正在检查账号…".into(), "正在读取系统在线账号".into(), false),
            }
        } else if drive::logged_in() {
            (
                "Google 账号".into(),
                "已保存授权，点击重新授权".into(),
                true,
            )
        } else {
            ("登录 Google".into(), "在浏览器中登录 Google".into(), false)
        };
        self.login_label.set_text(&label);
        self.login.set_tooltip_text(Some(&hint));
        self.sidebar.set_sensitive(connected);
        self.toolbar.set_sensitive(connected);
        connected
    }

    fn refresh_account_async(self: &Rc<Self>) {
        if !drive::uses_system_account() {
            if self.refresh_account() {
                self.navigate(Vec::new());
                self.refresh_storage_quota();
                self.prefetch_special_views();
            } else {
                self.show_empty_state(
                    "network-offline-symbolic",
                    "尚未连接 Google 云端硬盘",
                    "点击右上角「登录 Google」完成授权后即可浏览和传输文件",
                );
                self.status.set_text("点击「登录 Google」连接云端硬盘。");
                self.toolbar.set_sensitive(false);
            }
            return;
        }
        self.begin_spinner();
        self.status.set_text("正在读取系统 Google 账号…");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        thread::spawn(move || {
            let fetched = system_drive::accounts().map_err(|_| ());
            let _ = tx.send(fetched);
        });
        let ui = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            if let Some(fetched) = rx.recv().await {
                if let Some(ui) = ui.upgrade() {
                    ui.end_spinner();
                    ui.cached_accounts.replace(Some(fetched));
                    if ui.refresh_account() {
                        ui.navigate(Vec::new());
                        ui.refresh_storage_quota();
                        ui.prefetch_special_views();
                    } else {
                        ui.show_empty_state(
                            "network-offline-symbolic",
                            "尚未连接 Google 云端硬盘",
                            "点击右上角「登录 Google」完成授权后即可浏览和传输文件",
                        );
                        ui.status.set_text("点击「登录 Google」连接云端硬盘。");
                        ui.toolbar.set_sensitive(false);
                    }
                }
            }
        });
    }

    fn prefetch_special_views(self: &Rc<Self>) {
        let requests = drive::SPECIAL_VIEWS.map(|key| (key, self.dir_cache.borrow_mut().begin(key)));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        thread::spawn(move || {
            let _ = tx.send(drive::prefetch_special_views());
        });
        let ui = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            if let Some(views) = rx.recv().await {
                if let Some(ui) = ui.upgrade() {
                    let now = std::time::Instant::now();
                    let current_key = parent_id(&ui.folder.borrow()).to_owned();
                    let mut cache = ui.dir_cache.borrow_mut();
                    let mut updated_current = None;
                    let mut views: std::collections::HashMap<_, _> = views.into_iter().collect();
                    for (key, request) in requests {
                        if !cache.finish(key, request) {
                            continue;
                        }
                        let Some(entries) = views.remove(key) else {
                            continue;
                        };
                        if key == current_key {
                            updated_current = Some(entries.clone());
                        }
                        cache.insert(key.to_owned(), (now, entries));
                    }
                    drop(cache);
                    if let Some(entries) = updated_current {
                        let folder = ui.folder.borrow().clone();
                        ui.show_directory(folder, entries, true);
                        ui.update_actions();
                    }
                }
            }
        });
    }

    fn show_empty_state(&self, icon_name: &str, title: &str, desc: &str) {
        self.empty_icon
            .set_from_icon_name(Some(icon_name), gtk::IconSize::Dialog);
        self.empty_title.set_text(title);
        self.empty_desc.set_text(desc);
        self.content_stack.set_visible_child_name("empty");
    }

    fn update_actions(&self) {
        let folder = self.folder.borrow();
        let at_mydrive_root = self
            .mydrive_root
            .borrow()
            .as_ref()
            .is_some_and(|md| folder.len() == 1 && folder[0].0 == md.0);
        self.up.set_sensitive(!folder.is_empty() && !at_mydrive_root);
        let hist = self.nav_history.borrow();
        self.back_btn.set_sensitive(hist.can_back());
        self.forward_btn.set_sensitive(hist.can_forward());
        drop(hist);
        drop(folder);
        let in_trash = self.is_trash_view();
        let items = self.download_selection();
        let count = items.len();
        let can_download =
            !in_trash && count > 0 && items.iter().any(|i| !is_non_downloadable(&i.mime));
        let can_delete =
            count > 0 && items.iter().all(|i| can_trash(&i.id, i.is_dir));
        self.ctx_download_btn.set_visible(!in_trash && count > 0);
        self.ctx_download_btn.set_sensitive(can_download);
        self.ctx_restore_btn.set_visible(in_trash && count > 0);
        self.ctx_restore_btn.set_sensitive(in_trash && count > 0);
        self.ctx_trash_btn.set_visible(count > 0);
        self.ctx_trash_btn.set_sensitive(can_delete);
        self.ctx_trash_btn.set_tooltip_text(Some(if in_trash {
            "彻底删除 (Delete)"
        } else {
            "移到回收站 (Delete)"
        }));
        self.empty_trash_btn
            .set_sensitive(in_trash && self.item_count.get() > 0);

        if !self.busy.get() && !self.has_active_transfers() && self.toolbar.is_sensitive() {
            let total = self.item_count.get();
            if count == 0 && self.model_cursor.get() < self.current_entries.borrow().len() {
                self.status.set_text("正在加载目录…");
            } else if count == 0 {
                self.status.set_text(&format!("共 {total} 项"));
            } else {
                let file_bytes: i64 = items
                    .iter()
                    .filter(|i| !i.is_dir && i.size >= 0)
                    .map(|i| i.size)
                    .sum();
                let has_files = items.iter().any(|i| !i.is_dir && i.size >= 0);
                if has_files {
                    self.status.set_text(&format!(
                        "共 {total} 项 · 已选 {count} 项 ({})",
                        display_size(file_bytes)
                    ));
                } else {
                    self.status
                        .set_text(&format!("共 {total} 项 · 已选 {count} 项"));
                }
            }
        }
    }

    fn navigate(self: &Rc<Self>, folder: Folder) {
        self.navigate_internal(folder, true, false);
    }

    fn navigate_internal(self: &Rc<Self>, folder: Folder, record_history: bool, force_fresh: bool) {
        let key = parent_id(&folder).to_owned();
        if force_fresh {
            self.dir_cache.borrow_mut().remove(&key);
        } else {
            let cached = self.dir_cache.borrow_mut().lookup(&key);
            if let Some((age, entries)) = cached {
                if let Some(prev) = self.nav_cancel.borrow_mut().take() {
                    prev.cancel();
                }
                self.nav_seq.set(self.nav_seq.get().wrapping_add(1));
                if record_history {
                    self.nav_history.borrow_mut().push(folder.clone());
                }
                self.show_directory(folder.clone(), entries, false);
                self.refresh_account();
                self.update_actions();
                if age >= Duration::from_secs(15) {
                    self.silent_revalidate(folder);
                }
                return;
            }
        }
        self.fetch_directory_async(folder, record_history);
    }

    fn fetch_directory_async(self: &Rc<Self>, folder: Folder, record_history: bool) {
        if let Some(prev) = self.nav_cancel.borrow_mut().take() {
            prev.cancel();
        }
        let cancel = gio::Cancellable::new();
        self.nav_cancel.replace(Some(cancel.clone()));
        let seq = self.nav_seq.get().wrapping_add(1);
        self.nav_seq.set(seq);
        if record_history {
            self.nav_history.borrow_mut().push(folder.clone());
            self.update_actions();
        }
        // Optimistically update sidebar highlight and breadcrumbs immediately on click.
        self.update_sidebar_active(&folder);
        self.rebuild_breadcrumbs(&folder);

        self.begin_spinner();
        self.begin_nav_progress();
        if !self.busy.get() {
            self.status.set_text("正在读取目录…");
        }

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let request = self.dir_cache.borrow_mut().begin(parent_id(&folder));
        let target_folder = folder.clone();
        let cancel_bg = cancel.clone();
        thread::spawn(move || {
            let res = drive::list_cancellable(parent_id(&target_folder), &cancel_bg)
                .map_err(|e| e.to_string());
            let _ = tx.send(res);
        });

        let ui = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            if let Some(res) = rx.recv().await {
                if let Some(ui) = ui.upgrade() {
                    ui.end_spinner();
                    ui.end_nav_progress();
                    let key = parent_id(&folder);
                    let current = ui.dir_cache.borrow_mut().finish(key, request);
                    if ui.nav_seq.get() != seq || cancel.is_cancelled() {
                        return;
                    }
                    ui.nav_cancel.borrow_mut().take();
                    if !current {
                        ui.navigate_internal(folder, false, false);
                        return;
                    }
                    match res {
                        Ok(entries) => {
                            ui.dir_cache.borrow_mut().insert(
                                key.to_owned(),
                                (std::time::Instant::now(), entries.clone()),
                            );
                            let same_dir = parent_id(&ui.folder.borrow()) == parent_id(&folder);
                            ui.show_directory(folder, entries, same_dir);
                            ui.refresh_account();
                            ui.update_actions();
                        }
                        Err(message) => {
                            ui.notify(NoticeKind::Warning, displayed_error(&message));
                            ui.update_actions();
                        }
                    }
                }
            }
        });
    }

    fn silent_revalidate(self: &Rc<Self>, folder: Folder) {
        let key = parent_id(&folder).to_owned();
        if self.dir_cache.borrow().is_pending(&key) {
            return;
        }
        let request = self.dir_cache.borrow_mut().begin(&key);
        self.begin_nav_progress();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        thread::spawn(move || {
            let res = drive::list(&key).ok();
            let _ = tx.send(res);
        });
        let ui = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            if let Some(maybe_entries) = rx.recv().await {
                if let Some(ui) = ui.upgrade() {
                    ui.end_nav_progress();
                    let key = parent_id(&folder).to_owned();
                    let mut cache = ui.dir_cache.borrow_mut();
                    if !cache.finish(&key, request) {
                        return;
                    }
                    let Some(entries) = maybe_entries else {
                        return;
                    };
                    let changed = cache.values.get(&key).is_none_or(|(_, old)| *old != entries);
                    cache.insert(key.clone(), (std::time::Instant::now(), entries.clone()));
                    drop(cache);
                    if changed && parent_id(&ui.folder.borrow()) == key {
                        ui.show_directory(folder, entries, true);
                        ui.update_actions();
                    }
                }
            }
        });
    }

    fn navigate_fresh(self: &Rc<Self>, folder: Folder) {
        self.navigate_internal(folder, false, true);
    }

    fn go_back(self: &Rc<Self>) {
        if let Some(target) = self.nav_history.borrow_mut().back() {
            self.navigate_internal(target, false, false);
        } else {
            self.go_up();
        }
    }

    fn go_forward(self: &Rc<Self>) {
        if let Some(target) = self.nav_history.borrow_mut().forward() {
            self.navigate_internal(target, false, false);
        }
    }

    fn go_up(self: &Rc<Self>) {
        let mut folder = self.folder.borrow().clone();
        if let Some(md) = self.mydrive_root.borrow().as_ref() {
            if folder.len() == 1 && folder[0].0 == md.0 {
                return;
            }
        }
        if folder.pop().is_some() {
            self.navigate(folder);
        }
    }

    fn rebuild_breadcrumbs(self: &Rc<Self>, folder: &Folder) {
        for child in self.breadcrumb_box.children() {
            self.breadcrumb_box.remove(&child);
        }
        let make_crumb = |label_text: &str, is_current: bool, target: Folder, ui: &Rc<Self>| {
            let btn = Button::with_label(label_text);
            btn.set_relief(gtk::ReliefStyle::None);
            btn.set_can_focus(false);
            let ctx = btn.style_context();
            ctx.add_class("dw-crumb");
            if is_current {
                ctx.add_class("dw-crumb-current");
            }
            if let Some(lbl) = btn.child().and_then(|w| w.downcast::<Label>().ok()) {
                lbl.set_max_width_chars(26);
                lbl.set_ellipsize(gtk::pango::EllipsizeMode::End);
            }
            if !is_current {
                btn.connect_clicked(glib::clone!(@weak ui => move |_| {
                    ui.navigate(target.clone());
                }));
            }
            btn
        };

        let scroll_to_end = |scroll: ScrolledWindow| {
            glib::idle_add_local_once(move || {
                let adj = scroll.hadjustment();
                let upper = (adj.upper() - adj.page_size()).max(0.0);
                adj.set_value(upper);
            });
        };

        let starts_at_root_label = folder.first().is_some_and(|(id, _)| {
            id.starts_with("view:")
                || self
                    .mydrive_root
                    .borrow()
                    .as_ref()
                    .is_some_and(|md| md.0 == *id)
        });
        if starts_at_root_label {
            for (idx, (_, name)) in folder.iter().enumerate() {
                if idx > 0 {
                    let sep =
                        gtk::Image::from_icon_name(Some("go-next-symbolic"), gtk::IconSize::Menu);
                    sep.style_context().add_class("dw-crumb-sep");
                    self.breadcrumb_box.pack_start(&sep, false, false, 0);
                }
                let is_current = idx + 1 == folder.len();
                let prefix = folder[..=idx].to_vec();
                let btn = make_crumb(name, is_current, prefix, self);
                self.breadcrumb_box.pack_start(&btn, false, false, 0);
            }
            self.breadcrumb_box.show_all();
            scroll_to_end(self.breadcrumb_scroll.clone());
            return;
        }

        let root_btn = make_crumb("My Drive", folder.is_empty(), Vec::new(), self);
        self.breadcrumb_box.pack_start(&root_btn, false, false, 0);

        for (idx, (_, name)) in folder.iter().enumerate() {
            let sep = gtk::Image::from_icon_name(Some("go-next-symbolic"), gtk::IconSize::Menu);
            sep.style_context().add_class("dw-crumb-sep");
            self.breadcrumb_box.pack_start(&sep, false, false, 0);

            let is_current = idx + 1 == folder.len();
            let prefix = folder[..=idx].to_vec();
            let btn = make_crumb(name, is_current, prefix, self);
            self.breadcrumb_box.pack_start(&btn, false, false, 0);
        }
        self.breadcrumb_box.show_all();
        scroll_to_end(self.breadcrumb_scroll.clone());
    }

    fn remove_model_entry(&self, id: &str) {
        let mut entries = self.current_entries.borrow_mut();
        if let Some(index) = entries.iter().position(|entry| entry.id == id) {
            entries.remove(index);
            if index < self.model_cursor.get() {
                self.model_cursor.set(self.model_cursor.get() - 1);
            }
        }
        drop(entries);
        let mut row = self.model.iter_first();
        while let Some(iter) = row {
            if self
                .model
                .value(&iter, ID as i32)
                .get::<String>()
                .ok()
                .as_deref()
                == Some(id)
            {
                self.model.remove(&iter);
                self.item_count.set(self.item_count.get().saturating_sub(1));
                break;
            }
            row = self.model.iter_next(&iter).then_some(iter);
        }
        if self.item_count.get() == 0
            && self.model_cursor.get() == self.current_entries.borrow().len()
            && self.content_stack.visible_child_name().as_deref() != Some("transfers")
        {
            self.finish_model();
        }
    }

    fn populate_model(
        self: &Rc<Self>,
        query: String,
        append: bool,
        selected: std::collections::HashSet<String>,
        scroll: Option<f64>,
    ) {
        let generation = self.model_generation.get().wrapping_add(1);
        self.model_generation.set(generation);
        self.model_query.replace(query.clone());
        if !append {
            self.model.clear();
            self.model_cursor.set(0);
            self.item_count.set(0);
        }
        self.content_stack.set_visible_child_name("list");
        let query = query.trim().to_ascii_lowercase();
        let now = glib::DateTime::now_local().ok();
        let initial_cursor = self.model_cursor.get();
        let weak = Rc::downgrade(self);
        let render = move || {
            let Some(ui) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if ui.model_generation.get() != generation {
                return glib::ControlFlow::Break;
            }
            let entries = ui.current_entries.borrow();
            let start = ui.model_cursor.get();
            let batch = row_batch(start, entries.len());
            let end = batch.end;
            let mut shown = ui.item_count.get();
            for entry in &entries[batch] {
                let kind = file_kind_label(entry);
                if !query.is_empty()
                    && !entry.name.to_ascii_lowercase().contains(&query)
                    && !kind.to_ascii_lowercase().contains(&query)
                {
                    continue;
                }
                let size = if entry.is_dir {
                    "—".to_owned()
                } else {
                    display_size(entry.size)
                };
                let modified_str = display_modified_with_now(entry.modified, now.as_ref());
                let icon_pixbuf = resolve_entry_icon(entry);
                let iter = ui.model.insert_with_values(
                    None,
                    &[
                        (NAME, &entry.name),
                        (KIND, &kind),
                        (SIZE, &size),
                        (IS_DIRECTORY, &entry.is_dir),
                        (ID, &entry.id),
                        (MIME, &entry.mime),
                        (ICON, &icon_pixbuf),
                        (RAW_SIZE, &entry.size),
                        (MODIFIED, &modified_str),
                        (RAW_MODIFIED, &entry.modified),
                        (CHECKSUM, &entry.checksum),
                    ],
                );
                if !append && selected.contains(&entry.id) {
                    ui.tree.selection().select_iter(&iter);
                }
                shown += 1;
            }
            ui.item_count.set(shown);
            ui.model_cursor.set(end);
            if end < entries.len() {
                return glib::ControlFlow::Continue;
            }
            drop(entries);
            if ui.content_stack.visible_child_name().as_deref() != Some("transfers") {
                ui.finish_model();
                if start != initial_cursor {
                    ui.update_actions();
                }
            }
            if let Some(vpos) = scroll.filter(|_| !append) {
                let weak = Rc::downgrade(&ui);
                glib::idle_add_local_once(move || {
                    if let Some(ui) = weak.upgrade() {
                        if ui.model_generation.get() == generation {
                            let adj = ui.tree_scroll.vadjustment();
                            adj.set_value(vpos.min((adj.upper() - adj.page_size()).max(0.0)));
                        }
                    }
                });
            }
            glib::ControlFlow::Break
        };
        if render() == glib::ControlFlow::Continue {
            glib::idle_add_local(render);
        }
    }

    fn finish_model(&self) {
        if self.current_entries.borrow().is_empty() {
            if self.is_trash_view() {
                self.show_empty_state(
                    "user-trash-symbolic",
                    "回收站为空",
                    "移到回收站的项目会显示在这里，并在 30 天后自动永久删除",
                );
            } else {
                self.show_empty_state(
                    "folder-open-symbolic",
                    "此文件夹为空",
                    "拖入本地文件、右键空白处，或点击左上角「+ 新建」",
                );
            }
        } else if self.item_count.get() == 0 {
            self.show_empty_state(
                "edit-find-symbolic",
                "没有匹配的项目",
                "试试修改搜索关键词，或按 Esc 清除筛选",
            );
        } else {
            self.content_stack.set_visible_child_name("list");
        }
    }

    fn rebuild_mydrive_sidebar(self: &Rc<Self>, base: &(String, String), entries: &[Entry]) {
        for child in self.mydrive_subfolders.children() {
            self.mydrive_subfolders.remove(&child);
        }
        let dirs: Vec<&Entry> = entries.iter().filter(|e| e.is_dir).collect();
        for dir in dirs {
            let btn = Button::new();
            btn.set_relief(gtk::ReliefStyle::None);
            btn.style_context().add_class("dw-nav-sub");
            let row = gtk::Box::new(Orientation::Horizontal, 8);
            let ic = gtk::Image::from_icon_name(Some("folder-symbolic"), gtk::IconSize::Menu);
            let lbl = Label::new(Some(&dir.name));
            lbl.set_xalign(0.0);
            lbl.set_ellipsize(gtk::pango::EllipsizeMode::End);
            row.pack_start(&ic, false, false, 0);
            row.pack_start(&lbl, true, true, 0);
            btn.add(&row);

            let target = vec![base.clone(), (dir.id.clone(), dir.name.clone())];
            btn.connect_clicked(glib::clone!(@weak self as ui => move |_| {
                ui.navigate(target.clone());
            }));
            self.mydrive_subfolders.pack_start(&btn, false, false, 0);
        }
        self.mydrive_subfolders.show_all();
    }

    fn navigate_mydrive(self: &Rc<Self>) {
        if let Some(root) = self.mydrive_root.borrow().clone() {
            self.navigate(vec![root]);
        } else {
            self.navigate(Vec::new());
        }
    }

    fn show_directory(self: &Rc<Self>, folder: Folder, entries: Vec<Entry>, preserve_view: bool) {
        // Auto-enter "My Drive" when landing on the GVfs single-account wrapper root.
        if folder.is_empty() && drive::uses_system_account() {
            if let Some(md) = entries
                .iter()
                .find(|e| e.is_dir && e.name == "My Drive")
                .map(|e| (e.id.clone(), e.name.clone()))
            {
                self.mydrive_root.replace(Some(md.clone()));
                self.nav_history.borrow_mut().replace_current(vec![md.clone()]);
                self.navigate_internal(vec![md], false, false);
                return;
            }
        }
        let saved_selected: std::collections::HashSet<String> = if preserve_view {
            self.selected_items().into_iter().map(|i| i.0).collect()
        } else {
            Default::default()
        };
        let saved_scroll = if preserve_view {
            Some(self.tree_scroll.vadjustment().value())
        } else {
            None
        };
        if let Some(md) = self.mydrive_root.borrow().clone() {
            if folder.len() == 1 && folder[0].0 == md.0 {
                self.rebuild_mydrive_sidebar(&md, &entries);
            }
        } else if folder.is_empty() && !drive::uses_system_account() {
            self.rebuild_mydrive_sidebar(&("root".into(), "My Drive".into()), &entries);
        }
        let is_trash = parent_id(&folder) == "view:trash";
        self.trash_banner.set_visible(is_trash);
        self.modified_col.set_title(if is_trash {
            "移入回收站时间"
        } else {
            "修改时间"
        });
        let total = entries.len();
        self.folder.replace(folder.clone());
        let active_query = if preserve_view && self.search_bar.is_search_mode() {
            self.search_entry.text().to_string()
        } else {
            if self.search_bar.is_search_mode() {
                self.search_entry.set_text("");
                self.search_bar.set_search_mode(false);
            }
            String::new()
        };
        let append = preserve_view && can_append_rows(
            &self.current_entries.borrow(), &entries, self.model_cursor.get(),
            &self.model_query.borrow(), &active_query,
        );
        self.current_entries.replace(entries);
        self.search_seq.set(self.search_seq.get().wrapping_add(1));
        self.populate_model(active_query, append, saved_selected, saved_scroll);
        if !preserve_view {
            self.tree_scroll.vadjustment().set_value(0.0);
        }
        self.rebuild_breadcrumbs(&folder);
        self.update_sidebar_active(&folder);

        let subtitle = match folder.last() {
            Some((_, name)) => format!("{name} · {total} 项"),
            None => format!("我的云端硬盘 · {total} 项"),
        };
        self.header.set_subtitle(Some(&subtitle));
        if !self.busy.get() {
            if self.model_cursor.get() < total {
                self.status.set_text("正在加载目录…");
            } else {
                self.status.set_text(&format!("共 {} 项", self.item_count.get()));
            }
        }
        self.folder.replace(folder);
        self.prefetch_visible_subfolders();
    }

    fn prefetch_visible_subfolders(self: &Rc<Self>) {
        let subfolders: Vec<String> = {
            let cache = self.dir_cache.borrow();
            self.current_entries
                .borrow()
                .iter()
                .filter(|e| e.is_dir)
                .filter(|e| !cache.values.contains_key(&e.id) && !cache.is_pending(&e.id))
                .take(20)
                .map(|e| e.id.clone())
                .collect()
        };
        if subfolders.is_empty() {
            return;
        }
        let requests: Vec<_> = subfolders
            .iter()
            .map(|key| (key.clone(), self.dir_cache.borrow_mut().begin(key)))
            .collect();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        thread::spawn(move || {
            let _ = tx.send(drive::prefetch_folders(&subfolders));
        });
        let ui = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            if let Some(mut map) = rx.recv().await {
                if let Some(ui) = ui.upgrade() {
                    let now = std::time::Instant::now();
                    let mut cache = ui.dir_cache.borrow_mut();
                    for (key, request) in requests {
                        if cache.finish(&key, request) {
                            if let Some(entries) = map.remove(&key) {
                                cache.insert(key, (now, entries));
                            }
                        }
                    }
                }
            }
        });
    }

    fn selected_items(&self) -> Vec<(String, String, bool, String)> {
        let (paths, model) = self.tree.selection().selected_rows();
        paths
            .iter()
            .filter_map(|path| {
                let row = model.iter(path)?;
                Some((
                    model.value(&row, ID as i32).get().ok()?,
                    model.value(&row, NAME as i32).get().ok()?,
                    model.value(&row, IS_DIRECTORY as i32).get().ok()?,
                    model.value(&row, MIME as i32).get().ok()?,
                ))
            })
            .collect()
    }
    fn selected(&self) -> Option<(String, String, bool, String)> {
        let mut items = self.selected_items();
        if items.len() == 1 {
            items.pop()
        } else {
            None
        }
    }
    fn choose_file_async(
        self: &Rc<Self>,
        title: &str,
        action: FileChooserAction,
        name: Option<&str>,
        initial_dir: Option<PathBuf>,
        on_selected: impl FnOnce(Rc<Ui>, PathBuf) + 'static,
    ) {
        // Use a normal, non-modal, detached window so it opens normally and can be moved
        // freely to reveal or interact with the main window behind it.
        let dialog = FileChooserDialog::new(Some(title), None::<&ApplicationWindow>, action);
        dialog.set_modal(false);
        dialog.set_type_hint(gtk::gdk::WindowTypeHint::Normal);
        dialog.set_position(gtk::WindowPosition::Center);
        dialog.set_default_size(680, 460);
        if let Some(app_icon) = render_svg_pixbuf(APP_ICON_SVG, 64) {
            dialog.set_icon(Some(&app_icon));
        }
        dialog.add_buttons(&[
            ("取消", ResponseType::Cancel),
            ("确认", ResponseType::Accept),
        ]);
        dialog.set_default_response(ResponseType::Accept);
        if let Some(dir) = initial_dir.filter(|d| d.is_dir()) {
            let _ = dialog.set_current_folder(dir);
        }
        if let Some(name) = name {
            dialog.set_current_name(name);
        }
        let callback = RefCell::new(Some(on_selected));
        let ui = Rc::downgrade(self);
        dialog.connect_response(move |dlg, resp| {
            let path = (resp == ResponseType::Accept)
                .then(|| dlg.filename())
                .flatten();
            dlg.close();
            if let (Some(path), Some(ui), Some(cb)) =
                (path, ui.upgrade(), callback.borrow_mut().take())
            {
                cb(ui, path);
            }
        });
        dialog.show();
    }

    fn upload(self: &Rc<Self>) {
        self.choose_file_async(
            "选择上传文件",
            FileChooserAction::Open,
            None,
            None,
            |ui, source| {
                ui.upload_paths(vec![source]);
            },
        );
    }

    fn upload_paths(self: &Rc<Self>, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        let entries = self.current_entries.borrow();
        let existing: std::collections::HashSet<_> =
            entries.iter().map(|entry| entry.name.as_str()).collect();
        let mut names = std::collections::HashSet::new();
        for path in &paths {
            let Some(name) = path
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|n| valid_name(n))
            else {
                self.notify(NoticeKind::Warning, "文件名无效，无法上传。");
                return;
            };
            if !names.insert(name.to_owned()) || (!path.is_dir() && existing.contains(name)) {
                self.notify(NoticeKind::Warning, &format!("同名项目已存在：{name}"));
                return;
            }
        }
        let title = if paths.len() == 1 {
            paths[0]
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("上传项目")
                .to_owned()
        } else {
            format!("{} 个上传项目", paths.len())
        };
        let is_dir = paths.len() == 1 && paths[0].is_dir();
        let size_text = if paths.len() == 1 && paths[0].is_file() {
            paths[0]
                .metadata()
                .map(|m| display_size(m.len() as i64))
                .unwrap_or_else(|_| "--".into())
        } else {
            "--".into()
        };
        let folder = self.folder.borrow().clone();
        let cancel = gio::Cancellable::new();
        let cancel_bg = cancel.clone();
        self.spawn_transfer_task(
            TransferKind::Upload,
            title,
            is_dir,
            size_text,
            None,
            cancel,
            move |events| {
            let upload = drive::upload_paths(parent_id(&folder), paths, &events, &cancel_bg);
            if !cancel_bg.is_cancelled() {
                upload?;
            }
            if cancel_bg.is_cancelled() {
                return Ok(match drive::list(parent_id(&folder)) {
                    Ok(entries) => Event::Directory(folder, entries),
                    Err(_) => Event::Complete("上传已取消，请刷新目录。".into()),
                });
            }
            match drive::list(parent_id(&folder)) {
                Ok(entries) => Ok(Event::Directory(folder, entries)),
                Err(_) => Ok(Event::Complete(
                    "上传完成。目录暂未刷新，可点击「刷新」。".into(),
                )),
            }
        });
    }

    fn trash_selected(self: &Rc<Self>) {
        if self.is_trash_view() {
            self.delete_forever_selected();
            return;
        }
        let items = self.selected_items();
        if items.is_empty() || items.iter().any(|i| !can_trash(&i.0, i.2)) {
            return;
        }
        let dirs = items.iter().filter(|i| i.2).count();
        let mut summary = format!("共 {} 项，其中 {} 个文件夹。", items.len(), dirs);
        if dirs > 0 {
            summary.push_str("文件夹内的内容也将移到回收站。");
        }
        for item in items.iter().take(8) {
            summary.push('\n');
            summary.push_str(&item.1);
        }
        if items.len() > 8 {
            summary.push_str("\n…");
        }
        let dialog = gtk::MessageDialog::new(
            Some(&self.window),
            gtk::DialogFlags::MODAL,
            gtk::MessageType::Question,
            gtk::ButtonsType::None,
            "将选中项目移到 Google Drive 回收站？",
        );
        dialog.set_secondary_text(Some(&summary));
        dialog.add_button("取消", ResponseType::Cancel);
        dialog.add_button("移到回收站", ResponseType::Accept);
        dialog.set_default_response(ResponseType::Cancel);
        let confirmed = dialog.run() == ResponseType::Accept;
        dialog.close();
        if confirmed {
            let targets: Vec<(String, String)> =
                items.into_iter().map(|(id, name, _, _)| (id, name)).collect();
            self.run_file_op("正在移到回收站…", move |events| {
                drive::trash_many(targets, |id, name| {
                    let _ = events.send(Event::Trashed(id, name));
                })?;
                Ok(Event::Complete("选中项目已移到回收站。".into()))
            });
        }
    }

    fn restore_selected(self: &Rc<Self>) {
        if !self.is_trash_view() {
            return;
        }
        let items = self.selected_items();
        if items.is_empty() {
            return;
        }
        let targets: Vec<(String, String)> =
            items.into_iter().map(|(id, name, _, _)| (id, name)).collect();
        let count = targets.len();
        // Clear cached folders so restored files appear immediately when switching back.
        self.dir_cache.borrow_mut().clear();
        self.run_file_op("正在还原项目…", move |events| {
            drive::restore_items(targets, |id, name| {
                let _ = events.send(Event::Trashed(id, name));
            })?;
            Ok(Event::Complete(format!("已还原 {count} 个项目。")))
        });
    }

    fn delete_forever_selected(self: &Rc<Self>) {
        if !self.is_trash_view() {
            return;
        }
        let items = self.selected_items();
        if items.is_empty() {
            return;
        }
        let mut summary = format!("将永久删除选中的 {} 个项目，此操作无法撤销。", items.len());
        for item in items.iter().take(8) {
            summary.push('\n');
            summary.push_str(&item.1);
        }
        if items.len() > 8 {
            summary.push_str("\n…");
        }
        let dialog = gtk::MessageDialog::new(
            Some(&self.window),
            gtk::DialogFlags::MODAL,
            gtk::MessageType::Warning,
            gtk::ButtonsType::None,
            "彻底删除选中项目？",
        );
        dialog.set_secondary_text(Some(&summary));
        dialog.add_button("取消", ResponseType::Cancel);
        dialog.add_button("彻底删除", ResponseType::Accept);
        dialog.set_default_response(ResponseType::Cancel);
        let confirmed = dialog.run() == ResponseType::Accept;
        dialog.close();
        if confirmed {
            let targets: Vec<(String, String)> =
                items.into_iter().map(|(id, name, _, _)| (id, name)).collect();
            let count = targets.len();
            self.run_file_op("正在彻底删除…", move |events| {
                drive::delete_forever_items(targets, |id, name| {
                    let _ = events.send(Event::Trashed(id, name));
                })?;
                Ok(Event::Complete(format!("已彻底删除 {count} 个项目。")))
            });
        }
    }

    fn empty_trash_dialog(self: &Rc<Self>) {
        if !self.is_trash_view() {
            return;
        }
        let dialog = gtk::MessageDialog::new(
            Some(&self.window),
            gtk::DialogFlags::MODAL,
            gtk::MessageType::Warning,
            gtk::ButtonsType::None,
            "清空回收站？",
        );
        dialog.set_secondary_text(Some(
            "回收站中的所有项目都将被永久删除，此操作无法撤销。",
        ));
        dialog.add_button("取消", ResponseType::Cancel);
        dialog.add_button("清空回收站", ResponseType::Accept);
        dialog.set_default_response(ResponseType::Cancel);
        let confirmed = dialog.run() == ResponseType::Accept;
        dialog.close();
        if confirmed {
            let folder = self.folder.borrow().clone();
            self.dir_cache.borrow_mut().remove("view:trash");
            self.run_file_op("正在清空回收站…", move |_| {
                drive::empty_trash()?;
                Ok(Event::Directory(folder, Vec::new()))
            });
        }
    }

    fn display_download(&self, bytes: u64, total: Option<u64>, elapsed: Duration) {
        let rate = bytes as f64 / elapsed.as_secs_f64().max(0.001) / 1048576.;
        let mut amount = display_size(bytes as i64);
        if let Some(total) = total {
            let fraction = download_fraction(bytes, total);
            self.download_bar.set_fraction(fraction);
            self.download_bar
                .set_text(Some(&format!("{:.0}%", (fraction * 100.).floor())));
            amount = format!("{amount} / {}", display_size(total as i64));
        } else {
            self.download_bar.set_text(Some("下载中"));
            self.download_bar.pulse();
        }
        self.status
            .set_text(&format!("已下载 {amount} · {rate:.2} MiB/s"));
    }

    fn download_selection(&self) -> Vec<Entry> {
        let (paths, model) = self.tree.selection().selected_rows();
        paths
            .iter()
            .filter_map(|path| {
                let row = model.iter(path)?;
                Some(Entry {
                    checksum: model.value(&row, CHECKSUM as i32).get::<String>().ok(),
                    id: model.value(&row, ID as i32).get().ok()?,
                    name: model.value(&row, NAME as i32).get().ok()?,
                    is_dir: model.value(&row, IS_DIRECTORY as i32).get().ok()?,
                    mime: model.value(&row, MIME as i32).get().ok()?,
                    size: model.value(&row, RAW_SIZE as i32).get().ok()?,
                    modified: model.value(&row, RAW_MODIFIED as i32).get().ok().unwrap_or(0),
                })
            })
            .collect()
    }
    fn download(self: &Rc<Self>) {
        let selected = self.download_selection();
        if selected.is_empty() {
            return;
        }
        let mut items = Vec::with_capacity(selected.len());
        let mut skipped = 0usize;
        for item in selected {
            if is_non_downloadable(&item.mime) {
                skipped += 1;
            } else {
                items.push(item);
            }
        }
        let Some(_first) = items.first() else {
            self.notify(
                NoticeKind::Warning,
                &format!(
                    "已跳过 {skipped} 个仅在线项目（如 Google 地图/表单），没有可下载的文件。"
                ),
            );
            return;
        };
        self.show_download_dialog(items, skipped);
    }

    fn show_download_dialog(self: &Rc<Self>, items: Vec<Entry>, skipped: usize) {
        let initial_dir = self
            .last_download_dir
            .borrow()
            .clone()
            .or_else(load_default_download_dir)
            .or_else(|| glib::user_special_dir(glib::UserDirectory::Downloads))
            .unwrap_or_else(|| PathBuf::from("."));

        let win = gtk::Window::new(gtk::WindowType::Toplevel);
        win.set_title("下载");
        win.set_modal(false);
        win.set_type_hint(gtk::gdk::WindowTypeHint::Normal);
        win.set_position(gtk::WindowPosition::None);
        win.set_default_size(450, 200);
        win.set_resizable(false);
        if let Some(app_icon) = render_svg_pixbuf(APP_ICON_SVG, 64) {
            win.set_icon(Some(&app_icon));
        }
        let (wx, wy) = self.window.position();
        let (ww, wh) = self.window.size();
        let mut target_x = wx + ww - 260;
        let mut target_y = wy + ((wh - 200) * 6) / 10;
        if let Some(display) = gtk::gdk::Display::default() {
            if let Some(monitor) = self
                .window
                .window()
                .and_then(|w| display.monitor_at_window(&w))
                .or_else(|| display.primary_monitor())
            {
                let geo = monitor.workarea();
                let max_x = (geo.x() + geo.width() - 450).max(geo.x());
                let max_y = (geo.y() + geo.height() - 220).max(geo.y());
                target_x = target_x.clamp(geo.x(), max_x);
                target_y = target_y.clamp(geo.y(), max_y);
            }
        }
        win.move_(target_x.max(0), target_y.max(0));

        let content = gtk::Box::new(Orientation::Vertical, 14);
        content.set_margin_top(18);
        content.set_margin_bottom(16);
        content.set_margin_start(22);
        content.set_margin_end(22);

        // Row 1: Item icon + title
        let head = gtk::Box::new(Orientation::Horizontal, 10);
        let first = &items[0];
        let icon = resolve_entry_icon(first)
            .map(|pb| gtk::Image::from_pixbuf(Some(&pb)))
            .unwrap_or_else(|| {
                gtk::Image::from_icon_name(Some("folder-download-symbolic"), gtk::IconSize::Menu)
            });
        let title_text = if items.len() == 1 {
            first.name.clone()
        } else {
            format!("{} 等 {} 个项目", first.name, items.len())
        };
        let title_lbl = Label::new(Some(&title_text));
        title_lbl.style_context().add_class("dw-transfer-title");
        title_lbl.set_xalign(0.0);
        title_lbl.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        head.pack_start(&icon, false, false, 0);
        head.pack_start(&title_lbl, true, true, 0);
        content.pack_start(&head, false, false, 0);

        // Row 2: 下载到 + Entry + 浏览
        let dir_row = gtk::Box::new(Orientation::Horizontal, 8);
        let dir_lbl = Label::new(Some("下载到："));
        let dir_entry = gtk::Entry::new();
        dir_entry.set_text(&initial_dir.to_string_lossy());
        dir_entry.set_hexpand(true);
        let browse_btn = Button::with_label("浏览");
        dir_row.pack_start(&dir_lbl, false, false, 0);
        dir_row.pack_start(&dir_entry, true, true, 0);
        dir_row.pack_start(&browse_btn, false, false, 0);
        content.pack_start(&dir_row, false, false, 0);

        // Row 3: 设为默认路径
        let default_check = gtk::CheckButton::with_label("设为默认路径");
        default_check.set_active(load_default_download_dir().as_ref() == Some(&initial_dir));
        content.pack_start(&default_check, false, false, 0);

        // Row 4: 取消 + 确定
        let btn_row = gtk::Box::new(Orientation::Horizontal, 10);
        let cancel_btn = Button::with_label("取消");
        cancel_btn.set_size_request(76, -1);
        let ok_btn = Button::with_label("确定");
        ok_btn.set_size_request(76, -1);
        ok_btn.style_context().add_class("suggested-action");
        btn_row.pack_end(&ok_btn, false, false, 0);
        btn_row.pack_end(&cancel_btn, false, false, 0);
        content.pack_end(&btn_row, false, false, 0);

        win.add(&content);

        browse_btn.connect_clicked(glib::clone!(@weak self as ui, @weak dir_entry => move |_| {
            let cur = expand_tilde_path(&dir_entry.text());
            ui.choose_file_async(
                "选择下载目录",
                FileChooserAction::SelectFolder,
                None,
                cur.is_dir().then_some(cur),
                glib::clone!(@weak dir_entry => move |_, chosen| {
                    dir_entry.set_text(&chosen.to_string_lossy());
                }),
            );
        }));

        cancel_btn.connect_clicked(glib::clone!(@weak win => move |_| {
            win.close();
        }));

        let items_rc = Rc::new(RefCell::new(Some(items)));
        let submit = glib::clone!(@weak self as ui, @weak win, @weak dir_entry, @weak default_check, @strong items_rc => move || {
            let dir = expand_tilde_path(&dir_entry.text());
            if !dir.is_dir() {
                ui.notify(NoticeKind::Warning, "所选下载目录不存在，请重新选择。");
                return;
            }
            ui.last_download_dir.replace(Some(dir.clone()));
            if default_check.is_active() {
                save_default_download_dir(&dir);
            }
            if let Some(items) = items_rc.borrow_mut().take() {
                win.close();
                ui.start_download_with_skipped(items, dir, true, skipped);
            }
        });

        let submit_click = submit.clone();
        ok_btn.connect_clicked(move |_| submit_click());
        dir_entry.connect_activate(move |_| submit());
        win.connect_key_press_event(|w, ev| {
            if ev.keyval() == gtk::gdk::keys::constants::Escape {
                w.close();
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });

        win.show_all();
        win.move_(target_x.max(0), target_y.max(0));
        dir_entry.select_region(0, 0);
        ok_btn.grab_focus();
    }
    fn start_download(
        self: &Rc<Self>,
        items: Vec<Entry>,
        destination: PathBuf,
        directory: bool,
    ) -> bool {
        self.start_download_with_skipped(items, destination, directory, 0)
    }
    fn start_download_with_skipped(
        self: &Rc<Self>,
        raw_items: Vec<Entry>,
        destination: PathBuf,
        directory: bool,
        mut skipped: usize,
    ) -> bool {
        if raw_items.is_empty() {
            return false;
        }
        let mut items = Vec::with_capacity(raw_items.len());
        for item in raw_items {
            if is_non_downloadable(&item.mime) {
                skipped += 1;
            } else {
                items.push(item);
            }
        }
        if items.is_empty() {
            self.notify(
                NoticeKind::Warning,
                &format!("已跳过 {skipped} 个仅在线项目，没有可下载的文件。"),
            );
            return false;
        }
        let title = if items.len() == 1 {
            items[0].name.clone()
        } else {
            format!("{} 等 {} 个项目", items[0].name, items.len())
        };
        let is_dir = items.len() == 1 && items[0].is_dir;
        let size_text = if items.len() == 1 && !items[0].is_dir && items[0].size >= 0 {
            display_size(items[0].size)
        } else {
            "--".into()
        };
        let mut targets = std::collections::HashSet::new();
        let mut jobs = Vec::new();
        for item in items {
            let dest = if directory {
                destination.join(download_name(&item.name, &item.mime))
            } else {
                destination.clone()
            };
            if !targets.insert(dest.clone()) || dest.symlink_metadata().is_ok() {
                self.notify(NoticeKind::Warning, "下载目标重名，请另选位置。");
                return false;
            }
            jobs.push((item, dest));
        }
        let reveal_target = if jobs.len() == 1 {
            jobs[0].1.clone()
        } else {
            destination
        };
        let cancel = gio::Cancellable::new();
        let cancel_bg = cancel.clone();
        self.spawn_transfer_task(
            TransferKind::Download,
            title,
            is_dir,
            size_text,
            Some(reveal_target),
            cancel,
            move |events| {
                let folder_skipped = download_jobs(jobs, &events, &cancel_bg)?;
                let total_skipped = skipped + folder_skipped;
                if total_skipped > 0 {
                    Ok(Event::Complete(format!(
                        "下载完成（已自动跳过 {total_skipped} 个仅在线项目）。"
                    )))
                } else {
                    Ok(Event::Complete("下载完成。".into()))
                }
            },
        );
        true
    }

    fn begin_preview(&self, id: &str) -> Option<(gio::Cancellable, Option<String>)> {
        if self.preview_in_flight.borrow().as_deref() == Some(id) {
            return None;
        }
        if let Some(prev) = self.preview_cancel.borrow_mut().take() {
            prev.cancel();
        }
        let cancel = gio::Cancellable::new();
        self.preview_cancel.replace(Some(cancel.clone()));
        self.preview_in_flight.replace(Some(id.to_owned()));
        let checksum = self
            .current_entries
            .borrow()
            .iter()
            .find(|e| e.id == id)
            .and_then(|e| e.checksum.clone());
        self.begin_spinner();
        Some((cancel, checksum))
    }

    fn finish_preview(&self, id: &str) {
        self.end_spinner();
        if self.preview_in_flight.borrow().as_deref() == Some(id) {
            self.preview_in_flight.borrow_mut().take();
            self.preview_cancel.borrow_mut().take();
        }
    }

    fn preview_selected(self: &Rc<Self>) {
        if let Some((id, name, false, mime)) = self.selected() {
            if is_preview_image(&name, &mime) {
                self.preview_image(id, name, mime);
            } else if is_preview_pdf(&name, &mime) {
                self.open_external_preview(id, name, mime, false);
            } else if is_preview_text(&name, &mime) {
                self.preview_text(id, name, mime);
            }
        }
    }

    fn open_external_preview(self: &Rc<Self>, id: String, name: String, mime: String, markdown: bool) {
        let Some((cancel, checksum)) = self.begin_preview(&id) else {
            return;
        };
        self.status.set_text(&format!("正在后台读取全文：{name}…"));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let name_bg = name.clone();
        let id_bg = id.clone();
        let cancel_bg = cancel.clone();
        thread::spawn(move || {
            let res = download_preview(&id_bg, &name_bg, &mime, checksum.as_deref(), &cancel_bg);
            let _ = tx.send(res.map_err(|e| e.to_string()));
        });
        let ui = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            if let Some(res) = rx.recv().await {
                if let Some(ui) = ui.upgrade() {
                    ui.finish_preview(&id);
                    if cancel.is_cancelled() {
                        return;
                    }
                    match res {
                        Ok(path) if markdown => ui.open_markdown(&path),
                        Ok(path) => {
                            let uri = gio::File::for_path(&path).uri();
                            match gio::AppInfo::launch_default_for_uri(
                                &uri,
                                gio::AppLaunchContext::NONE,
                            ) {
                                Ok(()) => ui.notify(
                                    NoticeKind::Info,
                                    &format!("已使用系统阅读器打开：{name}"),
                                ),
                                Err(e) => ui.notify(
                                    NoticeKind::Warning,
                                    &format!("无法打开 PDF 阅读器：{e}"),
                                ),
                            }
                        }
                        Err(e) => ui.notify(NoticeKind::Warning, &format!("文件预览失败：{e}")),
                    }
                }
            }
        });
    }

    fn open_markdown(self: &Rc<Self>, path: &std::path::Path) {
        match std::process::Command::new("mdview").arg(path).spawn() {
            Ok(mut child) => {
                thread::spawn(move || { let _ = child.wait(); });
            }
            Err(e) => self.notify(NoticeKind::Warning, &format!("无法启动 mdview：{e}")),
        }
    }

    fn preview_text(self: &Rc<Self>, id: String, name: String, mime: String) {
        let Some((cancel, checksum)) = self.begin_preview(&id) else {
            return;
        };
        self.status.set_text(&format!("正在后台读取预览：{name}…"));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let name_bg = name.clone();
        let id_bg = id.clone();
        let mime_bg = mime.clone();
        let cancel_bg = cancel.clone();
        thread::spawn(move || {
            let res = read_text_preview(&id_bg, &name_bg, &mime_bg, checksum.as_deref(), &cancel_bg);
            let _ = tx.send(res.map_err(|e| e.to_string()));
        });
        let ui = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            if let Some(res) = rx.recv().await {
                if let Some(ui) = ui.upgrade() {
                    ui.finish_preview(&id);
                    if cancel.is_cancelled() {
                        return;
                    }
                    match res {
                        Ok((content, path)) => {
                            let preview_win = gtk::Window::new(gtk::WindowType::Toplevel);
                            preview_win.set_title(&name);
                            if let Some(app_icon) = render_svg_pixbuf(APP_ICON_SVG, 64) {
                                preview_win.set_icon(Some(&app_icon));
                            }
                            preview_win.set_default_size(820, 620);
                            preview_win.set_position(gtk::WindowPosition::None);

                            let bar = HeaderBar::new();
                            bar.set_title(Some(&name));
                            bar.set_subtitle(Some("文件预览"));
                            bar.set_show_close_button(true);

                            if matches!(
                                file_extension(&name).as_deref(),
                                Some("md" | "markdown")
                            ) {
                                let md_btn = icon_button(
                                    "document-open-symbolic",
                                    Some("用 mdview 渲染"),
                                    "使用本地 mdview 渲染 Markdown / LaTeX / Mermaid",
                                );
                                let filename = name.clone();
                                md_btn.connect_clicked(glib::clone!(@weak ui => move |_| {
                                    if let Some(path) = &path {
                                        ui.open_markdown(path);
                                    } else {
                                        ui.open_external_preview(id.clone(), filename.clone(), mime.clone(), true);
                                    }
                                }));
                                bar.pack_end(&md_btn);
                            }

                            preview_win.set_titlebar(Some(&bar));

                            let view = gtk::TextView::new();
                            view.set_editable(false);
                            view.set_cursor_visible(false);
                            view.set_wrap_mode(gtk::WrapMode::WordChar);
                            view.set_left_margin(18);
                            view.set_right_margin(18);
                            view.set_top_margin(14);
                            view.set_bottom_margin(14);
                            view.set_monospace(true);
                            if let Some(buf) = view.buffer() {
                                buf.set_text(&content);
                            }
                            let scroller = ScrolledWindow::new(
                                gtk::Adjustment::NONE,
                                gtk::Adjustment::NONE,
                            );
                            scroller.set_vexpand(true);
                            scroller.set_hexpand(true);
                            scroller.add(&view);
                            preview_win.add(&scroller);

                            preview_win.connect_key_press_event(|win, ev| {
                                if ev.keyval() == gtk::gdk::keys::constants::Escape {
                                    win.close();
                                    glib::Propagation::Stop
                                } else {
                                    glib::Propagation::Proceed
                                }
                            });
                            preview_win.show_all();
                            ui.status.set_text(&format!("已打开预览窗口：{name}"));
                        }
                        Err(e) => ui.notify(NoticeKind::Warning, &format!("无法预览文件：{e}")),
                    }
                }
            }
        });
    }

    fn prompt_name(&self, title: &str, placeholder: &str, initial: &str) -> Option<String> {
        let dialog = gtk::Dialog::with_buttons(
            Some(title),
            Some(&self.window),
            gtk::DialogFlags::MODAL,
            &[("取消", ResponseType::Cancel), ("确定", ResponseType::Accept)],
        );
        dialog.set_default_response(ResponseType::Accept);
        dialog.set_default_size(380, -1);
        let entry = gtk::Entry::new();
        entry.set_text(initial);
        entry.set_placeholder_text(Some(placeholder));
        entry.set_activates_default(true);
        entry.set_margin_top(12);
        entry.set_margin_bottom(12);
        entry.set_margin_start(14);
        entry.set_margin_end(14);
        dialog.content_area().add(&entry);
        dialog.show_all();
        if !initial.is_empty() {
            let end = initial
                .rfind('.')
                .filter(|&pos| pos > 0)
                .map(|pos| initial[..pos].chars().count() as i32)
                .unwrap_or(-1);
            entry.select_region(0, end);
        }
        let result = if dialog.run() == ResponseType::Accept {
            let text = entry.text().trim().to_string();
            (!text.is_empty()).then_some(text)
        } else {
            None
        };
        dialog.close();
        result
    }

    fn create_folder_dialog(self: &Rc<Self>) {
        if !self.toolbar.is_sensitive() {
            return;
        }
        let Some(name) = self.prompt_name("新建文件夹", "输入文件夹名称", "新建文件夹") else {
            return;
        };
        if !valid_name(&name) {
            self.notify(NoticeKind::Warning, "文件夹名称无效（不能包含 /）。");
            return;
        }
        let folder = self.folder.borrow().clone();
        let folder_id = parent_id(&folder).to_owned();
        self.dir_cache.borrow_mut().remove(&folder_id);
        self.run_file_op("正在创建文件夹…", move |_| {
            drive::create_folder(parent_id(&folder), &name)?;
            let entries = drive::list(parent_id(&folder))?;
            Ok(Event::Directory(folder, entries))
        });
    }

    fn rename_selected(self: &Rc<Self>) {
        let Some((id, current_name, is_dir, _)) = self.selected() else {
            return;
        };
        if !can_trash(&id, is_dir) {
            self.notify(NoticeKind::Warning, "不能重命名账号或云端硬盘根目录。");
            return;
        }
        let Some(new_name) = self.prompt_name("重命名", "输入新名称", &current_name) else {
            return;
        };
        if new_name == current_name {
            return;
        }
        if !valid_name(&new_name) {
            self.notify(NoticeKind::Warning, "名称无效（不能包含 /）。");
            return;
        }
        let folder = self.folder.borrow().clone();
        let folder_id = parent_id(&folder).to_owned();
        self.dir_cache.borrow_mut().remove(&folder_id);
        self.run_file_op("正在重命名…", move |_| {
            drive::rename(&id, &new_name)?;
            let entries = drive::list(parent_id(&folder))?;
            Ok(Event::Directory(folder, entries))
        });
    }

    fn copy_link(self: &Rc<Self>, id: &str, name: &str, mime: &str) {
        let Some(url) = drive_web_url(id, mime) else {
            self.notify(NoticeKind::Warning, "无法生成该项目的网页链接。");
            return;
        };
        if let Some(display) = gtk::gdk::Display::default() {
            let clipboard = gtk::Clipboard::default(&display);
            if let Some(cb) = clipboard {
                cb.set_text(&url);
                self.notify(NoticeKind::Success, &format!("已复制链接：{name}"));
                return;
            }
        }
        self.notify(NoticeKind::Warning, "无法访问系统剪贴板。");
    }

    fn copy_selected_to_clipboard(self: &Rc<Self>, cut: bool) {
        let selected = self.selected_items();
        if selected.is_empty() {
            return;
        }
        if cut && selected.iter().any(|i| !can_trash(&i.0, i.2)) {
            self.notify(NoticeKind::Warning, "不能剪切账号或云端硬盘根目录。");
            return;
        }
        let source_folder_id = parent_id(&self.folder.borrow()).to_owned();
        let items: Vec<(String, String, bool)> = selected
            .iter()
            .map(|(id, name, is_dir, _)| (id.clone(), name.clone(), *is_dir))
            .collect();
        let count = items.len();
        self.cloud_clipboard.replace(Some(CloudClipboard {
            op: if cut {
                CloudClipboardOp::Cut
            } else {
                CloudClipboardOp::Copy
            },
            source_folder_id,
            items,
        }));
        // Replace any stale local file URIs in the system clipboard with a plain text representation
        // so subsequent Ctrl+V inside the app unambiguously pastes these cloud items.
        if let Some(display) = gtk::gdk::Display::default() {
            if let Some(cb) = gtk::Clipboard::default(&display) {
                let text = if selected.len() == 1 {
                    drive_web_url(&selected[0].0, &selected[0].3)
                        .unwrap_or_else(|| selected[0].1.clone())
                } else {
                    selected
                        .iter()
                        .map(|i| i.1.as_str())
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                cb.set_text(&text);
            }
        }
        if cut {
            self.notify(
                NoticeKind::Info,
                &format!("已剪切 {count} 项，切换到目标目录按 Ctrl+V 移动。"),
            );
        } else {
            self.notify(
                NoticeKind::Info,
                &format!("已复制 {count} 项，切换到目标目录按 Ctrl+V 粘贴。"),
            );
        }
    }

    fn paste_from_clipboard(self: &Rc<Self>) {
        if !self.toolbar.is_sensitive() {
            return;
        }
        let folder = self.folder.borrow().clone();
        let dest_key = parent_id(&folder).to_owned();
        if dest_key.starts_with("view:") {
            self.notify(NoticeKind::Warning, "请先进入「My Drive」中的目录再粘贴。");
            return;
        }
        let local_files = read_system_clipboard_files();
        if !local_files.is_empty() {
            self.upload_paths(local_files);
            return;
        }
        let Some(clip) = self.cloud_clipboard.borrow().clone() else {
            self.notify(NoticeKind::Info, "剪贴板中没有可粘贴的文件。");
            return;
        };
        match clip.op {
            CloudClipboardOp::Cut => {
                if clip.source_folder_id == dest_key {
                    self.notify(NoticeKind::Info, "项目已在当前目录中。");
                    return;
                }
                let src_key = clip.source_folder_id.clone();
                let targets: Vec<(String, String)> = clip
                    .items
                    .into_iter()
                    .map(|(id, name, _)| (id, name))
                    .collect();
                self.cloud_clipboard.borrow_mut().take();
                self.dir_cache.borrow_mut().remove(&src_key);
                self.dir_cache.borrow_mut().remove(&dest_key);
                self.run_file_op("正在移动项目…", move |_| {
                    drive::move_items(targets, &src_key, &dest_key)?;
                    let entries = drive::list(&dest_key)?;
                    Ok(Event::Directory(folder, entries))
                });
            }
            CloudClipboardOp::Copy => {
                let targets = clip.items;
                self.dir_cache.borrow_mut().remove(&dest_key);
                self.run_file_op("正在复制项目…", move |_| {
                    drive::copy_items(targets, &dest_key)?;
                    let entries = drive::list(&dest_key)?;
                    Ok(Event::Directory(folder, entries))
                });
            }
        }
    }

    fn open_in_browser(self: &Rc<Self>, id: &str, name: &str, mime: &str) {
        let Some(url) = drive_web_url(id, mime) else {
            self.notify(NoticeKind::Warning, "无法生成该项目的网页链接。");
            return;
        };
        match gio::AppInfo::launch_default_for_uri(&url, gio::AppLaunchContext::NONE) {
            Ok(()) => self.notify(NoticeKind::Info, &format!("已在浏览器中打开：{name}")),
            Err(error) => self.notify(NoticeKind::Warning, &format!("无法打开浏览器：{error}")),
        }
    }

    fn show_context_menu(
        self: &Rc<Self>,
        event: &gtk::gdk::EventButton,
        anchor: Option<(gtk::TreePath, gtk::TreeViewColumn)>,
    ) {
        if !self.toolbar.is_sensitive() {
            return;
        }
        let menu = gtk::Menu::new();
        menu.style_context().add_class("dw-menu");
        let items = self.download_selection();

        if self.is_trash_view() {
            if !items.is_empty() {
                let restore_label = if items.len() == 1 {
                    "还原".to_owned()
                } else {
                    format!("还原 ({} 项)", items.len())
                };
                let restore = action_menu_item("edit-undo-symbolic", &restore_label, None);
                restore.connect_activate(
                    glib::clone!(@weak self as ui => move |_| ui.restore_selected()),
                );
                menu.append(&restore);

                menu.append(&gtk::SeparatorMenuItem::new());

                let del_label = if items.len() == 1 {
                    "彻底删除".to_owned()
                } else {
                    format!("彻底删除 ({} 项)", items.len())
                };
                let del = action_menu_item("edit-delete-symbolic", &del_label, Some("Delete"));
                del.connect_activate(
                    glib::clone!(@weak self as ui => move |_| ui.delete_forever_selected()),
                );
                menu.append(&del);
            } else {
                let empty = action_menu_item("user-trash-symbolic", "清空回收站", None);
                empty.set_sensitive(self.item_count.get() > 0);
                empty.connect_activate(
                    glib::clone!(@weak self as ui => move |_| ui.empty_trash_dialog()),
                );
                menu.append(&empty);

                menu.append(&gtk::SeparatorMenuItem::new());

                let refresh = action_menu_item("view-refresh-symbolic", "刷新回收站", Some("F5"));
                refresh.connect_activate(glib::clone!(@weak self as ui => move |_| {
                    ui.navigate_fresh(ui.folder.borrow().clone());
                }));
                menu.append(&refresh);
            }
            menu.show_all();
            if let (Some((path, col)), Some(bin_win)) = (anchor, self.tree.bin_window()) {
                let rect = self.tree.cell_area(Some(&path), Some(&col));
                menu.popup_at_rect(
                    &bin_win,
                    &rect,
                    gtk::gdk::Gravity::SouthWest,
                    gtk::gdk::Gravity::NorthEast,
                    Some(event),
                );
            } else {
                menu.popup_at_pointer(Some(event));
            }
            return;
        }

        let mut has_open_with = false;
        let mut has_primary_group = false;

        if items.len() == 1 && !items[0].is_dir {
            let item = &items[0];
            let can_preview = is_previewable(&item.name, &item.mime);
            let has_web = drive_web_url(&item.id, &item.mime).is_some();
            if can_preview || has_web {
                let open_with = action_menu_item("document-open-symbolic", "打开方式", None);
                let submenu = gtk::Menu::new();
                submenu.style_context().add_class("dw-menu");
                if can_preview {
                    let preview = action_menu_item("view-reveal-symbolic", "预览", Some("Space"));
                    preview.connect_activate(
                        glib::clone!(@weak self as ui => move |_| ui.preview_selected()),
                    );
                    submenu.append(&preview);
                }
                if has_web {
                    let id = item.id.clone();
                    let name = item.name.clone();
                    let mime = item.mime.clone();
                    let open_web =
                        action_menu_item("web-browser-symbolic", "在浏览器中打开", None);
                    open_web.connect_activate(glib::clone!(@weak self as ui => move |_| {
                        ui.open_in_browser(&id, &name, &mime);
                    }));
                    submenu.append(&open_web);
                }
                submenu.show_all();
                open_with.set_submenu(Some(&submenu));
                menu.append(&open_with);
                has_open_with = true;
            }
        }

        let downloadable_count = items
            .iter()
            .filter(|item| !is_non_downloadable(&item.mime))
            .count();
        let can_rename_single = items.len() == 1 && can_trash(&items[0].id, items[0].is_dir);
        if has_open_with && (downloadable_count > 0 || can_rename_single) {
            menu.append(&gtk::SeparatorMenuItem::new());
        }

        if downloadable_count > 0 {
            let label = if items.len() == 1 {
                "下载".to_owned()
            } else {
                format!("批量下载 ({downloadable_count} 项)")
            };
            let download = action_menu_item("folder-download-symbolic", &label, None);
            download.connect_activate(glib::clone!(@weak self as ui => move |_| ui.download()));
            menu.append(&download);
            has_primary_group = true;
        }

        if can_rename_single {
            let rename = action_menu_item("document-edit-symbolic", "重命名", Some("F2"));
            rename.connect_activate(
                glib::clone!(@weak self as ui => move |_| ui.rename_selected()),
            );
            menu.append(&rename);
            has_primary_group = true;
        }

        if !items.is_empty() {
            let copy_item = action_menu_item("edit-copy-symbolic", "复制", Some("Ctrl+C"));
            copy_item.connect_activate(
                glib::clone!(@weak self as ui => move |_| ui.copy_selected_to_clipboard(false)),
            );
            menu.append(&copy_item);
            if items.iter().all(|item| can_trash(&item.id, item.is_dir)) {
                let cut_item = action_menu_item("edit-cut-symbolic", "剪切", Some("Ctrl+X"));
                cut_item.connect_activate(
                    glib::clone!(@weak self as ui => move |_| ui.copy_selected_to_clipboard(true)),
                );
                menu.append(&cut_item);
            }
            has_primary_group = true;
        }

        let mut has_link_group = false;
        if items.len() == 1 && drive_web_url(&items[0].id, &items[0].mime).is_some() {
            if has_open_with || has_primary_group {
                menu.append(&gtk::SeparatorMenuItem::new());
            }
            if items[0].is_dir {
                let id = items[0].id.clone();
                let name = items[0].name.clone();
                let mime = items[0].mime.clone();
                let open_web = action_menu_item("web-browser-symbolic", "在浏览器中打开", None);
                open_web.connect_activate(glib::clone!(@weak self as ui => move |_| {
                    ui.open_in_browser(&id, &name, &mime);
                }));
                menu.append(&open_web);
            }

            let id2 = items[0].id.clone();
            let name2 = items[0].name.clone();
            let mime2 = items[0].mime.clone();
            let copy = action_menu_item("edit-copy-symbolic", "复制网页链接", None);
            copy.connect_activate(glib::clone!(@weak self as ui => move |_| {
                ui.copy_link(&id2, &name2, &mime2);
            }));
            menu.append(&copy);
            has_link_group = true;
        }

        let mut has_trash_group = false;
        if !items.is_empty() && items.iter().all(|item| can_trash(&item.id, item.is_dir)) {
            if has_open_with || has_primary_group || has_link_group {
                menu.append(&gtk::SeparatorMenuItem::new());
            }
            let label = if items.len() == 1 {
                "移到回收站".to_owned()
            } else {
                format!("移到回收站 ({} 项)", items.len())
            };
            let trash = action_menu_item("user-trash-symbolic", &label, Some("Delete"));
            trash.connect_activate(glib::clone!(@weak self as ui => move |_| ui.trash_selected()));
            menu.append(&trash);
            has_trash_group = true;
        }

        if !has_open_with && !has_primary_group && !has_link_group && !has_trash_group {
            let mkdir = action_menu_item("folder-new-symbolic", "新建文件夹", Some("Ctrl+Shift+N"));
            mkdir.connect_activate(
                glib::clone!(@weak self as ui => move |_| ui.create_folder_dialog()),
            );
            menu.append(&mkdir);

            let up_file = action_menu_item("document-send-symbolic", "上传文件", Some("Ctrl+U"));
            up_file.connect_activate(glib::clone!(@weak self as ui => move |_| ui.upload()));
            menu.append(&up_file);

            let up_dir = action_menu_item("folder-new-symbolic", "上传文件夹", None);
            up_dir.connect_activate(glib::clone!(@weak self as ui => move |_| {
                ui.choose_file_async(
                    "选择上传目录",
                    FileChooserAction::SelectFolder,
                    None,
                    None,
                    |ui, path| {
                        ui.upload_paths(vec![path]);
                    },
                );
            }));
            menu.append(&up_dir);

            let paste = action_menu_item("edit-paste-symbolic", "粘贴", Some("Ctrl+V"));
            paste.connect_activate(
                glib::clone!(@weak self as ui => move |_| ui.paste_from_clipboard()),
            );
            menu.append(&paste);

            menu.append(&gtk::SeparatorMenuItem::new());

            let refresh = action_menu_item("view-refresh-symbolic", "刷新当前目录", Some("F5"));
            refresh.connect_activate(glib::clone!(@weak self as ui => move |_| {
                ui.navigate_fresh(ui.folder.borrow().clone());
            }));
            menu.append(&refresh);
        }

        menu.show_all();
        if let (Some((path, col)), Some(bin_win)) = (anchor, self.tree.bin_window()) {
            let rect = self.tree.cell_area(Some(&path), Some(&col));
            menu.popup_at_rect(
                &bin_win,
                &rect,
                gtk::gdk::Gravity::SouthWest,
                gtk::gdk::Gravity::NorthEast,
                Some(event),
            );
        } else if let Some(bin_win) = self.tree.bin_window() {
            let (x, y) = event.position();
            let width = self.tree.allocated_width();
            if (x as i32) > width.saturating_sub(240) {
                let rect = gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1);
                menu.popup_at_rect(
                    &bin_win,
                    &rect,
                    gtk::gdk::Gravity::SouthWest,
                    gtk::gdk::Gravity::NorthEast,
                    Some(event),
                );
            } else {
                menu.popup_at_pointer(Some(event));
            }
        } else {
            menu.popup_at_pointer(Some(event));
        }
    }

    fn preview_image(self: &Rc<Self>, id: String, name: String, mime: String) {
        let Some((cancel, checksum)) = self.begin_preview(&id) else {
            return;
        };
        self.status.set_text(&format!("正在后台读取图片：{name}…"));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let id_bg = id.clone();
        let cancel_bg = cancel.clone();
        thread::spawn(move || {
            let res: JobResult<tempfile::TempDir> = (|| {
                let temp = tempfile::tempdir()?;
                let (ev_tx, _ev_rx) = mpsc::channel();
                drive::download_cancellable(
                    &id_bg,
                    &mime,
                    checksum.as_deref(),
                    &temp.path().join("image"),
                    &ev_tx,
                    &cancel_bg,
                )?;
                Ok(temp)
            })();
            let _ = tx.send(res.map_err(|e| e.to_string()));
        });
        let ui = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            if let Some(res) = rx.recv().await {
                if let Some(ui) = ui.upgrade() {
                    ui.finish_preview(&id);
                    if cancel.is_cancelled() {
                        return;
                    }
                    match res {
                        Ok(temporary) => {
                            match gtk::gdk_pixbuf::Pixbuf::from_file_at_scale(
                                temporary.path().join("image"),
                                1200,
                                900,
                                true,
                            ) {
                                Ok(pixels) => {
                                    let preview_win = gtk::Window::new(gtk::WindowType::Toplevel);
                                    preview_win.set_title(&name);
                                    if let Some(app_icon) = render_svg_pixbuf(APP_ICON_SVG, 64) {
                                        preview_win.set_icon(Some(&app_icon));
                                    }
                                    let w = (pixels.width() + 40).clamp(420, 1080);
                                    let h = (pixels.height() + 72).clamp(320, 820);
                                    preview_win.set_default_size(w, h);
                                    preview_win.set_position(gtk::WindowPosition::None);

                                    let bar = HeaderBar::new();
                                    bar.set_title(Some(&name));
                                    bar.set_subtitle(Some("图片预览"));
                                    bar.set_show_close_button(true);
                                    preview_win.set_titlebar(Some(&bar));

                                    let image = gtk::Image::from_pixbuf(Some(&pixels));
                                    image.set_margin_top(12);
                                    image.set_margin_bottom(12);
                                    image.set_margin_start(12);
                                    image.set_margin_end(12);
                                    let scroller = ScrolledWindow::new(
                                        gtk::Adjustment::NONE,
                                        gtk::Adjustment::NONE,
                                    );
                                    scroller.add(&image);
                                    preview_win.add(&scroller);

                                    preview_win.connect_key_press_event(|win, ev| {
                                        if ev.keyval() == gtk::gdk::keys::constants::Escape {
                                            win.close();
                                            glib::Propagation::Stop
                                        } else {
                                            glib::Propagation::Proceed
                                        }
                                    });
                                    preview_win.show_all();
                                    ui.status.set_text(&format!("已打开预览窗口：{name}"));
                                }
                                Err(error) => ui.notify(
                                    NoticeKind::Warning,
                                    &format!("无法预览图片：{error}"),
                                ),
                            }
                        }
                        Err(e) => ui.notify(NoticeKind::Warning, &format!("读取图片失败：{e}")),
                    }
                }
            }
        });
    }

    fn open_selected(self: &Rc<Self>) {
        if self.is_trash_view() {
            self.notify(
                NoticeKind::Info,
                "回收站中的项目需要先「还原」才能打开或下载。",
            );
            return;
        }
        if let Some((id, name, is_directory, mime)) = self.selected() {
            if is_directory {
                let mut folder = self.folder.borrow().clone();
                folder.push((id, name));
                self.navigate(folder);
            } else if is_non_downloadable(&mime) {
                self.open_in_browser(&id, &name, &mime);
            } else if is_preview_image(&name, &mime) {
                self.preview_image(id, name, mime);
            } else if is_preview_pdf(&name, &mime) {
                self.open_external_preview(id, name, mime, false);
            } else if is_preview_text(&name, &mime) {
                self.preview_text(id, name, mime);
            } else {
                self.download();
            }
        }
    }
}

fn download_jobs(
    jobs: Vec<(Entry, PathBuf)>,
    events: &Sender<Event>,
    cancel: &gio::Cancellable,
) -> JobResult<usize> {
    let _ = events.send(Event::DownloadPreparing);
    let mut total = Some(0u64);
    let mut skipped = 0usize;
    let mut groups = Vec::new();
    for (entry, dest) in jobs {
        if is_non_downloadable(&entry.mime) {
            skipped += 1;
            continue;
        }
        let mut files = Vec::new();
        collect_download(
            entry,
            PathBuf::new(),
            &mut files,
            &mut total,
            &mut skipped,
            cancel,
        )?;
        groups.push((dest, files));
    }
    let mut staged = Vec::new();
    let mut transfers = Vec::new();
    for (dest, files) in groups {
        let temporary = tempfile::tempdir_in(dest.parent().ok_or("无效目录")?)?;
        let pending = temporary.path().join("download");
        for (entry, rel) in files {
            drive::ensure_active(cancel)?;
            let target = if rel.as_os_str().is_empty() {
                pending.clone()
            } else {
                pending.join(rel)
            };
            if entry.is_dir {
                std::fs::create_dir(&target)?;
            } else {
                transfers.push((entry, target));
            }
        }
        staged.push((temporary, pending, dest));
    }
    let _ = events.send(Event::DownloadFile { saved: 0, total });
    download_files(&transfers, events, cancel)?;
    drive::ensure_active(cancel)?;
    for (_temporary, pending, dest) in staged {
        rustix::fs::renameat_with(
            rustix::fs::CWD,
            &pending,
            rustix::fs::CWD,
            &dest,
            rustix::fs::RenameFlags::NOREPLACE,
        )?;
    }
    Ok(skipped)
}

fn download_files(
    files: &[(Entry, PathBuf)],
    events: &Sender<Event>,
    cancel: &gio::Cancellable,
) -> JobResult<()> {
    use rayon::prelude::*;
    let session = drive::DownloadSession::new()?;
    let total = std::sync::Mutex::new((
        0u64,
        drive::ProgressThrottler::new(Duration::from_millis(100)),
    ));
    let start = std::time::Instant::now();
    // Consume current cache hits before newly fetched files can evict them.
    let mut missing = Vec::new();
    for (entry, path) in files {
        drive::ensure_active(cancel)?;
        if let Some(bytes) = entry
            .checksum
            .as_ref()
            .and_then(|digest| content_cache::get(&entry.id, digest))
        {
            std::fs::write(path, &*bytes)?;
            let mut state = total.lock().unwrap();
            state.0 += bytes.len() as u64;
            if state.1.should_emit(std::time::Instant::now(), false) {
                drive::progress(events, state.0, start);
            }
        } else {
            missing.push((entry, path));
        }
    }
    if missing.is_empty() {
        let sum = total.lock().unwrap().0;
        drive::progress(events, sum, start);
        return Ok(());
    }
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(missing.len().clamp(1, parallel::MAX))
        .build()?;
    pool.install(|| {
        missing.into_par_iter().try_for_each(|(entry, path)| {
            let mut previous = 0;
            let mut report = |bytes: u64| {
                if bytes > previous {
                    let mut state = total.lock().unwrap();
                    state.0 += bytes - previous;
                    previous = bytes;
                    if state.1.should_emit(std::time::Instant::now(), false) {
                        drive::progress(events, state.0, start);
                    }
                }
            };
            let mut fetch = || -> JobResult<()> {
                drive::ensure_active(cancel)?;
                session.fetch(
                    &entry.id,
                    &entry.mime,
                    entry.checksum.as_deref(),
                    path,
                    &mut report,
                    cancel,
                )?;
                drive::ensure_active(cancel)?;
                if let Some(digest) = &entry.checksum {
                    content_cache::remember(&entry.id, digest, path);
                }
                Ok(())
            };
            fetch()
                .and_then(|_| {
                    report(path.metadata()?.len());
                    Ok(())
                })
                .map_err(|e| format!("{}：{e}", entry.name))
        })
    })
    .map_err(Into::into)
}

fn collect_download(
    entry: Entry,
    relative: PathBuf,
    files: &mut Vec<(Entry, PathBuf)>,
    total: &mut Option<u64>,
    skipped: &mut usize,
    cancel: &gio::Cancellable,
) -> JobResult<()> {
    drive::ensure_active(cancel)?;
    let mut index = if entry.is_dir {
        drive::DownloadSession::new()?
            .directory_index(&entry.id, cancel)
            .ok()
    } else {
        None
    };
    collect_download_entries(entry, relative, files, total, skipped, &mut index, cancel)
}

fn collect_download_entries(
    entry: Entry,
    relative: PathBuf,
    files: &mut Vec<(Entry, PathBuf)>,
    total: &mut Option<u64>,
    skipped: &mut usize,
    index: &mut Option<std::collections::HashMap<String, Vec<Entry>>>,
    cancel: &gio::Cancellable,
) -> JobResult<()> {
    drive::ensure_active(cancel)?;
    if !entry.is_dir && is_non_downloadable(&entry.mime) {
        *skipped += 1;
        return Ok(());
    }
    if entry.is_dir {
        let children = match index {
            Some(map) => map.remove(&entry.id).ok_or("目录索引缺少项目")?,
            None if drive::uses_system_account() => {
                system_drive::list_cancellable(&entry.id, Some(cancel))?
            }
            None => drive::list(&entry.id)?,
        };
        files.push((entry, relative.clone()));
        let mut names = std::collections::HashSet::new();
        for child in children {
            if !child.is_dir && is_non_downloadable(&child.mime) {
                *skipped += 1;
                continue;
            }
            let name = download_name(&child.name, &child.mime);
            if !names.insert(name.clone()) {
                return Err(format!("目录中有同名文件：{name}").into());
            }
            collect_download_entries(
                child,
                relative.join(name),
                files,
                total,
                skipped,
                index,
                cancel,
            )?;
        }
    } else {
        *total = total.and_then(|sum| {
            if entry.mime.starts_with("application/vnd.google-apps.") {
                None
            } else {
                sum.checked_add(u64::try_from(entry.size).ok()?)
            }
        });
        files.push((entry, relative));
    }
    Ok(())
}

fn can_trash(id: &str, dir: bool) -> bool {
    if !dir {
        return true;
    }
    if id.starts_with("google-drive://") {
        return id.trim_end_matches('/').split('/').skip(3).count() >= 2;
    }
    id != "root"
}
fn read_text_preview(
    id: &str,
    name: &str,
    mime: &str,
    checksum: Option<&str>,
    cancel: &gio::Cancellable,
) -> JobResult<(String, Option<PathBuf>)> {
    use drive::TEXT_LIMIT;
    let dir = preview_dir();
    std::fs::create_dir_all(&dir)?;
    let staging = tempfile::tempdir_in(&dir)?;
    let pending = staging.path().join("text");
    let (tx, _rx) = mpsc::channel();
    drive::download_to(id, mime, checksum, &pending, &tx, cancel, true)?;
    drive::ensure_active(cancel)?;
    let raw = std::fs::read(&pending)?;
    let mut text = String::from_utf8_lossy(&raw[..raw.len().min(TEXT_LIMIT)]).into_owned();
    if raw.len() > TEXT_LIMIT {
        text.push_str("\n\n…（文件超过 1 MiB，已截断预览）");
        return Ok((text, None));
    }
    if text.is_empty() {
        text = "（空文件）".into();
    }
    let path = if matches!(file_extension(name).as_deref(), Some("md" | "markdown")) {
        let path = preview_path(&dir, id, checksum, name, mime)?;
        std::fs::rename(pending, &path)?;
        Some(path)
    } else {
        None
    };
    Ok((text, path))
}

fn preview_dir() -> PathBuf {
    dir_cache_path()
        .and_then(|p| p.parent().map(|d| d.join("preview")))
        .unwrap_or_else(std::env::temp_dir)
}

fn download_preview(
    id: &str,
    name: &str,
    mime: &str,
    checksum: Option<&str>,
    cancel: &gio::Cancellable,
) -> JobResult<PathBuf> {
    let dir = preview_dir();
    let path = preview_path(&dir, id, checksum, name, mime)?;
    let staging = tempfile::tempdir_in(&dir)?;
    let pending = staging.path().join("download");
    let (tx, _rx) = mpsc::channel();
    drive::download_cancellable(id, mime, checksum, &pending, &tx, cancel)?;
    drive::ensure_active(cancel)?;
    std::fs::rename(pending, &path)?;
    Ok(path)
}

fn preview_path(
    dir: &std::path::Path,
    id: &str,
    checksum: Option<&str>,
    name: &str,
    mime: &str,
) -> io::Result<PathBuf> {
    use sha2::{Digest, Sha256};
    let key = Sha256::digest(format!("{id}\0{}", checksum.unwrap_or_default()));
    let dir = dir.join(format!("{key:x}"));
    std::fs::create_dir_all(&dir)?;
    Ok(dir.join(download_name(name, mime)))
}

fn download_name(name: &str, mime: &str) -> String {
    let mut name = name.replace('/', "／");
    if !valid_name(&name) {
        name = "下载文件".into();
    }
    if !drive::uses_system_account()
        && mime.starts_with("application/vnd.google-apps.")
        && mime != "application/vnd.google-apps.folder"
    {
        name.push_str(".pdf");
    }
    name
}

fn account_name(roots: &[String], current: Option<&str>) -> String {
    let root = if roots.len() == 1 {
        roots.first()
    } else {
        current.and_then(|uri| {
            roots
                .iter()
                .find(|root| root.trim_end_matches('/') == uri.trim_end_matches('/'))
        })
    };
    if let Some(root) = root {
        let identity = root
            .trim_start_matches("google-drive://")
            .trim_end_matches('/');
        return glib::uri_unescape_string(identity, None::<&str>)
            .map(|s| s.to_string())
            .unwrap_or_else(|| identity.to_owned());
    }
    format!("{} 个 Google 账号", roots.len())
}

fn eta_label(total_bytes: u64, bytes: u64, total: usize, done: usize, elapsed: Duration) -> String {
    let seconds = elapsed.as_secs_f64();
    if seconds < 1.0 || (bytes == 0 && done == 0) {
        return "正在估算剩余时间…".into();
    }
    let byte_eta = if bytes > 0 {
        seconds * total_bytes.saturating_sub(bytes) as f64 / bytes as f64
    } else {
        0.
    };
    let file_eta = if done > 0 {
        seconds * total.saturating_sub(done) as f64 / done as f64
    } else {
        0.
    };
    let remaining = byte_eta.max(file_eta).ceil() as u64;
    match remaining {
        0 => "即将完成".into(),
        1..60 => format!("预计剩余 {remaining} 秒"),
        60..3600 => format!("预计剩余约 {} 分钟", remaining.div_ceil(60)),
        _ => format!(
            "预计剩余约 {} 小时 {} 分钟",
            remaining / 3600,
            (remaining % 3600) / 60
        ),
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains('/')
}

fn is_preview_image(name: &str, mime: &str) -> bool {
    mime.starts_with("image/")
        || std::path::Path::new(name)
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                matches!(
                    ext.to_ascii_lowercase().as_str(),
                    "png" | "jpg" | "jpeg" | "gif" | "bmp" | "webp" | "tiff"
                )
            })
}

fn is_preview_text(name: &str, mime: &str) -> bool {
    mime.starts_with("text/")
        || matches!(mime, "application/json" | "application/xml")
        || file_extension(name).as_deref().is_some_and(|ext| {
            matches!(
                ext,
                "md" | "markdown"
                    | "txt"
                    | "log"
                    | "json"
                    | "yaml"
                    | "yml"
                    | "toml"
                    | "ini"
                    | "cfg"
                    | "conf"
                    | "csv"
                    | "tsv"
                    | "rs"
                    | "py"
                    | "js"
                    | "ts"
                    | "tsx"
                    | "jsx"
                    | "c"
                    | "cpp"
                    | "h"
                    | "hpp"
                    | "go"
                    | "java"
                    | "sh"
                    | "bash"
                    | "xml"
                    | "html"
                    | "css"
                    | "sql"
            )
        })
}

fn is_preview_pdf(name: &str, mime: &str) -> bool {
    mime == "application/pdf" || file_extension(name).as_deref() == Some("pdf")
}

fn is_previewable(name: &str, mime: &str) -> bool {
    is_preview_image(name, mime) || is_preview_pdf(name, mime) || is_preview_text(name, mime)
}

fn drive_web_url(id: &str, mime: &str) -> Option<String> {
    let raw = if id.starts_with("google-drive://") {
        id.trim_end_matches('/').rsplit('/').next()?
    } else {
        id
    };
    if raw.is_empty()
        || raw == "root"
        || !raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return None;
    }
    Some(match mime {
        "application/vnd.google-apps.map" => {
            format!("https://www.google.com/maps/d/edit?mid={raw}")
        }
        "application/vnd.google-apps.document" => {
            format!("https://docs.google.com/document/d/{raw}/edit")
        }
        "application/vnd.google-apps.spreadsheet" => {
            format!("https://docs.google.com/spreadsheets/d/{raw}/edit")
        }
        "application/vnd.google-apps.presentation" => {
            format!("https://docs.google.com/presentation/d/{raw}/edit")
        }
        "application/vnd.google-apps.form" => {
            format!("https://docs.google.com/forms/d/{raw}/edit")
        }
        _ => format!("https://drive.google.com/open?id={raw}"),
    })
}

const APP_ICON_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 128 128">
  <rect x="6" y="6" width="116" height="116" rx="28" fill="#FFFFFF" stroke="#E0E4EA" stroke-width="3"/>
  <g transform="translate(18, 22) scale(0.92)">
    <path d="M35 10 L65 10 L96 64 L66 64 Z" fill="#FBBC04"/>
    <path d="M35 10 L50 36 L19 90 L4 64 Z" fill="#0F9D58"/>
    <path d="M19 90 L34 64 L96 64 L81 90 Z" fill="#4285F4"/>
    <path d="M66 64 L96 64 L81 90 L51 90 Z" fill="#1A73E8" opacity="0.22"/>
    <path d="M35 10 L50 36 L65 10 Z" fill="#EA4335" opacity="0.18"/>
  </g>
</svg>"##;

const GOOGLE_MAP_ICON_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24">
  <rect x="2" y="2" width="20" height="20" rx="4.5" fill="#EA4335"/>
  <path d="M12 5.4c-2.65 0-4.8 2.15-4.8 4.8 0 3.45 4.1 7.65 4.46 8.01a.48.48 0 0 0 .68 0c.36-.36 4.46-4.56 4.46-8.01 0-2.65-2.15-4.8-4.8-4.8zm0 6.55a1.85 1.85 0 1 1 0-3.7 1.85 1.85 0 0 1 0 3.7z" fill="#FFFFFF"/>
</svg>"##;

const GOOGLE_DOC_ICON_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24">
  <rect x="2" y="2" width="20" height="20" rx="4.5" fill="#4285F4"/>
  <rect x="6.5" y="7.5" width="11" height="1.8" rx="0.9" fill="#FFFFFF"/>
  <rect x="6.5" y="11.1" width="11" height="1.8" rx="0.9" fill="#FFFFFF"/>
  <rect x="6.5" y="14.7" width="7.2" height="1.8" rx="0.9" fill="#FFFFFF"/>
</svg>"##;

const GOOGLE_SHEET_ICON_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24">
  <rect x="2" y="2" width="20" height="20" rx="4.5" fill="#0F9D58"/>
  <rect x="6" y="7" width="12" height="10" rx="1.2" fill="none" stroke="#FFFFFF" stroke-width="1.6"/>
  <line x1="6" y1="10.8" x2="18" y2="10.8" stroke="#FFFFFF" stroke-width="1.4"/>
  <line x1="6" y1="14" x2="18" y2="14" stroke="#FFFFFF" stroke-width="1.4"/>
  <line x1="10.5" y1="7" x2="10.5" y2="17" stroke="#FFFFFF" stroke-width="1.4"/>
</svg>"##;

const GOOGLE_SLIDE_ICON_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24">
  <rect x="2" y="2" width="20" height="20" rx="4.5" fill="#F4B400"/>
  <rect x="6" y="7.5" width="12" height="9" rx="1.4" fill="none" stroke="#FFFFFF" stroke-width="1.7"/>
  <rect x="8.2" y="9.8" width="7.6" height="4.4" rx="0.7" fill="#FFFFFF"/>
</svg>"##;

const GOOGLE_FORM_ICON_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24">
  <rect x="2" y="2" width="20" height="20" rx="4.5" fill="#7248B9"/>
  <circle cx="7.4" cy="8.4" r="1.15" fill="#FFFFFF"/>
  <rect x="10" y="7.5" width="7.5" height="1.8" rx="0.9" fill="#FFFFFF"/>
  <circle cx="7.4" cy="12" r="1.15" fill="#FFFFFF"/>
  <rect x="10" y="11.1" width="7.5" height="1.8" rx="0.9" fill="#FFFFFF"/>
  <circle cx="7.4" cy="15.6" r="1.15" fill="#FFFFFF"/>
  <rect x="10" y="14.7" width="5.5" height="1.8" rx="0.9" fill="#FFFFFF"/>
</svg>"##;

fn is_non_downloadable(mime: &str) -> bool {
    matches!(
        mime,
        "application/vnd.google-apps.map"
            | "application/vnd.google-apps.form"
            | "application/vnd.google-apps.site"
            | "application/vnd.google-apps.jam"
            | "application/vnd.google-apps.script"
            | "application/vnd.google-apps.fusiontable"
            | "application/vnd.google-apps.shortcut"
    )
}

fn render_svg_pixbuf(svg: &str, size: i32) -> Option<gtk::gdk_pixbuf::Pixbuf> {
    let loader = gtk::gdk_pixbuf::PixbufLoader::with_type("svg").ok()?;
    loader.set_size(size, size);
    loader.write(svg.as_bytes()).ok()?;
    loader.close().ok()?;
    loader.pixbuf()
}

const FOLDER_ICON_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24">
  <path d="M10 4H4c-1.1 0-2 .9-2 2v12c0 1.1.9 2 2 2h16c1.1 0 2-.9 2-2V8c0-1.1-.9-2-2-2h-8l-2-2z" fill="#80868B"/>
</svg>"##;

const ACCOUNT_FOLDER_ICON_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24">
  <rect x="2" y="2" width="20" height="20" rx="5" fill="#E8F0FE"/>
  <path d="M8.8 5.5 L15.2 5.5 L20.5 14.7 L14.1 14.7 Z" fill="#FBBC04"/>
  <path d="M8.8 5.5 L12 11 L6.7 19.5 L3.5 14.7 Z" fill="#0F9D58"/>
  <path d="M6.7 19.5 L9.9 14.7 L20.5 14.7 L17.3 19.5 Z" fill="#4285F4"/>
</svg>"##;

const ZIP_ICON_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24">
  <rect x="3" y="3" width="18" height="18" rx="3.5" fill="#5F6368"/>
  <rect x="10.5" y="5.5" width="2" height="2" fill="#FFFFFF"/>
  <rect x="12.5" y="7.5" width="2" height="2" fill="#FFFFFF"/>
  <rect x="10.5" y="9.5" width="2" height="2" fill="#FFFFFF"/>
  <rect x="12.5" y="11.5" width="2" height="2" fill="#FFFFFF"/>
  <rect x="10.2" y="14" width="3.8" height="4" rx="0.8" fill="#FFFFFF"/>
</svg>"##;

const CODE_ICON_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24">
  <rect x="3" y="3" width="18" height="18" rx="3.5" fill="#B3261E"/>
  <path d="M9.4 8.6 L6.2 12 L9.4 15.4" fill="none" stroke="#FFFFFF" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>
  <path d="M14.6 8.6 L17.8 12 L14.6 15.4" fill="none" stroke="#FFFFFF" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>
  <line x1="13" y1="7.8" x2="11" y2="16.2" stroke="#FFFFFF" stroke-width="1.6" stroke-linecap="round"/>
</svg>"##;

const EXEC_ICON_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24">
  <rect x="3" y="3" width="18" height="18" rx="3.5" fill="#3949AB"/>
  <rect x="6" y="6.2" width="12" height="11.6" rx="1.4" fill="#FFFFFF" opacity="0.22"/>
  <path d="M7.5 15.5 L16.5 8.5 L16.5 15.5 Z" fill="#81D4FA"/>
  <path d="M7.5 8.5 L16.5 8.5 L7.5 15.5 Z" fill="#FFFFFF"/>
</svg>"##;

const PDF_ICON_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24">
  <rect x="3" y="3" width="18" height="18" rx="3.5" fill="#D93025"/>
  <path d="M7.5 15.2V8.8h2.3c1.3 0 2.1.7 2.1 1.9 0 1.2-.8 1.9-2.1 1.9H8.8v2.6H7.5zm1.3-3.7h.9c.6 0 1-.3 1-.8s-.4-.8-1-.8h-.9v1.6zm4.1 3.7V8.8h2.2c1.8 0 3 1.2 3 3.2s-1.2 3.2-3 3.2h-2.2zm1.3-1.1h.9c1 0 1.7-.7 1.7-2.1s-.7-2.1-1.7-2.1h-.9v4.2z" fill="#FFFFFF"/>
</svg>"##;

const IMAGE_ICON_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24">
  <rect x="3" y="3" width="18" height="18" rx="3.5" fill="#D93025"/>
  <circle cx="9" cy="9" r="1.6" fill="#FFFFFF"/>
  <path d="M6.2 16.5 L10.2 11.8 L13 14.8 L15.2 12.2 L17.8 16.5 Z" fill="#FFFFFF"/>
</svg>"##;

const VIDEO_ICON_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24">
  <rect x="3" y="3" width="18" height="18" rx="3.5" fill="#D93025"/>
  <path d="M10 8.2 L16.4 12 L10 15.8 Z" fill="#FFFFFF"/>
</svg>"##;

const AUDIO_ICON_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24">
  <rect x="3" y="3" width="18" height="18" rx="3.5" fill="#F29900"/>
  <path d="M11 15.8a2 2 0 1 1-1-1.73V8.2l6-1.4v7.4a2 2 0 1 1-1-1.73V8.6l-4 .93v6.27z" fill="#FFFFFF"/>
</svg>"##;

const MARKDOWN_ICON_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24">
  <rect x="3" y="3" width="18" height="18" rx="3.5" fill="#4285F4"/>
  <path d="M5.6 15.2V8.8h1.7l1.8 2.4 1.8-2.4h1.7v6.4h-1.6v-3.8l-1.9 2.4-1.9-2.4v3.8H5.6z" fill="#FFFFFF"/>
  <path d="M16.2 8.8v3.7h1.6l-2.4 2.9-2.4-2.9h1.6V8.8h1.6z" fill="#FFFFFF"/>
</svg>"##;

const MORE_IDLE_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 28 28">
  <circle cx="14" cy="9" r="1.55" fill="#80868B"/>
  <circle cx="14" cy="14" r="1.55" fill="#80868B"/>
  <circle cx="14" cy="19" r="1.55" fill="#80868B"/>
</svg>"##;

const MORE_HOVER_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 28 28">
  <circle cx="14" cy="14" r="12.5" fill="#80868B" fill-opacity="0.22"/>
  <circle cx="14" cy="9" r="1.65" fill="#80868B"/>
  <circle cx="14" cy="14" r="1.65" fill="#80868B"/>
  <circle cx="14" cy="19" r="1.65" fill="#80868B"/>
</svg>"##;

const GENERIC_FILE_ICON_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24">
  <path d="M6 2.5C4.9 2.5 4 3.4 4 4.5v15c0 1.1.9 2 2 2h12c1.1 0 2-.9 2-2V8.5l-6-6H6z" fill="#4285F4"/>
  <path d="M14 2.5v4.2c0 1 .8 1.8 1.8 1.8H20l-6-6z" fill="#A1C2FA"/>
</svg>"##;

fn custom_entry_svg(entry: &Entry) -> Option<(&'static str, &'static str)> {
    if is_account_root(entry) {
        return Some(("account_root", ACCOUNT_FOLDER_ICON_SVG));
    }
    if entry.is_dir {
        return Some(("folder", FOLDER_ICON_SVG));
    }
    if entry.mime == "text/markdown"
        || matches!(
            file_extension(&entry.name).as_deref(),
            Some("md" | "markdown")
        )
    {
        return Some(("markdown", MARKDOWN_ICON_SVG));
    }
    match entry.mime.as_str() {
        "application/vnd.google-apps.map" => return Some(("gmap", GOOGLE_MAP_ICON_SVG)),
        "application/vnd.google-apps.document" => return Some(("gdoc", GOOGLE_DOC_ICON_SVG)),
        "application/vnd.google-apps.spreadsheet" => return Some(("gsheet", GOOGLE_SHEET_ICON_SVG)),
        "application/vnd.google-apps.presentation" => return Some(("gslide", GOOGLE_SLIDE_ICON_SVG)),
        "application/vnd.google-apps.form" => return Some(("gform", GOOGLE_FORM_ICON_SVG)),
        _ => {}
    }
    match file_icon(entry) {
        "application-pdf" => Some(("pdf", PDF_ICON_SVG)),
        "image-x-generic" => Some(("image", IMAGE_ICON_SVG)),
        "video-x-generic" => Some(("video", VIDEO_ICON_SVG)),
        "audio-x-generic" => Some(("audio", AUDIO_ICON_SVG)),
        "x-office-spreadsheet" => Some(("gsheet", GOOGLE_SHEET_ICON_SVG)),
        "x-office-presentation" => Some(("gslide", GOOGLE_SLIDE_ICON_SVG)),
        "x-office-document" => Some(("gdoc", GOOGLE_DOC_ICON_SVG)),
        "package-x-generic" => Some(("zip", ZIP_ICON_SVG)),
        "text-x-script" => Some(("code", CODE_ICON_SVG)),
        "application-x-executable" => {
            if file_extension(&entry.name).as_deref() == Some("appimage") {
                Some(("generic", GENERIC_FILE_ICON_SVG))
            } else {
                Some(("exec", EXEC_ICON_SVG))
            }
        }
        _ => Some(("generic", GENERIC_FILE_ICON_SVG)),
    }
}

fn cached_svg_icon(key: &'static str, svg: &str) -> Option<gtk::gdk_pixbuf::Pixbuf> {
    thread_local! {
        static ICONS: RefCell<std::collections::HashMap<&'static str, gtk::gdk_pixbuf::Pixbuf>> =
            RefCell::new(std::collections::HashMap::new());
    }
    ICONS.with(|icons| {
        let mut icons = icons.borrow_mut();
        if let Some(pb) = icons.get(key) {
            return Some(pb.clone());
        }
        let pb = render_svg_pixbuf(svg, 22)?;
        icons.insert(key, pb.clone());
        Some(pb)
    })
}

fn resolve_entry_icon(entry: &Entry) -> Option<gtk::gdk_pixbuf::Pixbuf> {
    if let Some((key, svg)) = custom_entry_svg(entry) {
        return cached_svg_icon(key, svg);
    }
    thread_local! {
        static CACHE: RefCell<std::collections::HashMap<&'static str, gtk::gdk_pixbuf::Pixbuf>> =
            RefCell::new(std::collections::HashMap::new());
    }
    let name = file_icon(entry);
    CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some(pb) = cache.get(name) {
            return Some(pb.clone());
        }
        let theme = gtk::IconTheme::default()?;
        let pb = theme
            .load_icon(name, 22, gtk::IconLookupFlags::FORCE_SIZE)
            .ok()
            .flatten()
            .or_else(|| {
                theme
                    .load_icon("text-x-generic", 22, gtk::IconLookupFlags::FORCE_SIZE)
                    .ok()
                    .flatten()
            })?;
        cache.insert(name, pb.clone());
        Some(pb)
    })
}

fn file_extension(name: &str) -> Option<String> {
    std::path::Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase())
}

fn is_account_root(entry: &Entry) -> bool {
    entry.is_dir
        && entry.id.starts_with("google-drive://")
        && entry.id.trim_end_matches('/').split('/').skip(3).count() == 0
}

fn file_icon(entry: &Entry) -> &'static str {
    if is_account_root(entry) {
        return "folder-remote";
    }
    if entry.is_dir {
        return "folder";
    }
    let mime = entry.mime.as_str();
    let ext = file_extension(&entry.name);
    let ext = ext.as_deref().unwrap_or("");

    if mime == "application/vnd.google-apps.map" {
        "gnome-maps"
    } else if mime == "application/pdf" || ext == "pdf" {
        "application-pdf"
    } else if mime == "application/vnd.google-apps.shortcut" {
        "emblem-symbolic-link"
    } else if mime.starts_with("image/")
        || matches!(
            ext,
            "png" | "jpg" | "jpeg" | "gif" | "bmp" | "webp" | "svg" | "tiff" | "ico" | "heic"
        )
    {
        "image-x-generic"
    } else if mime.starts_with("video/")
        || matches!(ext, "mp4" | "mkv" | "mov" | "avi" | "webm" | "flv" | "wmv")
    {
        "video-x-generic"
    } else if mime.starts_with("audio/")
        || matches!(ext, "mp3" | "wav" | "flac" | "ogg" | "m4a" | "aac" | "opus")
    {
        "audio-x-generic"
    } else if mime.contains("spreadsheet")
        || mime.contains("excel")
        || matches!(ext, "xlsx" | "xls" | "ods" | "csv" | "tsv")
    {
        "x-office-spreadsheet"
    } else if mime.contains("presentation")
        || mime.contains("powerpoint")
        || matches!(ext, "pptx" | "ppt" | "odp" | "key")
    {
        "x-office-presentation"
    } else if mime == "application/vnd.google-apps.document"
        || mime.contains("wordprocessing")
        || mime == "application/msword"
        || matches!(ext, "docx" | "doc" | "odt" | "rtf")
    {
        "x-office-document"
    } else if mime.contains("zip")
        || mime.contains("tar")
        || mime.contains("gzip")
        || mime.contains("compressed")
        || matches!(
            ext,
            "zip" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "7z" | "rar" | "zst"
        )
    {
        "package-x-generic"
    } else if matches!(
        ext,
        "rs" | "py"
            | "js"
            | "ts"
            | "tsx"
            | "jsx"
            | "c"
            | "cpp"
            | "h"
            | "hpp"
            | "go"
            | "java"
            | "sh"
            | "bash"
            | "json"
            | "yaml"
            | "yml"
            | "toml"
            | "xml"
            | "html"
            | "css"
            | "sql"
    ) {
        "text-x-script"
    } else if matches!(ext, "deb" | "rpm" | "appimage" | "exe" | "msi" | "dmg") {
        "application-x-executable"
    } else {
        "text-x-generic"
    }
}

fn file_kind_label(entry: &Entry) -> &'static str {
    if is_account_root(entry) {
        return "Google 账号";
    }
    if entry.is_dir {
        return "文件夹";
    }
    let mime = entry.mime.as_str();
    let ext = file_extension(&entry.name);
    let ext = ext.as_deref().unwrap_or("");

    if mime == "application/vnd.google-apps.map" {
        "Google 地图"
    } else if mime == "application/vnd.google-apps.form" {
        "Google 表单"
    } else if mime == "application/vnd.google-apps.site" {
        "Google 网站"
    } else if mime == "application/pdf" || ext == "pdf" {
        "PDF 文档"
    } else if mime == "application/vnd.google-apps.shortcut" {
        "快捷方式"
    } else if mime == "application/vnd.google-apps.document" {
        "Google 文档"
    } else if mime == "application/vnd.google-apps.spreadsheet" {
        "Google 表格"
    } else if mime == "application/vnd.google-apps.presentation" {
        "Google 幻灯片"
    } else if mime.starts_with("image/")
        || matches!(
            ext,
            "png" | "jpg" | "jpeg" | "gif" | "bmp" | "webp" | "svg" | "tiff" | "ico" | "heic"
        )
    {
        "图片"
    } else if mime.starts_with("video/")
        || matches!(ext, "mp4" | "mkv" | "mov" | "avi" | "webm" | "flv" | "wmv")
    {
        "视频"
    } else if mime.starts_with("audio/")
        || matches!(ext, "mp3" | "wav" | "flac" | "ogg" | "m4a" | "aac" | "opus")
    {
        "音频"
    } else if mime.contains("spreadsheet")
        || mime.contains("excel")
        || matches!(ext, "xlsx" | "xls" | "ods" | "csv" | "tsv")
    {
        "电子表格"
    } else if mime.contains("presentation")
        || mime.contains("powerpoint")
        || matches!(ext, "pptx" | "ppt" | "odp" | "key")
    {
        "演示文稿"
    } else if mime.contains("wordprocessing")
        || mime == "application/msword"
        || matches!(ext, "docx" | "doc" | "odt" | "rtf")
    {
        "文档"
    } else if mime.contains("zip")
        || mime.contains("tar")
        || mime.contains("gzip")
        || mime.contains("compressed")
        || matches!(
            ext,
            "zip" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "7z" | "rar" | "zst"
        )
    {
        "压缩包"
    } else if matches!(
        ext,
        "rs" | "py"
            | "js"
            | "ts"
            | "tsx"
            | "jsx"
            | "c"
            | "cpp"
            | "h"
            | "hpp"
            | "go"
            | "java"
            | "sh"
            | "bash"
            | "json"
            | "yaml"
            | "yml"
            | "toml"
            | "xml"
            | "html"
            | "css"
            | "sql"
    ) {
        "代码 / 配置"
    } else if matches!(ext, "md" | "markdown") || mime == "text/markdown" {
        "Markdown"
    } else if matches!(ext, "txt" | "log") || mime.starts_with("text/") {
        "文本"
    } else if matches!(ext, "deb" | "rpm" | "appimage" | "exe" | "msi" | "dmg") {
        "安装包"
    } else {
        "文件"
    }
}

fn install_css() {
    let provider = CssProvider::new();
    let css = r#"
        .dw-toolbar {
            padding: 10px 14px;
        }
        .dw-breadcrumb-wrap {
            background-color: alpha(@theme_fg_color, 0.045);
            border: 1px solid alpha(@borders, 0.55);
            border-radius: 18px;
            padding: 2px 8px;
        }
        button.dw-crumb {
            padding: 2px 8px;
            min-height: 26px;
            border-radius: 12px;
            font-weight: 400;
        }
        button.dw-crumb:hover {
            background-color: alpha(@theme_fg_color, 0.08);
        }
        button.dw-crumb-current {
            font-weight: 600;
        }
        .dw-crumb-sep {
            opacity: 0.45;
            margin: 0 1px;
        }
        treeview.dw-tree.view:selected,
        treeview.dw-tree.view:selected:focus,
        treeview.dw-tree.view:selected:backdrop {
            background-color: alpha(@theme_selected_bg_color, 0.22);
            color: @theme_fg_color;
        }
        treeview.dw-tree header button {
            padding: 9px 12px;
            font-weight: 600;
            font-size: 0.90em;
            border-top: none;
            border-left: none;
            border-right: none;
            border-bottom: 1px solid alpha(@borders, 0.75);
            background-image: none;
            background-color: @theme_base_color;
            box-shadow: none;
        }
        treeview.dw-tree header button:hover {
            background-color: alpha(@theme_fg_color, 0.04);
        }
        .dw-footer {
            padding: 7px 14px;
        }
        .dw-notice {
            padding: 10px 14px;
            border-bottom: 1px solid alpha(@borders, 0.7);
            color: @theme_fg_color;
        }
        .dw-notice-warning {
            background-color: alpha(#F29900, 0.16);
            border-bottom-color: alpha(#F29900, 0.45);
        }
        .dw-notice-info {
            background-color: alpha(#1A73E8, 0.14);
            border-bottom-color: alpha(#1A73E8, 0.38);
        }
        .dw-notice-success {
            background-color: alpha(#1E8E3E, 0.14);
            border-bottom-color: alpha(#1E8E3E, 0.38);
        }
        .dw-notice-text {
            font-weight: 600;
            font-size: 0.95em;
        }
        button.dw-notice-close {
            padding: 2px 6px;
            min-height: 22px;
            min-width: 22px;
        }
        .dw-status {
            font-size: 0.90em;
            opacity: 0.85;
        }
        .dw-empty-title {
            font-size: 1.15em;
            font-weight: 600;
            margin-top: 10px;
        }
        .dw-empty-desc {
            opacity: 0.65;
            margin-top: 4px;
        }
        progressbar.dw-progress trough,
        progressbar.dw-progress progress {
            min-height: 18px;
            border-radius: 9px;
        }
        progressbar.dw-nav-progress {
            min-height: 3px;
        }
        progressbar.dw-nav-progress > trough {
            min-height: 3px;
            border: none;
            border-radius: 0;
            background-image: none;
            background-color: alpha(@theme_selected_bg_color, 0.14);
            box-shadow: none;
        }
        progressbar.dw-nav-progress > trough > progress {
            min-height: 3px;
            border: none;
            border-radius: 0;
            background-image: none;
            background-color: @theme_selected_bg_color;
            box-shadow: none;
        }
        menu.dw-menu {
            padding: 6px 0;
            border-radius: 10px;
        }
        menu.dw-menu menuitem.dw-menu-item {
            padding: 8px 16px;
            min-width: 210px;
        }
        menu.dw-menu menuitem.dw-menu-item:hover {
            background-color: alpha(@theme_fg_color, 0.08);
            color: @theme_fg_color;
        }
        menu.dw-menu separator {
            margin: 5px 0;
        }
        .dw-menu-icon {
            opacity: 0.78;
        }
        .dw-menu-shortcut {
            font-size: 0.86em;
            opacity: 0.55;
        }
        .dw-sidebar {
            padding: 12px 10px 10px 10px;
            background-color: alpha(@theme_fg_color, 0.025);
        }
        scrolledwindow.dw-sidebar-scroll {
            background-color: transparent;
            border: none;
        }
        button.dw-new-btn {
            padding: 9px 16px;
            border-radius: 16px;
            font-weight: 600;
            font-size: 0.95em;
            background-image: none;
            background-color: @theme_base_color;
            border: 1px solid alpha(@borders, 0.85);
            box-shadow: 0 1px 3px alpha(#000000, 0.10);
            margin-bottom: 10px;
        }
        button.dw-new-btn:hover {
            background-color: alpha(@theme_selected_bg_color, 0.12);
            box-shadow: 0 2px 6px alpha(#000000, 0.14);
        }
        button.dw-nav-btn {
            padding: 6px 12px;
            min-height: 30px;
            border-radius: 18px;
            border: none;
            background-image: none;
            background-color: transparent;
            box-shadow: none;
            font-weight: 400;
        }
        button.dw-nav-btn:hover {
            background-color: alpha(@theme_fg_color, 0.06);
        }
        button.dw-nav-active,
        button.dw-nav-active:hover {
            background-color: alpha(@theme_selected_bg_color, 0.22);
            color: @theme_fg_color;
            font-weight: 600;
        }
        button.dw-nav-arrow {
            padding: 2px 4px;
            min-width: 24px;
            min-height: 24px;
            border: none;
            background-image: none;
            background-color: transparent;
            box-shadow: none;
            border-radius: 12px;
        }
        button.dw-nav-arrow:hover {
            background-color: alpha(@theme_fg_color, 0.08);
        }
        button.dw-nav-sub {
            padding: 4px 10px 4px 28px;
            min-height: 26px;
            border-radius: 14px;
            border: none;
            background-image: none;
            background-color: transparent;
            box-shadow: none;
            font-size: 0.92em;
        }
        button.dw-nav-sub:hover {
            background-color: alpha(@theme_fg_color, 0.06);
        }
        .dw-storage-box {
            padding: 10px 8px 4px 8px;
        }
        .dw-storage-label {
            font-size: 0.85em;
            color: alpha(@theme_fg_color, 0.72);
            margin-top: 6px;
        }
        progressbar.dw-storage-bar > trough {
            min-height: 4px;
            border: none;
            border-radius: 2px;
            background-image: none;
            background-color: alpha(@theme_fg_color, 0.14);
            box-shadow: none;
        }
        progressbar.dw-storage-bar > trough > progress {
            min-height: 4px;
            border: none;
            border-radius: 2px;
            background-image: none;
            background-color: #1A73E8;
            box-shadow: none;
        }
        progressbar.dw-storage-warn > trough > progress {
            background-color: #F29900;
        }
        progressbar.dw-storage-full > trough > progress {
            background-color: #D93025;
        }
        .dw-drop-target {
            border: 2px solid transparent;
        }
        .dw-drop-active {
            border: 2px dashed @theme_selected_bg_color;
            background-color: alpha(@theme_selected_bg_color, 0.06);
        }
        .dw-nav-badge {
            background-color: #1A73E8;
            color: #FFFFFF;
            border-radius: 10px;
            padding: 1px 7px;
            font-size: 0.78em;
            font-weight: 700;
            min-width: 18px;
        }
        .dw-transfer-header {
            padding: 12px 18px;
            border-bottom: 1px solid alpha(@borders, 0.7);
        }
        .dw-trash-banner {
            padding: 9px 16px;
            background-color: alpha(@theme_fg_color, 0.045);
            border-bottom: 1px solid alpha(@borders, 0.65);
        }
        .dw-trash-banner-text {
            font-size: 0.90em;
            opacity: 0.80;
        }
        button.dw-transfer-tab {
            padding: 6px 14px;
            border-radius: 16px;
            border: none;
            background-image: none;
            background-color: transparent;
            box-shadow: none;
            font-weight: 500;
        }
        button.dw-transfer-tab:hover {
            background-color: alpha(@theme_fg_color, 0.06);
        }
        button.dw-transfer-tab-active,
        button.dw-transfer-tab-active:hover {
            background-color: alpha(@theme_selected_bg_color, 0.20);
            color: @theme_fg_color;
            font-weight: 600;
        }
        .dw-transfer-list {
            padding: 0;
        }
        .dw-transfer-subhead {
            padding: 12px 18px 8px 18px;
        }
        .dw-transfer-section {
            font-weight: 600;
            font-size: 0.96em;
        }
        .dw-transfer-thead {
            padding: 9px 18px;
            background-color: alpha(@theme_fg_color, 0.035);
            border-top: 1px solid alpha(@borders, 0.5);
            border-bottom: 1px solid alpha(@borders, 0.65);
        }
        .dw-transfer-th {
            font-size: 0.86em;
            font-weight: 600;
            opacity: 0.68;
        }
        .dw-transfer-row {
            padding: 12px 18px;
            border-bottom: 1px solid alpha(@borders, 0.45);
        }
        .dw-transfer-row:hover {
            background-color: alpha(@theme_fg_color, 0.035);
        }
        .dw-transfer-ok-icon {
            color: #1A73E8;
        }
        .dw-transfer-err-icon {
            color: #D93025;
        }
        .dw-transfer-title {
            font-weight: 500;
            font-size: 0.94em;
        }
        .dw-transfer-detail {
            font-size: 0.85em;
            opacity: 0.72;
        }
        progressbar.dw-transfer-bar > trough {
            min-height: 6px;
            border: none;
            border-radius: 3px;
            background-image: none;
            background-color: alpha(@theme_fg_color, 0.12);
            box-shadow: none;
        }
        progressbar.dw-transfer-bar > trough > progress {
            min-height: 6px;
            border: none;
            border-radius: 3px;
            background-image: none;
            background-color: #1A73E8;
            box-shadow: none;
        }
    "#;
    match provider.load_from_data(css.as_bytes()) {
        Ok(()) => {
            if let Some(screen) = gtk::gdk::Screen::default() {
                gtk::StyleContext::add_provider_for_screen(
                    &screen,
                    &provider,
                    gtk::STYLE_PROVIDER_PRIORITY_USER,
                );
            }
        }
        Err(err) => eprintln!("CSS load error: {err}"),
    }
}

fn action_menu_item(icon_name: &str, title: &str, shortcut: Option<&str>) -> gtk::MenuItem {
    let item = gtk::MenuItem::new();
    item.style_context().add_class("dw-menu-item");
    let row = gtk::Box::new(Orientation::Horizontal, 12);
    let icon = gtk::Image::from_icon_name(Some(icon_name), gtk::IconSize::Menu);
    icon.style_context().add_class("dw-menu-icon");
    let label = Label::new(Some(title));
    label.set_xalign(0.0);
    label.set_hexpand(true);
    row.pack_start(&icon, false, false, 0);
    row.pack_start(&label, true, true, 0);
    if let Some(hint) = shortcut {
        let key = Label::new(Some(hint));
        key.style_context().add_class("dw-menu-shortcut");
        key.set_xalign(1.0);
        key.set_margin_start(24);
        row.pack_end(&key, false, false, 0);
    }
    item.add(&row);
    item
}

fn icon_button(icon_name: &str, label: Option<&str>, tooltip: &str) -> Button {
    let button = Button::new();
    let content = gtk::Box::new(Orientation::Horizontal, 6);
    let icon = gtk::Image::from_icon_name(Some(icon_name), gtk::IconSize::Button);
    content.pack_start(&icon, false, false, 0);
    if let Some(text) = label {
        let lbl = Label::new(Some(text));
        content.pack_start(&lbl, false, false, 0);
    }
    button.add(&content);
    button.set_tooltip_text(Some(tooltip));
    button
}

fn default_sidebar_width() -> i32 {
    214
}

#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
struct WindowState {
    width: i32,
    height: i32,
    #[serde(default)]
    maximized: bool,
    #[serde(default = "default_sidebar_width")]
    sidebar_width: i32,
}

impl Default for WindowState {
    fn default() -> Self {
        Self {
            width: 1040,
            height: 660,
            maximized: false,
            sidebar_width: default_sidebar_width(),
        }
    }
}

impl WindowState {
    fn sanitized(self) -> Self {
        Self {
            width: self.width.clamp(560, 4096),
            height: self.height.clamp(380, 2400),
            maximized: self.maximized,
            sidebar_width: self.sidebar_width.clamp(160, 420),
        }
    }
}

fn dir_cache_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))?;
    Some(base.join("drive-workspace").join("dir-cache.json"))
}

fn load_disk_dir_cache() -> dir_cache::Snapshot {
    let Some(path) = dir_cache_path() else {
        return Default::default();
    };
    let Ok(bytes) = std::fs::read(path) else {
        return Default::default();
    };
    let Ok(raw) = serde_json::from_slice::<std::collections::HashMap<String, Vec<Entry>>>(&bytes)
    else {
        return Default::default();
    };
    // Mark loaded entries as slightly aged so first view renders in 0ms and silently refreshes.
    let stale_ts = std::time::Instant::now()
        .checked_sub(Duration::from_secs(30))
        .unwrap_or_else(std::time::Instant::now);
    raw.into_iter().map(|(k, v)| (k, (stale_ts, v))).collect()
}

fn save_disk_dir_cache(cache: &dir_cache::Snapshot) {
    let Some(path) = dir_cache_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let snapshot: std::collections::HashMap<&String, &Vec<Entry>> = cache
        .iter()
        .map(|(k, (_, v))| (k, v))
        .collect();
    if let Ok(bytes) = serde_json::to_vec(&snapshot) {
        let _ = std::fs::write(path, bytes);
    }
}

fn window_state_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("drive-workspace").join("window.json"))
}

fn load_window_state() -> WindowState {
    window_state_path()
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice::<WindowState>(&bytes).ok())
        .map(WindowState::sanitized)
        .unwrap_or_default()
}

fn save_window_state(state: WindowState) {
    let Some(path) = window_state_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(bytes) = serde_json::to_vec(&state.sanitized()) {
        let _ = std::fs::write(path, bytes);
    }
}

fn default_download_dir_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("drive-workspace").join("download-dir.txt"))
}

fn load_default_download_dir() -> Option<PathBuf> {
    let path = default_download_dir_path()?;
    let raw = std::fs::read_to_string(path).ok()?;
    let dir = PathBuf::from(raw.trim());
    dir.is_dir().then_some(dir)
}

fn save_default_download_dir(dir: &PathBuf) {
    let Some(path) = default_download_dir_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, dir.to_string_lossy().as_bytes());
}

fn reveal_in_file_manager(path: &std::path::Path) -> JobResult<()> {
    let target_uri = gio::File::for_path(path).uri().to_string();
    if let Ok(bus) = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE) {
        let uris = vec![target_uri.as_str()];
        let params = (uris, "").to_variant();
        if bus
            .call_sync(
                Some("org.freedesktop.FileManager1"),
                "/org/freedesktop/FileManager1",
                "org.freedesktop.FileManager1",
                "ShowItems",
                Some(&params),
                None,
                gio::DBusCallFlags::NONE,
                3000,
                gio::Cancellable::NONE,
            )
            .is_ok()
        {
            return Ok(());
        }
    }
    let fallback_dir = if path.is_dir() {
        path
    } else {
        path.parent().unwrap_or(path)
    };
    let uri = gio::File::for_path(fallback_dir).uri();
    gio::AppInfo::launch_default_for_uri(&uri, gio::AppLaunchContext::NONE)?;
    Ok(())
}

fn expand_tilde_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(rest);
        }
    } else if trimmed == "~" {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home);
        }
    }
    PathBuf::from(trimmed)
}

fn build(app: &Application) {
    if let Some(window) = app.active_window() {
        window.present();
        return;
    }
    install_css();
    let saved_state = load_window_state();
    let window = ApplicationWindow::new(app);
    window.set_default_size(saved_state.width, saved_state.height);
    if saved_state.maximized {
        window.maximize();
    }
    window.set_title(APP_NAME);
    if let Some(app_icon) = render_svg_pixbuf(APP_ICON_SVG, 128) {
        window.set_icon(Some(&app_icon));
    } else {
        window.set_icon_name(Some("folder-remote"));
    }

    let header = HeaderBar::new();
    header.set_title(Some(APP_NAME));
    header.set_subtitle(Some("Google Drive 客户端"));
    header.set_show_close_button(true);
    let app_badge = match render_svg_pixbuf(APP_ICON_SVG, 26) {
        Some(pb) => gtk::Image::from_pixbuf(Some(&pb)),
        None => gtk::Image::from_icon_name(Some("folder-remote"), gtk::IconSize::LargeToolbar),
    };
    app_badge.set_margin_start(4);
    header.pack_start(&app_badge);
    window.set_titlebar(Some(&header));

    let login = Button::new();
    let login_box = gtk::Box::new(Orientation::Horizontal, 6);
    let login_icon =
        gtk::Image::from_icon_name(Some("avatar-default-symbolic"), gtk::IconSize::Button);
    let login_label = Label::new(Some("登录 Google"));
    login_label.set_max_width_chars(24);
    login_label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    login_box.pack_start(&login_icon, false, false, 0);
    login_box.pack_start(&login_label, false, false, 0);
    login.add(&login_box);
    header.pack_end(&login);

    let layout = gtk::Box::new(Orientation::Vertical, 0);
    let toolbar = gtk::Box::new(Orientation::Horizontal, 8);
    toolbar.style_context().add_class("dw-toolbar");

    let nav_group = gtk::Box::new(Orientation::Horizontal, 0);
    nav_group.style_context().add_class("linked");
    let back_btn = icon_button("go-previous-symbolic", None, "后退 (Alt+← / 鼠标后退键)");
    let forward_btn = icon_button("go-next-symbolic", None, "前进 (Alt+→ / 鼠标前进键)");
    let up = icon_button("go-up-symbolic", None, "上一级 (Backspace / Alt+↑)");
    let refresh = icon_button("view-refresh-symbolic", None, "刷新当前目录 (F5 / Ctrl+R)");
    back_btn.set_sensitive(false);
    forward_btn.set_sensitive(false);
    nav_group.pack_start(&back_btn, false, false, 0);
    nav_group.pack_start(&forward_btn, false, false, 0);
    nav_group.pack_start(&up, false, false, 0);
    nav_group.pack_start(&refresh, false, false, 0);

    let breadcrumb_box = gtk::Box::new(Orientation::Horizontal, 2);
    let breadcrumb_scroll = ScrolledWindow::new(gtk::Adjustment::NONE, gtk::Adjustment::NONE);
    breadcrumb_scroll.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Never);
    breadcrumb_scroll.set_shadow_type(gtk::ShadowType::None);
    breadcrumb_scroll.style_context().add_class("dw-breadcrumb-wrap");
    breadcrumb_scroll.add(&breadcrumb_box);

    let ctx_download_btn = icon_button("folder-download-symbolic", None, "下载选中项目");
    ctx_download_btn.set_no_show_all(true);
    let ctx_restore_btn = icon_button("edit-undo-symbolic", Some("还原"), "还原选中的回收站项目");
    ctx_restore_btn.set_no_show_all(true);
    let ctx_trash_btn = icon_button("user-trash-symbolic", None, "移到回收站 (Delete)");
    ctx_trash_btn.set_no_show_all(true);

    let search_toggle = gtk::ToggleButton::new();
    search_toggle.set_image(Some(&gtk::Image::from_icon_name(
        Some("edit-find-symbolic"),
        gtk::IconSize::Button,
    )));
    search_toggle.set_tooltip_text(Some("在当前目录中筛选 (Ctrl+F)"));

    toolbar.pack_start(&nav_group, false, false, 0);
    toolbar.pack_start(&breadcrumb_scroll, true, true, 0);
    toolbar.pack_start(&ctx_download_btn, false, false, 0);
    toolbar.pack_start(&ctx_restore_btn, false, false, 0);
    toolbar.pack_start(&ctx_trash_btn, false, false, 0);
    toolbar.pack_start(&search_toggle, false, false, 0);

    let search_entry = gtk::SearchEntry::new();
    search_entry.set_placeholder_text(Some("筛选当前目录中的文件名或类型…"));
    search_entry.set_width_chars(36);
    let search_bar = gtk::SearchBar::new();
    search_bar.connect_entry(&search_entry);
    search_bar.set_show_close_button(true);
    search_bar.add(&search_entry);

    let model = ListStore::new(&[
        String::static_type(),
        String::static_type(),
        String::static_type(),
        bool::static_type(),
        String::static_type(),
        String::static_type(),
        gtk::gdk_pixbuf::Pixbuf::static_type(),
        i64::static_type(),
        String::static_type(),
        i64::static_type(),
        String::static_type(),
    ]);

    // Keep folders pinned above files regardless of active sort column or direction.
    let register_dir_first_sort = |model: &ListStore, sort_col: i32| {
        model.set_sort_func(gtk::SortColumn::Index(sort_col as u32), move |m, a, b| {
            let ascending = m
                .dynamic_cast_ref::<gtk::TreeSortable>()
                .and_then(|s| s.sort_column_id())
                .map(|(_, order)| order == gtk::SortType::Ascending)
                .unwrap_or(true);
            let a_dir = m
                .value(a, IS_DIRECTORY as i32)
                .get::<bool>()
                .unwrap_or(false);
            let b_dir = m
                .value(b, IS_DIRECTORY as i32)
                .get::<bool>()
                .unwrap_or(false);
            let cmp = match sort_col as u32 {
                RAW_SIZE => {
                    let av = m.value(a, RAW_SIZE as i32).get::<i64>().unwrap_or(-1);
                    let bv = m.value(b, RAW_SIZE as i32).get::<i64>().unwrap_or(-1);
                    av.cmp(&bv)
                }
                RAW_MODIFIED => {
                    let av = m.value(a, RAW_MODIFIED as i32).get::<i64>().unwrap_or(0);
                    let bv = m.value(b, RAW_MODIFIED as i32).get::<i64>().unwrap_or(0);
                    av.cmp(&bv)
                }
                KIND => {
                    let av = m.value(a, KIND as i32).get::<String>().unwrap_or_default();
                    let bv = m.value(b, KIND as i32).get::<String>().unwrap_or_default();
                    av.cmp(&bv)
                }
                _ => {
                    let av = m.value(a, NAME as i32).get::<String>().unwrap_or_default();
                    let bv = m.value(b, NAME as i32).get::<String>().unwrap_or_default();
                    av.to_lowercase().cmp(&bv.to_lowercase())
                }
            };
            compare_dir_first(a_dir, b_dir, ascending, cmp)
        });
    };
    for col_id in [NAME as i32, KIND as i32, RAW_MODIFIED as i32, RAW_SIZE as i32] {
        register_dir_first_sort(&model, col_id);
    }

    let tree = TreeView::with_model(&model);
    tree.style_context().add_class("dw-tree");
    tree.selection().set_mode(gtk::SelectionMode::Multiple);
    tree.set_headers_clickable(true);
    tree.set_enable_search(true);
    tree.set_search_column(NAME as i32);
    tree.set_activate_on_single_click(false);
    tree.set_grid_lines(gtk::TreeViewGridLines::Horizontal);

    let hover_bg_rgba = |tree: &TreeView| -> gtk::gdk::RGBA {
        let fg = tree.style_context().color(gtk::StateFlags::NORMAL);
        let bg = tree
            .style_context()
            .lookup_color("theme_base_color")
            .unwrap_or_else(|| gtk::gdk::RGBA::new(1.0, 1.0, 1.0, 1.0));
        let t = 0.065;
        gtk::gdk::RGBA::new(
            bg.red() * (1.0 - t) + fg.red() * t,
            bg.green() * (1.0 - t) + fg.green() * t,
            bg.blue() * (1.0 - t) + fg.blue() * t,
            1.0,
        )
    };
    let secondary_fg_rgba = |tree: &TreeView| -> gtk::gdk::RGBA {
        let fg = tree.style_context().color(gtk::StateFlags::NORMAL);
        gtk::gdk::RGBA::new(fg.red(), fg.green(), fg.blue(), 0.72)
    };
    let redraw_row = |tree: &TreeView, path: &gtk::TreePath| {
        let rect = tree.background_area(Some(path), None::<&TreeViewColumn>);
        let (wx, wy) = tree.convert_bin_window_to_widget_coords(rect.x(), rect.y());
        tree.queue_draw_area(wx, wy, rect.width().max(tree.allocated_width()), rect.height());
    };

    let hovered_path: Rc<RefCell<Option<gtk::TreePath>>> = Rc::new(RefCell::new(None));
    let hovered_more = Rc::new(Cell::new(false));
    let more_idle_pb = render_svg_pixbuf(MORE_IDLE_SVG, 28);
    let more_hover_pb = render_svg_pixbuf(MORE_HOVER_SVG, 28);
    let tabular_attrs = {
        let list = gtk::pango::AttrList::new();
        list.insert(gtk::pango::AttrFontFeatures::new("tnum"));
        list
    };

    let mut modified_col: Option<TreeViewColumn> = None;
    for (index, title, sort_col) in [
        (NAME, "名称", NAME as i32),
        (KIND, "类型", KIND as i32),
        (MODIFIED, "修改时间", RAW_MODIFIED as i32),
        (SIZE, "大小", RAW_SIZE as i32),
    ] {
        let column = TreeViewColumn::new();
        column.set_title(title);
        column.set_resizable(true);
        column.set_expand(index == NAME);
        column.set_sort_column_id(sort_col);
        if index == NAME {
            column.set_sizing(gtk::TreeViewColumnSizing::Autosize);
            column.set_min_width(220);
        } else {
            column.set_sizing(gtk::TreeViewColumnSizing::Fixed);
            column.set_fixed_width(match index {
                KIND => 116,
                MODIFIED => 126,
                _ => 104,
            });
        }
        if index == NAME {
            let icon = gtk::CellRendererPixbuf::new();
            icon.set_padding(12, 7);
            gtk::prelude::TreeViewColumnExt::pack_start(&column, &icon, false);
            gtk::prelude::TreeViewColumnExt::add_attribute(&column, &icon, "pixbuf", ICON as i32);
            let tree_weak = tree.downgrade();
            gtk::prelude::TreeViewColumnExt::set_cell_data_func(
                &column,
                &icon,
                Some(Box::new(glib::clone!(@strong hovered_path => move |_, cell, model, iter| {
                    let is_hovered = model
                        .path(iter)
                        .is_some_and(|p| hovered_path.borrow().as_ref() == Some(&p));
                    if is_hovered {
                        if let Some(t) = tree_weak.upgrade() {
                            cell.set_property("cell-background-rgba", hover_bg_rgba(&t));
                        }
                    } else {
                        cell.set_property("cell-background-set", false);
                    }
                }))),
            );
        }
        let text = gtk::CellRendererText::new();
        text.set_padding(10, 10);
        text.set_ellipsize(gtk::pango::EllipsizeMode::End);
        if index == SIZE {
            text.set_xalign(1.0);
            column.set_alignment(1.0);
        }
        if index == MODIFIED || index == SIZE {
            text.set_attributes(Some(&tabular_attrs));
        }
        gtk::prelude::TreeViewColumnExt::pack_start(&column, &text, true);
        gtk::prelude::TreeViewColumnExt::add_attribute(&column, &text, "text", index as i32);
        let is_secondary = index != NAME;
        let tree_weak = tree.downgrade();
        gtk::prelude::TreeViewColumnExt::set_cell_data_func(
            &column,
            &text,
            Some(Box::new(glib::clone!(@strong hovered_path => move |_, cell, model, iter| {
                let is_hovered = model
                    .path(iter)
                    .is_some_and(|p| hovered_path.borrow().as_ref() == Some(&p));
                if let Some(t) = tree_weak.upgrade() {
                    if is_hovered {
                        cell.set_property("cell-background-rgba", hover_bg_rgba(&t));
                    } else {
                        cell.set_property("cell-background-set", false);
                    }
                    if is_secondary {
                        cell.set_property("foreground-rgba", secondary_fg_rgba(&t));
                    }
                }
            }))),
        );
        if index == MODIFIED {
            modified_col = Some(column.clone());
        }
        tree.append_column(&column);
    }
    let modified_col = modified_col.expect("modified column created");

    let more_column = TreeViewColumn::new();
    more_column.set_sizing(gtk::TreeViewColumnSizing::Fixed);
    more_column.set_fixed_width(48);
    more_column.set_resizable(false);
    let more_renderer = gtk::CellRendererPixbuf::new();
    more_renderer.set_padding(6, 4);
    gtk::prelude::TreeViewColumnExt::pack_start(&more_column, &more_renderer, true);
    let tree_weak_more = tree.downgrade();
    gtk::prelude::TreeViewColumnExt::set_cell_data_func(
        &more_column,
        &more_renderer,
        Some(Box::new(
            glib::clone!(@strong hovered_path, @strong hovered_more, @strong more_idle_pb, @strong more_hover_pb => move |_, cell, model, iter| {
                let is_hovered = model
                    .path(iter)
                    .is_some_and(|p| hovered_path.borrow().as_ref() == Some(&p));
                if is_hovered {
                    if let Some(t) = tree_weak_more.upgrade() {
                        cell.set_property("cell-background-rgba", hover_bg_rgba(&t));
                    }
                } else {
                    cell.set_property("cell-background-set", false);
                }
                let pb = if is_hovered && hovered_more.get() {
                    more_hover_pb.as_ref()
                } else {
                    more_idle_pb.as_ref()
                };
                if let Some(pb) = pb {
                    cell.set_property("pixbuf", pb);
                }
            }),
        )),
    );
    tree.append_column(&more_column);

    tree.add_events(
        gtk::gdk::EventMask::POINTER_MOTION_MASK | gtk::gdk::EventMask::LEAVE_NOTIFY_MASK,
    );
    tree.connect_motion_notify_event(
        glib::clone!(@strong hovered_path, @strong hovered_more, @strong more_column => @default-return glib::Propagation::Proceed, move |tree, event| {
            let (x, y) = event.position();
            let hit = tree.path_at_pos(x as i32, y as i32);
            let new_path = hit.as_ref().and_then(|(p, _, _, _)| p.clone());
            let new_more = hit
                .as_ref()
                .and_then(|(_, col, _, _)| col.as_ref())
                .is_some_and(|c| c == &more_column);
            let changed = *hovered_path.borrow() != new_path || hovered_more.get() != new_more;
            if changed {
                let old_path = hovered_path.replace(new_path.clone());
                hovered_more.set(new_more);
                if let Some(old) = old_path.as_ref() {
                    redraw_row(tree, old);
                }
                if let Some(new) = new_path.as_ref() {
                    redraw_row(tree, new);
                }
            }
            glib::Propagation::Proceed
        }),
    );
    tree.connect_leave_notify_event(
        glib::clone!(@strong hovered_path, @strong hovered_more => @default-return glib::Propagation::Proceed, move |tree, _| {
            if hovered_path.borrow().is_some() || hovered_more.get() {
                let old_path = hovered_path.replace(None);
                hovered_more.set(false);
                if let Some(old) = old_path.as_ref() {
                    redraw_row(tree, old);
                }
            }
            glib::Propagation::Proceed
        }),
    );
    tree.set_has_tooltip(true);
    tree.connect_query_tooltip(
        glib::clone!(@strong more_column => @default-return false, move |tree, x, y, keyboard_tip, tooltip| {
            if keyboard_tip {
                return false;
            }
            let (bx, by) = tree.convert_widget_to_bin_window_coords(x, y);
            let Some((Some(path), Some(col), _, _)) = tree.path_at_pos(bx, by) else {
                return false;
            };
            if col == more_column {
                tooltip.set_text(Some("更多操作"));
                tree.set_tooltip_cell(tooltip, Some(&path), Some(&col), None::<&gtk::CellRenderer>);
                return true;
            }
            false
        }),
    );

    let scroll = ScrolledWindow::new(gtk::Adjustment::NONE, gtk::Adjustment::NONE);
    scroll.style_context().add_class("dw-drop-target");
    scroll.add(&tree);

    let empty_box = gtk::Box::new(Orientation::Vertical, 4);
    empty_box.set_valign(gtk::Align::Center);
    empty_box.set_halign(gtk::Align::Center);
    let empty_icon =
        gtk::Image::from_icon_name(Some("folder-open-symbolic"), gtk::IconSize::Dialog);
    empty_icon.set_pixel_size(56);
    let empty_title = Label::new(Some("我的云端硬盘"));
    empty_title.style_context().add_class("dw-empty-title");
    let empty_desc = Label::new(Some("正在准备…"));
    empty_desc.style_context().add_class("dw-empty-desc");
    empty_box.pack_start(&empty_icon, false, false, 0);
    empty_box.pack_start(&empty_title, false, false, 0);
    empty_box.pack_start(&empty_desc, false, false, 0);

    let empty_container = gtk::EventBox::new();
    empty_container.style_context().add_class("dw-drop-target");
    empty_container.add(&empty_box);

    let content_stack = Stack::new();
    content_stack.set_transition_type(gtk::StackTransitionType::Crossfade);
    content_stack.set_transition_duration(120);
    content_stack.add_named(&scroll, "list");
    content_stack.add_named(&empty_container, "empty");

    let transfer_page = gtk::Box::new(Orientation::Vertical, 0);
    let transfer_header = gtk::Box::new(Orientation::Horizontal, 8);
    transfer_header.style_context().add_class("dw-transfer-header");

    let make_transfer_tab = |title: &str, active: bool| -> (Button, Label) {
        let btn = Button::new();
        btn.set_relief(gtk::ReliefStyle::None);
        btn.style_context().add_class("dw-transfer-tab");
        if active {
            btn.style_context().add_class("dw-transfer-tab-active");
        }
        let row = gtk::Box::new(Orientation::Horizontal, 6);
        let lbl = Label::new(Some(title));
        let badge = Label::new(None);
        badge.style_context().add_class("dw-nav-badge");
        badge.set_no_show_all(true);
        row.pack_start(&lbl, false, false, 0);
        row.pack_start(&badge, false, false, 0);
        btn.add(&row);
        (btn, badge)
    };
    let (tab_up_btn, tab_up_badge) = make_transfer_tab("正在上传", false);
    let (tab_dl_btn, tab_dl_badge) = make_transfer_tab("正在下载", true);
    let (tab_done_btn, tab_done_badge) = make_transfer_tab("传输完成", false);
    let transfer_clear_btn =
        icon_button("edit-clear-all-symbolic", Some("清空全部记录"), "清空已完成/已取消/失败的传输记录");
    transfer_clear_btn.set_sensitive(false);

    transfer_header.pack_start(&tab_up_btn, false, false, 0);
    transfer_header.pack_start(&tab_dl_btn, false, false, 0);
    transfer_header.pack_start(&tab_done_btn, false, false, 0);
    transfer_header.pack_end(&transfer_clear_btn, false, false, 0);

    let transfer_container = gtk::Box::new(Orientation::Vertical, 0);
    transfer_container.style_context().add_class("dw-transfer-list");
    // Subheader bar: section title on left, count on right (like Baidu Netdisk)
    let subhead = gtk::Box::new(Orientation::Horizontal, 8);
    subhead.style_context().add_class("dw-transfer-subhead");
    let transfer_section = Label::new(None);
    transfer_section.style_context().add_class("dw-transfer-section");
    transfer_section.set_xalign(0.0);
    let transfer_count = Label::new(None);
    transfer_count.style_context().add_class("dw-transfer-detail");
    subhead.pack_start(&transfer_section, true, true, 0);
    subhead.pack_end(&transfer_count, false, false, 0);
    transfer_container.pack_start(&subhead, false, false, 0);

    // Table column header: 文件名 | 大小 | 状态 | 操作
    let thead = gtk::Box::new(Orientation::Horizontal, 12);
    thead.style_context().add_class("dw-transfer-thead");
    let th_name = Label::new(Some("文件名"));
    th_name.set_xalign(0.0);
    th_name.style_context().add_class("dw-transfer-th");
    let th_size = Label::new(Some("大小"));
    th_size.set_xalign(0.0);
    th_size.set_size_request(96, -1);
    th_size.style_context().add_class("dw-transfer-th");
    let th_status = Label::new(Some("状态"));
    th_status.set_xalign(0.0);
    th_status.set_size_request(230, -1);
    th_status.style_context().add_class("dw-transfer-th");
    let th_ops = Label::new(Some("操作"));
    th_ops.set_xalign(0.0);
    th_ops.set_size_request(84, -1);
    th_ops.style_context().add_class("dw-transfer-th");
    thead.pack_start(&th_name, true, true, 0);
    thead.pack_start(&th_size, false, false, 0);
    thead.pack_start(&th_status, false, false, 0);
    thead.pack_start(&th_ops, false, false, 0);
    transfer_container.pack_start(&thead, false, false, 0);

    let transfer_list_box = gtk::Box::new(Orientation::Vertical, 0);
    transfer_container.pack_start(&transfer_list_box, false, false, 0);
    let transfer_empty = Label::new(None);
    transfer_empty.style_context().add_class("dw-empty-desc");
    transfer_empty.set_margin_top(48);
    transfer_empty.set_no_show_all(true);
    transfer_container.pack_start(&transfer_empty, false, false, 0);
    let transfer_scroll = ScrolledWindow::new(gtk::Adjustment::NONE, gtk::Adjustment::NONE);
    transfer_scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    transfer_scroll.set_shadow_type(gtk::ShadowType::None);
    transfer_scroll.add(&transfer_container);

    transfer_page.pack_start(&transfer_header, false, false, 0);
    transfer_page.pack_start(&transfer_scroll, true, true, 0);
    content_stack.add_named(&transfer_page, "transfers");

    let transfer_tab_btns = vec![
        (TransferTab::Uploading, tab_up_btn, tab_up_badge),
        (TransferTab::Downloading, tab_dl_btn, tab_dl_badge),
        (TransferTab::Finished, tab_done_btn, tab_done_badge),
    ];

    let nav_progress = gtk::ProgressBar::new();
    nav_progress.style_context().add_class("dw-nav-progress");
    nav_progress.set_pulse_step(0.16);
    nav_progress.set_valign(gtk::Align::Start);
    nav_progress.set_hexpand(true);
    nav_progress.set_no_show_all(true);

    let content_overlay = gtk::Overlay::new();
    content_overlay.add(&content_stack);
    content_overlay.add_overlay(&nav_progress);
    content_overlay.set_overlay_pass_through(&nav_progress, true);

    let status = Label::new(None);
    status.style_context().add_class("dw-status");
    status.set_xalign(0.0);
    status.set_ellipsize(gtk::pango::EllipsizeMode::End);

    let notice_box = gtk::Box::new(Orientation::Horizontal, 10);
    notice_box.style_context().add_class("dw-notice");
    notice_box.style_context().add_class("dw-notice-info");
    let notice_icon =
        gtk::Image::from_icon_name(Some("dialog-information-symbolic"), gtk::IconSize::Button);
    let notice_label = Label::new(None);
    notice_label.style_context().add_class("dw-notice-text");
    notice_label.set_xalign(0.0);
    notice_label.set_line_wrap(true);
    let notice_close = Button::from_icon_name(Some("window-close-symbolic"), gtk::IconSize::Menu);
    notice_close.set_relief(gtk::ReliefStyle::None);
    notice_close.style_context().add_class("dw-notice-close");
    notice_close.set_tooltip_text(Some("关闭提示"));
    notice_box.pack_start(&notice_icon, false, false, 0);
    notice_box.pack_start(&notice_label, true, true, 0);
    notice_box.pack_end(&notice_close, false, false, 0);

    let notice_revealer = gtk::Revealer::new();
    notice_revealer.set_transition_type(gtk::RevealerTransitionType::SlideDown);
    notice_revealer.set_transition_duration(160);
    notice_revealer.set_reveal_child(false);
    notice_revealer.add(&notice_box);
    notice_close.connect_clicked(glib::clone!(@weak notice_revealer => move |_| {
        notice_revealer.set_reveal_child(false);
    }));

    let trash_banner = gtk::Box::new(Orientation::Horizontal, 10);
    trash_banner.style_context().add_class("dw-trash-banner");
    trash_banner.set_no_show_all(true);
    let trash_banner_icon =
        gtk::Image::from_icon_name(Some("user-trash-symbolic"), gtk::IconSize::Menu);
    let trash_banner_lbl = Label::new(Some("回收站中的项目将在 30 天后永久删除"));
    trash_banner_lbl.style_context().add_class("dw-trash-banner-text");
    trash_banner_lbl.set_xalign(0.0);
    let empty_trash_btn = icon_button(
        "edit-delete-symbolic",
        Some("清空回收站"),
        "永久删除回收站中的所有项目",
    );
    trash_banner_icon.show();
    trash_banner_lbl.show();
    empty_trash_btn.show_all();
    trash_banner.pack_start(&trash_banner_icon, false, false, 0);
    trash_banner.pack_start(&trash_banner_lbl, true, true, 0);
    trash_banner.pack_end(&empty_trash_btn, false, false, 0);

    layout.pack_start(&toolbar, false, false, 0);
    layout.pack_start(&search_bar, false, false, 0);
    layout.pack_start(
        &gtk::Separator::new(Orientation::Horizontal),
        false,
        false,
        0,
    );
    layout.pack_start(&notice_revealer, false, false, 0);
    layout.pack_start(&trash_banner, false, false, 0);
    layout.pack_start(&content_overlay, true, true, 0);

    let footer = gtk::Box::new(Orientation::Horizontal, 8);
    footer.style_context().add_class("dw-footer");
    let spinner = gtk::Spinner::new();
    footer.pack_start(&spinner, false, false, 0);
    footer.pack_start(&status, true, true, 0);

    let download_bar = gtk::ProgressBar::new();
    download_bar.style_context().add_class("dw-progress");
    download_bar.set_text(Some("等待传输"));
    download_bar.set_show_text(true);
    download_bar.set_size_request(164, -1);
    download_bar.set_no_show_all(true);
    footer.pack_end(&download_bar, false, false, 0);
    let cancel_button = icon_button("process-stop-symbolic", Some("取消"), "取消当前传输 (Esc)");
    cancel_button.set_no_show_all(true);
    footer.pack_end(&cancel_button, false, false, 0);

    layout.pack_start(
        &gtk::Separator::new(Orientation::Horizontal),
        false,
        false,
        0,
    );
    layout.pack_start(&footer, false, false, 0);

    // Left sidebar matching Google Drive Web navigation & storage section.
    let sidebar = gtk::Box::new(Orientation::Vertical, 0);
    sidebar.style_context().add_class("dw-sidebar");
    sidebar.set_size_request(160, -1);

    let new_btn = icon_button("list-add-symbolic", Some("新建"), "新建文件夹或上传文件");
    new_btn.style_context().add_class("dw-new-btn");
    new_btn.set_halign(gtk::Align::Start);
    sidebar.pack_start(&new_btn, false, false, 0);

    let make_nav = |icon_name: &str, text: &str| -> Button {
        let btn = Button::new();
        btn.set_relief(gtk::ReliefStyle::None);
        btn.style_context().add_class("dw-nav-btn");
        let row = gtk::Box::new(Orientation::Horizontal, 12);
        let ic = gtk::Image::from_icon_name(Some(icon_name), gtk::IconSize::Menu);
        let lbl = Label::new(Some(text));
        lbl.set_xalign(0.0);
        row.pack_start(&ic, false, false, 0);
        row.pack_start(&lbl, true, true, 0);
        btn.add(&row);
        btn
    };

    let mydrive_row = gtk::Box::new(Orientation::Horizontal, 2);
    let nav_mydrive = make_nav("drive-harddisk-symbolic", "My Drive");
    nav_mydrive.style_context().add_class("dw-nav-active");
    let mydrive_arrow_btn = Button::new();
    mydrive_arrow_btn.set_relief(gtk::ReliefStyle::None);
    mydrive_arrow_btn.style_context().add_class("dw-nav-arrow");
    let mydrive_arrow = gtk::Image::from_icon_name(Some("pan-end-symbolic"), gtk::IconSize::Menu);
    mydrive_arrow_btn.add(&mydrive_arrow);
    mydrive_arrow_btn.set_tooltip_text(Some("展开 / 收起 My Drive 子文件夹"));
    mydrive_row.pack_start(&nav_mydrive, true, true, 0);
    mydrive_row.pack_end(&mydrive_arrow_btn, false, false, 0);

    let mydrive_subfolders = gtk::Box::new(Orientation::Vertical, 1);
    let mydrive_revealer = gtk::Revealer::new();
    mydrive_revealer.set_transition_type(gtk::RevealerTransitionType::SlideDown);
    mydrive_revealer.set_transition_duration(140);
    mydrive_revealer.set_reveal_child(false);
    mydrive_revealer.add(&mydrive_subfolders);

    let nav_shared = make_nav("system-users-symbolic", "与我共享");
    let nav_recent = make_nav("document-open-recent-symbolic", "最近使用");
    let nav_starred = make_nav("starred-symbolic", "已加星标");
    let nav_trash = make_nav("user-trash-symbolic", "回收站");

    let nav_transfers = Button::new();
    nav_transfers.set_relief(gtk::ReliefStyle::None);
    nav_transfers.style_context().add_class("dw-nav-btn");
    let tr_row = gtk::Box::new(Orientation::Horizontal, 12);
    let tr_ic = gtk::Image::from_icon_name(Some("emblem-synchronizing-symbolic"), gtk::IconSize::Menu);
    let tr_lbl = Label::new(Some("传输列表"));
    tr_lbl.set_xalign(0.0);
    let transfer_badge = Label::new(None);
    transfer_badge.style_context().add_class("dw-nav-badge");
    transfer_badge.set_no_show_all(true);
    tr_row.pack_start(&tr_ic, false, false, 0);
    tr_row.pack_start(&tr_lbl, true, true, 0);
    tr_row.pack_end(&transfer_badge, false, false, 0);
    nav_transfers.add(&tr_row);

    let nav_list = gtk::Box::new(Orientation::Vertical, 3);
    nav_list.pack_start(&mydrive_row, false, false, 0);
    nav_list.pack_start(&mydrive_revealer, false, false, 0);
    let gap1 = gtk::Box::new(Orientation::Vertical, 0);
    gap1.set_size_request(-1, 8);
    nav_list.pack_start(&gap1, false, false, 0);
    nav_list.pack_start(&nav_shared, false, false, 0);
    nav_list.pack_start(&nav_recent, false, false, 0);
    nav_list.pack_start(&nav_starred, false, false, 0);
    let gap2 = gtk::Box::new(Orientation::Vertical, 0);
    gap2.set_size_request(-1, 8);
    nav_list.pack_start(&gap2, false, false, 0);
    nav_list.pack_start(&nav_trash, false, false, 0);
    let gap3 = gtk::Box::new(Orientation::Vertical, 0);
    gap3.set_size_request(-1, 8);
    nav_list.pack_start(&gap3, false, false, 0);
    nav_list.pack_start(&nav_transfers, false, false, 0);
    let nav_sync = make_nav("folder-sync-symbolic", "同步盘");
    nav_list.pack_start(&nav_sync, false, false, 0);

    let sidebar_scroll = ScrolledWindow::new(gtk::Adjustment::NONE, gtk::Adjustment::NONE);
    sidebar_scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    sidebar_scroll.set_shadow_type(gtk::ShadowType::None);
    sidebar_scroll.style_context().add_class("dw-sidebar-scroll");
    sidebar_scroll.add(&nav_list);
    sidebar.pack_start(&sidebar_scroll, true, true, 0);

    let storage_box = gtk::Box::new(Orientation::Vertical, 4);
    storage_box.style_context().add_class("dw-storage-box");
    storage_box.set_no_show_all(true);
    let storage_sep = gtk::Separator::new(Orientation::Horizontal);
    storage_sep.set_margin_bottom(6);
    storage_sep.show();
    let storage_bar = gtk::ProgressBar::new();
    storage_bar.style_context().add_class("dw-storage-bar");
    let storage_label = Label::new(None);
    storage_label.style_context().add_class("dw-storage-label");
    storage_label.set_xalign(0.0);
    storage_box.pack_start(&storage_sep, false, false, 0);
    storage_box.pack_start(&storage_bar, false, false, 0);
    storage_box.pack_start(&storage_label, false, false, 0);
    sidebar.pack_end(&storage_box, false, false, 0);

    let nav_buttons = vec![
        ("mydrive", nav_mydrive.clone()),
        ("view:shared", nav_shared.clone()),
        ("view:recent", nav_recent.clone()),
        ("view:starred", nav_starred.clone()),
        ("view:trash", nav_trash.clone()),
        ("view:transfers", nav_transfers.clone()),
    ];

    let root_paned = gtk::Paned::new(Orientation::Horizontal);
    root_paned.set_position(saved_state.sidebar_width);
    root_paned.pack1(&sidebar, false, false);
    root_paned.pack2(&layout, true, false);
    window.add(&root_paned);

    let ui = Rc::new(Ui {
        sync: sync_ui::Control::default(),
        window,
        header,
        sidebar,
        nav_buttons,
        mydrive_arrow,
        mydrive_revealer,
        mydrive_subfolders,
        mydrive_root: RefCell::new(None),
        toolbar,
        breadcrumb_scroll,
        breadcrumb_box,
        notice_revealer,
        notice_box,
        notice_icon,
        notice_label,
        notice_seq: Cell::new(0),
        search_bar: search_bar.clone(),
        search_entry: search_entry.clone(),
        search_seq: Cell::new(0),
        login: login.clone(),
        login_label,
        back_btn: back_btn.clone(),
        forward_btn: forward_btn.clone(),
        up: up.clone(),
        ctx_download_btn: ctx_download_btn.clone(),
        ctx_restore_btn: ctx_restore_btn.clone(),
        ctx_trash_btn: ctx_trash_btn.clone(),
        trash_banner,
        empty_trash_btn: empty_trash_btn.clone(),
        modified_col,
        spinner,
        spinner_count: Cell::new(0),
        nav_progress,
        nav_progress_count: Cell::new(0),
        storage_box: storage_box.clone(),
        storage_bar,
        storage_label,
        download_bar,
        cancel_button: cancel_button.clone(),
        transfer_cancel: RefCell::new(None),
        transfer_badge,
        transfer_tab: Cell::new(TransferTab::Downloading),
        transfer_tab_btns: transfer_tab_btns.clone(),
        transfer_list_box,
        transfer_section,
        transfer_count,
        transfer_empty,
        transfer_clear_btn: transfer_clear_btn.clone(),
        transfers: RefCell::new(Vec::new()),
        transfer_seq: Cell::new(0),
        nav_cancel: RefCell::new(None),
        nav_seq: Cell::new(0),
        nav_history: RefCell::new(NavHistory::default()),
        preview_cancel: RefCell::new(None),
        preview_in_flight: RefCell::new(None),
        last_download_dir: RefCell::new(None),
        cloud_clipboard: RefCell::new(None),
        content_stack,
        empty_icon,
        empty_title,
        empty_desc,
        tree_scroll: scroll.clone(),
        tree,
        model,
        status,
        folder: RefCell::new(Vec::new()),
        current_entries: RefCell::new(Vec::new()),
        model_generation: Cell::new(0),
        model_cursor: Cell::new(0),
        model_query: RefCell::new(String::new()),
        dir_cache: RefCell::new(dir_cache::DirCache::new(load_disk_dir_cache())),
        cached_accounts: RefCell::new(None),
        item_count: Cell::new(0),
        busy: Cell::new(false),
        active_ops: Cell::new(0),
        logging_in: Cell::new(false),
    });

    new_btn.connect_clicked(glib::clone!(@weak ui => move |btn| {
        let menu = gtk::Menu::new();
        menu.style_context().add_class("dw-menu");
        let mkdir = action_menu_item("folder-new-symbolic", "新建文件夹", Some("Ctrl+Shift+N"));
        mkdir.connect_activate(glib::clone!(@weak ui => move |_| ui.create_folder_dialog()));
        menu.append(&mkdir);
        menu.append(&gtk::SeparatorMenuItem::new());
        let up_file = action_menu_item("document-send-symbolic", "上传文件", Some("Ctrl+U"));
        up_file.connect_activate(glib::clone!(@weak ui => move |_| ui.upload()));
        menu.append(&up_file);
        let up_dir = action_menu_item("folder-new-symbolic", "上传文件夹", None);
        up_dir.connect_activate(glib::clone!(@weak ui => move |_| {
            ui.choose_file_async(
                "选择上传目录",
                FileChooserAction::SelectFolder,
                None,
                None,
                |ui, path| {
                    ui.upload_paths(vec![path]);
                },
            );
        }));
        menu.append(&up_dir);
        menu.show_all();
        menu.popup_at_widget(
            btn,
            gtk::gdk::Gravity::SouthWest,
            gtk::gdk::Gravity::NorthWest,
            None,
        );
    }));
    back_btn.connect_clicked(glib::clone!(@weak ui => move |_| ui.go_back()));
    forward_btn.connect_clicked(glib::clone!(@weak ui => move |_| ui.go_forward()));
    ctx_download_btn.connect_clicked(glib::clone!(@weak ui => move |_| ui.download()));
    ctx_restore_btn.connect_clicked(glib::clone!(@weak ui => move |_| ui.restore_selected()));
    ctx_trash_btn.connect_clicked(glib::clone!(@weak ui => move |_| ui.trash_selected()));
    empty_trash_btn.connect_clicked(glib::clone!(@weak ui => move |_| ui.empty_trash_dialog()));

    mydrive_arrow_btn.connect_clicked(glib::clone!(@weak ui => move |_| {
        let expanded = !ui.mydrive_revealer.reveals_child();
        ui.mydrive_revealer.set_reveal_child(expanded);
        ui.mydrive_arrow.set_from_icon_name(
            Some(if expanded { "pan-down-symbolic" } else { "pan-end-symbolic" }),
            gtk::IconSize::Menu,
        );
    }));
    nav_mydrive.connect_clicked(glib::clone!(@weak ui => move |_| ui.navigate_mydrive()));
    nav_shared.connect_clicked(glib::clone!(@weak ui => move |_| {
        ui.navigate(vec![("view:shared".into(), "与我共享".into())]);
    }));
    nav_recent.connect_clicked(glib::clone!(@weak ui => move |_| {
        ui.navigate(vec![("view:recent".into(), "最近使用".into())]);
    }));
    nav_starred.connect_clicked(glib::clone!(@weak ui => move |_| {
        ui.navigate(vec![("view:starred".into(), "已加星标".into())]);
    }));
    nav_trash.connect_clicked(glib::clone!(@weak ui => move |_| {
        ui.navigate(vec![("view:trash".into(), "回收站".into())]);
    }));
    sync_ui::install(&ui, &nav_sync);
    nav_transfers.connect_clicked(glib::clone!(@weak ui => move |_| {
        ui.show_transfers_view(None);
    }));
    for (tab, btn, _) in &transfer_tab_btns {
        let tab = *tab;
        btn.connect_clicked(glib::clone!(@weak ui => move |_| {
            ui.show_transfers_view(Some(tab));
        }));
    }
    transfer_clear_btn.connect_clicked(glib::clone!(@weak ui => move |_| {
        if ui.transfer_tab.get() == TransferTab::Finished {
            for row in ui.transfer_list_box.children() {
                ui.transfer_list_box.remove(&row);
            }
        }
        clear_finished_transfers(&mut ui.transfers.borrow_mut());
        ui.sync_transfer_list();
        ui.update_transfer_badges();
    }));

    cancel_button.connect_clicked(glib::clone!(@weak ui => move |button| {
        let active = ui.transfer_cancel.borrow().clone();
        if let Some(cancel) = active {
            cancel.cancel();
            button.set_sensitive(false);
            ui.status.set_text("正在取消传输…");
        }
    }));

    login.connect_clicked(glib::clone!(@weak ui => move |_| {
        if drive::uses_system_account() && ui.is_system_connected() {
            match std::process::Command::new("gnome-control-center")
                .arg("online-accounts")
                .spawn()
            {
                Ok(mut child) => {
                    std::thread::spawn(move || {
                        let _ = child.wait();
                    });
                }
                Err(error) => ui.status.set_text(&format!("无法打开在线账号设置：{error}")),
            }
            return;
        }
        ui.logging_in.set(true);
        ui.login_label.set_text("等待授权…");
        ui.job("请在 Google 登录窗口完成授权…", move |events| {
            drive::login()?;
            if drive::uses_system_account() {
                let _ = events.send(Event::Accounts(
                    system_drive::accounts().map_err(|e| e.to_string()),
                ));
            }
            Ok(Event::Directory(vec![], drive::list("root")?))
        });
    }));

    ui.tree
        .selection()
        .connect_changed(glib::clone!(@weak ui => move |_| ui.update_actions()));

    let targets = [gtk::TargetEntry::new(
        "text/uri-list",
        gtk::TargetFlags::OTHER_APP,
        0,
    )];
    let connect_drop_upload = |widget: &gtk::Widget, highlight: &gtk::Widget| {
        widget.drag_dest_set(gtk::DestDefaults::ALL, &targets, gtk::gdk::DragAction::COPY);
        widget.connect_drag_motion(glib::clone!(@weak highlight => @default-return false, move |_, _, _, _, _| {
            highlight.style_context().add_class("dw-drop-active");
            true
        }));
        widget.connect_drag_leave(glib::clone!(@weak highlight => move |_, _, _| {
            highlight.style_context().remove_class("dw-drop-active");
        }));
        widget.connect_drag_data_received(glib::clone!(@weak ui, @weak highlight => move |_, _, _, _, data, _, _| {
            highlight.style_context().remove_class("dw-drop-active");
            if !ui.toolbar.is_sensitive() {
                return;
            }
            let paths: Option<Vec<_>> = data
                .uris()
                .iter()
                .map(|uri| {
                    let file = gio::File::for_uri(uri);
                    if file.is_native() {
                        file.path()
                    } else {
                        None
                    }
                })
                .collect();
            match paths {
                Some(paths) => ui.upload_paths(paths),
                None => ui.notify(NoticeKind::Warning, "请从本地文件管理器拖入文件或目录。"),
            }
        }));
    };
    connect_drop_upload(ui.tree.upcast_ref(), scroll.upcast_ref());
    connect_drop_upload(empty_container.upcast_ref(), empty_container.upcast_ref());

    let dragged = Rc::new(Cell::new(false));
    let lock_selection = Rc::new(Cell::new(false));
    let deferred_select: Rc<RefCell<Option<gtk::TreePath>>> = Rc::new(RefCell::new(None));
    ui.tree
        .selection()
        .set_select_function(Some(Box::new(
            glib::clone!(@strong lock_selection => move |_, _, _, _| {
                !lock_selection.get()
            }),
        )));

    let x11 = gtk::gdk::Display::default()
        .is_some_and(|display| display.type_().name() == "GdkX11Display");
    if x11 || drive::uses_system_account() {
        let direct = [gtk::TargetEntry::new(
            "XdndDirectSave0",
            gtk::TargetFlags::OTHER_APP,
            1,
        )];
        ui.tree.drag_source_set(
            gtk::gdk::ModifierType::BUTTON1_MASK,
            if x11 { &direct } else { &targets },
            gtk::gdk::DragAction::COPY,
        );
        ui.tree
            .connect_drag_begin(glib::clone!(@strong dragged, @strong lock_selection, @strong deferred_select, @weak ui => move |_, context| {
                dragged.set(true);
                lock_selection.set(false);
                deferred_select.borrow_mut().take();
                if x11 {
                    let selection = ui.download_selection();
                    if let Some(first) = selection
                        .iter()
                        .find(|item| !is_non_downloadable(&item.mime))
                        .or_else(|| selection.first())
                    {
                        let name = download_name(&first.name, &first.mime);
                        gtk::gdk::property_change(
                            &context.source_window(),
                            &gtk::gdk::Atom::intern("XdndDirectSave0"),
                            &gtk::gdk::Atom::intern("text/plain"),
                            8,
                            gtk::gdk::PropMode::Replace,
                            gtk::gdk::ChangeData::UChars(name.as_bytes()),
                        );
                    }
                }
            }));
        ui.tree
            .connect_drag_data_get(glib::clone!(@weak ui => move |_, ctx, data, info, _| {
                if info == 1 {
                    let prop = gtk::gdk::Atom::intern("XdndDirectSave0");
                    let text = gtk::gdk::Atom::intern("text/plain");
                    let path = gtk::gdk::property_get(&ctx.source_window(), &prop, &text, 0, 8192, 0)
                        .and_then(|(_, _, bytes)| String::from_utf8(bytes).ok())
                        .and_then(|uri| reqwest::Url::parse(uri.trim_end_matches('\0')).ok())
                        .and_then(|url| url.to_file_path().ok());
                    let items = ui.download_selection();
                    let all_online_only =
                        !items.is_empty() && items.iter().all(|i| is_non_downloadable(&i.mime));
                    let accepted = if all_online_only {
                        ui.notify(
                            NoticeKind::Warning,
                            "选中的仅在线项目（如 Google 地图/表单）无法下载到本地，点击可在浏览器中打开。",
                        );
                        false
                    } else {
                        path.is_some_and(|path| {
                            if items.len() == 1 {
                                ui.start_download(items, path, false)
                            } else {
                                path.parent()
                                    .is_some_and(|dir| ui.start_download(items, dir.into(), true))
                            }
                        })
                    };
                    if !accepted && !all_online_only && !ui.busy.get() {
                        ui.notify(
                            NoticeKind::Warning,
                            "无法下载到此位置，请右键或点击「⋮」选择「下载」。",
                        );
                    }
                    data.set(&text, 8, if accepted { b"S" } else { b"E" });
                } else {
                    let items = ui.selected_items();
                    let uris: Vec<_> = items
                        .iter()
                        .map(|item| item.0.as_str())
                        .filter(|id| id.starts_with("google-drive://"))
                        .collect();
                    data.set_uris(&uris);
                    ui.status.set_text("拖出传输由系统文件管理器显示进度。");
                }
            }));
        if x11 {
            ui.tree.connect_drag_end(glib::clone!(@strong lock_selection => move |_, ctx| {
                lock_selection.set(false);
                gtk::gdk::property_delete(
                    &ctx.source_window(),
                    &gtk::gdk::Atom::intern("XdndDirectSave0"),
                )
            }));
        } else {
            ui.tree.connect_drag_end(glib::clone!(@strong lock_selection => move |_, _| {
                lock_selection.set(false);
            }));
        }
    }

    // Mouse interaction: preserve multi-selection when dragging a selected row,
    // clicking ⋮ opens row menu, clear on blank area, right-click context menu,
    // and back navigation on mouse button 8.
    ui.tree
        .connect_button_press_event(glib::clone!(@weak ui, @strong more_column, @strong dragged, @strong lock_selection, @strong deferred_select => @default-return glib::Propagation::Proceed, move |tree, event| {
            let button = event.button();
            if button == 8 {
                ui.go_back();
                return glib::Propagation::Stop;
            }
            if button == 9 {
                ui.go_forward();
                return glib::Propagation::Stop;
            }
            let (x, y) = event.position();
            let hit = tree.path_at_pos(x as i32, y as i32);
            let hit_path = hit.as_ref().and_then(|(p, _, _, _)| p.clone());
            let hit_more = hit
                .as_ref()
                .and_then(|(_, col, _, _)| col.as_ref())
                .is_some_and(|col| col == &more_column);

            if button == 1 && hit_more {
                lock_selection.set(false);
                deferred_select.borrow_mut().take();
                if let Some(path) = hit_path {
                    let selection = tree.selection();
                    if !selection.path_is_selected(&path) {
                        selection.unselect_all();
                        selection.select_path(&path);
                    }
                    ui.show_context_menu(event, Some((path, more_column.clone())));
                    return glib::Propagation::Stop;
                }
            }
            if button == 3 {
                lock_selection.set(false);
                deferred_select.borrow_mut().take();
                let selection = tree.selection();
                match hit_path {
                    Some(path) => {
                        if !selection.path_is_selected(&path) {
                            selection.unselect_all();
                            selection.select_path(&path);
                        }
                    }
                    None => selection.unselect_all(),
                }
                ui.show_context_menu(event, None);
                return glib::Propagation::Stop;
            }
            if button == 1 {
                dragged.set(false);
                let mods = event.state();
                let plain_click = event.event_type() == gtk::gdk::EventType::ButtonPress
                    && !mods.intersects(
                        gtk::gdk::ModifierType::CONTROL_MASK
                            | gtk::gdk::ModifierType::SHIFT_MASK
                            | gtk::gdk::ModifierType::MOD1_MASK,
                    );
                if let Some(path) = hit_path {
                    let selection = tree.selection();
                    if plain_click
                        && selection.count_selected_rows() > 1
                        && selection.path_is_selected(&path)
                    {
                        lock_selection.set(true);
                        deferred_select.replace(Some(path));
                    } else {
                        lock_selection.set(false);
                        deferred_select.borrow_mut().take();
                    }
                } else {
                    lock_selection.set(false);
                    deferred_select.borrow_mut().take();
                    tree.selection().unselect_all();
                }
            }
            glib::Propagation::Proceed
        }));

    ui.tree.connect_button_release_event(
        glib::clone!(@strong dragged, @strong lock_selection, @strong deferred_select => @default-return glib::Propagation::Proceed, move |tree, event| {
            if event.button() == 1 {
                lock_selection.set(false);
                if let Some(path) = deferred_select.borrow_mut().take() {
                    if !dragged.get() {
                        let selection = tree.selection();
                        selection.unselect_all();
                        selection.select_path(&path);
                    }
                }
            }
            glib::Propagation::Proceed
        }),
    );

    search_toggle.connect_toggled(glib::clone!(@weak ui => move |btn| {
        let active = btn.is_active();
        ui.search_bar.set_search_mode(active);
        if active {
            ui.search_entry.grab_focus();
        } else {
            ui.search_entry.set_text("");
        }
    }));
    search_bar.connect_search_mode_enabled_notify(glib::clone!(@weak search_toggle, @weak ui => move |bar| {
        let enabled = bar.is_search_mode();
        if search_toggle.is_active() != enabled {
            search_toggle.set_active(enabled);
        }
        if !enabled && !ui.search_entry.text().is_empty() {
            ui.search_entry.set_text("");
        }
    }));
    search_entry.connect_search_changed(glib::clone!(@weak ui => move |entry| {
        let query = entry.text().to_string();
        let seq = ui.search_seq.get().wrapping_add(1);
        ui.search_seq.set(seq);
        let ui_weak = Rc::downgrade(&ui);
        glib::timeout_add_local_once(Duration::from_millis(90), move || {
            if let Some(ui) = ui_weak.upgrade() {
                if ui.search_seq.get() == seq {
                    ui.populate_model(query, false, Default::default(), None);
                    ui.update_actions();
                }
            }
        });
    }));

    // Keyboard shortcuts for snappy desktop navigation.
    ui.window
        .connect_key_press_event(glib::clone!(@weak ui => @default-return glib::Propagation::Proceed, move |_, event| {
            use gtk::gdk::keys::constants as key;
            let state = event.state();
            let ctrl = state.contains(gtk::gdk::ModifierType::CONTROL_MASK);
            let shift = state.contains(gtk::gdk::ModifierType::SHIFT_MASK);
            let alt = state.contains(gtk::gdk::ModifierType::MOD1_MASK);
            let keyval = event.keyval();

            if keyval == key::Escape {
                if ui.search_bar.is_search_mode() {
                    ui.search_bar.set_search_mode(false);
                    ui.tree.grab_focus();
                } else if let Some(cancel) = ui.preview_cancel.borrow_mut().take() {
                    cancel.cancel();
                    ui.preview_in_flight.borrow_mut().take();
                    ui.status.set_text("已取消预览读取。");
                } else if let Some(cancel) = ui.transfer_cancel.borrow().clone() {
                    cancel.cancel();
                    ui.cancel_button.set_sensitive(false);
                    ui.status.set_text("正在取消传输…");
                } else {
                    ui.tree.selection().unselect_all();
                }
                return glib::Propagation::Stop;
            }
            if !ui.toolbar.is_sensitive() {
                return glib::Propagation::Proceed;
            }
            if ctrl && matches!(keyval, key::f | key::F) {
                ui.search_bar.set_search_mode(true);
                ui.search_entry.grab_focus();
                return glib::Propagation::Stop;
            }
            if ui.search_entry.has_focus() {
                return glib::Propagation::Proceed;
            }
            if keyval == key::F5 || (ctrl && matches!(keyval, key::r | key::R)) {
                ui.navigate_fresh(ui.folder.borrow().clone());
                return glib::Propagation::Stop;
            }
            if alt && keyval == key::Left {
                ui.go_back();
                return glib::Propagation::Stop;
            }
            if alt && keyval == key::Right {
                ui.go_forward();
                return glib::Propagation::Stop;
            }
            if keyval == key::BackSpace || (alt && keyval == key::Up) {
                ui.go_up();
                return glib::Propagation::Stop;
            }
            if keyval == key::space {
                ui.preview_selected();
                return glib::Propagation::Stop;
            }
            if keyval == key::F2 {
                ui.rename_selected();
                return glib::Propagation::Stop;
            }
            if ctrl && shift && matches!(keyval, key::n | key::N) {
                ui.create_folder_dialog();
                return glib::Propagation::Stop;
            }
            if keyval == key::Delete {
                ui.trash_selected();
                return glib::Propagation::Stop;
            }
            if ctrl && matches!(keyval, key::c | key::C) {
                ui.copy_selected_to_clipboard(false);
                return glib::Propagation::Stop;
            }
            if ctrl && matches!(keyval, key::x | key::X) {
                ui.copy_selected_to_clipboard(true);
                return glib::Propagation::Stop;
            }
            if ctrl && matches!(keyval, key::v | key::V) {
                ui.paste_from_clipboard();
                return glib::Propagation::Stop;
            }
            if ui.busy.get() {
                return glib::Propagation::Proceed;
            }
            if ctrl && matches!(keyval, key::u | key::U) {
                ui.upload();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        }));

    up.connect_clicked(glib::clone!(@weak ui => move |_| ui.go_up()));
    refresh.connect_clicked(glib::clone!(@weak ui => move |_| {
        ui.navigate_fresh(ui.folder.borrow().clone());
    }));
    ui.tree
        .connect_row_activated(glib::clone!(@weak ui => move |_, _, _| ui.open_selected()));
    let tracked_state = Rc::new(Cell::new(saved_state));
    ui.window.connect_configure_event(
        glib::clone!(@strong tracked_state => @default-return false, move |win, _| {
            let maximized = win.is_maximized();
            let mut state = tracked_state.get();
            state.maximized = maximized;
            if !maximized {
                let (w, h) = win.size();
                if w > 0 && h > 0 {
                    state.width = w;
                    state.height = h;
                }
            }
            tracked_state.set(state);
            false
        }),
    );
    ui.window.connect_delete_event(
        glib::clone!(@weak ui, @weak root_paned, @strong tracked_state => @default-return glib::Propagation::Proceed, move |win, _| {
            if ui.busy.get() || ui.active_ops.get() > 0 || ui.has_active_transfers() || ui.sync.busy() {
                ui.notify(NoticeKind::Warning, "当前传输或文件操作完成后即可关闭窗口。");
                glib::Propagation::Stop
            } else {
                let mut state = tracked_state.get();
                state.maximized = win.is_maximized();
                state.sidebar_width = root_paned.position();
                if !state.maximized {
                    let (w, h) = win.size();
                    if w > 0 && h > 0 {
                        state.width = w;
                        state.height = h;
                    }
                }
                save_window_state(state);
                save_disk_dir_cache(&ui.dir_cache.borrow().values);
                glib::Propagation::Proceed
            }
        }),
    );
    // Keep the controller alive for the window's lifetime and release it on destroy.
    let controller = Rc::new(RefCell::new(Some(Rc::clone(&ui))));
    ui.window.connect_destroy(move |_| {
        controller.borrow_mut().take();
    });
    ui.rebuild_breadcrumbs(&Vec::new());
    ui.window.show_all();
    ui.refresh_account_async();
}

fn main() -> io::Result<glib::ExitCode> {
    if std::env::args_os().any(|arg| arg == "--help" || arg == "-h") {
        println!(
            "{APP_NAME}\n用法：drive-workspace\n使用 Google 账号登录，通过 Drive API 浏览和传输文件。"
        );
        return Ok(glib::ExitCode::SUCCESS);
    }
    let app = Application::new(
        Some("io.github.driveworkspace.Client"),
        gio::ApplicationFlags::FLAGS_NONE,
    );
    app.connect_activate(build);
    Ok(app.run())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_download_does_not_create_destination() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("example");
        let cancel = gio::Cancellable::new();
        cancel.cancel();
        let entry = Entry {
            id: "fixture".into(),
            name: "example".into(),
            is_dir: false,
            size: 10,
            modified: 0,
            mime: "text/plain".into(),
            checksum: None,
        };
        let (tx, _rx) = mpsc::channel();
        assert!(download_jobs(vec![(entry, path.clone())], &tx, &cancel).is_err());
        assert!(!path.exists());
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
    }
    #[test]
    fn fast_transfer_completion_remains_visible() {
        assert!(keep_completed_bar(true, true));
        assert!(!keep_completed_bar(true, false));
        assert!(!keep_completed_bar(false, true));
    }
    #[test]
    fn download_fraction_handles_batch_offsets_and_empty_files() {
        assert_eq!(download_fraction(30 + 20, 100), 0.5);
        assert_eq!(download_fraction(0, 0), 0.);
        assert_eq!(download_fraction(105, 100), 1.);
    }
    #[test]
    fn eta_accounts_for_small_files_and_partial_large_files() {
        assert!(eta_label(100, 0, 10, 0, Duration::ZERO).contains("估算"));
        assert_eq!(
            eta_label(100, 95, 10, 2, Duration::from_secs(10)),
            "预计剩余 40 秒"
        );
        assert_eq!(
            eta_label(100, 10, 1, 0, Duration::from_secs(10)),
            "预计剩余约 2 分钟"
        );
    }
    #[test]
    fn trash_protects_virtual_roots_and_allows_user_directories() {
        assert!(!can_trash("google-drive://me@example.org/", true));
        assert!(!can_trash("google-drive://me@example.org/mydrive", true));
        assert!(can_trash("google-drive://me@example.org/mydrive/dir", true));
        assert!(!can_trash("root", true));
        assert!(can_trash("folderid", true));
    }
    #[test]
    fn account_header_identifies_selected_account() {
        let roots = vec![
            "google-drive://first%40example.com/".into(),
            "google-drive://second@example.com/".into(),
        ];
        assert_eq!(account_name(&roots[..1], None), "first@example.com");
        assert_eq!(account_name(&roots, None), "2 个 Google 账号");
        assert_eq!(account_name(&roots, Some(&roots[1])), "second@example.com");
    }
    #[test]
    fn preview_paths_isolate_same_names_and_versions() {
        let dir = tempfile::tempdir().unwrap();
        let path = |id, checksum| {
            preview_path(dir.path(), id, checksum, "a.md", "text/plain").unwrap()
        };
        let first = path("A", Some("v1"));
        assert_ne!(first, path("B", Some("v1")));
        assert_ne!(first, path("A", Some("v2")));
        assert_ne!(path("A", None), path("B", None));
        assert_eq!(first.file_name().unwrap(), "a.md");
        assert!(first.parent().unwrap().is_dir());
    }

    #[test]
    fn preview_recognizes_images_with_generic_metadata() {
        assert!(is_preview_image(
            "Pasted image.PNG",
            "application/octet-stream"
        ));
        assert!(is_preview_image("photo", "image/jpeg"));
        assert!(!is_preview_image("paper.pdf", "application/pdf"));
    }
    #[test]
    fn append_requires_completed_unchanged_prefix_and_same_filter() {
        let mut entries = vec![Entry {
            id: "a".into(),
            name: "file".into(),
            mime: "text/plain".into(),
            size: 10,
            modified: 0,
            checksum: None,
            is_dir: false,
        }];
        let old = entries.clone();
        let mut next = entries[0].clone();
        next.id = "b".into();
        entries.push(next);
        assert!(can_append_rows(&old, &entries, 1, "file", "file"));
        assert!(!can_append_rows(&old, &entries, 0, "", ""));
        assert!(!can_append_rows(&old, &entries, 1, "file", ""));
        entries[0].size += 1;
        assert!(!can_append_rows(&old, &entries, 1, "", ""));
        assert!(!can_append_rows(&old, &[], 1, "", ""));
    }

    #[test]
    fn directory_batches_are_bounded_and_cover_all_rows() {
        let mut start = 0;
        let mut rows = Vec::new();
        while start < 10_003 {
            let batch = row_batch(start, 10_003);
            assert!(
                !batch.is_empty() && batch.len() <= 128,
                "batch size {}",
                batch.len()
            );
            start = batch.end;
            rows.extend(batch);
        }
        assert_eq!(rows, (0..10_003).collect::<Vec<_>>());
        assert!(row_batch(0, 0).is_empty());
    }

    #[test]
    fn navigation_uses_ids_even_for_duplicate_titles() {
        assert_eq!(parent_id(&vec![]), "root");
        assert_eq!(parent_id(&vec![("abc".into(), "论文".into())]), "abc");
        assert!(valid_name("中文.pdf"));
    }

    #[test]
    fn file_icons_and_kinds_cover_mime_and_extensions() {
        let make = |id: &str, name: &str, mime: &str, is_dir: bool| Entry {
            checksum: None,
            id: id.into(),
            mime: mime.into(),
            name: name.into(),
            size: 128,
            modified: 0,
            is_dir,
        };
        let account = make("google-drive://me@example.com/", "me@example.com", "", true);
        assert_eq!(file_icon(&account), "folder-remote");
        assert_eq!(file_kind_label(&account), "Google 账号");

        let img = make("1", "photo.WEBP", "application/octet-stream", false);
        assert_eq!(file_icon(&img), "image-x-generic");
        assert_eq!(file_kind_label(&img), "图片");

        let archive = make("2", "backup.tar.gz", "application/octet-stream", false);
        assert_eq!(file_icon(&archive), "package-x-generic");
        assert_eq!(file_kind_label(&archive), "压缩包");

        let code = make("3", "main.rs", "application/octet-stream", false);
        assert_eq!(file_icon(&code), "text-x-script");
        assert_eq!(file_kind_label(&code), "代码 / 配置");

        let sheet = make(
            "4",
            "Budget",
            "application/vnd.google-apps.spreadsheet",
            false,
        );
        assert_eq!(file_icon(&sheet), "x-office-spreadsheet");
        assert_eq!(file_kind_label(&sheet), "Google 表格");
        assert!(!is_non_downloadable(&sheet.mime));

        let gmap = make("5", "未命名的地图", "application/vnd.google-apps.map", false);
        assert_eq!(file_icon(&gmap), "gnome-maps");
        assert_eq!(file_kind_label(&gmap), "Google 地图");
        assert!(is_non_downloadable(&gmap.mime));
        assert!(custom_entry_svg(&gmap).is_some());
        assert_eq!(
            drive_web_url(
                "google-drive://me@example.com/rootid/fixtureMapId_12345",
                &gmap.mime
            ),
            Some("https://www.google.com/maps/d/edit?mid=fixtureMapId_12345".into())
        );

        let md = make("6", "git.md", "application/octet-stream", false);
        assert_eq!(file_kind_label(&md), "Markdown");
        assert!(is_preview_text(&md.name, &md.mime));
        assert!(is_previewable(&md.name, &md.mime));

        assert_eq!(
            WindowState {
                width: 100,
                height: 9999,
                maximized: true,
                sidebar_width: 80,
            }
            .sanitized(),
            WindowState {
                width: 560,
                height: 2400,
                maximized: true,
                sidebar_width: 160,
            }
        );
    }

    #[test]
    fn nav_history_supports_back_forward_truncation_and_replace() {
        let mut hist = NavHistory::default();
        assert!(!hist.can_back());
        assert!(!hist.can_forward());

        let root: Folder = vec![];
        let a: Folder = vec![("a".into(), "A".into())];
        let b: Folder = vec![("b".into(), "B".into())];
        let c: Folder = vec![("c".into(), "C".into())];

        hist.push(root.clone());
        hist.push(root.clone()); // consecutive duplicate ignored
        assert!(!hist.can_back());

        hist.replace_current(a.clone());
        hist.push(b.clone());
        assert!(hist.can_back());
        assert!(!hist.can_forward());

        assert_eq!(hist.back(), Some(a.clone()));
        assert!(!hist.can_back());
        assert!(hist.can_forward());

        assert_eq!(hist.forward(), Some(b.clone()));
        assert_eq!(hist.back(), Some(a.clone()));

        // Pushing a new branch discards forward history.
        hist.push(c.clone());
        assert!(!hist.can_forward());
        assert_eq!(hist.back(), Some(a));
    }

    #[test]
    fn dir_first_sort_keeps_folders_above_files_in_both_directions() {
        use std::cmp::Ordering;
        // Ascending: folder before file.
        assert_eq!(
            compare_dir_first(true, false, true, Ordering::Greater),
            Ordering::Less
        );
        assert_eq!(
            compare_dir_first(false, true, true, Ordering::Less),
            Ordering::Greater
        );
        // Descending: GTK reverses the result, so compare_dir_first returns Greater for dir<file.
        assert_eq!(
            compare_dir_first(true, false, false, Ordering::Less),
            Ordering::Greater
        );
        assert_eq!(
            compare_dir_first(false, true, false, Ordering::Greater),
            Ordering::Less
        );
        // Same kind preserves value comparison.
        assert_eq!(
            compare_dir_first(false, false, true, Ordering::Less),
            Ordering::Less
        );
        assert_eq!(
            compare_dir_first(true, true, false, Ordering::Greater),
            Ordering::Greater
        );
    }

    #[test]
    fn window_state_deserializes_legacy_json_and_clamps_sidebar_width() {
        let legacy: WindowState =
            serde_json::from_str(r#"{"width":1200,"height":800,"maximized":false}"#).unwrap();
        assert_eq!(legacy.sidebar_width, 214);
        assert_eq!(
            WindowState {
                width: 1200,
                height: 800,
                maximized: false,
                sidebar_width: 900,
            }
            .sanitized()
            .sidebar_width,
            420
        );
    }

    #[test]
    fn display_modified_with_now_reuses_reference_time() {
        assert_eq!(display_modified_with_now(0, None), "—");
        let now = glib::DateTime::from_unix_utc(1_735_689_600).unwrap(); // 2025-01-01 00:00 UTC
        let past_year = display_modified_with_now(1_672_531_200, Some(&now)); // 2023-01-01
        assert!(past_year.starts_with("2023-") || past_year.starts_with("2022-"));
    }

    #[test]
    fn parse_clipboard_file_uris_handles_gnome_and_uri_list_formats() {
        let gnome = "copy\nfile:///home/user/Downloads/demo.zip\nfile:///home/user/My%20Docs/%E8%B5%84%E6%96%99.pdf\n";
        let paths = parse_clipboard_file_uris(gnome);
        assert_eq!(
            paths,
            vec![
                PathBuf::from("/home/user/Downloads/demo.zip"),
                PathBuf::from("/home/user/My Docs/资料.pdf"),
            ]
        );

        let uri_list = "# comment\r\nhttps://drive.google.com/\r\nfile:///tmp/a.txt\r\n";
        assert_eq!(
            parse_clipboard_file_uris(uri_list),
            vec![PathBuf::from("/tmp/a.txt")]
        );
    }

    #[test]
    fn transfer_manager_counts_filters_and_clears_finished_only() {
        let make = |id: u64, kind: TransferKind, status: TransferStatus| TransferItem {
            id,
            kind,
            title: format!("item-{id}"),
            is_dir: false,
            size_text: "--".into(),
            detail: String::new(),
            finished_date: None,
            fraction: 0.0,
            pulsing: false,
            status,
            local_path: None,
            cancel: None,
            row: None,
            row_bar: None,
            row_detail: None,
        };
        let mut items = vec![
            make(1, TransferKind::Upload, TransferStatus::Running),
            make(2, TransferKind::Download, TransferStatus::Running),
            make(3, TransferKind::Download, TransferStatus::Completed),
            make(4, TransferKind::Upload, TransferStatus::Cancelled),
            make(5, TransferKind::Download, TransferStatus::Failed),
        ];
        assert_eq!(transfer_counts(&items), (1, 1, 3));
        assert!(transfer_matches_tab(&items[0], TransferTab::Uploading));
        assert!(!transfer_matches_tab(&items[0], TransferTab::Downloading));
        assert!(transfer_matches_tab(&items[1], TransferTab::Downloading));
        assert!(transfer_matches_tab(&items[2], TransferTab::Finished));
        assert!(transfer_matches_tab(&items[3], TransferTab::Finished));
        assert!(transfer_matches_tab(&items[4], TransferTab::Finished));

        let removed = clear_finished_transfers(&mut items);
        assert_eq!(removed, 3);
        assert_eq!(transfer_counts(&items), (1, 1, 0));
    }
}
