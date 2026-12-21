//! Contract test of `cidr release chain` (the unit driver of `hosts/srv/release-chain.nix`): a recording stand-in for
//! the cidr subcommands (`RC_CIDR`), a request directory and a permit, no network except one loopback fake forge for
//! the `failed` mode. Ports every case of the former shell contract test: each mode runs exactly one cidr command with
//! the arguments of its role (fetch takes `--forge`/`--signer`/`--signature`; build takes `--source`/`--fetch-owner`
//! and no forge; publish takes the permit, state, spool and owner, journal and identity; dry adds `--dry-run`), and
//! refusals happen before cidr starts. The root steps are proved with the test's own uid standing in for root
//! (`RC_SEAL_UID`, `RC_GROUP`): prepare makes an empty directory or leaves a sealed result alone, seal marks the
//! result and refuses a hard-linked file or a missing manifest, and a sealed result is reused by the unit's command.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

const C: &str = "1111111111111111111111111111111111111111";
const OTHER_COMMIT: &str = "2222222222222222222222222222222222222222";

fn sha256(bytes: &[u8]) -> String {
    cidr::worker::pack::sha256_hex(bytes)
}

fn me() -> (u32, u32) {
    let meta = std::fs::metadata("/proc/self").unwrap();
    (meta.uid(), meta.gid())
}

fn mode_of(path: &Path) -> u32 {
    path.metadata().unwrap().mode() & 0o7777
}

/// A loopback fake forge for the `failed` mode: records every request, answers 201.
struct FakeForge {
    base: String,
    requests: Arc<Mutex<Vec<String>>>,
}

impl FakeForge {
    fn start() -> FakeForge {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let shared = requests.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let shared = shared.clone();
                std::thread::spawn(move || {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 8192];
                    // Read headers, then the body by Content-Length.
                    let mut header_end = None;
                    while header_end.is_none() {
                        match stream.read(&mut chunk) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                buf.extend_from_slice(&chunk[..n]);
                                header_end =
                                    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4);
                            }
                        }
                    }
                    if let Some(end) = header_end {
                        let headers = String::from_utf8_lossy(&buf[..end]).to_lowercase();
                        let length: usize = headers
                            .lines()
                            .find_map(|line| {
                                line.strip_prefix("content-length:")
                                    .and_then(|v| v.trim().parse().ok())
                            })
                            .unwrap_or(0);
                        while buf.len() < end + length {
                            match stream.read(&mut chunk) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                            }
                        }
                    }
                    shared
                        .lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&buf).into_owned());
                    let body = b"{}";
                    let head = format!(
                        "HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(body);
                });
            }
        });
        FakeForge {
            base: format!("http://127.0.0.1:{port}"),
            requests,
        }
    }

    fn all(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }

    fn count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    /// The JSON body of the last request.
    fn last_body(&self) -> serde_json::Value {
        let all = self.all();
        let last = all.last().expect("a request was made");
        let json = last.split("\r\n\r\n").nth(1).expect("a body");
        serde_json::from_str(json).unwrap()
    }
}

struct Fixture {
    root: tempfile::TempDir,
    calls: PathBuf,
    env: BTreeMap<String, String>,
}

impl Fixture {
    fn path(&self, rest: &str) -> PathBuf {
        self.root.path().join(rest)
    }

    fn request(&self, repo: &str, tag: &str) {
        std::fs::write(
            self.path("req").join(C),
            format!("REPO={repo}\nTAG={tag}\n"),
        )
        .unwrap();
    }

    fn calls(&self) -> Vec<String> {
        std::fs::read_to_string(&self.calls)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn last_call(&self) -> String {
        self.calls().last().cloned().unwrap_or_default()
    }

    fn run(&self, mode: &str, commit: &str) -> (i32, String) {
        self.run_env(mode, commit, &[], &[])
    }

    fn run_env(
        &self,
        mode: &str,
        commit: &str,
        set: &[(&str, &str)],
        remove: &[&str],
    ) -> (i32, String) {
        let out: Output = {
            let mut command = Command::new(env!("CARGO_BIN_EXE_cidr"));
            command
                .args(["release", "chain", mode, commit])
                .env_clear()
                .envs(self.env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
            for (key, value) in set {
                command.env(key, value);
            }
            for key in remove {
                command.env_remove(key);
            }
            command.output().unwrap()
        };
        let code = out.status.code().unwrap_or(-1);
        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&out.stderr));
        (code, text)
    }

    fn expect_refused(&self, what: &str, args: (&str, &str)) {
        self.expect_refused_env(what, args, &[], &[]);
    }

    fn expect_refused_env(
        &self,
        what: &str,
        args: (&str, &str),
        set: &[(&str, &str)],
        remove: &[&str],
    ) {
        let before = self.calls().len();
        let (code, text) = self.run_env(args.0, args.1, set, remove);
        assert_eq!(code, 2, "{what}: exit {code}, output:\n{text}");
        assert!(text.contains("REFUSED"), "{what}: no REFUSED line:\n{text}");
        assert_eq!(self.calls().len(), before, "{what}: cidr was started");
    }

    fn failed_run(&self, forge: &FakeForge, unit: &str, result: &str) -> (i32, String) {
        let cred = self.path("cred");
        let bin = self.path("bin").display().to_string();
        let path = format!("{bin}:{}", std::env::var("PATH").unwrap_or_default());
        let forge_base = forge.base.clone();
        let cred_text = cred.display().to_string();
        let path_text = path.as_str();
        self.run_env(
            "failed",
            C,
            &[
                ("RC_FORGE", forge_base.as_str()),
                ("CREDENTIALS_DIRECTORY", cred_text.as_str()),
                ("MONITOR_UNIT", unit),
                ("MONITOR_SERVICE_RESULT", result),
                ("PATH", path_text),
            ],
            &[],
        )
    }
}

fn fixture() -> Fixture {
    let root = tempfile::tempdir().unwrap();
    let (uid, gid) = me();
    for dir in ["req", "source", "spool", "bin", "cred"] {
        std::fs::create_dir_all(root.path().join(dir)).unwrap();
    }
    std::fs::write(
        root.path().join("permit.toml"),
        "schema = 1\n\n[[repository]]\nname = \"org-a/prog\"\nchannels = []\n\n[[repository]]\nname = \"org-b/other\"\nchannels = [\"crates\"]\n",
    )
    .unwrap();
    // The recording stand-in for cidr: appends its arguments to $CALLS.
    let stub = root.path().join("cidr-stub");
    std::fs::write(
        &stub,
        "#!/usr/bin/env bash\nprintf '%s\\n' \"$*\" >> \"${CALLS:?}\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    let calls = root.path().join("calls");
    std::fs::write(&calls, "").unwrap();
    // The credential the failure handler posts with (assembled from pieces on separate lines).
    let token = ["test", "token", "value"].join("-");
    std::fs::write(root.path().join("cred/forge-write"), format!("{token}\n")).unwrap();

    let path = root.path();
    let path_of = |rest: &str| path.join(rest).display().to_string();
    let mut env: BTreeMap<String, String> = BTreeMap::new();
    let mut put = |key: &str, value: String| {
        env.insert(key.to_owned(), value);
    };
    put("PATH", std::env::var("PATH").unwrap_or_default());
    put("CALLS", calls.display().to_string());
    put("RC_CIDR", stub.display().to_string());
    put("RC_REQUESTS", path_of("req"));
    put("RC_PERMIT", path_of("permit.toml"));
    put("RC_FORGE", "https://forge.example".to_owned());
    put("RC_SIGNER", "signer-user".to_owned());
    put("RC_SIGNATURE", "commit".to_owned());
    put("RC_SOURCE", path_of("source"));
    put("RC_SOURCE_OWNER", uid.to_string());
    put("RC_SPOOL", path_of("spool"));
    put("RC_SPOOL_OWNER", uid.to_string());
    put("RC_STATE", path_of("state"));
    put("RC_GROUP", gid.to_string());
    put("RC_SEAL_UID", uid.to_string());
    put("RC_JOURNAL_REPO", "j/journal".to_owned());
    put("RC_JOURNAL_PATH", "releases/journal.jsonl".to_owned());
    put("RC_IDENTITY_NAME", "N".to_owned());
    put("RC_IDENTITY_EMAIL", "n@example.invalid".to_owned());
    put("HOME", path_of("home"));
    Fixture { root, calls, env }
}

fn write_systemctl(fx: &Fixture, body: &str) {
    let stub = fx.path("bin/systemctl");
    std::fs::write(&stub, body).unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn the_release_chain_contract() {
    let fx = fixture();
    let (uid, _gid) = me();
    let _ = uid;

    // The roles: each mode runs exactly one cidr command with the arguments of its role.
    fx.request("org-a/prog", "v0.1.0");
    let source_out = fx.path("source").join(C).join("out");
    let (code, text) = fx.run("source", C);
    assert_eq!(code, 0, "source: {text}");
    assert_eq!(
        fx.last_call(),
        format!(
            "release source --forge https://forge.example --repo org-a/prog --tag v0.1.0 --commit {C} --signer signer-user --signature commit --out {}",
            source_out.display()
        )
    );
    assert!(text.contains(&format!(
        "release-chain: source repository org-a/prog tag v0.1.0 commit {C}"
    )));

    let (code, text) = fx.run("spool", C);
    assert_eq!(code, 0, "spool: {text}");
    let spool_out = fx.path("spool").join(C).join("out");
    let want_spool = format!(
        "release spool --repo org-a/prog --tag v0.1.0 --commit {C} --source {} --fetch-owner {} --out {}",
        source_out.display(),
        fx.env["RC_SOURCE_OWNER"],
        spool_out.display()
    );
    assert_eq!(fx.last_call(), want_spool);
    let home = fx.path("home");
    assert!(home.is_dir(), "spool did not make HOME");
    assert_eq!(mode_of(&home), 0o700, "the private home is not mode 0700");
    for forbidden in ["--forge", "--signer", "--signature", "--source-url"] {
        assert!(
            !fx.last_call().contains(forbidden),
            "spool: the build unit must not be given {forbidden}: {}",
            fx.last_call()
        );
    }

    let (code, text) = fx.run("publish", C);
    assert_eq!(code, 0, "publish: {text}");
    let want_publish = format!(
        "release publish --forge https://forge.example --repo org-a/prog --tag v0.1.0 --commit {C} --signer signer-user --signature commit --permit {} --state {} --from {} --build-owner {} --journal-repo j/journal --journal-path releases/journal.jsonl --identity-name N --identity-email n@example.invalid",
        fx.env["RC_PERMIT"],
        fx.env["RC_STATE"],
        spool_out.display(),
        fx.env["RC_SPOOL_OWNER"],
    );
    assert_eq!(fx.last_call(), want_publish);

    let (code, text) = fx.run("dry", C);
    assert_eq!(code, 0, "dry: {text}");
    assert!(
        fx.last_call().contains(" --dry-run"),
        "dry: {}",
        fx.last_call()
    );
    assert_eq!(fx.last_call().replace(" --dry-run", ""), want_publish);

    // The AUR known-hosts file is passed through when declared.
    let known = fx.path("known_hosts");
    std::fs::write(&known, "").unwrap();
    let (code, text) = fx.run_env(
        "publish",
        C,
        &[("RC_AUR_KNOWN_HOSTS", known.to_str().unwrap())],
        &[],
    );
    assert_eq!(code, 0, "publish with aur known hosts: {text}");
    assert!(
        fx.last_call()
            .contains(&format!("--aur-known-hosts {}", known.display())),
        "{}",
        fx.last_call()
    );

    // Without a journal repository, no journal argument is given.
    let (code, text) = fx.run_env("publish", C, &[], &["RC_JOURNAL_REPO"]);
    assert_eq!(code, 0, "publish without a journal: {text}");
    assert!(
        !fx.last_call().contains("--journal-repo"),
        "{}",
        fx.last_call()
    );

    // A program of a repository with several programs: the product tag forms cidr itself makes.
    fx.request("org-b/other", "tray-v1.2.3-rc.1");
    let (code, text) = fx.run("source", C);
    assert_eq!(code, 0, "product tag: {text}");
    fx.request("org-a/prog", "v0.1.1");
    let (code, text) = fx.run("source", C);
    assert_eq!(code, 0, "one program's tag v0.1.1: {text}");
    fx.request("org-a/prog", "netipv6-v0.1.1");
    let (code, text) = fx.run("source", C);
    assert_eq!(code, 0, "a product's tag netipv6-v0.1.1: {text}");
    fx.request("org-a/prog", "netevents-v0.1.1");
    let (code, text) = fx.run("source", C);
    assert_eq!(code, 0, "a product's tag netevents-v0.1.1: {text}");

    // The root steps: prepare clears an unsealed leftover, mode 0750, and starts no cidr.
    fx.request("org-a/prog", "v0.1.0");
    let src_dir = fx.path("source").join(C);
    let spool_dir = fx.path("spool").join(C);
    let before = fx.calls().len();
    std::fs::create_dir_all(src_dir.join("old")).unwrap();
    std::fs::create_dir_all(spool_dir.join("old")).unwrap();
    std::fs::write(src_dir.join("old/f"), "x").unwrap();
    std::fs::write(spool_dir.join("old/f"), "x").unwrap();
    let (code, text) = fx.run("prepare-source", C);
    assert_eq!(code, 0, "prepare-source: {text}");
    assert!(src_dir.is_dir() && !src_dir.join("old").exists());
    assert_eq!(mode_of(&src_dir), 0o750);
    let (code, text) = fx.run("prepare-spool", C);
    assert_eq!(code, 0, "prepare-spool: {text}");
    assert!(spool_dir.is_dir() && !spool_dir.join("old").exists());
    assert_eq!(fx.calls().len(), before, "a root step started cidr");

    // Seal: nothing to seal, a file with a second name, then a real seal.
    let (code, text) = fx.run("seal-source", C);
    assert_eq!(code, 2, "seal without a manifest: exit {code}: {text}");
    assert!(text.contains("nothing to seal"), "{text}");

    let out = src_dir.join("out");
    std::fs::create_dir_all(&out).unwrap();
    std::fs::write(out.join("source.bundle"), "data\n").unwrap();
    std::fs::hard_link(out.join("source.bundle"), out.join("b")).unwrap();
    let bundle_sha = sha256(b"data\n");
    std::fs::write(
        out.join("source.json"),
        format!(
            "{{\"schema\":1,\"repository\":\"org-a/prog\",\"tag\":\"v0.1.0\",\"commit\":\"{C}\",\"bundle_sha256\":\"{bundle_sha}\"}}\n"
        ),
    )
    .unwrap();
    let (code, text) = fx.run("seal-source", C);
    assert_eq!(code, 2, "seal with a hard-linked file: exit {code}: {text}");
    assert!(text.contains("more than one link"), "{text}");
    std::fs::remove_file(out.join("b")).unwrap();

    let (code, text) = fx.run("seal-source", C);
    assert_eq!(code, 0, "seal-source: {text}");
    assert!(src_dir.join("SEALED").is_file());
    let sealed_text = std::fs::read_to_string(src_dir.join("SEALED")).unwrap();
    assert!(
        sealed_text.contains(&format!("commit {C}")),
        "{sealed_text}"
    );
    // Nothing under the sealed directory is writable by group or others.
    fn any_group_other_writable(dir: &Path) -> bool {
        let meta = std::fs::symlink_metadata(dir).unwrap();
        if !meta.file_type().is_symlink() && meta.mode() & 0o022 != 0 {
            return true;
        }
        if meta.is_dir() && !meta.file_type().is_symlink() {
            return std::fs::read_dir(dir)
                .unwrap()
                .any(|entry| any_group_other_writable(&entry.unwrap().path()));
        }
        false
    }
    assert!(!any_group_other_writable(&src_dir), "seal left go-w bits");
    let (code, text) = fx.run("seal-source", C);
    assert_eq!(code, 0, "second seal: {text}");
    assert!(text.contains("sealed already"), "{text}");

    // A sealed source of the same repository, tag and commit is reused; prepare leaves it alone.
    let n = fx.calls().len();
    let (code, text) = fx.run("prepare-source", C);
    assert_eq!(code, 0, "prepare over a sealed source: {text}");
    assert!(
        out.join("source.bundle").is_file(),
        "prepare removed a sealed source"
    );
    let (code, text) = fx.run("source", C);
    assert_eq!(code, 0, "source reuse: {text}");
    assert_eq!(fx.calls().len(), n, "a sealed source was fetched again");

    // Another tag for the same commit is not the same result.
    fx.request("org-a/prog", "v0.2.0");
    let (code, text) = fx.run("prepare-source", C);
    assert_eq!(code, 0, "prepare for another tag: {text}");
    assert!(
        !out.join("source.bundle").exists(),
        "a sealed source of another tag was kept"
    );
    let (code, text) = fx.run("source", C);
    assert_eq!(code, 0, "source of another tag: {text}");
    assert_eq!(
        fx.calls().len(),
        n + 1,
        "the source of another tag was not fetched"
    );
    fx.request("org-a/prog", "v0.1.0");

    // The spool the same way, with one package file the manifest names.
    let spool_out_dir = spool_dir.join("out");
    std::fs::create_dir_all(&spool_out_dir).unwrap();
    let crate_bytes = b"crate bytes";
    std::fs::write(spool_out_dir.join("p-0.1.0.crate"), crate_bytes).unwrap();
    let good = sha256(crate_bytes);
    let spool_manifest = |commit: &str, digest: &str| {
        format!(
            "{{\"schema\":1,\"repository\":\"org-a/prog\",\"program\":\"p\",\"version\":\"0.1.0\",\"tag\":\"v0.1.0\",\"commit\":\"{commit}\",\"packages\":[{{\"registry\":\"crates\",\"name\":\"p\",\"file\":\"p-0.1.0.crate\",\"sha256\":\"{digest}\"}}]}}\n"
        )
    };
    std::fs::write(
        spool_out_dir.join("packages.json"),
        spool_manifest(C, &good),
    )
    .unwrap();
    let (code, text) = fx.run("seal-spool", C);
    assert_eq!(code, 0, "seal-spool: {text}");
    let n = fx.calls().len();
    let (code, text) = fx.run("spool", C);
    assert_eq!(code, 0, "spool reuse: {text}");
    assert_eq!(fx.calls().len(), n, "a sealed spool was built again");
    assert!(text.contains("nothing is built again"), "{text}");
    let (code, text) = fx.run("publish", C);
    assert_eq!(code, 0, "publish from sealed spool: {text}");
    assert!(
        fx.last_call()
            .contains(&format!("--from {} ", spool_out_dir.display())),
        "publish does not read the sealed spool: {}",
        fx.last_call()
    );

    // A package file taken away: not sealed, so the unit builds again (never "reuse").
    for p in [&spool_dir, &spool_out_dir] {
        let mut perms = std::fs::metadata(p).unwrap().permissions();
        perms.set_mode(perms.mode() | 0o200);
        std::fs::set_permissions(p, perms).unwrap();
    }
    std::fs::rename(
        spool_out_dir.join("p-0.1.0.crate"),
        spool_dir.join("crate.away"),
    )
    .unwrap();
    let n = fx.calls().len();
    let (code, _) = fx.run("spool", C);
    assert_eq!(code, 0);
    assert_eq!(
        fx.calls().len(),
        n + 1,
        "a spool with a missing package file was reused"
    );

    // The same for a file whose bytes are not the manifest's digest.
    std::fs::rename(
        spool_dir.join("crate.away"),
        spool_out_dir.join("p-0.1.0.crate"),
    )
    .unwrap();
    let mut perms = std::fs::metadata(spool_out_dir.join("p-0.1.0.crate"))
        .unwrap()
        .permissions();
    perms.set_mode(perms.mode() | 0o200);
    std::fs::set_permissions(spool_out_dir.join("p-0.1.0.crate"), perms).unwrap();
    std::fs::write(spool_out_dir.join("p-0.1.0.crate"), b"other bytes").unwrap();
    let n = fx.calls().len();
    let (code, _) = fx.run("spool", C);
    assert_eq!(code, 0);
    assert_eq!(
        fx.calls().len(),
        n + 1,
        "a spool whose package file differs from its digest was reused"
    );
    std::fs::write(spool_out_dir.join("p-0.1.0.crate"), crate_bytes).unwrap();
    let n = fx.calls().len();
    let (code, text) = fx.run("spool", C);
    assert_eq!(code, 0, "intact spool reuse: {text}");
    assert_eq!(fx.calls().len(), n, "the intact spool was not reused again");

    // A source without its bundle is fetched again.
    let src_dir2 = fx.path("source").join(C);
    let _ = std::fs::remove_dir_all(&src_dir2);
    let out2 = src_dir2.join("out");
    std::fs::create_dir_all(&out2).unwrap();
    std::fs::write(out2.join("source.bundle"), "bundle\n").unwrap();
    let bundle2_sha = sha256(b"bundle\n");
    std::fs::write(
        out2.join("source.json"),
        format!(
            "{{\"schema\":1,\"repository\":\"org-a/prog\",\"tag\":\"v0.1.0\",\"commit\":\"{C}\",\"bundle_sha256\":\"{bundle2_sha}\"}}\n"
        ),
    )
    .unwrap();
    let (code, text) = fx.run("seal-source", C);
    assert_eq!(code, 0, "seal-source (second): {text}");
    let n = fx.calls().len();
    let (code, text) = fx.run("source", C);
    assert_eq!(code, 0, "intact source reuse: {text}");
    assert_eq!(
        fx.calls().len(),
        n,
        "the intact sealed source was not reused"
    );
    let mut perms = std::fs::metadata(&out2).unwrap().permissions();
    perms.set_mode(perms.mode() | 0o200);
    std::fs::set_permissions(&out2, perms).unwrap();
    std::fs::remove_file(out2.join("source.bundle")).unwrap();
    let n = fx.calls().len();
    let (code, _) = fx.run("source", C);
    assert_eq!(code, 0);
    assert_eq!(
        fx.calls().len(),
        n + 1,
        "a source without its bundle was reused"
    );

    // A spool of another commit's manifest is not reused.
    std::fs::write(
        spool_out_dir.join("packages.json"),
        spool_manifest(OTHER_COMMIT, &good),
    )
    .unwrap();
    let n = fx.calls().len();
    let (code, _) = fx.run("spool", C);
    assert_eq!(code, 0);
    assert_eq!(
        fx.calls().len(),
        n + 1,
        "a spool that names another commit was reused"
    );

    // The failure handler: a failure status for a repository of the permit; the key is a header, never printed text.
    let forge = FakeForge::start();
    fx.request("org-a/prog", "v0.1.0");
    let (code, text) = fx.failed_run(&forge, "cidrspool@x.service", "timeout");
    assert_eq!(code, 0, "failed: {text}");
    assert_eq!(forge.count(), 1);
    let raw = &forge.all()[0];
    assert!(
        raw.contains(&format!("POST /api/v1/repos/org-a/prog/statuses/{C} HTTP/")),
        "{raw}"
    );
    let header_value = ["test", "token", "value"].join("-");
    assert!(
        raw.to_lowercase()
            .contains(&format!("authorization: token {header_value}").to_lowercase()),
        "{raw}"
    );
    assert!(!text.contains(&header_value), "the key was printed: {text}");
    assert!(
        !raw.lines().next().unwrap_or("").contains("test-token"),
        "key in the request line"
    );
    let body = forge.last_body();
    assert_eq!(body["state"], "failure");
    assert_eq!(body["context"], "release-publish");
    assert_eq!(body["description"], "release chain: cidrspool timeout");

    // A failed fetch reaches the handler as the dependency failure of the publish unit: the unit is named from systemd.
    write_systemctl(
        &fx,
        "#!/usr/bin/env bash\ncase $* in *cidrsource@*) echo exit-code ;; *) echo success ;; esac\n",
    );
    let (code, text) = fx.failed_run(&forge, "cidrpublish@x.service", "success");
    assert_eq!(code, 0, "failed dependency: {text}");
    assert_eq!(
        forge.last_body()["description"],
        "release chain: cidrsource exit-code"
    );

    // The reason the failed unit gave: the last refusal of THIS run in its own log, printable, cut at 100 characters.
    let logs = fx.path("logs");
    std::fs::create_dir_all(&logs).unwrap();
    let start = format!("release-chain: source repository org-a/prog tag v0.1.0 commit {C}\n");
    let log_path = logs.join(format!("cidrsource@{C}.service.log"));
    let failed_with_logs = |fx: &Fixture, forge: &FakeForge| {
        let cred = fx.path("cred").display().to_string();
        let bin = fx.path("bin").display().to_string();
        let path = format!("{bin}:{}", std::env::var("PATH").unwrap_or_default());
        let forge_base = forge.base.clone();
        let logs_text = logs.display().to_string();
        fx.run_env(
            "failed",
            C,
            &[
                ("RC_FORGE", forge_base.as_str()),
                ("CREDENTIALS_DIRECTORY", cred.as_str()),
                ("MONITOR_UNIT", "cidrpublish@x.service"),
                ("MONITOR_SERVICE_RESULT", "success"),
                ("RC_LOGS", logs_text.as_str()),
                ("PATH", path.as_str()),
            ],
            &[],
        )
    };

    std::fs::write(
        &log_path,
        format!(
            "{start}Error: an older run refused for a reason that must not be posted again\n{start}cidr release source: gate signature: verified (signer-user)\nError: --forge \"http://forge.invalid\" is not an https address (plain http is accepted for this machine only)\ncidr release source: gate main: {C} is on it\nsome later noise\n"
        ),
    )
    .unwrap();
    let (code, text) = failed_with_logs(&fx, &forge);
    assert_eq!(code, 0, "failed with log reason: {text}");
    let description = forge.last_body()["description"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        description.starts_with(
            "release chain: cidrsource exit-code: --forge \"http://forge.invalid\" is not an https address (plain http is accepted for this machine"
        ),
        "{description}"
    );
    for stale in ["gate main", "later noise", "older run"] {
        assert!(!description.contains(stale), "{description}");
    }

    // A clean current run after an older run's refusal posts no stale reason.
    std::fs::write(
        &log_path,
        format!(
            "{start}Error: an older run refused for a reason that must not be posted again\n{start}cidr release source: gate signature: verified (signer-user)\n"
        ),
    )
    .unwrap();
    let (code, text) = failed_with_logs(&fx, &forge);
    assert_eq!(code, 0, "failed clean run: {text}");
    assert_eq!(
        forge.last_body()["description"],
        "release chain: cidrsource exit-code"
    );

    // This script's own refusal is a reason too, and the last one of the run wins.
    std::fs::write(
        &log_path,
        format!(
            "{start}release-chain: REFUSED: the first one\nrelease-chain: REFUSED: the tag names another commit\n"
        ),
    )
    .unwrap();
    let (code, text) = failed_with_logs(&fx, &forge);
    assert_eq!(code, 0, "failed with chain refusal: {text}");
    assert!(
        forge.last_body()["description"]
            .as_str()
            .unwrap()
            .contains("cidrsource exit-code: the tag names another commit"),
        "{}",
        forge.last_body()["description"]
    );

    // A unit name that is no unit of the chain is never used as a file name.
    std::fs::write(fx.path("secret.log"), "Error: leaked\n").unwrap();
    let cred = fx.path("cred").display().to_string();
    let bin = fx.path("bin").display().to_string();
    let path = format!("{bin}:{}", std::env::var("PATH").unwrap_or_default());
    let forge_base = forge.base.clone();
    let logs_text = logs.display().to_string();
    let before = forge.count();
    let (code, text) = fx.run_env(
        "failed",
        C,
        &[
            ("RC_FORGE", forge_base.as_str()),
            ("CREDENTIALS_DIRECTORY", cred.as_str()),
            ("MONITOR_UNIT", "../secret"),
            ("MONITOR_SERVICE_RESULT", "timeout"),
            ("RC_LOGS", logs_text.as_str()),
            ("PATH", path.as_str()),
        ],
        &[],
    );
    assert_eq!(code, 0, "failed with a foreign unit name: {text}");
    assert_eq!(forge.count(), before + 1);
    assert!(
        !forge.last_body()["description"]
            .as_str()
            .unwrap()
            .contains("leaked"),
        "{}",
        forge.last_body()["description"]
    );

    // Both dependency probes say success: the failure is worded as before the publish unit ran.
    write_systemctl(&fx, "#!/usr/bin/env bash\necho success\n");
    let (code, text) = fx.failed_run(&forge, "cidrpublish@x.service", "success");
    assert_eq!(code, 0, "failed unnamed dependency: {text}");
    assert!(
        forge.last_body()["description"]
            .as_str()
            .unwrap()
            .contains("failed before the publish unit ran"),
        "{}",
        forge.last_body()["description"]
    );
    let _ = std::fs::remove_file(fx.path("bin/systemctl"));

    // A repository outside the permit: refused before anything is posted.
    fx.request("x/outside", "v0.1.0");
    let before = forge.count();
    let (code, text) = fx.failed_run(&forge, "cidrspool@x.service", "timeout");
    assert_eq!(code, 2, "failed outside the permit: exit {code}: {text}");
    assert_eq!(
        forge.count(),
        before,
        "a status was posted outside the permit"
    );
    fx.request("org-a/prog", "v0.1.0");

    // Refusals, none of which starts cidr.
    fx.expect_refused("bad mode", ("fetch", C));
    fx.expect_refused("no mode", ("", C));
    fx.expect_refused("short commit", ("source", "1234"));
    fx.expect_refused(
        "uppercase commit",
        ("source", "1111111111111111111111111111111111111AAA"),
    );
    let req = fx.path("req").join(C);
    let _ = std::fs::remove_file(&req);
    fx.expect_refused("no request", ("source", C));
    std::fs::write(&req, "REPO=org-a/prog\n").unwrap();
    fx.expect_refused("no tag", ("source", C));
    std::fs::write(&req, "TAG=v0.1.0\n").unwrap();
    fx.expect_refused("no repository", ("source", C));
    fx.request("org-a/prog/../x", "v0.1.0");
    fx.expect_refused("repository shape", ("source", C));
    fx.request("prog", "v0.1.0");
    fx.expect_refused("repository without an owner", ("source", C));
    fx.request("org-a/prog", "aur/1.0-1");
    fx.expect_refused("an AUR packaging tag", ("source", C));
    fx.request("org-a/prog", "main");
    fx.expect_refused("a branch name as a tag", ("source", C));
    fx.request("org-a/prog", "v1.0");
    fx.expect_refused("a tag without a patch number", ("source", C));
    fx.request("org-a/prog", "v1.0.0 --out /etc");
    fx.expect_refused("a tag with arguments in it", ("source", C));
    fx.request("org-a/prog", "v0.1.0");
    fx.expect_refused_env(
        "an unknown signature mode",
        ("source", C),
        &[("RC_SIGNATURE", "both")],
        &[],
    );
    fx.expect_refused_env("no signature mode", ("source", C), &[], &["RC_SIGNATURE"]);
    fx.request("x/outside", "v0.1.0");
    fx.expect_refused("a repository outside the permit", ("source", C));
    let (_, text) = fx.run("source", C);
    assert!(text.contains("not in the owner"), "{text}");
    fx.request("x/outside", "v0.1.0");
    fx.expect_refused("a repository outside the permit (build)", ("spool", C));
    fx.request("x/outside", "v0.1.0");
    fx.expect_refused("a repository outside the permit (publish)", ("publish", C));
    let _ = std::fs::remove_file(&req);
    symlink(fx.path("permit.toml"), &req).unwrap();
    fx.expect_refused("a symlinked request", ("source", C));
    let _ = std::fs::remove_file(&req);
    std::fs::write(fx.path("empty.toml"), "schema = 1\n").unwrap();
    fx.request("org-a/prog", "v0.1.0");
    let empty_permit = fx.path("empty.toml").display().to_string();
    fx.expect_refused_env(
        "an empty permit",
        ("source", C),
        &[("RC_PERMIT", empty_permit.as_str())],
        &[],
    );
    std::fs::write(fx.path("broken.toml"), "this is not toml [[\n").unwrap();
    let broken_permit = fx.path("broken.toml").display().to_string();
    fx.expect_refused_env(
        "a permit that does not parse",
        ("source", C),
        &[("RC_PERMIT", broken_permit.as_str())],
        &[],
    );
}

#[test]
fn without_rc_cidr_the_command_runs_in_process() {
    // No recorder: the spool runs in-process, reads the (absent) source directory and fails as cidr itself fails
    // (exit 1, an `Error:` line), never as a chain refusal (exit 2).
    let fx = fixture();
    fx.request("org-a/prog", "v0.1.0");
    let (code, text) = fx.run_env("spool", C, &[], &["RC_CIDR"]);
    assert_eq!(
        code, 1,
        "in-process spool of an absent source: exit {code}: {text}"
    );
    assert!(text.contains("Error:"), "{text}");
    assert!(!text.contains("REFUSED"), "{text}");
}

#[test]
fn seal_refuses_a_preexisting_sealed_symlink() {
    let fx = fixture();
    fx.request("org-a/prog", "v0.1.0");
    let src_dir = fx.path("source").join(C);
    let out = src_dir.join("out");
    std::fs::create_dir_all(&out).unwrap();
    std::fs::write(out.join("source.bundle"), "data\n").unwrap();
    let bundle_sha = sha256(b"data\n");
    std::fs::write(
        out.join("source.json"),
        format!(
            "{{\"schema\":1,\"repository\":\"org-a/prog\",\"tag\":\"v0.1.0\",\"commit\":\"{C}\",\"bundle_sha256\":\"{bundle_sha}\"}}\n"
        ),
    )
    .unwrap();
    let outside = fx.path("outside.txt");
    std::fs::write(&outside, "keep me\n").unwrap();
    symlink(&outside, src_dir.join("SEALED")).unwrap();

    let (code, text) = fx.run("seal-source", C);
    assert_eq!(code, 2, "seal with symlinked SEALED: exit {code}: {text}");
    assert!(text.contains("REFUSED"), "{text}");
    assert_eq!(
        std::fs::read_to_string(&outside).unwrap(),
        "keep me\n",
        "seal followed the SEALED symlink"
    );
}

#[test]
fn failed_logs_full_reason_while_truncating_json_description() {
    let fx = fixture();
    let forge = FakeForge::start();
    fx.request("org-a/prog", "v0.1.0");
    let logs = fx.path("logs");
    std::fs::create_dir_all(&logs).unwrap();
    let unit = format!("cidrpublishdry@{C}.service");
    let reason = format!("{}TAILMARK", "a".repeat(92));
    assert_eq!(reason.len(), 100);
    let start = format!("release-chain: dry repository org-a/prog tag v0.1.0 commit {C}\n");
    std::fs::write(
        logs.join(format!("{unit}.log")),
        format!("{start}Error: {reason}\n"),
    )
    .unwrap();

    let cred = fx.path("cred").display().to_string();
    let forge_base = forge.base.clone();
    let logs_text = logs.display().to_string();
    let (code, text) = fx.run_env(
        "failed",
        C,
        &[
            ("RC_FORGE", forge_base.as_str()),
            ("CREDENTIALS_DIRECTORY", cred.as_str()),
            ("MONITOR_UNIT", unit.as_str()),
            ("MONITOR_SERVICE_RESULT", "start-limit-hit"),
            ("RC_LOGS", logs_text.as_str()),
        ],
        &[],
    );
    assert_eq!(code, 0, "failed long reason: {text}");
    let description = forge.last_body()["description"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(description.chars().count(), 140, "{description}");
    assert!(!description.contains("TAILMARK"), "{description}");
    assert!(
        text.contains("TAILMARK"),
        "stdout truncated why_full: {text}"
    );
}
