use std::{env, fs, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=DRIVE_WORKSPACE_OAUTH_JSON");
    let mut config = Vec::new();
    if let Some(path) = env::var_os("DRIVE_WORKSPACE_OAUTH_JSON") {
        let path = fs::canonicalize(path).expect("找不到发布用 OAuth JSON");
        println!("cargo:rerun-if-changed={}", path.display());
        let json: serde_json::Value =
            serde_json::from_slice(&fs::read(path).expect("无法读取 OAuth JSON"))
                .expect("无效 OAuth JSON");
        let desktop = &json["installed"];
        let field = |key: &str| {
            desktop[key]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .expect("需要 Google Desktop app 的 client_id 和 client_secret")
        };
        config = serde_json::to_vec(&serde_json::json!({"installed": {"client_id": field("client_id"), "client_secret": field("client_secret")}})).unwrap();
    }
    fs::write(
        PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("desktop-client.json"),
        config,
    )
    .unwrap();
}
