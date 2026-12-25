use super::*;
use serde::Serialize;
use std::collections::BTreeMap;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;

#[derive(Clone, Serialize, Deserialize)]
struct Baseline {
    id: String,
    digest: Option<String>,
    stamp: Option<LocalStamp>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct LocalStamp {
    inode: u64,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl From<&fs::Metadata> for LocalStamp {
    fn from(m: &fs::Metadata) -> Self {
        Self {
            inode: m.ino(),
            size: m.len(),
            modified: (m.mtime(), m.mtime_nsec()),
            changed: (m.ctime(), m.ctime_nsec()),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Pair {
    pub local: PathBuf,
    pub folder: String,
    pub label: String,
    pub account: String,
    pub paused: bool,
    owner: String,
    root: String,
    device: u64,
    inode: u64,
    files: BTreeMap<String, Baseline>,
}

#[derive(PartialEq, Debug)]
enum Action {
    Upload,
    Download,
    Equal,
    Conflict,
}

fn decide(local: Option<&str>, remote: Option<&str>, base: Option<&str>) -> Action {
    match (local, remote) {
        (Some(_), None) if base.is_none() => Action::Upload,
        (None, Some(_)) if base.is_none() => Action::Download,
        (Some(_), Some(_)) if local != remote && remote == base => Action::Upload,
        (Some(_), Some(_)) if local != remote && local == base => Action::Download,
        (Some(l), Some(r)) if l == r => Action::Equal,
        _ => Action::Conflict,
    }
}

const HOST: &str = "https://www.googleapis.com";
const FOLDER: &str = "application/vnd.google-apps.folder";

struct Remote<'a> {
    host: &'a str,
    client: Client,
    token: String,
    cancel: &'a gio::Cancellable,
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

impl<'a> Remote<'a> {
    fn connect(folder: &str, cancel: &'a gio::Cancellable) -> JobResult<(Self, String)> {
        let (id, token) = if folder.starts_with("google-drive://") && uses_system_account() {
            resolve_system_folder(folder)?
        } else if !uses_system_account() && valid_id(folder) {
            (folder.to_string(), connection()?.1)
        } else {
            return Err("账号或云端目录已变更，请检查同步设置".into());
        };
        if !valid_id(&id) || id == "root" || id == "mydrive" {
            return Err("请选择具体的云端子目录".into());
        }
        Ok((
            Self {
                host: HOST,
                client: shared_http()?,
                token,
                cancel,
            },
            id,
        ))
    }

    fn identity(&self, root: &str) -> JobResult<(String, String)> {
        let about: serde_json::Value = checked(
            self.client
                .get(format!("{}/drive/v3/about", self.host))
                .bearer_auth(&self.token)
                .query(&[("fields", "user(permissionId,emailAddress)")])
                .send()?,
        )?
        .json()?;
        let user = &about["user"];
        let owner = user["permissionId"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or("无法识别云端账号")?;
        let folder: serde_json::Value = checked(
            self.client
                .get(format!("{}/drive/v3/files/{root}", self.host))
                .bearer_auth(&self.token)
                .query(&[
                    ("fields", "id,trashed,mimeType"),
                    ("supportsAllDrives", "true"),
                ])
                .send()?,
        )?
        .json()?;
        if folder["id"] != root || folder["trashed"] != false || folder["mimeType"] != FOLDER {
            return Err("同步目录已删除、已移入回收站或不可访问".into());
        }
        Ok((
            owner.into(),
            user["emailAddress"].as_str().unwrap_or(owner).into(),
        ))
    }

    fn list(&self, id: &str) -> JobResult<Vec<Entry>> {
        list_at_with_cancel(
            &self.client,
            &self.token,
            &format!("{}/drive/v3/files", self.host),
            id,
            Some(self.cancel),
        )
    }

    fn create_dir(&self, parent: &str, name: &str) -> JobResult<String> {
        let _permit = parallel::UPLOADS
            .enter_transfer(|| self.cancel.is_cancelled())
            .ok_or("同步已停止")?;
        let item: serde_json::Value = checked(
            self.client
                .post(format!("{}/drive/v3/files", self.host))
                .bearer_auth(&self.token)
                .query(&[("supportsAllDrives", "true")])
                .json(&serde_json::json!({"name":name, "parents":[parent], "mimeType":FOLDER}))
                .send()?,
        )?
        .json()?;
        response_id(&item)
    }

    fn upload(
        &self,
        parent: &str,
        name: &str,
        old: Option<&Entry>,
        mut file: File,
        digest: &str,
    ) -> JobResult<String> {
        let (events, _rx) = std::sync::mpsc::channel();
        let batch = UploadBatch {
            client: &self.client,
            token: &self.token,
            events: &events,
            start: Instant::now(),
            counts: Mutex::default(),
            throttler: Mutex::new(ProgressThrottler::new(Duration::from_secs(1))),
            total: 1,
            limit: &parallel::UPLOADS,
            stopped: AtomicBool::new(false),
            cancel: self.cancel,
        };
        let url = format!("{}/upload/drive/v3/files", self.host);
        let mut request = if let Some(entry) = old {
            // v2 exposes the file ETag explicitly. Use the same API version for the conditional update.
            let meta: serde_json::Value = checked(
                self.client
                    .get(format!("{}/drive/v2/files/{}", self.host, entry.id))
                    .bearer_auth(&self.token)
                    .query(&[
                        (
                            "fields",
                            "title,parents(id),sha256Checksum,labels(trashed),etag",
                        ),
                        ("supportsAllDrives", "true"),
                    ])
                    .send()?,
            )?
            .json()?;
            let etag = meta["etag"]
                .as_str()
                .filter(|tag| tag.starts_with('"') && tag.ends_with('"'))
                .ok_or("云端未提供版本标识，已保留本地修改")?;
            if meta["title"] != name
                || meta["labels"]["trashed"] != false
                || meta["sha256Checksum"].as_str() != entry.checksum.as_deref()
                || !meta["parents"]
                    .as_array()
                    .is_some_and(|ids| ids.iter().any(|id| id["id"] == parent))
            {
                return Err("上传前云端已变化，已停止覆盖".into());
            }
            self.client
                .put(format!("{}/upload/drive/v2/files/{}", self.host, entry.id))
                .header("If-Match", etag)
        } else {
            self.client.post(url)
        };
        let metadata = if old.is_none() {
            serde_json::json!({"name":name,"parents":[parent]})
        } else {
            serde_json::json!({})
        };
        request = request.bearer_auth(&self.token).query(&[
            ("fields", "id,sha256Checksum"),
            ("supportsAllDrives", "true"),
        ]);
        file.rewind()?;
        let result = batch.upload_file(file, request, metadata)?;
        let item: serde_json::Value = result.json()?;
        let id = response_id(&item)?;
        if old.is_some_and(|e| e.id != id) || item["sha256Checksum"] != digest {
            return Err("上传结果待确认，下次同步将重新核对".into());
        }
        Ok(id)
    }

    fn download(&self, entry: &Entry, path: &Path, before: Option<&str>) -> JobResult<()> {
        let expected = entry.checksum.as_deref().ok_or("没有校验值")?;
        let mut temp = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
        let permit = parallel::DOWNLOADS
            .enter_transfer(|| self.cancel.is_cancelled())
            .ok_or("同步已停止")?;
        let mut input = checked(
            self.client
                .get(format!("{}/drive/v3/files/{}", self.host, entry.id))
                .query(&[("alt", "media"), ("supportsAllDrives", "true")])
                .bearer_auth(&self.token)
                .send()?,
        )?;
        if copy_digest(&mut input, &mut temp, self.cancel)? != expected {
            return Err("云端内容已变化或下载不完整".into());
        }
        permit.success(temp.as_file().metadata()?.len());
        drop(permit);
        temp.as_file().sync_all()?;
        ensure_active(self.cancel)?;
        if let Some(before) = before {
            let mut current = open_local(path)?;
            let stamp = LocalStamp::from(&current.metadata()?);
            if copy_digest(&mut current, &mut std::io::sink(), self.cancel)? != before
                || stamp != LocalStamp::from(&path.symlink_metadata()?)
            {
                return Err("下载期间本地已修改，已保留本地版本".into());
            }
            temp.as_file()
                .set_permissions(current.metadata()?.permissions())?;
            temp.persist(path)?;
        } else {
            temp.persist_noclobber(path)?;
        }
        Ok(())
    }
}

fn response_id(item: &serde_json::Value) -> JobResult<String> {
    Ok(item["id"]
        .as_str()
        .filter(|id| valid_id(id))
        .ok_or("无效的云端项目 ID")?
        .into())
}

fn copy_digest(
    input: &mut impl Read,
    output: &mut impl Write,
    cancel: &gio::Cancellable,
) -> JobResult<String> {
    let mut hash = Sha256::new();
    let mut buf = [0; 64 * 1024];
    loop {
        ensure_active(cancel)?;
        let n = input.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
        output.write_all(&buf[..n])?;
    }
    Ok(format!("{:x}", hash.finalize()))
}

fn open_local(path: &Path) -> JobResult<File> {
    use rustix::fs::{open, Mode, OFlags};
    let file = File::from(open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    if !file.metadata()?.is_file() {
        return Err("仅支持普通文件".into());
    }
    Ok(file)
}

#[derive(Default)]
pub struct Report {
    pub uploaded: usize,
    pub downloaded: usize,
    pub conflicts: usize,
    pub skipped: usize,
    details: Vec<String>,
}

impl Report {
    fn conflict(&mut self, key: &str) {
        self.conflicts += 1;
        if self.details.len() < 8 {
            self.details.push(key.to_owned());
        }
    }

    pub fn summary(&self) -> String {
        let mut s = format!(
            "上传 {} 项，下载 {} 项，跳过 {} 项，冲突 {} 项",
            self.uploaded, self.downloaded, self.skipped, self.conflicts
        );
        if self.conflicts > 0 {
            s.push_str("\n以下项目已保留原状，请检查两端内容、重名或删除情况：\n");
            s.push_str(&self.details.join("\n"));
        }
        s
    }
}

fn open_dir(path: &Path) -> JobResult<File> {
    use rustix::fs::{open, Mode, OFlags};
    Ok(File::from(open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?))
}

impl Pair {
    pub fn bind(
        local: PathBuf,
        folder: String,
        label: String,
        cancel: &gio::Cancellable,
    ) -> JobResult<Self> {
        let local = local.canonicalize()?;
        let config_dir = config()?.canonicalize()?;
        if local.parent().is_none()
            || config_dir.starts_with(&local)
            || local.starts_with(&config_dir)
            || std::env::var_os("HOME").is_some_and(|home| Path::new(&home).starts_with(&local))
        {
            return Err("请选择独立的本地子目录，不要同步整个主目录或程序配置".into());
        }
        let meta = open_dir(&local)?.metadata()?;
        let (remote, root) = Remote::connect(&folder, cancel)?;
        let (owner, account) = remote.identity(&root)?;
        Ok(Self {
            local,
            folder,
            label,
            owner,
            account,
            root,
            device: meta.dev(),
            inode: meta.ino(),
            paused: false,
            files: BTreeMap::new(),
        })
    }

    pub fn load() -> JobResult<Option<Self>> {
        let path = config()?.join("sync.json");
        match File::open(path) {
            Ok(f) => Ok(Some(serde_json::from_reader(f)?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn save(&self) -> JobResult<()> {
        self.save_in(&config()?)
    }

    fn save_in(&self, dir: &Path) -> JobResult<()> {
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer(&mut file, self)?;
        file.as_file().sync_all()?;
        file.persist(dir.join("sync.json"))?;
        Ok(())
    }

    pub fn forget() -> JobResult<()> {
        fs::remove_file(config()?.join("sync.json"))?;
        Ok(())
    }

    pub fn run(&mut self, cancel: &gio::Cancellable) -> JobResult<Report> {
        if self.paused {
            return Err("同步已暂停".into());
        }
        let (remote, root) = Remote::connect(&self.folder, cancel)?;
        if self.root != root {
            return Err("绑定的云端目录已变化".into());
        }
        self.reconcile(&remote)
    }

    fn reconcile(&mut self, remote: &Remote) -> JobResult<Report> {
        if self.paused {
            return Err("同步已暂停".into());
        }
        ensure_active(remote.cancel)?;
        let local = open_dir(&self.local)?;
        let meta = local.metadata()?;
        if self.device != meta.dev() || self.inode != meta.ino() {
            return Err("本地同步目录已被替换或磁盘未挂载".into());
        }
        if remote.identity(&self.root)?.0 != self.owner {
            return Err("登录账号与绑定账号不符，已停止同步".into());
        }
        let mut report = Report::default();
        self.walk(remote, local, &self.root.clone(), "", &mut report)?;
        Ok(report)
    }

    fn walk(
        &mut self,
        remote: &Remote,
        local: File,
        parent: &str,
        prefix: &str,
        report: &mut Report,
    ) -> JobResult<()> {
        ensure_active(remote.cancel)?;
        // Pin each directory while processing it so replacing a parent with a symlink cannot redirect writes.
        let dir = PathBuf::from(format!("/proc/self/fd/{}", local.as_raw_fd()));
        let mut names = std::collections::BTreeSet::new();
        let mut cloud = BTreeMap::new();
        let mut duplicates = std::collections::HashSet::new();
        for item in remote.list(parent)? {
            let name = item.name.clone();
            names.insert(name.clone());
            if cloud.insert(name.clone(), item).is_some() {
                duplicates.insert(name);
            }
        }
        for child in fs::read_dir(&dir)? {
            match child?.file_name().into_string() {
                Ok(name) => {
                    names.insert(name);
                }
                Err(_) => report.skipped += 1,
            }
        }
        // Forget a baseline only when both complete listings agree that the path is gone.
        let gone: Vec<_> = self
            .files
            .range(prefix.to_string()..)
            .take_while(|(key, _)| key.starts_with(prefix))
            .filter(|(key, _)| !names.contains(key[prefix.len()..].split('/').next().unwrap()))
            .map(|(key, _)| key.clone())
            .collect();
        for key in gone {
            self.files.remove(&key);
        }
        for name in names {
            ensure_active(remote.cancel)?;
            let key = format!("{prefix}{name}");
            if !crate::valid_name(&name)
                || name.starts_with('.')
                || name.contains('\0')
                || name.ends_with('~')
            {
                report.skipped += 1;
                continue;
            }
            let path = dir.join(&name);
            let meta = match path.symlink_metadata() {
                Ok(m) if (m.is_dir() || m.is_file()) && m.dev() == self.device => Some(m),
                Ok(_) => {
                    report.skipped += 1;
                    continue;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(e.into()),
            };
            let item = cloud.get(&name);
            let base = self.files.get(&key);
            if duplicates.contains(&name)
                || item.is_some_and(|r| {
                    !valid_id(&r.id) || meta.as_ref().is_some_and(|m| m.is_dir() != r.is_dir)
                })
                || base.is_some_and(|b| {
                    meta.is_none()
                        || item.is_none_or(|r| r.id != b.id || r.is_dir != b.digest.is_none())
                })
            {
                report.conflict(&key);
                continue;
            }
            if meta.as_ref().is_some_and(|m| m.is_dir()) || item.is_some_and(|r| r.is_dir) {
                let id = if let Some(r) = item {
                    if meta.is_none() {
                        fs::create_dir(&path)?;
                        report.downloaded += 1;
                    }
                    r.id.clone()
                } else {
                    let id = remote.create_dir(parent, &name)?;
                    report.uploaded += 1;
                    id
                };
                self.files.insert(
                    key.clone(),
                    Baseline {
                        id: id.clone(),
                        digest: None,
                        stamp: None,
                    },
                );
                let child = open_dir(&path)?;
                if child.metadata()?.dev() != self.device {
                    return Err("同步目录挂载点变化".into());
                }
                self.walk(remote, child, &id, &format!("{key}/"), report)?;
                continue;
            }
            if item.is_some_and(|r| {
                r.mime.starts_with("application/vnd.google-apps.")
                    || r.checksum
                        .as_ref()
                        .is_none_or(|v| v.len() != 64 || !v.bytes().all(|c| c.is_ascii_hexdigit()))
            }) {
                report.skipped += 1;
                continue;
            }
            let mut stamp = meta.as_ref().map(LocalStamp::from);
            let here = if let Some(previous) = base.filter(|b| stamp.is_some() && b.stamp == stamp)
            {
                previous.digest.clone()
            } else if meta.is_some() {
                Some(copy_digest(
                    &mut open_local(&path)?,
                    &mut std::io::sink(),
                    remote.cancel,
                )?)
            } else {
                None
            };
            let there = item.and_then(|r| r.checksum.as_deref());
            let (id, digest) = match decide(
                here.as_deref(),
                there,
                base.and_then(|b| b.digest.as_deref()),
            ) {
                Action::Conflict => {
                    report.conflict(&key);
                    continue;
                }
                Action::Equal => (item.unwrap().id.clone(), here.unwrap()),
                Action::Download => {
                    let r = item.unwrap();
                    remote.download(r, &path, here.as_deref())?;
                    stamp = None;
                    report.downloaded += 1;
                    (r.id.clone(), there.unwrap().to_owned())
                }
                Action::Upload => {
                    let mut snapshot = tempfile::tempfile()?;
                    let digest =
                        copy_digest(&mut open_local(&path)?, &mut snapshot, remote.cancel)?;
                    if Some(&digest) != here.as_ref() {
                        report.conflict(&key);
                        continue;
                    }
                    let id = remote.upload(parent, &name, item, snapshot, &digest)?;
                    report.uploaded += 1;
                    (id, digest)
                }
            };
            self.files.insert(
                key,
                Baseline {
                    id,
                    digest: Some(digest),
                    stamp,
                },
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
