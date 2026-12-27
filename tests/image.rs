//! The `image` kind end to end: the real `cidr` binary builds an image from released files on a base, releases it and
//! publishes it to the forge's registry, against a forge and registries in memory on a loopback socket (tests/support).
#![cfg(unix)]

mod support;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use support::{Fake, READ, SHA, WRITE};

const SERVER: &[u8] = b"a released server";
const SETTINGS: &[u8] = b"released settings";
const BASE_LAYER: &[u8] = b"the base's layer";
const TAG: &str = "v1.2.0";

fn digest(bytes: &[u8]) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(bytes)))
}

fn hex_of(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

struct Rig {
    fake: Fake,
    repo: tempfile::TempDir,
    scratch: tempfile::TempDir,
    /// The digest of the base's index, which the table names.
    base: String,
}

impl Rig {
    /// A repository declaring an image of two released files on a base that is an index of two processors.
    fn new() -> Rig {
        let rig = Rig {
            fake: Fake::start(),
            repo: tempfile::tempdir().unwrap(),
            scratch: tempfile::tempdir().unwrap(),
            base: String::new(),
        };
        let config = json!({"os": "linux", "architecture": "amd64", "config": {"Env": ["A=b"]},
            "rootfs": {"type": "layers", "diff_ids": [digest(b"uncompressed")]}})
        .to_string()
        .into_bytes();
        let manifest = json!({"schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {"digest": digest(&config), "size": config.len()},
            "layers": [{"mediaType": "application/vnd.oci.image.layer.v1.tar+gzip",
                "digest": digest(BASE_LAYER), "size": BASE_LAYER.len()}]})
        .to_string()
        .into_bytes();
        let index = json!({"schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.index.v1+json",
            "manifests": [
                {"digest": digest(b"arm"), "platform": {"os": "linux", "architecture": "arm64"}},
                {"digest": digest(&manifest), "platform": {"os": "linux", "architecture": "amd64"}}]})
        .to_string()
        .into_bytes();
        rig.fake.with(|s| {
            s.oci.files.insert("server-v1.0.0".into(), SERVER.to_vec());
            s.oci.files.insert("settings".into(), SETTINGS.to_vec());
            for bytes in [&config[..], BASE_LAYER] {
                s.oci
                    .blobs
                    .insert(("base/os".into(), digest(bytes)), bytes.to_vec());
            }
            for bytes in [&manifest, &index] {
                s.oci
                    .manifests
                    .insert(("base/os".into(), digest(bytes)), bytes.clone());
            }
        });
        let rig = Rig {
            base: digest(&index),
            ..rig
        };
        std::fs::write(
            rig.repo.path().join("Cargo.toml"),
            "[package]\nname = \"server\"\nversion = \"1.2.0\"\n",
        )
        .unwrap();
        rig.declare(&rig.table());
        std::fs::write(rig.scratch.path().join("read-token"), READ).unwrap();
        rig
    }

    /// The release table of the image.
    fn table(&self) -> String {
        let base = self.fake.base();
        let registry = base.trim_start_matches("http://");
        format!(
            r#"schema = 1

[[program]]
name = "server"
kind = "image"
version = "Cargo.toml"
base = "{registry}/base/os@{}"
command = ["/app/server", "--config", "/etc/server.toml"]
user = "65532:65532"
files = [
  {{ url = "{base}/files/server-v{{version}}", version = "1.0.0", sha256 = "{}", path = "/app/server", executable = true }},
  {{ url = "{base}/files/settings", version = "3", sha256 = "{}", path = "/etc/server.toml" }},
]
"#,
            self.base,
            hex_of(SERVER),
            hex_of(SETTINGS)
        )
    }

    fn declare(&self, table: &str) {
        std::fs::create_dir_all(self.repo.path().join(".ci")).unwrap();
        std::fs::write(self.repo.path().join(".ci/release.toml"), table).unwrap();
    }

    fn dir(&self, name: &str) -> PathBuf {
        self.scratch.path().join(name)
    }

    /// A step of the release; `token` for the steps that talk to the forge.
    fn cidr(&self, token: bool, args: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cidr"));
        command
            .args(args)
            .current_dir(self.repo.path())
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.repo.path())
            .env("CI_COMMIT_SHA", SHA);
        if token {
            command
                .env("GITHUB_SERVER_URL", self.fake.base())
                .env("GITHUB_REPOSITORY", "o/r")
                .env("CIDR_FORGE_TOKEN", WRITE)
                .env("CIDR_FORGE_READ_TOKEN_FILE", self.dir("read-token"))
                .env("CIDR_RELEASE_RETRY_DELAY", "0");
        }
        command.output().unwrap()
    }

    fn ok(&self, token: bool, args: &[&str]) {
        let out = self.cidr(token, args);
        assert!(
            out.status.success(),
            "cidr {args:?}: {}\n{}",
            String::from_utf8_lossy(&out.stderr),
            String::from_utf8_lossy(&out.stdout)
        );
    }

    fn build_into(&self, name: &str) -> Output {
        let out = self.dir(name).display().to_string();
        self.cidr(false, &["release", "build", "--out", &out])
    }

    /// What the build refuses with, when it must refuse.
    fn refusal(&self) -> String {
        let _ = std::fs::remove_dir_all(self.dir("refused"));
        let out = self.build_into("refused");
        assert!(!out.status.success(), "the build should refuse");
        String::from_utf8_lossy(&out.stderr).into_owned()
    }

    /// Build, upload, stage, seal and promote: the public release of version 1.2.0.
    fn release(&self) {
        let out = self.dir("out").display().to_string();
        let work = self.dir("work").display().to_string();
        assert!(self.build_into("out").status.success());
        self.ok(true, &["release", "upload", "--from", &out]);
        self.ok(true, &["release", "stage", "--work", &work]);
        self.ok(false, &["release", "seal", "--work", &work]);
        self.ok(true, &["release", "promote", "--work", &work]);
        // What the publication gates ask for besides: a signed tag on main and a green commit.
        let table = self.table();
        self.fake.with(|s| {
            s.tags.insert(TAG.into(), SHA.into());
            s.annotated
                .insert(TAG.into(), ("9".repeat(40), true, "signer / ABCDEF".into()));
            s.ancestors.insert(SHA.into());
            s.statuses
                .insert("ci".into(), vec![("success".into(), String::new())]);
            s.repo_files
                .insert(".ci/release.toml".into(), table.into_bytes());
        });
    }

    fn publish(&self) -> Output {
        let creds = self.dir("creds");
        std::fs::create_dir_all(&creds).unwrap();
        std::fs::write(creds.join("forge-write"), WRITE).unwrap();
        std::fs::write(
            self.dir("permit.toml"),
            "schema = 1\n[[repository]]\nname = \"o/r\"\nchannels = [\"image\"]\n",
        )
        .unwrap();
        Command::new(env!("CARGO_BIN_EXE_cidr"))
            .args(["release", "publish", "--forge", &self.fake.base()])
            .args(["--repo", "o/r", "--tag", TAG, "--commit", SHA])
            .args(["--signer", "signer", "--permit"])
            .arg(self.dir("permit.toml"))
            .arg("--state")
            .arg(self.dir("state"))
            .args(["--pace", "0", "--visible-delay", "0", "--ci-wait", "0"])
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("CREDENTIALS_DIRECTORY", creds)
            .output()
            .unwrap()
    }

    fn published(&self) {
        let out = self.publish();
        assert!(
            out.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn pushed_manifest(&self) -> Option<Vec<u8>> {
        self.fake.with(|s| {
            s.oci
                .manifests
                .get(&("o/server".into(), "1.2.0".into()))
                .cloned()
        })
    }

    fn uploads(&self) -> usize {
        self.fake.count("POST /v2/o/server/blobs/uploads/")
    }
}

fn read(dir: &Path, name: &str) -> Vec<u8> {
    std::fs::read(dir.join("files").join(name)).unwrap()
}

#[test]
fn the_same_input_gives_the_same_image_twice() {
    let rig = Rig::new();
    for out in ["one", "two"] {
        let made = rig.build_into(out);
        assert!(
            made.status.success(),
            "{}",
            String::from_utf8_lossy(&made.stderr)
        );
    }
    for name in cidr::image::ASSETS {
        assert_eq!(
            read(&rig.dir("one"), name),
            read(&rig.dir("two"), name),
            "{name}"
        );
    }
    let config: Value =
        serde_json::from_slice(&read(&rig.dir("one"), cidr::image::CONFIG)).unwrap();
    assert_eq!(config["config"]["User"], "65532:65532");
    assert_eq!(config["config"]["Env"], json!(["A=b"]));
    assert_eq!(config["config"]["Entrypoint"][0], "/app/server");
}

#[test]
fn a_released_image_is_pushed_once_completed_when_half_there_and_its_tag_never_moved() {
    let rig = Rig::new();
    rig.release();
    let (draft, files) = rig.fake.release(TAG).unwrap();
    assert!(!draft);
    let held = |name: &str| files.iter().find(|(n, _)| n == name).unwrap().1.clone();
    let manifest = held(cidr::image::MANIFEST);
    // The image digest stands in SHA256SUMS: it is the manifest's own line.
    assert!(String::from_utf8(held("SHA256SUMS"))
        .unwrap()
        .contains(&format!("{}  {}", hex_of(&manifest), cidr::image::MANIFEST)));

    rig.published();
    assert_eq!(rig.pushed_manifest(), Some(manifest.clone()));
    let blobs = |rig: &Rig| {
        rig.fake.with(|s| {
            s.oci
                .blobs
                .keys()
                .filter(|(repository, _)| repository == "o/server")
                .count()
        })
    };
    // The base's layer, ours and the configuration.
    assert_eq!(blobs(&rig), 3);
    assert_eq!(rig.uploads(), 3);

    // A second start finds the image and sends nothing.
    rig.published();
    assert_eq!(rig.uploads(), 3);

    // Half there: the manifest and one blob are gone. Only what is missing is sent.
    rig.fake.with(|s| {
        s.oci.manifests.remove(&("o/server".into(), "1.2.0".into()));
        s.oci.blobs.remove(&("o/server".into(), digest(BASE_LAYER)));
    });
    rig.published();
    assert_eq!(rig.uploads(), 4);
    assert_eq!(rig.pushed_manifest(), Some(manifest));

    // Another image under the tag: nothing is written over it.
    rig.fake.with(|s| {
        s.oci
            .manifests
            .insert(("o/server".into(), "1.2.0".into()), b"{}".to_vec());
    });
    let out = rig.publish();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout).contains("stopped"));
    assert_eq!(rig.pushed_manifest(), Some(b"{}".to_vec()));
    assert_eq!(rig.uploads(), 4);
}

#[test]
fn a_wrong_checksum_a_base_without_digest_and_a_path_twice_are_refused() {
    let rig = Rig::new();
    let table = rig.table();
    for (from, to, said) in [
        (hex_of(SERVER), "0".repeat(64), "the table names"),
        (
            format!("@{}", rig.base),
            ":latest".into(),
            "names no digest",
        ),
        (
            "/etc/server.toml\" }".into(),
            "/app/server\" }".into(),
            "named twice",
        ),
    ] {
        assert!(table.contains(&from), "{from}");
        rig.declare(&table.replacen(&from, &to, 1));
        let refusal = rig.refusal();
        assert!(refusal.contains(said), "{said}: {refusal}");
    }
}
