use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Mutex;

use cidr::decl;
use cidr::worker::resolve;

static ENV_LOCK: Mutex<()> = Mutex::new(());

fn write_executable(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    let mut permissions = fs::metadata(path).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions).unwrap();
}

fn fixture(root: &Path, node_json: &str) -> decl::WorkerDecl {
    fs::create_dir_all(root.join(".ci")).unwrap();
    fs::create_dir_all(root.join("apps/site")).unwrap();
    fs::create_dir_all(root.join("bin")).unwrap();
    fs::write(
        root.join(".ci/release.toml"),
        r#"schema = 1

[[program]]
name = "site"
kind = "worker"
dir = "apps/site"
"#,
    )
    .unwrap();
    let fake_node = root.join("bin/fake-node");
    write_executable(
        &fake_node,
        &format!("#!/bin/sh\ncat <<'JSON'\n{node_json}\nJSON\n"),
    );
    std::env::set_var("CIDR_NODE", &fake_node);
    decl::load_worker(root, "site").unwrap().worker
}

#[test]
fn resolve_returns_flat_config_and_name() {
    let _guard = ENV_LOCK.lock().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let program = fixture(
        tmp.path(),
        r#"{
  "name": "site-prod",
  "main": "src/index.js",
  "compatibility_date": "2026-11-01",
  "workers_dev": false,
  "routes": [
    { "pattern": "example.com/*", "custom_domain": true }
  ],
  "configPath": "wrangler.toml"
}"#,
    );

    let resolved = resolve(tmp.path(), &program).unwrap();
    assert_eq!(resolved.name, "site-prod");
    assert!(resolved.has_main);
    assert_eq!(resolved.flat["name"], serde_json::json!("site-prod"));
    assert_eq!(resolved.flat["main"], serde_json::json!("worker/index.js"));
    assert_eq!(resolved.flat["workers_dev"], serde_json::json!(false));
    assert_eq!(resolved.flat["preview_urls"], serde_json::json!(false));
    assert_eq!(
        resolved.routes_declared,
        vec![serde_json::json!({
            "pattern": "example.com/*",
            "custom_domain": true
        })]
    );
}

#[test]
fn resolve_refuses_workers_dev() {
    let _guard = ENV_LOCK.lock().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let program = fixture(
        tmp.path(),
        r#"{
  "name": "site-prod",
  "compatibility_date": "2026-11-01",
  "workers_dev": true
}"#,
    );

    let err = resolve(tmp.path(), &program).unwrap_err();
    assert!(err.to_string().contains("workers_dev must be off"), "{err}");
}
