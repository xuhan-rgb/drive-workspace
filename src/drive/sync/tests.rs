
use super::*;

#[test]
fn only_propagate_one_sided_edits() {
    use Action::*;
    let b = Some("original");
    let a = Some("edited");
    assert_eq!(decide(a, None, None), Upload);
    assert_eq!(decide(None, a, None), Download);
    assert_eq!(decide(a, a, b), Equal);
    assert_eq!(decide(a, b, b), Upload);
    assert_eq!(decide(b, a, b), Download);
    assert_eq!(decide(a, Some("other"), b), Conflict);
    assert_eq!(decide(a, b, None), Conflict);
}

#[test]
fn never_recreate_or_propagate_deletions() {
    let b = Some("original");
    assert_eq!(decide(b, None, b), Action::Conflict);
    assert_eq!(decide(None, b, b), Action::Conflict);
}

fn pair(local: &Path) -> Pair {
    let meta = local.metadata().unwrap();
    Pair {
        local: local.into(),
        folder: "D".into(),
        label: "test".into(),
        account: "user@test".into(),
        paused: false,
        owner: "U".into(),
        root: "D".into(),
        device: meta.dev(),
        inode: meta.ino(),
        files: BTreeMap::new(),
    }
}

fn digest(s: &str) -> String {
    format!("{:x}", Sha256::digest(s.as_bytes()))
}
fn entry(id: &str, name: &str, content: &str) -> serde_json::Value {
    serde_json::json!({"id":id,"name":name,"mimeType":"text/plain","sha256Checksum":digest(content)})
}

fn run(
    pair: &mut Pair,
    files: Vec<serde_json::Value>,
    replies: &[&str],
) -> (JobResult<Report>, Vec<String>) {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = server.local_addr().unwrap();
    let host = format!("http://{addr}");
    let mut script = vec![
        r#"{"user":{"permissionId":"U","emailAddress":"user@test"}}"#.to_string(),
        serde_json::json!({"id":"D","mimeType":FOLDER,"trashed":false}).to_string(),
        serde_json::json!({"files":files}).to_string(),
    ];
    script.extend(replies.iter().map(|s| s.to_string()));
    let worker = std::thread::spawn(move || {
        let mut requests = Vec::new();
        for body in script {
            let (mut stream, _) = server.accept().unwrap();
            let mut reader = BufReader::new(&stream);
            let mut headers = String::new();
            let mut len = 0;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 {
                    return requests;
                }
                if line == "\r\n" {
                    break;
                }
                if let Some(n) = line.to_lowercase().strip_prefix("content-length:") {
                    len = n.trim().parse().unwrap();
                }
                headers.push_str(&line);
            }
            let mut data = vec![0; len];
            reader.read_exact(&mut data).unwrap();
            headers.push_str(&String::from_utf8_lossy(&data));
            requests.push(headers);
            let status = if body == "unavailable" {
                "503 Unavailable"
            } else {
                "200 OK"
            };
            write!(stream, "HTTP/1.1 {status}\r\nETag: \"v1\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body).unwrap();
        }
        requests
    });
    let remote = Remote {
        host: &host,
        client: Client::builder().no_proxy().build().unwrap(),
        token: "fake-access-token".into(),
        cancel: &gio::Cancellable::new(),
    };
    let result = pair.reconcile(&remote);
    let _ = std::net::TcpStream::connect(addr);
    (result, worker.join().unwrap())
}

#[test]
fn first_sync_then_restart_does_not_transfer_unchanged_files() {
    let local = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let mut p = pair(local.path());
    fs::write(p.local.join("a"), "abc").unwrap();
    let a = entry("A", "a", "abc");
    let b = entry("B", "b", "def");
    let (res, req) = run(&mut p, vec![b.clone()], &[&a.to_string(), "def"]);
    let report = res.unwrap();
    assert_eq!((report.uploaded, report.downloaded), (1, 1));
    assert!(req[3].starts_with("POST /upload/drive/v3/files?"));
    assert!(req[3].contains("abc"));
    assert!(req[4].starts_with("GET /drive/v3/files/B?"));
    assert_eq!(fs::read(p.local.join("b")).unwrap(), b"def");
    p.save_in(config.path()).unwrap();
    let json = fs::read_to_string(config.path().join("sync.json")).unwrap();
    assert!(!json.contains("fake-access-token"));
    let mut restored: Pair = serde_json::from_str(&json).unwrap();
    let (res, req) = run(&mut restored, vec![a, b], &[]);
    assert_eq!(res.unwrap().conflicts, 0);
    assert_eq!(req.len(), 3);
}

#[test]
fn both_edit_conflict_and_deleted_file_do_not_write() {
    let d = tempfile::tempdir().unwrap();
    let mut p = pair(d.path());
    fs::write(p.local.join("a"), "v1").unwrap();
    run(&mut p, vec![entry("A", "a", "v1")], &[]).0.unwrap();
    fs::write(p.local.join("a"), "v2").unwrap();
    let (res, req) = run(&mut p, vec![entry("A", "a", "other")], &[]);
    assert_eq!(res.unwrap().conflicts, 1);
    assert_eq!(req.len(), 3);
    assert_eq!(fs::read(p.local.join("a")).unwrap(), b"v2");
    assert_eq!(run(&mut p, vec![], &[]).0.unwrap().conflicts, 1);
    fs::remove_file(p.local.join("a")).unwrap();
    assert_eq!(
        run(&mut p, vec![entry("A", "a", "v1")], &[])
            .0
            .unwrap()
            .conflicts,
        1
    );
    assert!(!p.local.join("a").exists());
}

#[test]
fn remote_edit_and_corruption_keep_last_good_file() {
    let d = tempfile::tempdir().unwrap();
    let mut p = pair(d.path());
    fs::write(p.local.join("a"), "v1").unwrap();
    run(&mut p, vec![entry("A", "a", "v1")], &[]).0.unwrap();
    for bad in ["damaged", "unavailable"] {
        assert!(run(&mut p, vec![entry("A", "a", "v2")], &[bad]).0.is_err());
        assert_eq!(fs::read(p.local.join("a")).unwrap(), b"v1");
        assert_eq!(p.files["a"].digest, Some(digest("v1")));
    }
    run(&mut p, vec![entry("A", "a", "v2")], &["v2"]).0.unwrap();
    assert_eq!(fs::read(p.local.join("a")).unwrap(), b"v2");
}

#[test]
fn local_edit_is_conditional_and_rechecked() {
    let d = tempfile::tempdir().unwrap();
    let mut p = pair(d.path());
    fs::write(p.local.join("a"), "old").unwrap();
    run(&mut p, vec![entry("A", "a", "old")], &[]).0.unwrap();
    fs::write(p.local.join("a"), "new").unwrap();
    let meta = serde_json::json!({"title":"a","parents":[{"id":"D"}],"labels":{"trashed":false},"sha256Checksum":digest("old"),"etag":"\"verified\""});
    let (result, req) = run(&mut p, vec![entry("A", "a", "old")], &["{}"]);
    assert!(result.is_err());
    assert_eq!(req.len(), 4);
    let (result, req) = run(
        &mut p,
        vec![entry("A", "a", "old")],
        &[&meta.to_string(), &entry("A", "a", "new").to_string()],
    );
    assert_eq!(result.unwrap().uploaded, 1);
    assert!(req[4].starts_with("PUT /upload/drive/v2/files/A?"));
    assert!(req[4].to_lowercase().contains("if-match: \"verified\""));
    assert!(req[4].contains("new"));
}

#[test]
fn nested_dirs_duplicates_symlinks_and_unsafe_names() {
    let d = tempfile::tempdir().unwrap();
    let mut p = pair(d.path());
    std::os::unix::fs::symlink("/etc", p.local.join("link")).unwrap();
    fs::write(p.local.join(".hidden"), b"private").unwrap();
    fs::create_dir(p.local.join("empty")).unwrap();
    let folder = serde_json::json!({"id":"sub","name":"sub","mimeType":FOLDER});
    let inner = serde_json::json!({"files":[entry("Q","q","child")]});
    let (result, _) = run(
        &mut p,
        vec![
            folder,
            entry("C", "same", "c"),
            entry("D", "same", "d"),
            entry("X", "../escape", "x"),
            entry("L", "link", "link"),
        ],
        &[
            r#"{"id":"E"}"#,
            r#"{"files":[]}"#,
            &inner.to_string(),
            "child",
        ],
    );
    let report = result.unwrap();
    assert_eq!(
        (
            report.uploaded,
            report.downloaded,
            report.conflicts,
            report.skipped
        ),
        (1, 2, 1, 3)
    );
    assert_eq!(fs::read(p.local.join("sub/q")).unwrap(), b"child");
    assert!(!p.local.join("same").exists());
}

#[test]
fn wrong_account_replaced_directory_and_cancel_stop_before_copy() {
    let d = tempfile::tempdir().unwrap();
    let mut p = pair(d.path());
    p.owner = "different".into();
    let (result, req) = run(&mut p, vec![], &[]);
    assert!(result.is_err());
    assert_eq!(req.len(), 2);
    p.inode += 1;
    let (result, req) = run(&mut p, vec![], &[]);
    assert!(result.is_err());
    assert!(req.is_empty());
    let cancel = gio::Cancellable::new();
    cancel.cancel();
    assert!(copy_digest(&mut &b"secret"[..], &mut std::io::sink(), &cancel).is_err());
}

#[test]
fn recreated_path_after_both_sides_removed_is_new() {
    let d = tempfile::tempdir().unwrap();
    let mut p = pair(d.path());
    fs::write(p.local.join("a"), "old").unwrap();
    run(&mut p, vec![entry("A", "a", "old")], &[]).0.unwrap();
    fs::remove_file(p.local.join("a")).unwrap();
    run(&mut p, vec![], &[]).0.unwrap();
    assert!(!p.files.contains_key("a"));
    let report = run(&mut p, vec![entry("B", "a", "new")], &["new"])
        .0
        .unwrap();
    assert_eq!(report.downloaded, 1);
    assert_eq!(fs::read(p.local.join("a")).unwrap(), b"new");
}

#[test]
fn incomplete_cloud_page_cannot_trigger_a_new_upload() {
    let d = tempfile::tempdir().unwrap();
    let mut p = pair(d.path());
    fs::create_dir(p.local.join("nested")).unwrap();
    fs::write(p.local.join("nested/local"), "unchanged").unwrap();
    let folder = serde_json::json!({"id":"sub","name":"nested","mimeType":FOLDER});
    let (result, requests) = run(
        &mut p,
        vec![folder],
        &[
            r#"{"files":[],"incompleteSearch":true}"#,
            &entry("id", "local", "unchanged").to_string(),
        ],
    );
    assert!(result.is_err());
    assert_eq!(requests.len(), 4);
}

#[test]
fn paused_binding_survives_restart_without_network() {
    let d = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let mut p = pair(d.path());
    p.paused = true;
    p.save_in(config.path()).unwrap();
    let path = config.path().join("sync.json");
    assert_eq!(path.metadata().unwrap().mode() & 0o077, 0);
    let mut restored: Pair = serde_json::from_reader(File::open(path).unwrap()).unwrap();
    assert!(restored.paused);
    let (result, requests) = run(&mut restored, vec![], &[]);
    assert!(requests.is_empty());
    assert!(result.is_err());
}
