//! One small Worker release, shared by the test suites of `cidr` and of `cidd`.
//!
//! `cidr worker build` writes a directory (`bundle.tar.gz`, `release.json`, `SHA256SUMS`) that `cidd` reads as its spool
//! source. A test on each side with its own idea of that directory could drift apart; instead both build THIS release
//! with the real `cidr` build, and `cidd`'s suite then opens the result with its real spool checks. What `cidr` writes
//! therefore provably passes what `cidd` checks, for as long as both suites pass at the same `cidr` commit.
//!
//! The repository is a program `ui` of kind worker with `source = "build-output"` (no wrangler, no node, no build
//! command), a few modules and a few assets, laid out as a framework adapter's Build Output v1 leaves them.

use std::fs;
use std::path::Path;

use crate::worker::{build, BuildOptions, Release};
use crate::Result;

/// The commit the fixture release is built for.
pub const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
/// The program of the fixture repository.
pub const PROGRAM: &str = "ui";
/// The Worker's name in its configuration (what a permit binds the program to).
pub const WORKER: &str = "example-ui";

const RELEASE_TOML: &str = "schema = 1\n\n[[program]]\nname = \"ui\"\nkind = \"worker\"\ndir = \"ui\"\nsource = \"build-output\"\n";
const OUTPUT_CONFIG: &str = r#"{"producer":{"name":"@sveltejs/adapter-cloudflare","version":"10.0.1"},"buildContext":{"isPreview":false,"mode":"production"}}"#;
const WORKER_CONFIG: &str = r#"{
  "name": "example-ui",
  "compatibilityDate": "2026-04-25",
  "compatibilityFlags": ["nodejs_compat"],
  "triggers": [],
  "workersDev": false,
  "previewUrls": false,
  "env": {
    "ASSETS": { "type": "assets" },
    "APP_MODE": { "type": "text", "value": "production" }
  },
  "assets": {},
  "manifest": { "type": "partial", "mainModule": "index.js", "modules": {} }
}
"#;

/// Write `body` as an executable file at `path` (creating its parent directory), for a test to run.
///
/// A child writes it, never this process: while a thread of this test binary forks (another test probing a tool),
/// the child briefly inherits this process's descriptors before it execs, and a descriptor open for writing on
/// the file then makes exec answer `ETXTBSY` ("text file busy"), which a probing caller reads as "not there".
/// A child that writes and exits leaves no descriptor of ours on the file, so it can be run at once. This is the
/// `cfg(test)` twin of `tests/support::write_executable`, which unit tests cannot reach.
#[cfg(all(test, unix))]
pub fn write_executable(path: &Path, body: &str) {
    use std::io::Write;
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut child = std::process::Command::new("sh")
        .args(["-c", "cat > \"$1\" && chmod -- 755 \"$1\"", "sh"])
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(body.as_bytes())
        .unwrap();
    assert!(child.wait().unwrap().success());
}

/// Write the fixture repository under `root`: `.ci/release.toml` and the output of the build at `ui/.cloudflare/output/v1`.
pub fn write_repository(root: &Path) -> Result<()> {
    let put = |path: &str, text: &str| -> Result<()> {
        let path = root.join(path);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        Ok(fs::write(path, text)?)
    };
    let output = "ui/.cloudflare/output/v1";
    put(".ci/release.toml", RELEASE_TOML)?;
    put(&format!("{output}/config.json"), OUTPUT_CONFIG)?;
    put(
        &format!("{output}/workers/default/worker.config.json"),
        WORKER_CONFIG,
    )?;
    put(
        &format!("{output}/workers/default/bundle/index.js"),
        "import { handle } from \"./server/handle.js\";\nexport default { fetch: (request, env) => handle(request, env) };\n",
    )?;
    put(
        &format!("{output}/workers/default/bundle/server/handle.js"),
        "export function handle(request, env) { return new Response(env.APP_MODE); }\n",
    )?;
    put(
        &format!("{output}/workers/default/assets/index.html"),
        "<!doctype html><title>example</title><h1>example</h1>\n",
    )?;
    put(
        &format!("{output}/workers/default/assets/_app/app.js"),
        "console.log(\"example\");\n",
    )?;
    Ok(())
}

/// Build the fixture release into `out` with the real `cidr worker build`, in a repository of its own.
pub fn build_into(out: &Path) -> Result<Release> {
    let repo = tempfile::tempdir()?;
    write_repository(repo.path())?;
    build(&BuildOptions {
        repo_root: repo.path().to_owned(),
        program: PROGRAM.to_owned(),
        commit: COMMIT.to_owned(),
        out: out.to_owned(),
    })
}
