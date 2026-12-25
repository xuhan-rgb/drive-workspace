use crate::{Entry, JobResult};
use gtk::{gio, glib, prelude::*};
use std::{path::Path, process::Command};

const SERVICE: &str = "org.gnome.OnlineAccounts";

fn google_accounts(objects: &glib::Variant) -> Vec<(String, String)> {
    let mut roots = Vec::new();
    for object in objects.child_value(0).iter() {
        for interface in object.child_value(1).iter() {
            if interface.child_value(0).str() == Some("org.gnome.OnlineAccounts.Files") {
                let properties = glib::VariantDict::new(Some(&interface.child_value(1)));
                if let Ok(Some(uri)) = properties.lookup::<String>("Uri") {
                    if uri.starts_with("google-drive://") {
                        roots.push((
                            uri,
                            object.child_value(0).str().unwrap_or_default().to_owned(),
                        ));
                    }
                }
            }
        }
    }
    roots.sort();
    roots.dedup();
    roots
}

fn managed_accounts(bus: &gio::DBusConnection) -> JobResult<Vec<(String, String)>> {
    let objects = bus.call_sync(
        Some(SERVICE),
        "/org/gnome/OnlineAccounts",
        "org.freedesktop.DBus.ObjectManager",
        "GetManagedObjects",
        None,
        None,
        gio::DBusCallFlags::NONE,
        5000,
        gio::Cancellable::NONE,
    )?;
    Ok(google_accounts(&objects))
}

pub fn accounts() -> JobResult<Vec<String>> {
    let bus = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE)?;
    Ok(managed_accounts(&bus)?
        .into_iter()
        .map(|(uri, _)| uri)
        .collect())
}

pub(crate) fn account_grant(uri: &str) -> JobResult<(String, i32)> {
    let bus = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE)?;
    let (_, object) = managed_accounts(&bus)?
        .into_iter()
        .find(|(root, _)| {
            uri.strip_prefix(root.trim_end_matches('/'))
                .is_some_and(|suffix| suffix.starts_with('/'))
        })
        .ok_or("找不到此文件所属的 Google 账号")?;
    let reply = bus.call_sync(
        Some(SERVICE),
        &object,
        "org.gnome.OnlineAccounts.OAuth2Based",
        "GetAccessToken",
        None,
        None,
        gio::DBusCallFlags::NONE,
        15000,
        gio::Cancellable::NONE,
    )?;
    let grant = reply
        .get::<(String, i32)>()
        .ok_or("系统账号未返回有效授权")?;
    Ok(grant)
}
fn account_token(uri: &str) -> JobResult<String> {
    Ok(account_grant(uri)?.0)
}
pub fn upload_parent(folder: &str) -> JobResult<(String, String)> {
    let file = folder_file(folder)?;
    let uri = file.uri();
    let token = account_token(&uri)?;
    // Enumerated GVfs children use Drive IDs in their canonical URI.
    let id = file
        .basename()
        .and_then(|p| p.into_os_string().into_string().ok())
        .ok_or("请选择「我的云端硬盘」中的目录")?;
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err("请选择真实的云端目录".into());
    }
    Ok((id, token))
}
pub fn trash_target(uri: &str) -> JobResult<(String, String)> {
    let info = folder_file(uri)?.query_info(
        "standard::name,standard::type",
        gio::FileQueryInfoFlags::NONE,
        gio::Cancellable::NONE,
    )?;
    if !crate::can_trash(uri, info.file_type() == gio::FileType::Directory) {
        return Err("不能移除账号或云端硬盘根目录".into());
    }
    let id = info
        .name()
        .into_os_string()
        .into_string()
        .map_err(|_| "无效的文件 ID")?;
    let token = account_token(uri)?;
    Ok((id, token))
}

pub fn login() -> JobResult<()> {
    if accounts()?.is_empty() {
        let mut panel = Command::new("gnome-control-center")
            .args(["online-accounts", "add", "google"])
            .spawn()?;
        std::thread::spawn(move || {
            let _ = panel.wait();
        });
        for _ in 0..120 {
            std::thread::sleep(std::time::Duration::from_secs(1));
            if !accounts()?.is_empty() {
                return Ok(());
            }
        }
        return Err(
            "系统尚未提供 Google 文件账号。请完成在线账号授权并开启「文件」，然后再点登录。".into(),
        );
    }
    Ok(())
}

fn folder_file(folder: &str) -> JobResult<gio::File> {
    let uri = if folder == "root" {
        let roots = accounts()?;
        match roots.as_slice() {
            [only] => only.clone(),
            [] => return Err("请在 GNOME 在线账号中登录 Google，并启用「文件」。".into()),
            _ => return Err("请先进入需要使用的 Google 账号。".into()),
        }
    } else {
        folder.to_string()
    };
    if !uri.starts_with("google-drive://") {
        return Err("无效的 Google 云盘地址".into());
    }
    Ok(gio::File::for_uri(&uri))
}

pub fn list(folder: &str) -> JobResult<Vec<Entry>> {
    list_cancellable(folder, None)
}
pub fn list_cancellable(folder: &str, cancel: Option<&gio::Cancellable>) -> JobResult<Vec<Entry>> {
    if folder == "root" {
        let roots = accounts()?;
        if roots.len() > 1 {
            return Ok(roots
                .into_iter()
                .map(|id| Entry {
                    checksum: None,
                    name: id
                        .trim_start_matches("google-drive://")
                        .trim_end_matches('/')
                        .to_owned(),
                    id,
                    size: -1,
                    modified: 0,
                    is_dir: true,
                    mime: String::new(),
                })
                .collect());
        }
    }
    let file = folder_file(folder)?;
    match entries(&file, cancel) {
        Err(error)
            if error
                .downcast_ref::<glib::Error>()
                .is_some_and(|e| e.matches(gio::IOErrorEnum::NotMounted)) =>
        {
            let output = Command::new("gio")
                .args(["mount", file.uri().as_str()])
                .output()?;
            entries(&file, cancel).map_err(|e| {
                format!("{} {}", e, String::from_utf8_lossy(&output.stderr).trim()).into()
            })
        }
        result => result,
    }
}

fn entries(dir: &gio::File, cancel: Option<&gio::Cancellable>) -> JobResult<Vec<Entry>> {
    let iter=dir.enumerate_children("standard::name,standard::display-name,standard::type,standard::size,standard::content-type,time::modified",gio::FileQueryInfoFlags::NONE,cancel)?;
    let mut rows = Vec::new();
    while let Some(info) = iter.next_file(cancel)? {
        let modified = info.attribute_uint64("time::modified") as i64;
        rows.push(Entry {
            checksum: None,
            id: iter.child(&info).uri().to_string(),
            name: info.display_name().to_string(),
            mime: info.content_type().unwrap_or_default().to_string(),
            is_dir: info.file_type() == gio::FileType::Directory,
            size: info.size(),
            modified,
        });
    }
    rows.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then(a.name.cmp(&b.name)));
    Ok(rows)
}

#[cfg(test)]
fn copy(
    source: &gio::File,
    dest: &gio::File,
    events: &std::sync::mpsc::Sender<crate::Event>,
    cancel: Option<&gio::Cancellable>,
) -> JobResult<()> {
    let start = std::time::Instant::now();
    source.copy(
        dest,
        gio::FileCopyFlags::NONE,
        cancel,
        Some(&mut |bytes, _| crate::drive::progress(events, bytes.max(0) as u64, start)),
    )?;
    Ok(())
}
pub fn preview_text(uri: &str, path: &Path, cancel: &gio::Cancellable) -> JobResult<()> {
    read_text_prefix(&folder_file(uri)?, path, cancel)
}

fn read_text_prefix(file: &gio::File, path: &Path, cancel: &gio::Cancellable) -> JobResult<()> {
    let stream = file.read(Some(cancel))?;
    let mut bytes = vec![0; crate::drive::TEXT_LIMIT + 1];
    let (n, error) = stream.read_all(&mut bytes, Some(cancel))?;
    if let Some(error) = error {
        return Err(error.into());
    }
    std::fs::write(path, &bytes[..n])?;
    Ok(())
}

pub fn download_reporting(
    uri: &str,
    path: &Path,
    report: &mut dyn FnMut(u64),
    cancel: &gio::Cancellable,
) -> JobResult<()> {
    folder_file(uri)?.copy(
        &gio::File::for_path(path),
        gio::FileCopyFlags::NONE,
        Some(cancel),
        Some(&mut |bytes, _| report(bytes.max(0) as u64)),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn discovers_only_google_files_accounts() {
        let payload = glib::Variant::parse(None, "({objectpath '/account/test': {'org.gnome.OnlineAccounts.Files': {'Uri': <'google-drive://test@example.org/'>}}, '/account/other': {'org.gnome.OnlineAccounts.Files': {'Uri': <'dav://example.org/'>}}},)").unwrap();
        assert_eq!(
            google_accounts(&payload),
            [(
                "google-drive://test@example.org/".to_string(),
                "/account/test".to_string()
            )]
        );
    }

    #[test]
    #[ignore = "requires an authorized GNOME Google Files account"]
    fn live_account_lists_root() {
        let rows = list("root").unwrap();
        println!("Root listing succeeded, {} entries", rows.len());
        for folder in rows.iter().filter(|row| row.is_dir).take(1) {
            let contents = list(&folder.id).unwrap();
            println!("Opened a cloud folder, {} entries", contents.len());
        }
    }

    #[test]
    fn gio_text_preview_stops_at_limit_and_handles_short_reads() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("source");
        let dst = dir.path().join("preview");
        let limit = crate::drive::TEXT_LIMIT;
        for size in [0, 5, limit, limit + 512] {
            std::fs::write(&src, vec![b'a'; size]).unwrap();
            read_text_prefix(&gio::File::for_path(&src), &dst, &gio::Cancellable::new()).unwrap();
            assert_eq!(dst.metadata().unwrap().len() as usize, size.min(limit + 1));
        }
    }

    #[test]
    fn gio_lists_downloads_and_rejects_overwrite() {
        let d = tempfile::tempdir().unwrap();
        let a = d.path().join("论文.txt");
        std::fs::write(&a, b"paper").unwrap();
        let rows = entries(&gio::File::for_path(d.path()), None).unwrap();
        assert_eq!(rows[0].name, "论文.txt");
        let dst = gio::File::for_path(d.path().join("download"));
        let (tx, _rx) = std::sync::mpsc::channel();
        copy(&gio::File::for_uri(&rows[0].id), &dst, &tx, None).unwrap();
        assert_eq!(std::fs::read(dst.path().unwrap()).unwrap(), b"paper");
        assert!(copy(&gio::File::for_path(&a), &dst, &tx, None).is_err());
    }
}
