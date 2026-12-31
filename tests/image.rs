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

/// [`digest`] under a name a method with an argument `digest` can use.
fn digest_of(bytes: &[u8]) -> String {
    digest(bytes)
}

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
        let table = std::fs::read(self.repo.path().join(".ci/release.toml")).unwrap();
        self.fake.with(|s| {
            s.tags.insert(TAG.into(), SHA.into());
            s.annotated
                .insert(TAG.into(), ("9".repeat(40), true, "signer / ABCDEF".into()));
            s.ancestors.insert(SHA.into());
            s.statuses
                .insert("ci".into(), vec![("success".into(), String::new())]);
            s.repo_files.insert(".ci/release.toml".into(), table);
        });
    }

    fn publish(&self) -> Output {
        self.publish_permitted("image")
    }

    /// Publish with a permit for one channel alone.
    fn publish_permitted(&self, channel: &str) -> Output {
        let creds = self.dir("creds");
        std::fs::create_dir_all(&creds).unwrap();
        std::fs::write(creds.join("forge-write"), WRITE).unwrap();
        std::fs::write(
            self.dir("permit.toml"),
            format!("schema = 1\n[[repository]]\nname = \"o/r\"\nchannels = [\"{channel}\"]\n"),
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

    /// The table with `from` replaced by `to`, which must be in it.
    fn change(&self, from: &str, to: &str) -> String {
        let table = self.table();
        assert!(table.contains(from), "{from}");
        table.replacen(from, to, 1)
    }

    /// The digest of the base's manifest for this test's processor, which its index names second.
    fn manifest(&self) -> String {
        self.fake.with(|s| {
            let index = &s.oci.manifests[&("base/os".to_owned(), self.base.clone())];
            let index: Value = serde_json::from_slice(index).unwrap();
            index["manifests"][1]["digest"].as_str().unwrap().to_owned()
        })
    }

    /// The document at `digest` in the base's repository, changed and stored again; its new digest.
    fn rebase(&self, digest: &str, change: impl FnOnce(&mut Value)) -> String {
        self.fake.with(|s| {
            let old = s.oci.manifests[&("base/os".to_owned(), digest.to_owned())].clone();
            let mut document: Value = serde_json::from_slice(&old).unwrap();
            change(&mut document);
            let bytes = document.to_string().into_bytes();
            let new = digest_of(&bytes);
            s.oci
                .manifests
                .insert(("base/os".into(), new.clone()), bytes);
            new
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
    // The base's layer, one for each of the two files, and the configuration.
    assert_eq!(blobs(&rig), 4);
    assert_eq!(rig.uploads(), 4);

    // A second start finds the image and sends nothing.
    rig.published();
    assert_eq!(rig.uploads(), 4);

    // Half there: the manifest and one blob are gone. Only what is missing is sent.
    rig.fake.with(|s| {
        s.oci.manifests.remove(&("o/server".into(), "1.2.0".into()));
        s.oci.blobs.remove(&("o/server".into(), digest(BASE_LAYER)));
    });
    rig.published();
    assert_eq!(rig.uploads(), 5);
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
    assert_eq!(rig.uploads(), 5);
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

/// A `.tar.gz` of `(name, mode, bytes)`; a name that ends with `/` is a directory.
fn archive(entries: &[(&str, u32, &[u8])]) -> Vec<u8> {
    let mut tar = tar::Builder::new(Vec::new());
    for (name, mode, bytes) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(if name.ends_with('/') {
            tar::EntryType::Directory
        } else {
            tar::EntryType::Regular
        });
        // Written into the header as it is: `append_data` would refuse the names a test wants refused by cidr.
        header.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
        header.set_size(bytes.len() as u64);
        header.set_mode(*mode);
        header.set_mtime(1_234_567);
        header.set_uid(1000);
        header.set_cksum();
        tar.append(&header, *bytes).unwrap();
    }
    let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    std::io::Write::write_all(&mut gzip, &tar.into_inner().unwrap()).unwrap();
    gzip.finish().unwrap()
}

/// The layers of the pushed image that lie on the base's one, as the registry holds them.
fn tops(rig: &Rig) -> Vec<(String, Vec<u8>)> {
    let manifest: Value = serde_json::from_slice(&rig.pushed_manifest().unwrap()).unwrap();
    let layers = manifest["layers"].as_array().unwrap();
    layers[1..]
        .iter()
        .map(|layer| {
            let name = layer["digest"].as_str().unwrap().to_owned();
            let held = rig
                .fake
                .with(|s| s.oci.blobs[&("o/server".to_owned(), name.clone())].clone());
            assert_eq!(layer["size"], held.len());
            (name, held)
        })
        .collect()
}

/// `(path, mode, bytes)` of every file cidr put on the base, each checked to be a plain file of nobody at time 0.
fn pushed_files(rig: &Rig) -> Vec<(String, u32, Vec<u8>)> {
    let mut files = Vec::new();
    for (_, layer) in tops(rig) {
        let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(layer.as_slice()));
        for entry in tar.entries().unwrap() {
            let mut entry = entry.unwrap();
            let header = entry.header().clone();
            assert_eq!(header.entry_type(), tar::EntryType::Regular);
            assert_eq!((header.uid().unwrap(), header.gid().unwrap()), (0, 0));
            assert_eq!(header.mtime().unwrap(), 0);
            let path = entry.path().unwrap().display().to_string();
            let mut bytes = Vec::new();
            std::io::Read::read_to_end(&mut entry, &mut bytes).unwrap();
            files.push((path, header.mode().unwrap(), bytes));
        }
    }
    files
}

/// What several versions a day live from: the program changed, the settings did not. (The registry is brought into the
/// state that the version before has left: everything is there but the program's layer and the tag.)
#[test]
fn an_unchanged_file_is_neither_fetched_nor_sent_again() {
    let rig = Rig::new();
    rig.release();
    rig.published();
    let program = tops(&rig)[0].0.clone();
    rig.fake.with(|s| {
        s.oci.manifests.remove(&("o/server".into(), "1.2.0".into()));
        s.oci.blobs.remove(&("o/server".into(), program));
        s.log.clear();
    });
    rig.published();
    assert_eq!(rig.uploads(), 1);
    assert_eq!(rig.fake.count("GET /files/server-v1.0.0"), 1);
    assert_eq!(rig.fake.count("GET /files/settings"), 0);
}

/// The order of the entries in the table is no part of the image.
#[test]
fn another_order_of_the_table_gives_the_same_image() {
    let rig = Rig::new();
    assert!(rig.build_into("one").status.success());
    let table = rig.table();
    let mut lines: Vec<&str> = table.lines().collect();
    let first = lines
        .iter()
        .position(|l| l.contains("/app/server\""))
        .unwrap();
    let first = if lines[first].contains("url") {
        first
    } else {
        lines.iter().position(|l| l.contains("url")).unwrap()
    };
    lines.swap(first, first + 1);
    rig.declare(&lines.join("\n"));
    assert!(rig.build_into("two").status.success());
    let name = cidr::image::MANIFEST;
    assert_eq!(read(&rig.dir("one"), name), read(&rig.dir("two"), name));
}

/// The manifest of the release decides what is pushed. A layer that comes out differently (as with another compressor)
/// is refused, and the tag is not written.
#[test]
fn a_layer_that_is_not_the_one_the_manifest_names_is_refused() {
    let rig = Rig::new();
    rig.release();
    let changed = rig.change("/etc/server.toml\" }", "/etc/other.toml\" }");
    rig.fake.with(|s| {
        s.repo_files
            .insert(".ci/release.toml".into(), changed.into_bytes());
    });
    let out = rig.publish();
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        !out.status.success() && said.contains("when it is made again"),
        "{said}"
    );
    assert_eq!(rig.pushed_manifest(), None);
}

#[test]
fn an_unpacked_archive_puts_its_files_below_its_path() {
    let rig = Rig::new();
    let folder = archive(&[
        ("./", 0o755, b""),
        ("./index.html", 0o600, b"page"),
        ("./bin/", 0o755, b""),
        ("./bin/run", 0o700, b"run"),
    ]);
    rig.fake.with(|s| {
        s.oci.files.insert("settings".into(), folder.clone());
    });
    let table = rig.change(&hex_of(SETTINGS), &hex_of(&folder)).replace(
        "path = \"/etc/server.toml\"",
        "path = \"/srv/web\", unpack = true",
    );
    rig.declare(&table);
    rig.release();
    rig.published();
    assert_eq!(
        pushed_files(&rig),
        [
            ("app/server".to_owned(), 0o755, SERVER.to_vec()),
            ("srv/web/bin/run".to_owned(), 0o755, b"run".to_vec()),
            ("srv/web/index.html".to_owned(), 0o644, b"page".to_vec()),
        ]
    );
    // The configuration names the layer by the digest of the tar, not of the compressed file.
    let layer = tops(&rig)[1].1.clone();
    let mut tar = Vec::new();
    std::io::Read::read_to_end(
        &mut flate2::read::GzDecoder::new(layer.as_slice()),
        &mut tar,
    )
    .unwrap();
    let config: Value =
        serde_json::from_slice(&read(&rig.dir("out"), cidr::image::CONFIG)).unwrap();
    assert_eq!(config["rootfs"]["diff_ids"][2], digest(&tar));

    // An archive that leaves its directory, deletes, or meets a file the table names.
    for (name, at, said) in [
        ("../server", "/srv/web", "plain path"),
        ("a/.wh.b", "/srv/web", "plain path"),
        ("server", "/app", "named twice"),
        ("server/x", "/app", "both a file and a directory"),
        ("only/", "/srv/web", "holds no file"),
    ] {
        let folder = archive(&[(name, 0o644, b"")]);
        rig.fake.with(|s| {
            s.oci.files.insert("settings".into(), folder.clone());
        });
        let table = rig.change(&hex_of(SETTINGS), &hex_of(&folder)).replace(
            "path = \"/etc/server.toml\"",
            &format!("path = \"{at}\", unpack = true"),
        );
        rig.declare(&table);
        let refusal = rig.refusal();
        assert!(refusal.contains(said), "{name}: {refusal}");
    }
}

#[test]
fn a_private_file_is_read_by_the_upload_with_the_read_credential_and_by_nobody_else() {
    let rig = Rig::new();
    rig.fake.with(|s| {
        s.oci.private_files.insert("settings".into());
    });
    // The build holds no login: it leaves the image to the upload and says so.
    let made = rig.build_into("out");
    let said = String::from_utf8_lossy(&made.stderr).into_owned();
    assert!(
        made.status.success() && said.contains("without a login"),
        "{said}"
    );
    assert_eq!(
        std::fs::read_dir(rig.dir("out").join("files"))
            .unwrap()
            .count(),
        0
    );
    let from = rig.dir("out").display().to_string();
    // What an upload that was stopped while it wrote the image leaves: a part of a file, and the build's own record.
    std::fs::write(rig.dir("out").join("files").join(cidr::image::CONFIG), b"{").unwrap();
    for _ in 0..2 {
        // A second start finds the image and the draft as the first one left them.
        rig.ok(true, &["release", "upload", "--from", &from]);
    }
    rig.fake.with(|s| {
        let logins = &s.oci.logins;
        // The files of the forge got the read credential, never the one that writes.
        assert!(logins
            .iter()
            .filter(|(path, _)| path.starts_with("/files/"))
            .all(|(_, auth)| *auth == format!("Bearer {READ}")));
        assert!(logins.iter().any(|(path, _)| path == "/files/settings"));
        // The base's registry got only the token it hands to anybody.
        assert!(logins
            .iter()
            .filter(|(path, _)| path.starts_with("/v2/base/"))
            .all(|(_, auth)| auth == "Bearer t:base/os"));
    });

    // The same image as from files anybody can read.
    rig.fake.with(|s| s.oci.private_files.clear());
    assert!(rig.build_into("open").status.success());
    for name in cidr::image::ASSETS {
        assert_eq!(
            read(&rig.dir("out"), name),
            read(&rig.dir("open"), name),
            "{name}"
        );
    }
}

/// Between the two jobs of a release the build lies in the forge's artifact store, which keeps files only: the empty
/// folder the build leaves for a private image does not arrive (first seen on 2026-12-29).
#[test]
fn a_private_image_is_put_together_though_its_empty_folder_got_lost_on_the_way() {
    let rig = Rig::new();
    rig.fake.with(|s| {
        s.oci.private_files.insert("settings".into());
    });
    assert!(rig.build_into("out").status.success());
    std::fs::remove_dir(rig.dir("out").join("files")).unwrap();
    let from = rig.dir("out").display().to_string();
    rig.ok(true, &["release", "upload", "--from", &from]);
    rig.fake.with(|s| s.oci.private_files.clear());
    assert!(rig.build_into("open").status.success());
    let name = cidr::image::MANIFEST;
    assert_eq!(read(&rig.dir("out"), name), read(&rig.dir("open"), name));
}

/// The publication makes the layers again, so it reads the private files too: with its own credential, at the forge alone.
#[test]
fn the_publication_reads_a_private_file_with_its_own_credential() {
    let rig = Rig::new();
    rig.fake.with(|s| {
        s.oci.private_files.insert("settings".into());
    });
    rig.release();
    rig.fake.with(|s| s.oci.logins.clear());
    rig.published();
    assert_eq!(
        pushed_files(&rig),
        [
            ("app/server".to_owned(), 0o755, SERVER.to_vec()),
            ("etc/server.toml".to_owned(), 0o644, SETTINGS.to_vec()),
        ]
    );
    rig.fake.with(|s| {
        let read = |path: &str, auth: String| s.oci.logins.contains(&(path.to_owned(), auth));
        assert!(read("/files/settings", format!("Bearer {WRITE}")));
        assert!(!s
            .oci
            .logins
            .iter()
            .any(|(path, auth)| path.starts_with("/v2/base/") && auth.contains(WRITE)));
    });
}

/// A runner reaches the forge at an address of its own network, the table names the forge's public one: it is one forge
/// (first seen on 2026-12-29). Any other address still gets no login.
#[test]
fn a_private_file_at_the_address_the_forge_calls_its_own_is_read_with_the_login() {
    for (own, read) in [(true, true), (false, false)] {
        let (rig, public) = (Rig::new(), Fake::start());
        for fake in [&rig.fake, &public] {
            fake.with(|s| {
                s.oci.private_files.insert("settings".into());
            });
        }
        let files = rig.fake.with(|s| s.oci.files.clone());
        public.with(|s| s.oci.files = files);
        if own {
            rig.fake.with(|s| s.public = Some(public.base()));
        }
        let settings = format!("{}/files/settings", rig.fake.base());
        rig.declare(&rig.change(&settings, &format!("{}/files/settings", public.base())));
        assert!(rig.build_into("out").status.success());
        let from = rig.dir("out").display().to_string();
        let out = rig.cidr(true, &["release", "upload", "--from", &from]);
        assert_eq!(
            out.status.success(),
            read,
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let sent = public.with(|s| s.oci.logins.iter().any(|(_, auth)| !auth.is_empty()));
        assert_eq!(sent, read);
    }
}

#[test]
fn a_file_of_another_address_never_gets_the_read_credential() {
    let (rig, other) = (Rig::new(), Fake::start());
    other.with(|s| {
        s.oci.files.insert("settings".into(), SETTINGS.to_vec());
        s.oci.private_files.insert("settings".into());
    });
    let table = rig.change(
        &format!("{}/files/settings", rig.fake.base()),
        &format!("{}/files/settings", other.base()),
    );
    rig.declare(&table);
    assert!(rig.build_into("out").status.success());
    let from = rig.dir("out").display().to_string();
    let out = rig.cidr(true, &["release", "upload", "--from", &from]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("answered 404"));
    other.with(|s| assert!(s.oci.logins.is_empty()));
}

#[test]
fn the_image_of_a_private_repository_says_that_its_owner_decides_who_sees_it() {
    let rig = Rig::new();
    rig.fake.with(|s| s.private = true);
    assert!(rig.build_into("out").status.success());
    let from = rig.dir("out").display().to_string();
    let out = rig.cidr(true, &["release", "upload", "--from", &from]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("visible as its OWNER"));
    assert!(rig.fake.with(|s| s.releases.is_empty()));

    rig.declare(&rig.change("user = ", "visibility = \"owner\"\nuser = "));
    rig.ok(true, &["release", "upload", "--from", &from]);
    // A repository that became private after its release: the publication asks again, before it sends anything.
    let later = Rig::new();
    later.release();
    later.fake.with(|s| s.private = true);
    let out = later.publish();
    let said = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        !out.status.success() && said.contains("visible as its OWNER"),
        "{said}"
    );
    assert_eq!((later.uploads(), later.pushed_manifest()), (0, None));

    rig.declare(&rig.change("user = ", "visibility = \"private\"\nuser = "));
    assert!(rig.refusal().contains("is not one"));
}

#[test]
fn a_base_that_is_not_a_whole_image_is_refused() {
    let rig = Rig::new();
    let manifest = rig.manifest();
    let type_of = |value: &'static str| {
        rig.rebase(&manifest, move |m| {
            m["config"]["mediaType"] = json!(value);
        })
    };
    let no_image = type_of("application/vnd.example.chart");
    let layer_more = rig.rebase(&manifest, |m| {
        let layer = m["layers"][0].clone();
        m["layers"].as_array_mut().unwrap().push(layer);
    });
    let other = rig.rebase(&manifest, |m| m["mediaType"] = json!("text/plain"));
    // Served under a digest that is not that of its bytes.
    let lie = digest(b"another");
    rig.fake.with(|s| {
        let bytes = s.oci.manifests[&("base/os".to_owned(), manifest.clone())].clone();
        s.oci
            .manifests
            .insert(("base/os".into(), lie.clone()), bytes);
    });
    for (base, said) in [
        (no_image, "configuration of the type"),
        (other, "manifest of the type"),
        (layer_more, "2 layers"),
        (lie, "under the digest"),
    ] {
        rig.declare(&rig.change(&rig.base, &base));
        let refusal = rig.refusal();
        assert!(refusal.contains(said), "{said}: {refusal}");
    }
    // Bytes of the configuration that are not its digest's.
    rig.fake.with(|s| {
        for ((_, key), bytes) in &mut s.oci.blobs {
            if *key != digest(BASE_LAYER) {
                *bytes = b"{}".to_vec();
            }
        }
    });
    rig.declare(&rig.table());
    assert!(rig.refusal().contains("under the digest"));
}

#[test]
fn an_address_a_registry_names_elsewhere_gets_nothing() {
    let (rig, other) = (Rig::new(), Fake::start());
    // The base sends to a place that is not https for its token.
    rig.fake
        .with(|s| s.oci.realm = "http://registry.example.org/token".into());
    assert!(rig.refusal().contains("not an https address"));
    // A realm that has a question of its own keeps it.
    let realm = format!("{}/v2/token?a=b", rig.fake.base());
    rig.fake.with(|s| s.oci.realm = realm);
    rig.release();
    // The forge names another address for the bytes of an upload: they are not sent there.
    rig.fake.with(|s| s.oci.upload_origin = other.base());
    let out = rig.publish();
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("not its own address")
            || String::from_utf8_lossy(&out.stderr).contains("not its own address")
    );
    assert_eq!(other.count(""), 0);
    assert_eq!(rig.pushed_manifest(), None);
}

#[test]
fn the_tag_is_written_last_and_only_with_a_permit() {
    let rig = Rig::new();
    rig.release();
    let out = rig.publish_permitted("generic");
    assert_eq!(rig.uploads(), 0, "{}", String::from_utf8_lossy(&out.stdout));
    assert_eq!(rig.pushed_manifest(), None);

    rig.published();
    let writes = rig.fake.with(|s| {
        let to_registry = |line: &&String| line.contains(" /v2/o/") && line.starts_with('P');
        s.log
            .iter()
            .filter(to_registry)
            .cloned()
            .collect::<Vec<_>>()
    });
    let tag = "PUT /v2/o/server/manifests/1.2.0";
    assert_eq!(writes.last().map(String::as_str), Some(tag));
    assert_eq!(writes.iter().filter(|w| *w == tag).count(), 1);
}

#[test]
fn a_layer_of_the_base_with_another_length_than_its_manifest_says_is_not_pushed() {
    let mut rig = Rig::new();
    let manifest = rig.manifest();
    rig.base = rig.rebase(&manifest, |m| m["layers"][0]["size"] = json!(1));
    rig.declare(&rig.table());
    rig.release();
    let out = rig.publish();
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        !out.status.success() && said.contains("its manifest names 1"),
        "{said}"
    );
    assert_eq!(rig.pushed_manifest(), None);
}

#[test]
fn a_program_of_another_kind_has_no_image_channel() {
    let rig = Rig::new();
    rig.declare(
        "schema = 1\n[[program]]\nname = \"server\"\nkind = \"binary\"\nversion = \"Cargo.toml\"\n\
         platforms = [\"linux-x86_64\"]\nbuild = [\"true\"]\nchannels = [\"image\"]\n\
         [program.artifacts]\nlinux-x86_64 = \"server-v{version}\"\n",
    );
    let refusal = rig.refusal();
    assert!(refusal.contains("image"), "{refusal}");
}
