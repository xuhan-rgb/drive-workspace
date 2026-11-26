use crate::{Entry, Event, JobResult};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use gtk::{
    gio,
    prelude::{CancellableExt, CancellableExtManual},
};
use rayon::prelude::*;
use reqwest::{
    blocking::{Client, Response},
    Url,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Mutex,
};
use std::{
    fs::{self, File},
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    process::Command,
    sync::mpsc::Sender,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use crate::parallel;
const API: &str = "https://www.googleapis.com/drive/v3/files";
const TOKEN: &str = "https://oauth2.googleapis.com/token";
#[derive(Deserialize)]
struct Desktop {
    client_id: String,
    client_secret: String,
}
#[derive(Deserialize)]
struct Credentials {
    installed: Desktop,
}
#[derive(Serialize, Deserialize)]
struct Session {
    client_id: String,
    client_secret: String,
    refresh_token: String,
    access_token: String,
    expires: u64,
}
#[derive(Deserialize)]
struct Grant {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: u64,
}
fn config() -> JobResult<PathBuf> {
    let dir = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .ok_or("找不到配置目录")?
        .join("drive-workspace");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    Ok(dir)
}
fn client_path() -> JobResult<PathBuf> {
    Ok(config()?.join("client.json"))
}
pub fn uses_system_account() -> bool {
    include_bytes!(concat!(env!("OUT_DIR"), "/desktop-client.json")).is_empty()
        && config().is_ok_and(|dir| {
            !dir.join("session.json").exists() && !dir.join("client.json").exists()
        })
}
pub fn logged_in() -> bool {
    if uses_system_account() {
        return crate::system_drive::accounts().is_ok_and(|accounts| !accounts.is_empty());
    }

    config().is_ok_and(|p| p.join("session.json").is_file())
}
fn http() -> JobResult<Client> {
    Ok(Client::builder()
        .timeout(Duration::from_secs(300))
        .build()?)
}
fn checked(r: Response) -> JobResult<Response> {
    if r.status().is_success() {
        return Ok(r);
    }
    let status = r.status();
    let j = r.json::<serde_json::Value>().unwrap_or_default();
    Err(format!(
        "Google {status}: {}",
        j.pointer("/error/message")
            .or_else(|| j.get("error_description"))
            .and_then(|v| v.as_str())
            .unwrap_or("请求失败")
    )
    .into())
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
fn save(s: &Session) -> JobResult<()> {
    let dir = config()?;
    let mut f = tempfile::NamedTempFile::new_in(&dir)?;
    serde_json::to_writer(&mut f, s)?;
    f.persist(dir.join("session.json"))?;
    Ok(())
}
fn random() -> JobResult<String> {
    let mut b = [0; 32];
    File::open("/dev/urandom")?.read_exact(&mut b)?;
    Ok(URL_SAFE_NO_PAD.encode(b))
}
fn desktop_client(bundled: &[u8], local: &Path) -> JobResult<Desktop> {
    let credentials: Credentials = if bundled.is_empty() {
        let file = File::open(local).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                "此版本缺少应用登录配置。发布者需要配置有效的 Google 桌面 OAuth 客户端。"
                    .to_string()
            } else {
                e.to_string()
            }
        })?;
        serde_json::from_reader(file)?
    } else {
        serde_json::from_slice(bundled)?
    };
    if credentials.installed.client_id.trim().is_empty()
        || credentials.installed.client_secret.trim().is_empty()
    {
        return Err("应用的 Google 桌面 OAuth 配置不完整。".into());
    }
    Ok(credentials.installed)
}

pub fn login() -> JobResult<()> {
    if uses_system_account() {
        return crate::system_drive::login();
    }
    let c = desktop_client(
        include_bytes!(concat!(env!("OUT_DIR"), "/desktop-client.json")),
        &client_path()?,
    )?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let redirect = format!("http://{}/callback", listener.local_addr()?);
    let state = random()?;
    let verifier = random()?;
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let mut url = Url::parse("https://accounts.google.com/o/oauth2/v2/auth")?;
    url.query_pairs_mut().extend_pairs([("client_id",c.client_id.as_str()),("redirect_uri",&redirect),("response_type","code"),("scope","https://www.googleapis.com/auth/drive.readonly https://www.googleapis.com/auth/drive.file"),("access_type","offline"),("prompt","consent"),("state",&state),("code_challenge",&challenge),("code_challenge_method","S256")]);
    Command::new("xdg-open").arg(url.as_str()).spawn()?;
    let start = Instant::now();
    let code = loop {
        if start.elapsed() > Duration::from_secs(180) {
            return Err("登录未完成。如果 Google 页面显示 deleted_client，需由发布者恢复或更换已删除的 OAuth 客户端；否则可重新登录。".into());
        }
        let (mut stream, _) = match listener.accept() {
            Ok(v) => v,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        let mut line = String::new();
        if BufReader::new((&stream).take(8192))
            .read_line(&mut line)
            .is_err()
        {
            continue;
        }
        let Some(path) = line
            .strip_prefix("GET ")
            .and_then(|l| l.split_whitespace().next())
        else {
            continue;
        };
        let Ok(callback) = Url::parse(&format!("http://localhost{path}")) else {
            continue;
        };
        let query = callback
            .query_pairs()
            .collect::<std::collections::HashMap<_, _>>();
        if callback.path() != "/callback"
            || query.get("state").map(|v| v.as_ref()) != Some(state.as_str())
        {
            continue;
        }
        let _=stream.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: text/plain\r\n\r\nReturn to Drive Workspace.");
        break query.get("code").ok_or("Google 授权已取消")?.to_string();
    };
    let grant: Grant = checked(
        http()?
            .post(TOKEN)
            .form(&[
                ("client_id", &c.client_id[..]),
                ("client_secret", &c.client_secret),
                ("code", &code),
                ("redirect_uri", &redirect),
                ("code_verifier", &verifier),
                ("grant_type", "authorization_code"),
            ])
            .send()?,
    )?
    .json()?;
    save(&Session {
        client_id: c.client_id,
        client_secret: c.client_secret,
        refresh_token: grant.refresh_token.ok_or("未取得长期授权")?,
        access_token: grant.access_token,
        expires: now() + grant.expires_in,
    })
}
fn connection() -> JobResult<(Client, String)> {
    let mut s: Session = serde_json::from_reader(
        File::open(config()?.join("session.json")).map_err(|_| "请先登录 Google 账号")?,
    )?;
    let c = shared_http()?;
    if s.expires <= now() + 60 {
        let g: Grant = checked(
            c.post(TOKEN)
                .form(&[
                    ("client_id", &s.client_id[..]),
                    ("client_secret", &s.client_secret),
                    ("refresh_token", &s.refresh_token),
                    ("grant_type", "refresh_token"),
                ])
                .send()?,
        )?
        .json()?;
        s.access_token = g.access_token;
        s.expires = now() + g.expires_in;
        if let Some(t) = g.refresh_token {
            s.refresh_token = t
        }
        save(&s)?;
    }
    Ok((c, s.access_token))
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page {
    files: Vec<Item>,
    next_page_token: Option<String>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Item {
    id: String,
    name: String,
    mime_type: String,
    size: Option<String>,
    modified_time: Option<String>,
    #[serde(default)]
    trashed_time: Option<String>,
    #[serde(default)]
    sha256_checksum: Option<String>,
}
fn shared_http() -> JobResult<Client> {
    static CLIENT: std::sync::OnceLock<Client> = std::sync::OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client.clone());
    }
    let client = http()?;
    let _ = CLIENT.set(client.clone());
    Ok(client)
}

fn shared_async_http() -> JobResult<reqwest::Client> {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client.clone());
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(300))
        .build()?;
    let _ = CLIENT.set(client.clone());
    Ok(client)
}

fn shared_runtime() -> JobResult<&'static tokio::runtime::Runtime> {
    static RUNTIME: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    if let Some(rt) = RUNTIME.get() {
        return Ok(rt);
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let _ = RUNTIME.set(rt);
    Ok(RUNTIME.get().unwrap())
}

pub(crate) struct ProgressThrottler {
    interval: Duration,
    last_sent: Option<Instant>,
}

impl ProgressThrottler {
    pub fn new(interval: Duration) -> Self {
        Self {
            interval,
            last_sent: None,
        }
    }

    pub fn should_emit(&mut self, now: Instant, force: bool) -> bool {
        if force
            || self
                .last_sent
                .is_none_or(|prev| now.saturating_duration_since(prev) >= self.interval)
        {
            self.last_sent = Some(now);
            true
        } else {
            false
        }
    }
}

fn cached_system_token(account: &str, uri: &str) -> JobResult<String> {
    static TOKENS: std::sync::OnceLock<
        Mutex<std::collections::HashMap<String, (String, Instant)>>,
    > = std::sync::OnceLock::new();
    let cache = TOKENS.get_or_init(Default::default);
    {
        let grants = cache.lock().unwrap();
        if let Some((token, expires)) = grants.get(account) {
            if *expires > Instant::now() {
                return Ok(token.clone());
            }
        }
    }
    let (token, lifetime) = crate::system_drive::account_grant(uri)?;
    let ttl = Duration::from_secs(lifetime.saturating_sub(15).clamp(0, 300) as u64);
    cache
        .lock()
        .unwrap()
        .insert(account.to_owned(), (token.clone(), Instant::now() + ttl));
    Ok(token)
}

fn list_system_fast(folder: &str) -> JobResult<Vec<Entry>> {
    let (account, folder_id) = system_file_identity(folder).ok_or("虚拟目录")?;
    let token = cached_system_token(account, folder)?;
    let client = shared_http()?;
    let mut entries = list_at(&client, &token, API, folder_id)?;
    let base = folder.trim_end_matches('/');
    for entry in &mut entries {
        entry.id = format!("{base}/{}", entry.id);
    }
    Ok(entries)
}

pub fn prefetch_folders(folders: &[String]) -> std::collections::HashMap<String, Vec<Entry>> {
    use std::collections::HashMap;
    let mut result = HashMap::new();
    if folders.is_empty() {
        return result;
    }
    let system = uses_system_account();
    let mut pairs: Vec<(String, String)> = Vec::new();
    let mut account_uri: Option<(String, String)> = None;
    for folder in folders.iter().take(20) {
        if system {
            if let Some((acc, id)) = system_file_identity(folder) {
                if account_uri.is_none() {
                    account_uri = Some((acc.to_owned(), folder.clone()));
                }
                pairs.push((id.to_owned(), folder.clone()));
            }
        } else if !folder.is_empty() && folder != "root" {
            pairs.push((folder.clone(), folder.clone()));
        }
    }
    if pairs.is_empty() {
        return result;
    }
    let (client, token) = if system {
        let Some((acc, uri)) = account_uri else {
            return result;
        };
        let (Ok(c), Ok(t)) = (shared_http(), cached_system_token(&acc, &uri)) else {
            return result;
        };
        (c, t)
    } else {
        let Ok((c, t)) = connection() else {
            return result;
        };
        (c, t)
    };

    #[derive(Deserialize)]
    struct PrefetchChild {
        #[serde(flatten)]
        item: Item,
        #[serde(default)]
        parents: Vec<String>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct PrefetchPage {
        files: Vec<PrefetchChild>,
        next_page_token: Option<String>,
    }

    let locations: HashMap<&str, &str> = pairs
        .iter()
        .map(|(id, uri)| (id.as_str(), uri.as_str()))
        .collect();
    for (_, uri) in &pairs {
        result.insert(uri.clone(), Vec::new());
    }
    let q = pairs
        .iter()
        .map(|(id, _)| format!("'{}' in parents", id.replace('\'', "\\'")))
        .collect::<Vec<_>>()
        .join(" or ");

    let mut page = String::new();
    for _ in 0..3 {
        let mut req = client.get(API).bearer_auth(&token).query(&[
            ("q", format!("({q}) and trashed = false")),
            (
                "fields",
                "nextPageToken,files(id,name,mimeType,size,modifiedTime,sha256Checksum,parents)".into(),
            ),
            ("pageSize", "1000".into()),
        ]);
        if !page.is_empty() {
            req = req.query(&[("pageToken", &page)]);
        }
        let Ok(resp) = req.send().and_then(|r| Ok(r)) else {
            return HashMap::new();
        };
        let Ok(ok_resp) = checked(resp) else {
            return HashMap::new();
        };
        let Ok(parsed) = ok_resp.json::<PrefetchPage>() else {
            return HashMap::new();
        };
        for child in parsed.files {
            let f = child.item;
            let modified = f
                .modified_time
                .as_deref()
                .and_then(parse_rfc3339_unix)
                .unwrap_or(0);
            let size = f.size.and_then(|s| s.parse().ok()).unwrap_or(-1);
            let is_dir = f.mime_type == "application/vnd.google-apps.folder";
            for parent in child.parents {
                if let Some(&uri) = locations.get(parent.as_str()) {
                    let id = if system {
                        format!("{}/{}", uri.trim_end_matches('/'), f.id)
                    } else {
                        f.id.clone()
                    };
                    if let Some(list) = result.get_mut(uri) {
                        list.push(Entry {
                            checksum: f.sha256_checksum.clone(),
                            id,
                            name: f.name.clone(),
                            size,
                            modified,
                            is_dir,
                            mime: f.mime_type.clone(),
                        });
                    }
                }
            }
        }
        match parsed.next_page_token {
            Some(p) => page = p,
            None => break,
        }
    }
    if !page.is_empty() {
        // Incomplete pagination — discard to avoid showing partial directory listings.
        return HashMap::new();
    }
    for list in result.values_mut() {
        list.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then(a.name.cmp(&b.name)));
    }
    result
}

pub struct StorageQuota {
    pub usage: u64,
    pub limit: Option<u64>,
    pub usage_in_drive: u64,
    pub usage_in_trash: u64,
}

pub fn storage_quota(hint_uri: Option<&str>) -> JobResult<StorageQuota> {
    let (client, token) = if uses_system_account() {
        let uri = match hint_uri {
            Some(u) if u.starts_with("google-drive://") => u.to_owned(),
            _ => crate::system_drive::accounts()?
                .into_iter()
                .next()
                .ok_or("未连接 Google 账号")?,
        };
        let account = uri
            .strip_prefix("google-drive://")
            .and_then(|rest| rest.split('/').next())
            .filter(|s| !s.is_empty())
            .ok_or("无效账号地址")?;
        let token_uri = format!("google-drive://{account}/");
        (shared_http()?, cached_system_token(account, &token_uri)?)
    } else {
        connection()?
    };

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct QuotaPayload {
        limit: Option<String>,
        usage: Option<String>,
        usage_in_drive: Option<String>,
        usage_in_drive_trash: Option<String>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct About {
        storage_quota: QuotaPayload,
    }

    let about: About = checked(
        client
            .get("https://www.googleapis.com/drive/v3/about")
            .bearer_auth(&token)
            .query(&[("fields", "storageQuota")])
            .send()?,
    )?
    .json()?;
    let q = about.storage_quota;
    Ok(StorageQuota {
        usage: q.usage.and_then(|s| s.parse().ok()).unwrap_or(0),
        limit: q.limit.and_then(|s| s.parse().ok()),
        usage_in_drive: q.usage_in_drive.and_then(|s| s.parse().ok()).unwrap_or(0),
        usage_in_trash: q
            .usage_in_drive_trash
            .and_then(|s| s.parse().ok())
            .unwrap_or(0),
    })
}

fn cached_first_system_account() -> JobResult<String> {
    static ACCOUNT: std::sync::OnceLock<Mutex<Option<(String, Instant)>>> =
        std::sync::OnceLock::new();
    let cache = ACCOUNT.get_or_init(Default::default);
    {
        let guard = cache.lock().unwrap();
        if let Some((uri, expires)) = guard.as_ref() {
            if *expires > Instant::now() {
                return Ok(uri.clone());
            }
        }
    }
    let uri = crate::system_drive::accounts()?
        .into_iter()
        .next()
        .ok_or("未连接 Google 账号")?;
    *cache.lock().unwrap() = Some((uri.clone(), Instant::now() + Duration::from_secs(60)));
    Ok(uri)
}

fn list_special_view_with(
    client: &Client,
    token: &str,
    base_prefix: Option<&str>,
    view: &str,
) -> JobResult<Vec<Entry>> {
    let (query, order_by, limit) = match view {
        "view:shared" => ("sharedWithMe = true and trashed = false", "sharedWithMeTime desc", 200),
        "view:recent" => (
            "trashed = false and mimeType != 'application/vnd.google-apps.folder'",
            "viewedByMeTime desc, modifiedTime desc",
            100,
        ),
        "view:starred" => ("starred = true and trashed = false", "modifiedTime desc", 200),
        "view:trash" => ("trashed = true and explicitlyTrashed = true", "modifiedTime desc", 200),
        "view:storage" => (
            "trashed = false and 'me' in owners and mimeType != 'application/vnd.google-apps.folder'",
            "quotaBytesUsed desc",
            200,
        ),
        _ => return Err("未知视图".into()),
    };
    let fields = if view == "view:trash" {
        "files(id,name,mimeType,size,modifiedTime,trashedTime,sha256Checksum)"
    } else {
        "files(id,name,mimeType,size,modifiedTime,sha256Checksum)"
    };
    let result: Page = checked(
        client
            .get(API)
            .bearer_auth(token)
            .query(&[
                ("q", query),
                ("fields", fields),
                ("orderBy", order_by),
                ("pageSize", &limit.to_string()),
            ])
            .send()?,
    )?
    .json()?;
    let mut entries = Vec::with_capacity(result.files.len());
    for f in result.files {
        let modified = if view == "view:trash" {
            f.trashed_time
                .as_deref()
                .or(f.modified_time.as_deref())
                .and_then(parse_rfc3339_unix)
                .unwrap_or(0)
        } else {
            f.modified_time
                .as_deref()
                .and_then(parse_rfc3339_unix)
                .unwrap_or(0)
        };
        let id = match base_prefix {
            Some(prefix) => format!("{prefix}/{}", f.id),
            None => f.id,
        };
        entries.push(Entry {
            checksum: f.sha256_checksum,
            id,
            name: f.name,
            size: f.size.and_then(|s| s.parse().ok()).unwrap_or(-1),
            modified,
            is_dir: f.mime_type == "application/vnd.google-apps.folder",
            mime: f.mime_type,
        });
    }
    if view == "view:trash" {
        entries.sort_by(|a, b| b.modified.cmp(&a.modified));
    }
    Ok(entries)
}

fn special_view_auth() -> JobResult<(Client, String, Option<String>)> {
    if uses_system_account() {
        let uri = cached_first_system_account()?;
        let account = uri
            .strip_prefix("google-drive://")
            .and_then(|rest| rest.split('/').next())
            .filter(|s| !s.is_empty())
            .ok_or("无效账号地址")?;
        let token_uri = format!("google-drive://{account}/");
        let token = cached_system_token(account, &token_uri)?;
        Ok((
            shared_http()?,
            token,
            Some(format!("google-drive://{account}/mydrive")),
        ))
    } else {
        let (c, t) = connection()?;
        Ok((c, t, None))
    }
}

fn list_special_view(view: &str) -> JobResult<Vec<Entry>> {
    let (client, token, base_prefix) = special_view_auth()?;
    list_special_view_with(&client, &token, base_prefix.as_deref(), view)
}

pub fn prefetch_special_views() -> Vec<(String, Vec<Entry>)> {
    let Ok((client, token, base_prefix)) = special_view_auth() else {
        return Vec::new();
    };
    const VIEWS: [&str; 4] = ["view:shared", "view:recent", "view:starred", "view:trash"];
    let Ok(pool) = rayon::ThreadPoolBuilder::new().num_threads(4).build() else {
        return Vec::new();
    };
    pool.install(|| {
        VIEWS
            .par_iter()
            .filter_map(|&view| {
                list_special_view_with(&client, &token, base_prefix.as_deref(), view)
                    .ok()
                    .map(|entries| (view.to_owned(), entries))
            })
            .collect()
    })
}

pub fn list(folder: &str) -> JobResult<Vec<Entry>> {
    if folder.starts_with("view:") {
        return list_special_view(folder);
    }
    if uses_system_account() {
        if let Ok(entries) = list_system_fast(folder) {
            return Ok(entries);
        }
        return crate::system_drive::list(folder);
    }
    let (c, t) = connection()?;
    list_at(&c, &t, API, folder)
}

pub fn list_cancellable(folder: &str, cancel: &gio::Cancellable) -> JobResult<Vec<Entry>> {
    ensure_active(cancel)?;
    if folder.starts_with("view:") {
        let entries = list_special_view(folder)?;
        ensure_active(cancel)?;
        return Ok(entries);
    }
    if uses_system_account() {
        if let Ok(entries) = list_system_fast(folder) {
            ensure_active(cancel)?;
            return Ok(entries);
        }
        return crate::system_drive::list_cancellable(folder, Some(cancel));
    }
    let (c, t) = connection()?;
    let entries = list_at(&c, &t, API, folder)?;
    ensure_active(cancel)?;
    Ok(entries)
}
fn list_at(c: &Client, t: &str, api: &str, folder: &str) -> JobResult<Vec<Entry>> {
    let mut page = String::new();
    let mut entries = Vec::new();
    loop {
        let mut req = c.get(api).bearer_auth(t).query(&[
            ("q", format!("'{folder}' in parents and trashed = false")),
            (
                "fields",
                "nextPageToken,files(id,name,mimeType,size,modifiedTime,sha256Checksum)".into(),
            ),
            ("pageSize", "1000".into()),
        ]);
        if !page.is_empty() {
            req = req.query(&[("pageToken", &page)])
        }
        let result: Page = checked(req.send()?)?.json()?;
        for f in result.files {
            let modified = f
                .modified_time
                .as_deref()
                .and_then(parse_rfc3339_unix)
                .unwrap_or(0);
            entries.push(Entry {
                checksum: f.sha256_checksum,
                id: f.id,
                name: f.name,
                size: f.size.and_then(|s| s.parse().ok()).unwrap_or(-1),
                modified,
                is_dir: f.mime_type == "application/vnd.google-apps.folder",
                mime: f.mime_type,
            })
        }
        match result.next_page_token {
            Some(p) => page = p,
            None => break,
        }
    }
    entries.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then(a.name.cmp(&b.name)));
    Ok(entries)
}
pub(crate) fn progress(events: &Sender<Event>, bytes: u64, start: Instant) {
    let _ = events.send(Event::Progress(bytes, start.elapsed()));
}
pub(crate) fn parse_rfc3339_unix(s: &str) -> Option<i64> {
    // Parses YYYY-MM-DDTHH:MM:SS(.fff)?Z
    let bytes = s.as_bytes();
    if bytes.len() < 19 || bytes[4] != b'-' || bytes[7] != b'-' || bytes[10] != b'T' {
        return None;
    }
    let year: i64 = s[0..4].parse().ok()?;
    let month: i64 = s[5..7].parse().ok()?;
    let day: i64 = s[8..10].parse().ok()?;
    let hour: i64 = s[11..13].parse().ok()?;
    let min: i64 = s[14..16].parse().ok()?;
    let sec: i64 = s[17..19].parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // Howard Hinnant's civil-to-days algorithm (UTC).
    let y = year - if month <= 2 { 1 } else { 0 };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + hour * 3600 + min * 60 + sec)
}

fn resolve_system_folder(folder: &str) -> JobResult<(String, String)> {
    if let Some((account, id)) = system_file_identity(folder) {
        if let Ok(token) = cached_system_token(account, folder) {
            return Ok((id.to_owned(), token));
        }
    }
    crate::system_drive::upload_parent(folder)
}

pub fn create_folder(parent_folder: &str, name: &str) -> JobResult<()> {
    let (client, token, parent_id) = if uses_system_account() {
        let (id, token) = resolve_system_folder(parent_folder)?;
        (shared_http()?, token, id)
    } else {
        let (client, token) = connection()?;
        (client, token, parent_folder.to_owned())
    };
    let existing = list_at(&client, &token, API, &parent_id)?;
    check_upload_name(&existing, name)?;
    checked(
        client
            .post(API)
            .bearer_auth(&token)
            .json(&serde_json::json!({
                "name": name,
                "parents": [parent_id],
                "mimeType": "application/vnd.google-apps.folder"
            }))
            .send()?,
    )?;
    Ok(())
}

fn resolve_system_target(selected: &str) -> JobResult<(String, String)> {
    if let Some((account, id)) = system_file_identity(selected) {
        if !crate::can_trash(selected, true) {
            return Err("不能修改或移除账号或云端硬盘根目录".into());
        }
        if let Ok(token) = cached_system_token(account, selected) {
            return Ok((id.to_owned(), token));
        }
    }
    crate::system_drive::trash_target(selected)
}

pub fn rename(selected: &str, new_name: &str) -> JobResult<()> {
    let (client, id, token) = if uses_system_account() {
        let (id, token) = resolve_system_target(selected)?;
        (shared_http()?, id, token)
    } else {
        let (client, token) = connection()?;
        (client, selected.to_owned(), token)
    };
    if id.is_empty()
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err("无效的云端文件 ID".into());
    }
    checked(
        client
            .patch(format!("{API}/{id}"))
            .bearer_auth(&token)
            .query(&[("fields", "id,name"), ("supportsAllDrives", "true")])
            .json(&serde_json::json!({ "name": new_name }))
            .send()?,
    )?;
    Ok(())
}

fn move_at(
    client: &Client,
    api: &str,
    id: &str,
    source_parent: &str,
    dest_parent: &str,
    token: &str,
) -> JobResult<()> {
    if id.is_empty()
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err("无效的云端文件 ID".into());
    }
    let mut query = vec![
        ("addParents", dest_parent.to_owned()),
        ("fields", "id,parents".into()),
        ("supportsAllDrives", "true".into()),
    ];
    if !source_parent.is_empty() && source_parent != dest_parent {
        query.push(("removeParents", source_parent.to_owned()));
    }
    checked(
        client
            .patch(format!("{api}/{id}"))
            .bearer_auth(token)
            .query(&query)
            .json(&serde_json::json!({}))
            .send()?,
    )?;
    Ok(())
}

fn copy_file_at(
    client: &Client,
    api: &str,
    id: &str,
    name: &str,
    dest_parent: &str,
    token: &str,
) -> JobResult<()> {
    if id.is_empty()
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err("无效的云端文件 ID".into());
    }
    checked(
        client
            .post(format!("{api}/{id}/copy"))
            .bearer_auth(token)
            .query(&[("fields", "id,name"), ("supportsAllDrives", "true")])
            .json(&serde_json::json!({
                "name": name,
                "parents": [dest_parent]
            }))
            .send()?,
    )?;
    Ok(())
}

fn copy_folder_recursive(
    client: &Client,
    api: &str,
    folder_id: &str,
    name: &str,
    dest_parent: &str,
    token: &str,
) -> JobResult<()> {
    let created: serde_json::Value = checked(
        client
            .post(api)
            .bearer_auth(token)
            .json(&serde_json::json!({
                "name": name,
                "parents": [dest_parent],
                "mimeType": "application/vnd.google-apps.folder"
            }))
            .send()?,
    )?
    .json()?;
    let new_parent = created["id"].as_str().ok_or("缺少新目录 ID")?;
    let children = list_at(client, token, api, folder_id)?;
    for child in children {
        if child.is_dir {
            copy_folder_recursive(client, api, &child.id, &child.name, new_parent, token)?;
        } else {
            copy_file_at(client, api, &child.id, &child.name, new_parent, token)?;
        }
    }
    Ok(())
}

pub fn move_items(
    items: Vec<(String, String)>,
    source_folder: &str,
    dest_folder: &str,
) -> JobResult<()> {
    if items.is_empty() {
        return Ok(());
    }
    let system = uses_system_account();
    let (client, dest_id, token) = if system {
        let (id, tok) = resolve_system_folder(dest_folder)?;
        (shared_http()?, id, tok)
    } else {
        let (c, tok) = connection()?;
        (c, dest_folder.to_owned(), tok)
    };
    let source_id = if system {
        resolve_system_folder(source_folder)
            .map(|(id, _)| id)
            .unwrap_or_default()
    } else if source_folder.starts_with("view:") {
        String::new()
    } else {
        source_folder.to_owned()
    };
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(items.len().clamp(1, 6))
        .build()?;
    pool.install(|| {
        items.into_par_iter().try_for_each(|(raw_id, name)| {
            let drive_id = if system {
                resolve_system_target(&raw_id)
                    .map(|(id, _)| id)
                    .map_err(|e| format!("{name}：{e}"))?
            } else {
                raw_id
            };
            if drive_id == dest_id {
                return Err(format!("{name}：不能将文件夹移动到自身"));
            }
            move_at(&client, API, &drive_id, &source_id, &dest_id, &token)
                .map_err(|e| format!("{name}：{e}"))?;
            Ok::<(), String>(())
        })
    })
    .map_err(Into::into)
}

pub fn copy_items(items: Vec<(String, String, bool)>, dest_folder: &str) -> JobResult<()> {
    if items.is_empty() {
        return Ok(());
    }
    let system = uses_system_account();
    let (client, dest_id, token) = if system {
        let (id, tok) = resolve_system_folder(dest_folder)?;
        (shared_http()?, id, tok)
    } else {
        let (c, tok) = connection()?;
        (c, dest_folder.to_owned(), tok)
    };
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(items.len().clamp(1, 6))
        .build()?;
    pool.install(|| {
        items.into_par_iter().try_for_each(|(raw_id, name, is_dir)| {
            let drive_id = if system {
                resolve_system_target(&raw_id)
                    .map(|(id, _)| id)
                    .map_err(|e| format!("{name}：{e}"))?
            } else {
                raw_id
            };
            if is_dir {
                if drive_id == dest_id {
                    return Err(format!("{name}：不能将文件夹复制到自身"));
                }
                copy_folder_recursive(&client, API, &drive_id, &name, &dest_id, &token)
                    .map_err(|e| format!("{name}：{e}"))?;
            } else {
                copy_file_at(&client, API, &drive_id, &name, &dest_id, &token)
                    .map_err(|e| format!("{name}：{e}"))?;
            }
            Ok::<(), String>(())
        })
    })
    .map_err(Into::into)
}

fn restore_at(client: &Client, api: &str, id: &str, token: &str) -> JobResult<()> {
    if id.is_empty()
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err("无效的云端文件 ID".into());
    }
    let result: serde_json::Value = checked(
        client
            .patch(format!("{api}/{id}"))
            .bearer_auth(token)
            .query(&[("fields", "id,trashed"), ("supportsAllDrives", "true")])
            .json(&serde_json::json!({ "trashed": false }))
            .send()?,
    )?
    .json()?;
    if result["id"].as_str() != Some(id) || result["trashed"].as_bool() != Some(false) {
        return Err("Google 尚未确认已还原，请刷新后检查。".into());
    }
    Ok(())
}

fn delete_forever_at(client: &Client, api: &str, id: &str, token: &str) -> JobResult<()> {
    if id.is_empty()
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err("无效的云端文件 ID".into());
    }
    checked(
        client
            .delete(format!("{api}/{id}"))
            .bearer_auth(token)
            .query(&[("supportsAllDrives", "true")])
            .send()?,
    )?;
    Ok(())
}

fn empty_trash_at(client: &Client, api: &str, token: &str) -> JobResult<()> {
    checked(client.delete(format!("{api}/trash")).bearer_auth(token).send()?)?;
    Ok(())
}

pub fn restore_items(
    items: Vec<(String, String)>,
    on_done: impl Fn(String, String) + Sync,
) -> JobResult<()> {
    if items.is_empty() {
        return Ok(());
    }
    let system = uses_system_account();
    let client = shared_http()?;
    let oauth_token = if system { None } else { Some(connection()?.1) };
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(items.len().clamp(1, 6))
        .build()?;
    pool.install(|| {
        items.into_par_iter().try_for_each(|(raw_id, name)| {
            let (drive_id, token) = if system {
                resolve_system_target(&raw_id).map_err(|e| format!("{name}：{e}"))?
            } else {
                (raw_id.clone(), oauth_token.clone().unwrap())
            };
            restore_at(&client, API, &drive_id, &token).map_err(|e| format!("{name}：{e}"))?;
            on_done(raw_id, name);
            Ok::<(), String>(())
        })
    })
    .map_err(Into::into)
}

pub fn delete_forever_items(
    items: Vec<(String, String)>,
    on_done: impl Fn(String, String) + Sync,
) -> JobResult<()> {
    if items.is_empty() {
        return Ok(());
    }
    let system = uses_system_account();
    let client = shared_http()?;
    let oauth_token = if system { None } else { Some(connection()?.1) };
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(items.len().clamp(1, 6))
        .build()?;
    pool.install(|| {
        items.into_par_iter().try_for_each(|(raw_id, name)| {
            let (drive_id, token) = if system {
                resolve_system_target(&raw_id).map_err(|e| format!("{name}：{e}"))?
            } else {
                (raw_id.clone(), oauth_token.clone().unwrap())
            };
            delete_forever_at(&client, API, &drive_id, &token)
                .map_err(|e| format!("{name}：{e}"))?;
            on_done(raw_id, name);
            Ok::<(), String>(())
        })
    })
    .map_err(Into::into)
}

pub fn empty_trash() -> JobResult<()> {
    let (client, token, _) = special_view_auth()?;
    empty_trash_at(&client, API, &token)
}

pub fn trash(selected: &str) -> JobResult<()> {
    let (client, id, token) = if uses_system_account() {
        let (id, token) = resolve_system_target(selected)?;
        (shared_http()?, id, token)
    } else {
        let (client, token) = connection()?;
        (client, selected.to_owned(), token)
    };
    trash_at(&client, API, &id, &token)
}

pub fn trash_many(
    items: Vec<(String, String)>,
    on_trashed: impl Fn(String, String) + Sync,
) -> JobResult<()> {
    if items.is_empty() {
        return Ok(());
    }
    if items.len() == 1 {
        let (id, name) = items.into_iter().next().unwrap();
        trash(&id).map_err(|e| format!("{name}：{e}"))?;
        on_trashed(id, name);
        return Ok(());
    }
    let system = uses_system_account();
    let client = shared_http()?;
    let oauth_token = if system { None } else { Some(connection()?.1) };
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(items.len().clamp(1, 6))
        .build()?;
    pool.install(|| {
        items.into_par_iter().try_for_each(|(raw_id, name)| {
            let (drive_id, token) = if system {
                resolve_system_target(&raw_id).map_err(|e| format!("{name}：{e}"))?
            } else {
                (raw_id.clone(), oauth_token.clone().unwrap())
            };
            trash_at(&client, API, &drive_id, &token).map_err(|e| format!("{name}：{e}"))?;
            on_trashed(raw_id, name);
            Ok::<(), String>(())
        })
    })
    .map_err(Into::into)
}

fn trash_at(client: &Client, api: &str, id: &str, token: &str) -> JobResult<()> {
    if id.is_empty()
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err("无效的云端文件 ID".into());
    }
    let result: serde_json::Value = checked(
        client
            .patch(format!("{api}/{id}"))
            .bearer_auth(token)
            .query(&[("fields", "id,trashed"), ("supportsAllDrives", "true")])
            .json(&serde_json::json!({"trashed":true}))
            .send()?,
    )?
    .json()?;
    if result["id"].as_str() != Some(id) || result["trashed"].as_bool() != Some(true) {
        return Err("Google 尚未确认已移到回收站，请刷新后检查。".into());
    }
    Ok(())
}

struct UploadNode {
    path: PathBuf,
    children: Option<Vec<UploadNode>>,
}

impl UploadNode {
    fn scan(
        path: PathBuf,
        total: &mut usize,
        bytes: &mut u64,
        cancel: &gio::Cancellable,
    ) -> JobResult<Self> {
        ensure_active(cancel)?;
        let meta = path.symlink_metadata()?;
        let kind = meta.file_type();
        let children = if kind.is_file() {
            *total += 1;
            *bytes += meta.len();
            None
        } else if kind.is_dir() {
            let mut children = Vec::new();
            for entry in path.read_dir()? {
                children.push(Self::scan(entry?.path(), total, bytes, cancel)?);
            }
            Some(children)
        } else {
            return Err(format!("不支持符号链接或特殊文件：{}", path.display()).into());
        };
        Ok(Self { path, children })
    }
}

pub(crate) fn ensure_active(cancel: &gio::Cancellable) -> JobResult<()> {
    if cancel.is_cancelled() {
        Err("传输已取消".into())
    } else {
        Ok(())
    }
}

pub fn upload_paths(
    folder: &str,
    paths: Vec<PathBuf>,
    events: &Sender<Event>,
    cancel: &gio::Cancellable,
) -> JobResult<()> {
    let mut total = 0;
    let mut bytes = 0;
    let nodes = paths
        .into_iter()
        .map(|p| UploadNode::scan(p, &mut total, &mut bytes, cancel))
        .collect::<JobResult<Vec<_>>>()?;
    let _ = events.send(Event::UploadSize(bytes));
    let _ = events.send(Event::UploadCount(0, total));
    let (c, t, parent) = if uses_system_account() {
        let (id, token) = resolve_system_folder(folder)?;
        (shared_http()?, token, id)
    } else {
        let (c, t) = connection()?;
        (c, t, folder.to_owned())
    };
    let existing = list_at(&c, &t, API, &parent)?;
    for node in &nodes {
        check_upload_name(&existing, upload_name(&node.path)?)?;
    }
    send_batch(&c, &t, &parent, &nodes, total, events, cancel)
}

fn send_batch(
    c: &Client,
    t: &str,
    parent: &str,
    nodes: &[UploadNode],
    total: usize,
    events: &Sender<Event>,
    cancel: &gio::Cancellable,
) -> JobResult<()> {
    let batch = UploadBatch {
        client: c,
        token: t,
        events,
        start: Instant::now(),
        counts: Mutex::new((0, 0)),
        throttler: Mutex::new(ProgressThrottler::new(Duration::from_millis(100))),
        total,
        limit: parallel::Limit::new(),
        stopped: AtomicBool::new(false),
        cancel,
    };
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(parallel::MAX.min(total.max(1)))
        .build()?;
    pool.install(|| batch.children(parent, nodes))
        .map_err(Into::into)
}

fn check_upload_name(existing: &[Entry], name: &str) -> JobResult<()> {
    if existing.iter().any(|entry| entry.name == name) {
        return Err(format!("Google Drive 当前目录已有同名项目：{name}").into());
    }
    Ok(())
}

fn upload_name(path: &Path) -> JobResult<&str> {
    path.file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| "无效文件名".into())
}

struct UploadBatch<'a> {
    client: &'a Client,
    token: &'a str,
    events: &'a Sender<Event>,
    start: Instant,
    counts: Mutex<(u64, usize)>,
    throttler: Mutex<ProgressThrottler>,
    total: usize,
    limit: parallel::Limit,
    stopped: AtomicBool,
    cancel: &'a gio::Cancellable,
}
impl UploadBatch<'_> {
    fn request(
        &self,
        request: reqwest::blocking::RequestBuilder,
        bytes: u64,
    ) -> JobResult<Response> {
        for attempt in 0..4 {
            let permit = self
                .limit
                .enter(|| self.cancel.is_cancelled() || self.stopped.load(Ordering::Acquire))
                .ok_or("上传队列已停止")?;
            let response = request.try_clone().ok_or("请求无法重放")?.send()?;
            let status = response.status().as_u16();
            if response.status().is_success() || status == 308 {
                permit.success(bytes);
                return Ok(response);
            }
            if status != 403 && status != 429 {
                return checked(response);
            }
            let retry = response
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0);
            let error = response.json::<serde_json::Value>().unwrap_or_default();
            let limited = status == 429
                || error
                    .pointer("/error/errors")
                    .and_then(|v| v.as_array())
                    .is_some_and(|a| {
                        a.iter().any(|e| {
                            matches!(
                                e["reason"].as_str(),
                                Some("userRateLimitExceeded" | "rateLimitExceeded")
                            )
                        })
                    });
            let message = error
                .pointer("/error/message")
                .and_then(|v| v.as_str())
                .unwrap_or("请求失败");
            if !limited || attempt == 3 || retry > 60 {
                return Err(format!("Google {status}: {message}").into());
            }
            permit.throttle(Duration::from_secs(retry.max(1 << attempt)));
        }
        unreachable!()
    }
    fn children(&self, parent: &str, nodes: &[UploadNode]) -> Result<(), String> {
        nodes.par_iter().try_for_each(|node| {
            if self.stopped.load(Ordering::Acquire) {
                return Ok(());
            }
            self.send(parent, node).map_err(|e| {
                self.stopped.store(true, Ordering::Release);
                format!("{}：{e}", node.path.display())
            })
        })
    }
    fn advance(&self, bytes: u64, complete: bool) {
        let mut counts = self.counts.lock().unwrap();
        counts.0 += bytes;
        let finished_all = complete && counts.1 + 1 >= self.total;
        if self
            .throttler
            .lock()
            .unwrap()
            .should_emit(Instant::now(), finished_all)
        {
            progress(self.events, counts.0, self.start);
        }
        if complete {
            counts.1 += 1;
            let _ = self.events.send(Event::UploadCount(counts.1, self.total));
        }
    }
    fn send(&self, folder: &str, node: &UploadNode) -> JobResult<()> {
        ensure_active(self.cancel)?;
        let path = &node.path;
        let Some(children) = &node.children else {
            return self.file(folder, path);
        };
        let name = upload_name(path)?;
        let item:serde_json::Value=self.request(self.client.post(API).bearer_auth(self.token)
        .json(&serde_json::json!({"name":name,"parents":[folder],"mimeType":"application/vnd.google-apps.folder"})),0)?.json()?;
        let child = item["id"].as_str().ok_or("缺少新目录 ID")?;
        self.children(child, children).map_err(Into::into)
    }
    fn file(&self, folder: &str, path: &Path) -> JobResult<()> {
        let c = self.client;
        let t = self.token;
        let mut file = File::open(path)?;
        let size = file.metadata()?.len();
        let name = path
            .file_name()
            .and_then(|v| v.to_str())
            .ok_or("无效文件名")?;
        if size <= 5_000_000 {
            let boundary = random()?;
            let mut body = Vec::with_capacity(size as usize + 512);
            write!(body,"--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n{}\r\n--{boundary}\r\nContent-Type: application/octet-stream\r\n\r\n",serde_json::json!({"name":name,"parents":[folder]}))?;
            let actual = std::io::copy(&mut file.take(size + 1), &mut body)?;
            if actual != size {
                return Err("上传期间源文件大小发生变化".into());
            }
            write!(body, "\r\n--{boundary}--\r\n")?;
            self.request(
                c.post("https://www.googleapis.com/upload/drive/v3/files?uploadType=multipart")
                    .bearer_auth(t)
                    .header(
                        "Content-Type",
                        format!("multipart/related; boundary={boundary}"),
                    )
                    .body(body),
                actual,
            )?;
            self.advance(actual, true);
            return Ok(());
        }
        let res = self.request(
            c.post("https://www.googleapis.com/upload/drive/v3/files?uploadType=resumable")
                .bearer_auth(&t)
                .header("X-Upload-Content-Length", size)
                .json(&serde_json::json!({"name":name,"parents":[folder]})),
            0,
        )?;
        let url = Url::parse(
            res.headers()
                .get("location")
                .ok_or("缺少上传会话")?
                .to_str()?,
        )?;
        if url.scheme() != "https"
            || !url
                .host_str()
                .is_some_and(|h| h.ends_with(".googleapis.com"))
        {
            return Err("无效上传地址".into());
        }

        let mut offset = 0;
        let mut buf = vec![0u8; 8 * 1024 * 1024];
        loop {
            ensure_active(self.cancel)?;
            let n = (size - offset).min(buf.len() as u64) as usize;
            file.read_exact(&mut buf[..n])?;
            let mut req = c.put(url.clone()).bearer_auth(&t).body(buf[..n].to_vec());
            if n > 0 {
                req = req.header(
                    "Content-Range",
                    format!("bytes {}-{}/{}", offset, offset + n as u64 - 1, size),
                )
            }
            let res = self.request(req, n as u64)?;
            offset += n as u64;
            if res.status().as_u16() == 308 {
                let expected = format!("bytes=0-{}", offset.saturating_sub(1));
                if offset >= size
                    || res.headers().get("range").and_then(|v| v.to_str().ok())
                        != Some(expected.as_str())
                {
                    return Err("上传进度未确认，请刷新目录后重试".into());
                }
            } else {
                checked(res)?;
                if offset != size {
                    return Err("服务提前结束上传".into());
                }
                self.advance(n as u64, true);
                return Ok(());
            }
            self.advance(n as u64, false);
        }
    }
}
pub fn download_cancellable(
    id: &str,
    mime: &str,
    checksum: Option<&str>,
    path: &Path,
    events: &Sender<Event>,
    cancel: &gio::Cancellable,
) -> JobResult<()> {
    ensure_active(cancel)?;
    if let Some(digest) = checksum {
        if let Some(bytes) = crate::content_cache::get(id, digest) {
            std::fs::write(path, &*bytes)?;
            progress(events, bytes.len() as u64, Instant::now());
            return Ok(());
        }
    }
    let start = Instant::now();
    let session = DownloadSession::new()?;
    session.fetch(
        id,
        mime,
        path,
        &mut |bytes| progress(events, bytes, start),
        cancel,
    )?;
    if let Some(digest) = checksum {
        crate::content_cache::remember(id, digest, path);
    }
    Ok(())
}

fn system_file_identity(uri: &str) -> Option<(&str, &str)> {
    let (account, path) = uri.strip_prefix("google-drive://")?.split_once('/')?;
    let id = path.rsplit('/').next()?;
    if account.is_empty()
        || id.is_empty()
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return None;
    }
    Some((account, id))
}

pub(crate) struct DownloadSession {
    limit: parallel::Limit,
    client: reqwest::Client,
    runtime: &'static tokio::runtime::Runtime,
    system: bool,
    grants: Mutex<std::collections::HashMap<String, (String, Instant)>>,
}
impl DownloadSession {
    pub fn new() -> JobResult<Self> {
        Ok(Self {
            limit: parallel::Limit::with_initial(12),
            client: shared_async_http()?,
            runtime: shared_runtime()?,
            system: uses_system_account(),
            grants: Mutex::default(),
        })
    }

    fn cancellable<T>(
        &self,
        cancel: &gio::Cancellable,
        work: impl std::future::Future<Output = JobResult<T>>,
    ) -> JobResult<T> {
        let (send, signal) = tokio::sync::oneshot::channel();
        let handler = cancel.connect_cancelled(move |_| {
            let _ = send.send(());
        });
        let result = self.runtime.block_on(async {
            tokio::select! {
                biased;
                _=signal=>Err("下载已取消".into()),
                result=work=>result,
            }
        });
        if let Some(handler) = handler {
            cancel.disconnect_cancelled(handler);
        }
        result
    }

    fn token(&self, account: &str, uri: &str) -> JobResult<String> {
        let mut grants = self.grants.lock().unwrap();
        if let Some((token, expires)) = grants.get(account) {
            if *expires > Instant::now() {
                return Ok(token.clone());
            }
        }
        let (token, lifetime) = if self.system {
            crate::system_drive::account_grant(uri)?
        } else {
            (connection()?.1, 60)
        };
        let ttl = Duration::from_secs(lifetime.saturating_sub(10).clamp(0, 300) as u64);
        grants.insert(account.to_owned(), (token.clone(), Instant::now() + ttl));
        Ok(token)
    }
    // List each level together so cold GVfs caches do not cost one round trip per folder.
    pub fn directory_index(
        &self,
        root: &str,
        cancel: &gio::Cancellable,
    ) -> JobResult<std::collections::HashMap<String, Vec<Entry>>> {
        use std::collections::HashMap;
        #[derive(Deserialize)]
        struct Capabilities {
            #[serde(rename = "canDownload")]
            can_download: bool,
        }
        #[derive(Deserialize)]
        struct Child {
            #[serde(flatten)]
            item: Item,
            parents: Vec<String>,
            #[serde(rename = "sha256Checksum")]
            checksum: Option<String>,
            capabilities: Option<Capabilities>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Children {
            files: Vec<Child>,
            next_page_token: Option<String>,
        }
        let (account, root_id) = if self.system {
            system_file_identity(root).ok_or("虚拟目录")?
        } else {
            ("", root)
        };
        let token = self.token(account, root)?;
        let mut index = HashMap::new();
        let mut parents = vec![(root_id.to_owned(), root.to_owned())];
        while !parents.is_empty() {
            let mut next = Vec::new();
            for group in parents.chunks(32) {
                let locations: HashMap<_, _> =
                    group.iter().map(|(id, path)| (id.as_str(), path)).collect();
                let q = group
                    .iter()
                    .map(|(id, _)| format!("'{}' in parents", id.replace('\'', "\\\'")))
                    .collect::<Vec<_>>()
                    .join(" or ");
                let mut page = None;
                for (_, path) in group {
                    index.insert(path.clone(), Vec::new());
                }
                loop {
                    ensure_active(cancel)?;
                    let mut req = self.client.get(API).bearer_auth(&token).query(&[
                        ("q", format!("({q}) and trashed = false")),
                        (
                            "fields",
                            "nextPageToken,files(id,name,mimeType,size,parents,sha256Checksum,capabilities/canDownload)".into(),
                        ),
                        ("pageSize", "1000".into()),
                    ]);
                    if let Some(cursor) = page {
                        req = req.query(&[("pageToken", cursor)]);
                    }
                    let result: Children = self.cancellable(cancel, async {
                        Ok(req.send().await?.error_for_status()?.json().await?)
                    })?;
                    for child in result.files {
                        let checksum = child
                            .checksum
                            .filter(|_| child.capabilities.is_some_and(|c| c.can_download));
                        let f = child.item;
                        if self.system
                            && f.mime_type.starts_with("application/vnd.google-apps.")
                            && f.mime_type != "application/vnd.google-apps.folder"
                        {
                            return Err("此目录需要系统导出或快捷方式处理".into());
                        }
                        for parent in child.parents {
                            if let Some(path) = locations.get(parent.as_str()) {
                                let id = if self.system {
                                    format!("{}/{}", path.trim_end_matches('/'), f.id)
                                } else {
                                    f.id.clone()
                                };
                                let is_dir = f.mime_type == "application/vnd.google-apps.folder";
                                if is_dir {
                                    next.push((f.id.clone(), id.clone()));
                                }
                                index.get_mut(*path).unwrap().push(Entry {
                                    checksum: checksum.clone(),
                                    id,
                                    name: f.name.clone(),
                                    mime: f.mime_type.clone(),
                                    size: f
                                        .size
                                        .as_ref()
                                        .and_then(|s| s.parse().ok())
                                        .unwrap_or(-1),
                                    modified: 0,
                                    is_dir,
                                });
                            }
                        }
                    }
                    page = result.next_page_token;
                    if page.is_none() {
                        break;
                    }
                }
            }
            parents = next;
        }
        Ok(index)
    }
    fn system_fetch(
        &self,
        uri: &str,
        path: &Path,
        report: &mut dyn FnMut(u64),
        cancel: &gio::Cancellable,
    ) -> JobResult<()> {
        let permit = self
            .limit
            .enter(|| cancel.is_cancelled())
            .ok_or("下载已取消")?;
        crate::system_drive::download_reporting(uri, path, report, cancel)?;
        permit.success(path.metadata()?.len());
        Ok(())
    }

    pub fn fetch(
        &self,
        uri: &str,
        mime: &str,
        path: &Path,
        report: &mut dyn FnMut(u64),
        cancel: &gio::Cancellable,
    ) -> JobResult<()> {
        ensure_active(cancel)?;
        let (account, id) = if self.system {
            if let Some(parts) = system_file_identity(uri)
                .filter(|_| !mime.starts_with("application/vnd.google-apps."))
            {
                parts
            } else {
                return self.system_fetch(uri, path, report, cancel);
            }
        } else {
            ("", uri)
        };
        let endpoint = if mime.starts_with("application/vnd.google-apps.") {
            format!("{API}/{id}/export?mimeType=application%2Fpdf")
        } else {
            format!("{API}/{id}?alt=media")
        };
        let token = match self.token(account, uri) {
            Ok(t) => t,
            Err(_) if self.system => return self.system_fetch(uri, path, report, cancel),
            Err(e) => return Err(e),
        };
        let mut attempt = 0u32;
        let (permit, response) = loop {
            let permit = self
                .limit
                .enter(|| cancel.is_cancelled())
                .ok_or("下载已取消")?;
            let request = self.client.get(&endpoint).bearer_auth(&token);
            let result = self.cancellable(cancel, async { Ok(request.send().await?) });
            let response = match result {
                Ok(response) => response,
                Err(error)
                    if attempt < 3
                        && error
                            .downcast_ref::<reqwest::Error>()
                            .is_some_and(|e| e.is_timeout() || e.is_connect()) =>
                {
                    permit.throttle(Duration::from_secs(1 << attempt));
                    attempt += 1;
                    continue;
                }
                Err(error) => return Err(error),
            };
            let status = response.status().as_u16();
            if status != 403 && status != 429 {
                break (permit, response);
            }
            let retry = response
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0);
            let error = self.cancellable(cancel, async {
                Ok(response
                    .json::<serde_json::Value>()
                    .await
                    .unwrap_or_default())
            })?;
            if status == 403
                && !error
                    .pointer("/error/errors")
                    .and_then(|v| v.as_array())
                    .is_some_and(|a| {
                        a.iter().any(|e| {
                            matches!(
                                e["reason"].as_str(),
                                Some("rateLimitExceeded" | "userRateLimitExceeded")
                            )
                        })
                    })
            {
                if self.system {
                    drop(permit);
                    return self.system_fetch(uri, path, report, cancel);
                }
                return Err(format!(
                    "Google 403: {}",
                    error
                        .pointer("/error/message")
                        .and_then(|m| m.as_str())
                        .unwrap_or("下载失败")
                )
                .into());
            }
            if attempt >= 3 || retry > 60 {
                return Err(format!("Google {status}：下载请求受到限流，请稍后重试").into());
            }
            permit.throttle(Duration::from_secs(retry.max(1 << attempt)));
            attempt += 1;
        };
        if response.status().as_u16() == 401 {
            self.grants.lock().unwrap().remove(account);
        }
        if self.system && !response.status().is_success() {
            drop(permit);
            return self.system_fetch(uri, path, report, cancel);
        }
        self.cancellable(cancel, async {
            let mut input = response.error_for_status()?;
            let mut out = std::io::BufWriter::new(File::create(path)?);
            let mut last = Instant::now();
            let mut total = 0;
            while let Some(chunk) = input.chunk().await? {
                ensure_active(cancel)?;
                out.write_all(&chunk)?;
                total += chunk.len() as u64;
                if last.elapsed() >= Duration::from_millis(300) {
                    report(total);
                    last = Instant::now();
                }
            }
            out.flush()?;
            report(total);
            permit.success(total);
            Ok(())
        })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cancel_interrupts_a_pending_download_request() {
        let session = DownloadSession::new().unwrap();
        let cancel = gio::Cancellable::new();
        let other = cancel.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let canceller = std::thread::spawn(move || {
            rx.recv().unwrap();
            other.cancel();
        });
        let result: JobResult<()> = session.cancellable(&cancel, async {
            tx.send(()).unwrap();
            std::future::pending().await
        });
        canceller.join().unwrap();
        assert!(result.is_err());
    }
    #[test]
    fn ordinary_files_share_only_their_accounts_download_session() {
        assert_eq!(
            system_file_identity("google-drive://a@b/root/abc-_"),
            Some(("a@b", "abc-_"))
        );
        assert_eq!(
            system_file_identity("google-drive://c@d/root/abc-_"),
            Some(("c@d", "abc-_"))
        );
        assert_eq!(system_file_identity("google-drive://a@b/"), None);
        assert_eq!(system_file_identity("file:///tmp/example"), None);
    }
    #[test]
    fn folder_retry_checks_only_live_children_of_destination() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/files", server.local_addr().unwrap());
        let worker = std::thread::spawn(move || {
            for files in [
                serde_json::json!([]),
                serde_json::json!([{"name":"same","id":"other-id","mimeType":"application/vnd.google-apps.folder"}]),
            ] {
                let (mut stream, _) = server.accept().unwrap();
                let mut request = String::new();
                BufReader::new(&stream).read_line(&mut request).unwrap();
                let target = Url::parse(&format!(
                    "http://localhost{}",
                    request.split_whitespace().nth(1).unwrap()
                ))
                .unwrap();
                assert!(target
                    .query_pairs()
                    .any(|(k, v)| k == "q" && v == "'parent-id' in parents and trashed = false"));
                let body = serde_json::json!({"files":files}).to_string();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .unwrap();
            }
        });
        let client = Client::builder().no_proxy().build().unwrap();
        check_upload_name(
            &list_at(&client, "fixture", &url, "parent-id").unwrap(),
            "same",
        )
        .unwrap();
        assert!(check_upload_name(
            &list_at(&client, "fixture", &url, "parent-id").unwrap(),
            "same"
        )
        .is_err());
        worker.join().unwrap();
    }
    #[test]
    fn trash_sets_flag_and_requires_remote_confirmation() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let api = format!("http://{}/files", server.local_addr().unwrap());
        let worker = std::thread::spawn(move || {
            for trashed in [true, false] {
                let (mut stream, _) = server.accept().unwrap();
                let mut reader = BufReader::new(&stream);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                assert!(line.starts_with("PATCH /files/id123?"));
                let mut length = 0;
                loop {
                    line.clear();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" {
                        break;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                assert_eq!(
                    serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
                    serde_json::json!({"trashed":true})
                );
                let response = serde_json::json!({"id":"id123","trashed":trashed}).to_string();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    response.len(),
                    response
                )
                .unwrap();
            }
        });
        let client = Client::builder().no_proxy().build().unwrap();
        assert!(trash_at(&client, &api, "id123", "fixture").is_ok());
        assert!(trash_at(&client, &api, "id123", "fixture").is_err());
        worker.join().unwrap();
    }
    #[test]
    fn listing_uses_token_and_paginates_by_id() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/files", server.local_addr().unwrap());
        let worker = std::thread::spawn(move || {
            for page in 0..2 {
                let (mut stream, _) = server.accept().unwrap();
                let mut reader = BufReader::new(&stream);
                let mut headers = String::new();
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" {
                        break;
                    }
                    headers.push_str(&line)
                }
                assert!(headers
                    .to_lowercase()
                    .contains("authorization: bearer fixture"));
                assert_eq!(headers.contains("pageToken=next"), page == 1);
                let json = if page == 0 {
                    r#"{"files":[{"id":"f","name":"X","size":"2","mimeType":"text/plain"}],"nextPageToken":"next"}"#
                } else {
                    r#"{"files":[{"id":"d","name":"X","mimeType":"application/vnd.google-apps.folder"}]}"#
                };
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    json.len(),
                    json
                )
                .unwrap();
            }
        });
        let files = list_at(
            &Client::builder().no_proxy().build().unwrap(),
            "fixture",
            &url,
            "root",
        )
        .unwrap();
        worker.join().unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].id, "d");
        assert_eq!(files[1].size, 2);
    }

    #[test]
    fn progress_throttler_coalesces_bursts_and_flushes_forced_updates() {
        let mut throttler = ProgressThrottler::new(Duration::from_millis(100));
        let t0 = Instant::now();
        assert!(throttler.should_emit(t0, false));
        assert!(!throttler.should_emit(t0 + Duration::from_millis(20), false));
        assert!(!throttler.should_emit(t0 + Duration::from_millis(99), false));
        assert!(throttler.should_emit(t0 + Duration::from_millis(100), false));
        assert!(throttler.should_emit(t0 + Duration::from_millis(110), true));
    }

    #[test]
    fn download_sessions_reuse_shared_runtime_and_cache_hits() {
        let s1 = DownloadSession::new().unwrap();
        let s2 = DownloadSession::new().unwrap();
        assert!(std::ptr::eq(s1.runtime, s2.runtime));

        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("src");
        let dst = temp.path().join("dst");
        fs::write(&src, b"cached-preview-body").unwrap();
        let digest = format!("{:x}", Sha256::digest(b"cached-preview-body"));
        crate::content_cache::remember("preview-cache-id", &digest, &src);

        let (tx, _rx) = std::sync::mpsc::channel();
        let cancel = gio::Cancellable::new();
        download_cancellable(
            "preview-cache-id",
            "text/plain",
            Some(&digest),
            &dst,
            &tx,
            &cancel,
        )
        .unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"cached-preview-body");
    }

    #[test]
    fn move_and_copy_hit_expected_drive_endpoints() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let api = format!("http://{}/files", server.local_addr().unwrap());
        let worker = std::thread::spawn(move || {
            // 1) PATCH move
            {
                let (mut stream, _) = server.accept().unwrap();
                let mut reader = BufReader::new(&stream);
                let mut req_line = String::new();
                reader.read_line(&mut req_line).unwrap();
                assert!(req_line.starts_with("PATCH /files/file1?"));
                assert!(req_line.contains("addParents=dst1"));
                assert!(req_line.contains("removeParents=src1"));
                let body = r#"{"id":"file1","parents":["dst1"]}"#;
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .unwrap();
            }
            // 2) POST copy
            {
                let (mut stream, _) = server.accept().unwrap();
                let mut reader = BufReader::new(&stream);
                let mut req_line = String::new();
                reader.read_line(&mut req_line).unwrap();
                assert!(req_line.starts_with("POST /files/file1/copy?"));
                let body = r#"{"id":"file2","name":"demo.zip"}"#;
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .unwrap();
            }
        });
        let client = Client::builder().no_proxy().build().unwrap();
        move_at(&client, &api, "file1", "src1", "dst1", "tok").unwrap();
        copy_file_at(&client, &api, "file1", "demo.zip", "dst1", "tok").unwrap();
        worker.join().unwrap();
    }

    #[test]
    fn trash_restore_delete_and_empty_hit_expected_endpoints() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let api = format!("http://{}/files", server.local_addr().unwrap());
        let worker = std::thread::spawn(move || {
            // 1) PATCH restore (trashed: false)
            {
                let (mut stream, _) = server.accept().unwrap();
                let mut reader = BufReader::new(&stream);
                let mut req_line = String::new();
                reader.read_line(&mut req_line).unwrap();
                assert!(req_line.starts_with("PATCH /files/t1?"));
                let body = r#"{"id":"t1","trashed":false}"#;
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .unwrap();
            }
            // 2) DELETE forever
            {
                let (mut stream, _) = server.accept().unwrap();
                let mut reader = BufReader::new(&stream);
                let mut req_line = String::new();
                reader.read_line(&mut req_line).unwrap();
                assert!(req_line.starts_with("DELETE /files/t1?"));
                write!(stream, "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n").unwrap();
            }
            // 3) DELETE empty trash
            {
                let (mut stream, _) = server.accept().unwrap();
                let mut reader = BufReader::new(&stream);
                let mut req_line = String::new();
                reader.read_line(&mut req_line).unwrap();
                assert!(req_line.starts_with("DELETE /files/trash "));
                write!(stream, "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n").unwrap();
            }
        });
        let client = Client::builder().no_proxy().build().unwrap();
        restore_at(&client, &api, "t1", "tok").unwrap();
        delete_forever_at(&client, &api, "t1", "tok").unwrap();
        empty_trash_at(&client, &api, "tok").unwrap();
        worker.join().unwrap();
    }
}

#[cfg(test)]
mod publisher_login_tests {
    use super::*;
    #[test]
    fn publisher_identity_takes_precedence_over_stale_local_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("client.json");
        assert!(desktop_client(b"", &path).is_err());
        fs::write(
            &path,
            br#"{"installed":{"client_id":"old","client_secret":"fixture"}}"#,
        )
        .unwrap();
        assert_eq!(
            desktop_client(
                br#"{"installed":{"client_id":"new","client_secret":"fixture"}}"#,
                &path
            )
            .unwrap()
            .client_id,
            "new"
        );
        assert_eq!(desktop_client(b"", &path).unwrap().client_id, "old");
    }
}

#[cfg(test)]
mod upload_count_tests {
    use super::*;
    #[test]
    fn parallel_completions_keep_one_ordered_file_and_byte_count() {
        let client = Client::new();
        let (tx, rx) = std::sync::mpsc::channel();
        let batch = UploadBatch {
            client: &client,
            token: "",
            events: &tx,
            start: Instant::now(),
            counts: Mutex::new((0, 0)),
            throttler: Mutex::new(ProgressThrottler::new(Duration::from_millis(100))),
            total: 48,
            cancel: &gio::Cancellable::new(),
            limit: parallel::Limit::new(),
            stopped: AtomicBool::new(false),
        };
        rayon::ThreadPoolBuilder::new()
            .num_threads(12)
            .build()
            .unwrap()
            .install(|| {
                (0..48).into_par_iter().for_each(|_| {
                    batch.advance(7, false);
                    batch.advance(3, true);
                })
            });
        assert_eq!(*batch.counts.lock().unwrap(), (480, 48));
        let completed: Vec<_> = rx
            .try_iter()
            .filter_map(|event| match event {
                Event::UploadCount(done, total) => Some((done, total)),
                _ => None,
            })
            .collect();
        assert_eq!(completed, (1..=48).map(|n| (n, 48)).collect::<Vec<_>>());
    }
    #[test]
    fn counts_all_selected_files_and_keeps_empty_folders() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("nested");
        fs::create_dir_all(folder.join("empty")).unwrap();
        fs::write(folder.join("zero"), []).unwrap();
        let single = temp.path().join("single");
        fs::write(&single, b"abc").unwrap();
        let mut total = 0;
        let mut bytes = 0;
        let cancel = gio::Cancellable::new();
        let tree = UploadNode::scan(folder, &mut total, &mut bytes, &cancel).unwrap();
        assert_eq!(tree.children.unwrap().len(), 2);
        UploadNode::scan(single.clone(), &mut total, &mut bytes, &cancel).unwrap();
        assert_eq!(bytes, 3);
        cancel.cancel();
        assert!(UploadNode::scan(single, &mut total, &mut bytes, &cancel).is_err());
        assert_eq!(total, 2);
    }
}
