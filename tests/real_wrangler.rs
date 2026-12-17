use std::fs;
use std::path::Path;
use std::process::Command;

use cidr::worker::{build, BuildOptions, Release};

fn command_available(program: &str, arg: &str) -> bool {
    Command::new(program)
        .arg(arg)
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

#[test]
#[ignore = "needs bun, node and network or a warm bun cache; run with cargo test --test real_wrangler -- --ignored --nocapture"]
fn real_bunx_wrangler_build() {
    if !command_available("bunx", "--version") {
        eprintln!("skipping: bunx is not installed");
        return;
    }
    if !command_available("node", "--version") {
        eprintln!("skipping: node is not installed");
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let site = root.join("apps/site");
    fs::create_dir_all(root.join(".ci")).unwrap();
    fs::create_dir_all(site.join("src")).unwrap();
    fs::create_dir_all(site.join("public")).unwrap();

    fs::write(site.join("package.json"), "{\"private\":true}\n").unwrap();
    fs::write(
        site.join("src/index.js"),
        "export default {\n  async fetch() {\n    return new Response(\"ok\");\n  },\n};\n",
    )
    .unwrap();
    fs::write(site.join("public/index.html"), "<h1>site</h1>\n").unwrap();
    fs::write(
        site.join("wrangler.toml"),
        "name = \"site\"\nmain = \"src/index.js\"\ncompatibility_date = \"2026-11-01\"\n\n[assets]\ndirectory = \"public\"\nbinding = \"ASSETS\"\n",
    )
    .unwrap();

    // Make wrangler resolvable from apps/site/package.json for read-config.mjs.
    let install = Command::new("bun")
        .args(["add", "--dev", "wrangler"])
        .current_dir(&site)
        .output()
        .expect("run bun add wrangler");
    assert!(
        install.status.success(),
        "bun add wrangler failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&install.stdout),
        String::from_utf8_lossy(&install.stderr)
    );

    fs::write(
        root.join(".ci/release.toml"),
        "schema = 1\n\n[[program]]\nname = \"site\"\nkind = \"worker\"\ndir = \"apps/site\"\n",
    )
    .unwrap();

    let commit = "0123456789abcdef0123456789abcdef01234567";
    let out = root.join("out");
    let release = build(&BuildOptions {
        repo_root: root.to_path_buf(),
        program: "site".to_owned(),
        commit: commit.to_owned(),
        out: out.clone(),
    })
    .expect("build real worker release");

    assert!(release.has_main);
    assert!(!release.wrangler_version.is_empty());
    assert!(Path::new(&out.join("bundle.tar.gz")).is_file());
    assert!(Path::new(&out.join("release.json")).is_file());
    assert!(Path::new(&out.join("SHA256SUMS")).is_file());
    assert!(release
        .files
        .iter()
        .any(|entry| entry.path == "worker/index.js"));
    assert!(release
        .files
        .iter()
        .any(|entry| entry.path == "assets/index.html"));
    let parsed: Release =
        serde_json::from_str(&fs::read_to_string(out.join("release.json")).unwrap()).unwrap();
    assert_eq!(parsed.worker_name, "site");
}
