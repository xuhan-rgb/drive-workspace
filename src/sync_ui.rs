use crate::{drive::sync::Pair, parent_id, NoticeKind, Ui};
use gtk::{gio, glib, prelude::*, Button, FileChooserAction, MessageDialog, ResponseType};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};

#[derive(Default)]
pub struct Control {
    pair: RefCell<Option<Pair>>,
    running: RefCell<Option<gio::Cancellable>>,
    status: RefCell<String>,
    error: RefCell<Option<String>>,
    managing: Cell<bool>,
}

impl Control {
    pub fn busy(&self) -> bool {
        self.running.borrow().is_some()
    }
}

pub fn install(ui: &Rc<Ui>, button: &Button) {
    match Pair::load() {
        Ok(pair) => {
            ui.sync.pair.replace(pair);
        }
        Err(e) => {
            ui.sync
                .error
                .replace(Some(format!("同步配置读取失败，已停止自动同步：{e}")));
        }
    };
    button.set_tooltip_text(Some("将当前云端文件夹与本地目录配对，或管理已有同步"));
    button.connect_clicked(glib::clone!(@weak ui => move |_| ui.manage_sync()));
    glib::timeout_add_seconds_local_once(5, glib::clone!(@weak ui => move || ui.run_sync(false)));
    glib::timeout_add_local(
        Duration::from_secs(60),
        glib::clone!(@weak ui => @default-return glib::ControlFlow::Break, move || {
            ui.run_sync(false);
            glib::ControlFlow::Continue
        }),
    );
}

impl Ui {
    fn manage_sync(self: &Rc<Self>) {
        if let Some(e) = self.sync.error.borrow().as_ref() {
            self.notify(NoticeKind::Warning, e);
            return;
        }
        let active = self.sync.running.borrow().clone();
        if let Some(cancel) = active {
            let dialog = MessageDialog::new(
                Some(&self.window),
                gtk::DialogFlags::MODAL,
                gtk::MessageType::Info,
                gtk::ButtonsType::None,
                "正在检查同步目录或传输文件",
            );
            dialog.add_button("继续运行", ResponseType::Cancel);
            dialog.add_button("暂停同步", ResponseType::Apply);
            dialog.set_default_response(ResponseType::Cancel);
            let pause = dialog.run() == ResponseType::Apply;
            dialog.close();
            if pause && self.sync.busy() {
                cancel.cancel();
                self.notify(NoticeKind::Info, "正在暂停同步，等待当前请求结束…");
            }
            return;
        }
        let settings = self.sync.pair.borrow().as_ref().map(|p| {
            (
                format!(
                    "账号：{}\n云端：{}\n本地：{}\n\n{}",
                    p.account,
                    p.label,
                    p.local.display(),
                    self.sync.status.borrow()
                ),
                p.paused,
            )
        });
        let Some((description, paused)) = settings else {
            let folder = self.folder.borrow().clone();
            let key = parent_id(&folder).to_owned();
            if key == "root"
                || key.starts_with("view:")
                || self.nav_cancel.borrow().is_some()
                || self.content_stack.visible_child_name().as_deref() == Some("transfers")
                || self
                    .mydrive_root
                    .borrow()
                    .as_ref()
                    .is_some_and(|r| r.0 == key)
            {
                self.notify(
                    NoticeKind::Info,
                    "请先进入要同步的云端子文件夹，再点击「同步盘」。",
                );
                return;
            }
            let label = folder
                .iter()
                .map(|(_, name)| name.as_str())
                .collect::<Vec<_>>()
                .join(" / ");
            self.choose_file_async(
                "同步盘 · 选择本地目录",
                FileChooserAction::SelectFolder,
                None,
                None,
                move |ui, local| ui.bind_sync(local, key, label),
            );
            return;
        };
        let dialog = MessageDialog::new(
            Some(&self.window),
            gtk::DialogFlags::MODAL,
            gtk::MessageType::Info,
            gtk::ButtonsType::None,
            if paused {
                "同步盘 · 已暂停"
            } else {
                "同步盘 · 每 60 秒检查"
            },
        );
        dialog.set_secondary_text(Some(&description));
        dialog.add_button("解除绑定（保留文件）", ResponseType::Reject);
        if !paused {
            dialog.add_button("暂停", ResponseType::Apply);
        }
        dialog.add_button("关闭", ResponseType::Cancel);
        dialog.add_button(
            if paused {
                "恢复同步"
            } else {
                "立即同步"
            },
            ResponseType::Accept,
        );
        dialog.set_default_response(ResponseType::Cancel);
        self.sync.managing.set(true);
        let action = dialog.run();
        dialog.close();
        self.sync.managing.set(false);
        if self.sync.busy() {
            return;
        }
        if action == ResponseType::Reject {
            match Pair::forget() {
                Ok(()) => {
                    self.sync.pair.borrow_mut().take();
                    self.sync.status.borrow_mut().clear();
                    self.notify(NoticeKind::Info, "已解除绑定，两端文件均保留。");
                }
                Err(e) => self.notify(NoticeKind::Warning, &e.to_string()),
            }
        } else if matches!(action, ResponseType::Apply | ResponseType::Accept) {
            if let Some(pair) = self.sync.pair.borrow_mut().as_mut() {
                pair.paused = action == ResponseType::Apply;
                if let Err(e) = pair.save() {
                    pair.paused = paused;
                    self.notify(NoticeKind::Warning, &format!("同步设置保存失败：{e}"));
                    return;
                }
            }
            if action == ResponseType::Accept {
                self.run_sync(true);
            }
        }
    }

    fn bind_sync(self: &Rc<Self>, local: std::path::PathBuf, folder: String, label: String) {
        if self.sync.busy() || self.sync.pair.borrow().is_some() {
            return;
        }
        let cancel = gio::Cancellable::new();
        self.sync.running.replace(Some(cancel.clone()));
        self.notify(NoticeKind::Info, "正在确认同步目录和账号…");
        let job = gio::spawn_blocking(move || {
            Pair::bind(local, folder, label, &cancel).map_err(|e| e.to_string())
        });
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let result = job.await.unwrap_or_else(|_| Err("读取同步目录失败".into()));
            let Some(ui) = weak.upgrade() else { return; };
            if ui.sync.running.borrow_mut().take().is_some_and(|c| c.is_cancelled()) { return; }
            let pair = match result {
                Ok(p) => p,
                Err(e) => { ui.notify(NoticeKind::Warning, &e); return; }
            };
            let dialog = MessageDialog::new(Some(&ui.window), gtk::DialogFlags::MODAL, gtk::MessageType::Question,
                gtk::ButtonsType::None, "启用双向同步？");
            dialog.set_secondary_text(Some(&format!(
                "账号：{}\n云端：{}\n本地：{}\n\n应用运行时每 60 秒同步新增和单边修改，包含子目录。冲突和删除保留原状。跳过隐藏项、链接和在线文档。", pair.account, pair.label, pair.local.display())));
            dialog.add_button("取消", ResponseType::Cancel);
            dialog.add_button("启用同步", ResponseType::Accept);
            dialog.set_default_response(ResponseType::Cancel);
            let confirmed = dialog.run() == ResponseType::Accept;
            dialog.close();
            if !confirmed { return; }
            if let Err(e) = pair.save() {
                ui.notify(NoticeKind::Warning, &format!("无法保存同步配置：{e}"));
                return;
            }
            ui.sync.pair.replace(Some(pair));
            ui.run_sync(true);
        });
    }

    fn run_sync(self: &Rc<Self>, manual: bool) {
        if self.sync.managing.get()
            || self.sync.busy()
            || self.sync.pair.borrow().as_ref().is_none_or(|p| p.paused)
        {
            return;
        }
        if self.busy.get() || self.active_ops.get() > 0 || self.has_active_transfers() {
            if manual {
                self.notify(NoticeKind::Info, "文件操作结束后将自动同步。");
            }
            return;
        }
        let mut pair = self.sync.pair.borrow_mut().take().unwrap();
        let cancel = gio::Cancellable::new();
        self.sync.running.replace(Some(cancel.clone()));
        if manual {
            self.notify(NoticeKind::Info, "正在同步，点击「同步盘」可暂停。");
        }
        let job = gio::spawn_blocking(move || {
            let result = pair.run(&cancel).map_err(|e| e.to_string());
            pair.paused = cancel.is_cancelled();
            let saved = pair.save().map_err(|e| format!("无法保存同步记录：{e}"));
            (pair, result, saved)
        });
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let result = job.await;
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let stopped = ui
                .sync
                .running
                .borrow_mut()
                .take()
                .is_some_and(|c| c.is_cancelled());
            let Ok((mut pair, result, mut saved)) = result else {
                ui.sync
                    .error
                    .replace(Some("同步线程异常，已停止。请重新启动应用。".into()));
                ui.notify(NoticeKind::Warning, "同步线程异常，已停止。");
                return;
            };
            if stopped && !pair.paused {
                pair.paused = true;
                saved = pair.save().map_err(|e| format!("无法保存暂停状态：{e}"));
            }
            let key = pair.folder.clone();
            ui.sync.pair.replace(Some(pair));
            let (kind, summary, changed) = match result {
                _ if saved.is_err() => (NoticeKind::Warning, saved.unwrap_err(), false),
                _ if stopped => (NoticeKind::Info, "已暂停同步".to_owned(), false),
                Ok(report) => (
                    if report.conflicts > 0 {
                        NoticeKind::Warning
                    } else {
                        NoticeKind::Success
                    },
                    report.summary(),
                    report.uploaded + report.downloaded > 0,
                ),
                Err(e) => (
                    NoticeKind::Warning,
                    format!("同步未完成，将自动重试：{e}"),
                    false,
                ),
            };
            let previous = ui.sync.status.replace(summary.clone());
            if manual
                || stopped
                || changed
                || matches!(kind, NoticeKind::Warning) && previous != summary
            {
                ui.notify(kind, summary.lines().next().unwrap_or("同步结束"));
            }
            if changed {
                let current = ui.folder.borrow().clone();
                if current.iter().any(|(id, _)| id == &key)
                    && ui.content_stack.visible_child_name().as_deref() != Some("transfers")
                {
                    ui.silent_revalidate(current);
                } else {
                    ui.dir_cache.borrow_mut().remove(&key);
                }
            }
        });
    }
}
