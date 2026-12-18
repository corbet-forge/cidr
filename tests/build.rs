use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use cidr::worker::pack::sha256_hex;
use cidr::worker::{build, BuildOptions, Release};

/// The tests set process-wide environment variables (the fake node): one at a time.
static ENV_LOCK: Mutex<()> = Mutex::new(());

fn write_executable(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    let mut permissions = fs::metadata(path).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions).unwrap();
}

fn shell_quote(path: &Path) -> String {
    let text = path.to_string_lossy();
    format!("'{}'", text.replace('\'', "'\\''"))
}

fn fixture_repo(root: &Path) -> (PathBuf, PathBuf) {
    fs::create_dir_all(root.join(".ci")).unwrap();
    fs::create_dir_all(root.join("apps/site/public/nested")).unwrap();
    fs::create_dir_all(root.join("scripts")).unwrap();
    fs::create_dir_all(root.join("bin")).unwrap();

    fs::write(
        root.join("apps/site/wrangler.toml"),
        "name = \"site\"\ncompatibility_date = \"2026-11-01\"\n",
    )
    .unwrap();
    fs::write(root.join("apps/site/public/index.html"), "<h1>site</h1>\n").unwrap();
    fs::write(
        root.join("apps/site/public/nested/app.css"),
        "body { margin: 0; }\n",
    )
    .unwrap();

    let env_dump = root.join("wrangler-env.txt");
    let args_dump = root.join("wrangler-args.txt");

    let fake_node = root.join("bin/fake-node");
    write_executable(
        &fake_node,
        r#"#!/bin/sh
cat <<'JSON'
{
  "name": "site-prod",
  "main": "src/index.js",
  "compatibility_date": "2026-11-01",
  "workers_dev": false,
  "vars": { "MODE": "prod" },
  "routes": [
    { "pattern": "example.com/*", "custom_domain": true }
  ],
  "assets": { "directory": "public", "binding": "ASSETS" },
  "configPath": "wrangler.toml",
  "topLevelName": "site",
  "targetEnvironment": "production",
  "definedEnvironments": ["production"],
  "build": { "watch_dir": "./src" },
  "dev": { "ip": "localhost" },
  "jsx_factory": "React.createElement",
  "jsx_fragment": "React.Fragment",
  "python_modules": { "exclude": ["**/*.pyc"] },
  "unsafe": {},
  "logfwdr": { "bindings": [] }
}
JSON
"#,
    );

    let fake_wrangler = root.join("bin/fake-wrangler");
    let body = format!(
        r#"#!/bin/sh
if [ "$1" = "--version" ]; then
  echo "4.0.0"
  exit 0
fi
if [ "$1" = "deploy" ] && [ "$2" = "--dry-run" ]; then
  printf '%s\n' "$@" > {args}
  env | sort > {env}
  shift 2
  outdir=""
  while [ $# -gt 0 ]; do
    case "$1" in
      --outdir) outdir="$2"; shift 2 ;;
      *) shift ;;
    esac
  done
  mkdir -p "$outdir"
  printf 'export default {{ fetch() {{ return new Response("ok"); }} }};\n' > "$outdir/index.js"
  printf 'built by wrangler\n' > "$outdir/README.md"
  exit 0
fi
echo "unexpected wrangler args: $*" >&2
exit 2
"#,
        args = shell_quote(&args_dump),
        env = shell_quote(&env_dump),
    );
    write_executable(&fake_wrangler, &body);

    fs::write(
        root.join(".ci/release.toml"),
        format!(
            r#"schema = 1

[[program]]
name = "site"
kind = "worker"
dir = "apps/site"
config = "wrangler.toml"
env = "production"
wrangler = [{wrangler}]

[[program]]
name = "nightly"
kind = "cron"
dir = "apps/nightly"
"#,
            wrangler = toml_string(&fake_wrangler.to_string_lossy())
        ),
    )
    .unwrap();

    (fake_node, env_dump)
}

fn toml_string(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

#[test]
fn build_end_to_end_with_fakes() {
    let _env = ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let (fake_node, env_dump) = fixture_repo(root);

    for key in [
        "CLOUDFLARE_API_TOKEN",
        "CLOUDFLARE_API_KEY",
        "CLOUDFLARE_EMAIL",
        "CF_API_TOKEN",
        "CF_API_KEY",
        "CF_EMAIL",
    ] {
        std::env::set_var(key, "must-not-leak");
    }
    std::env::set_var("CIDR_NODE", &fake_node);

    let commit = "0123456789abcdef0123456789abcdef01234567";
    let out1 = root.join("out1");
    let out2 = root.join("out2");
    let first = build(&BuildOptions {
        repo_root: root.to_path_buf(),
        program: "site".to_owned(),
        commit: commit.to_owned(),
        out: out1.clone(),
    })
    .unwrap();
    let second = build(&BuildOptions {
        repo_root: root.to_path_buf(),
        program: "site".to_owned(),
        commit: commit.to_owned(),
        out: out2.clone(),
    })
    .unwrap();
    assert_eq!(first, second);

    let mut names: Vec<String> = fs::read_dir(&out1)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, vec!["SHA256SUMS", "bundle.tar.gz", "release.json"]);

    for name in ["bundle.tar.gz", "release.json", "SHA256SUMS"] {
        assert_eq!(
            fs::read(out1.join(name)).unwrap(),
            fs::read(out2.join(name)).unwrap(),
            "two builds must give identical {name}"
        );
    }

    let sums = fs::read_to_string(out1.join("SHA256SUMS")).unwrap();
    let sum_lines: Vec<&str> = sums.lines().collect();
    assert_eq!(sum_lines.len(), 2);
    assert!(sum_lines[0].ends_with("  bundle.tar.gz"), "{sums}");
    assert!(sum_lines[1].ends_with("  release.json"), "{sums}");
    for (line, name) in sum_lines.iter().zip(["bundle.tar.gz", "release.json"]) {
        let (digest, file) = line.split_once("  ").unwrap();
        assert_eq!(file, name);
        assert_eq!(digest, sha256_hex(&fs::read(out1.join(name)).unwrap()));
    }

    let release: Release =
        serde_json::from_str(&fs::read_to_string(out1.join("release.json")).unwrap()).unwrap();
    assert_eq!(release.schema, 1);
    assert_eq!(release.kind, "worker");
    assert_eq!(release.program, "site");
    assert_eq!(release.commit, commit);
    assert_eq!(release.worker_name, "site-prod");
    assert!(release.has_main);
    assert_eq!(release.wrangler_version, "4.0.0");
    assert_eq!(release.bundle.file, "bundle.tar.gz");
    let bundle_bytes = fs::read(out1.join("bundle.tar.gz")).unwrap();
    assert_eq!(release.bundle.sha256, sha256_hex(&bundle_bytes));
    assert_eq!(release.bundle.size, bundle_bytes.len() as u64);
    assert_eq!(
        release.routes_declared,
        vec![serde_json::json!({
            "pattern": "example.com/*",
            "custom_domain": true
        })]
    );
    assert!(release.migrations.is_empty());

    let mut archive_files = BTreeMap::new();
    let decoder = flate2::read::GzDecoder::new(bundle_bytes.as_slice());
    let mut archive = tar::Archive::new(decoder);
    let mut tar_paths = Vec::new();
    for entry in archive.entries().unwrap() {
        let mut entry = entry.unwrap();
        let path = entry.path().unwrap().to_string_lossy().into_owned();
        let header = entry.header().clone();
        assert_eq!(header.mtime().unwrap(), 0, "{path} mtime");
        assert_eq!(header.uid().unwrap(), 0, "{path} uid");
        assert_eq!(header.gid().unwrap(), 0, "{path} gid");
        if entry.header().entry_type().is_dir() {
            assert_eq!(header.mode().unwrap(), 0o755, "{path} mode");
            tar_paths.push(path);
        } else {
            assert_eq!(header.mode().unwrap(), 0o644, "{path} mode");
            let mut data = Vec::new();
            entry.read_to_end(&mut data).unwrap();
            tar_paths.push(path.clone());
            archive_files.insert(path, data);
        }
    }
    let mut sorted_paths = tar_paths.clone();
    sorted_paths.sort();
    assert_eq!(tar_paths, sorted_paths);
    assert!(archive_files.contains_key("wrangler.json"));
    assert!(archive_files.contains_key("worker/index.js"));
    assert!(archive_files.contains_key("assets/index.html"));
    assert!(archive_files.contains_key("assets/nested/app.css"));
    assert!(!archive_files.contains_key("worker/README.md"));
    assert_eq!(
        archive_files.get("assets/__release.txt").unwrap(),
        format!("{commit}\n").as_bytes(),
        "every release with assets names its commit"
    );
    assert_eq!(
        archive_files.get("assets/index.html").unwrap(),
        b"<h1>site</h1>\n"
    );
    assert_eq!(
        archive_files.get("assets/nested/app.css").unwrap(),
        b"body { margin: 0; }\n"
    );

    let wrangler_json: serde_json::Value =
        serde_json::from_slice(archive_files.get("wrangler.json").unwrap()).unwrap();
    assert_eq!(
        wrangler_json,
        serde_json::json!({
            "name": "site-prod",
            "main": "worker/index.js",
            "no_bundle": true,
            "find_additional_modules": true,
            "base_dir": "worker",
            "compatibility_date": "2026-11-01",
            "vars": { "MODE": "prod" },
            "assets": { "directory": "assets", "binding": "ASSETS" },
            "workers_dev": false,
            "preview_urls": false
        })
    );

    let mut file_paths: Vec<String> = release
        .files
        .iter()
        .map(|entry| entry.path.clone())
        .collect();
    let sorted_file_paths = {
        let mut copy = file_paths.clone();
        copy.sort();
        copy
    };
    assert_eq!(file_paths, sorted_file_paths);
    file_paths.dedup();
    assert_eq!(file_paths.len(), release.files.len());
    assert_eq!(release.files.len(), archive_files.len());
    for file in &release.files {
        let data = archive_files.get(&file.path).unwrap();
        assert_eq!(file.size, data.len() as u64, "{}", file.path);
        assert_eq!(file.sha256, sha256_hex(data), "{}", file.path);
    }

    let env_text = fs::read_to_string(&env_dump).unwrap();
    for key in [
        "CLOUDFLARE_API_TOKEN",
        "CLOUDFLARE_API_KEY",
        "CLOUDFLARE_EMAIL",
        "CF_API_TOKEN",
        "CF_API_KEY",
        "CF_EMAIL",
    ] {
        assert!(
            !env_text
                .lines()
                .any(|line| line.starts_with(&format!("{key}="))),
            "{key} leaked into wrangler environment:\n{env_text}"
        );
    }
    assert!(env_text.lines().any(|line| line == "CI=1"), "{env_text}");
    assert!(
        env_text
            .lines()
            .any(|line| line == "WRANGLER_SEND_METRICS=false"),
        "{env_text}"
    );
    assert!(
        env_text
            .lines()
            .any(|line| line == "WRANGLER_HIDE_BANNER=true"),
        "{env_text}"
    );

    let args_text = fs::read_to_string(root.join("wrangler-args.txt")).unwrap();
    let args: Vec<&str> = args_text.lines().collect();
    assert_eq!(&args[..2], &["deploy", "--dry-run"]);
    assert!(args.windows(2).any(|pair| pair == ["--env", "production"]));
    assert!(args
        .windows(2)
        .any(|pair| pair == ["--config", "wrangler.toml"]));
    assert!(args.contains(&"--outdir"));
}

#[test]
fn assets_outside_the_repository_are_refused() {
    let _env = ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let (fake_node, _) = fixture_repo(&root);
    std::env::set_var("CIDR_NODE", &fake_node);
    // The fixture's assets directory becomes a symlink to a directory outside the repository.
    let site = root.join("apps/site");
    let outside = tmp.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("secret.txt"), "x").unwrap();
    std::fs::remove_dir_all(site.join("public")).unwrap();
    std::os::unix::fs::symlink(&outside, site.join("public")).unwrap();
    let err = build(&BuildOptions {
        repo_root: root.clone(),
        program: "site".to_owned(),
        commit: "0123456789abcdef0123456789abcdef01234567".to_owned(),
        out: tmp.path().join("out"),
    })
    .unwrap_err();
    assert!(err.to_string().contains("outside the repository"), "{err}");
}
