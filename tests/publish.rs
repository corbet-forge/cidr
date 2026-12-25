//! `cidr release publish` end to end: the real binary, started as the host unit starts it (credentials as files of a
//! directory, nothing secret in the environment or the arguments), against a forge and registries in memory.
#![cfg(unix)]
mod support;

use cidr::release::record::{Asset, Package, Record};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::PathBuf;
use std::process::{Command, Output};
use support::{Fake, SHA};

const TAG: &str = "v1.2.0";
const TAG_OBJECT: &str = "9999999999999999999999999999999999999999";

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// A `.crate` of the crate `thing` at 1.2.0.
fn krate() -> Vec<u8> {
    krate_of("thing", "1.2.0")
}

/// A `.crate` of the crate `name` at `version`.
fn krate_of(name: &str, version: &str) -> Vec<u8> {
    let manifest = format!("[package]\nname = \"{name}\"\nversion = \"{version}\"\ndescription = \"A thing\"\nlicense = \"MIT\"\n");
    let mut tar = tar::Builder::new(Vec::new());
    let toml_path = format!("{name}-{version}/Cargo.toml");
    let lib_path = format!("{name}-{version}/src/lib.rs");
    for (path, bytes) in [
        (toml_path.as_str(), manifest.as_bytes()),
        (lib_path.as_str(), &b"pub fn f() {}\n"[..]),
    ] {
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        tar.append_data(&mut header, path, bytes).unwrap();
    }
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(&tar.into_inner().unwrap()).unwrap();
    gz.finish().unwrap()
}

/// The line of `TABLE` that declares the crate.
const CRATES_PACKAGE: &str =
    "packages = [{ registry = \"crates\", name = \"thing\", file = \"thing-{version}.crate\" }]\n";

const DEB_BYTES: &[u8] = b"!<arch>\ndebian-binary placeholder";
const DEB_FILE: &str = "prog_1.2.0_amd64.deb";

const TABLE: &str = r#"
schema = 1

[[program]]
name = "prog"
kind = "binary"
version = "Cargo.toml"
platforms = ["linux-x86_64", "macos-arm64"]
artifacts = { linux-x86_64 = "prog-v{version}-linux-x86_64", macos-arm64 = "prog-v{version}-macos-arm64" }
build = ["true"]
legs = { macos = ["true"] }
channels = ["crates", "homebrew", "deb"]
packages = [{ registry = "crates", name = "thing", file = "thing-{version}.crate" }]

[program.homebrew]
description = "A tool for the tests"
homepage = "https://prog.example"
license = "MIT"
"#;

const PERMIT: &str = r#"
schema = 1

[[repository]]
name = "o/r"
channels = ["crates", "homebrew", "deb"]

[repository.homebrew]
tap = "o/tap"

[repository.deb]
distribution = "stable"
component = "main"
"#;

struct Rig {
    fake: Fake,
    dir: tempfile::TempDir,
    krate: Vec<u8>,
    /// Whether the unit is started with `--from` (the default), and the account it is told built the spool.
    from: std::cell::Cell<bool>,
    build_owner: std::cell::Cell<u32>,
    sha: String,
}

impl Rig {
    fn spool(&self) -> PathBuf {
        self.dir.path().join("build").join("spool")
    }
}

impl Rig {
    fn new() -> Rig {
        Rig::with(TABLE, PERMIT, true)
    }

    /// A released `v1.2.0` of `o/r` on the fake forge: signed tag, on main, CI green, its release public with the record.
    fn with(table: &str, permit: &str, both_platforms: bool) -> Rig {
        Rig::at(table, permit, both_platforms, SHA)
    }

    /// The same, for a release whose tag names `sha` (a commit of a real repository for the build unit's tests).
    fn at(table: &str, permit: &str, both_platforms: bool, sha: &str) -> Rig {
        Rig::released(table, permit, both_platforms, sha, "1.2.0")
    }

    /// The same, for a release record (and a spool) of `version` under the tag `v1.2.0`.
    fn released(table: &str, permit: &str, both_platforms: bool, sha: &str, version: &str) -> Rig {
        let fake = Fake::start();
        let krate = krate_of("thing", version);
        let linux = b"linux-binary".to_vec();
        let mac = b"mac-binary".to_vec();
        let base = fake.base();
        let asset = |name: &str, platform: Option<&str>, bytes: &[u8]| Asset {
            name: name.into(),
            platform: platform.map(str::to_owned),
            size: bytes.len() as u64,
            sha256: sha256(bytes),
            url: format!("{base}/o/r/releases/download/{TAG}/{name}"),
        };
        let mut assets = vec![asset(
            &format!("prog-v{version}-linux-x86_64"),
            Some("linux-x86_64"),
            &linux,
        )];
        if both_platforms {
            assets.push(asset(
                &format!("prog-v{version}-macos-arm64"),
                Some("macos-arm64"),
                &mac,
            ));
        }
        let record = Record {
            schema: 1,
            program: "prog".into(),
            product: None,
            repository: "o/r".into(),
            version: version.into(),
            class: "minor".into(),
            commit: sha.into(),
            tag: TAG.into(),
            release_url: format!("{base}/o/r/releases/tag/{TAG}"),
            assets,
            packages: vec![Package {
                registry: "deb".into(),
                name: "prog".into(),
                file: DEB_FILE.into(),
                sha256: sha256(DEB_BYTES),
            }],
            toolchain: Default::default(),
        };
        let record_bytes = record.to_json().unwrap().into_bytes();
        let mut files: Vec<(String, Vec<u8>)> = vec![
            (format!("prog-v{version}-linux-x86_64"), linux),
            // A file of the release under the crate's name that is not the build unit's: no channel may take it.
            ("thing-1.2.0.crate".into(), b"a replaced crate".to_vec()),
            (DEB_FILE.into(), DEB_BYTES.to_vec()),
            ("release-record.json".into(), record_bytes),
        ];
        if both_platforms {
            files.push((format!("prog-v{version}-macos-arm64"), mac));
        }
        files.sort();
        let sums: String = files
            .iter()
            .map(|(n, b)| format!("{}  {n}\n", sha256(b)))
            .collect();
        let sums_digest = sha256(sums.as_bytes());
        files.push(("SHA256SUMS".into(), sums.into_bytes()));
        fake.with(|s| {
            // The release job's record of the SHA256SUMS it published (`cidr release promote`).
            s.statuses.insert(
                format!("release-sums/{TAG}"),
                vec![("success".into(), format!("sha256:{sums_digest}"))],
            );
            s.tags.insert(TAG.into(), sha.into());
            s.branches.insert("main".into(), sha.into());
            s.annotated.insert(
                TAG.into(),
                (TAG_OBJECT.into(), true, "signer / ABCDEF".into()),
            );
            s.ancestors.insert(sha.into());
            s.statuses
                .insert("ci".into(), vec![("success".into(), String::new())]);
            s.repo_files
                .insert(".ci/release.toml".into(), table.as_bytes().to_vec());
            s.next += 1;
            let id = s.next;
            s.releases.push(support::StoredRelease {
                id,
                tag: TAG.into(),
                target: sha.into(),
                draft: false,
                prerelease: false,
                title: "1.2.0".into(),
                notes: String::new(),
                files: files
                    .into_iter()
                    .enumerate()
                    .map(|(i, (name, bytes))| support::StoredFile {
                        id: 1000 + i as u64,
                        name,
                        bytes,
                    })
                    .collect(),
            });
            // crates.io knows the name (an earlier version), not this one; the Debian registry will serve the upload.
            s.crates
                .insert(("thing".into(), "1.1.0".into()), "0".repeat(64));
            s.debs
                .insert("expect-name".into(), b"prog/1.2.0/amd64".to_vec());
        });
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("creds")).unwrap();
        for (name, value) in [
            ("forge-write", support::WRITE),
            ("crates-io", support::CRATES),
            ("tap-write", support::TAP),
            ("deb-write", support::DEB),
            ("jsr", support::JSR),
        ] {
            std::fs::write(dir.path().join("creds").join(name), format!("{value}\n")).unwrap();
        }
        std::fs::write(dir.path().join("permit.toml"), permit).unwrap();
        // The build unit's spool: its manifest and the crate, in a directory only the build account (here the test's own) writes.
        let spool = dir.path().join("build").join("spool");
        std::fs::create_dir_all(&spool).unwrap();
        for tight in [
            dir.path().to_path_buf(),
            dir.path().join("build"),
            spool.clone(),
        ] {
            std::fs::set_permissions(&tight, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let crate_file = format!("thing-{version}.crate");
        std::fs::write(spool.join(&crate_file), &krate).unwrap();
        let manifest = format!(
            r#"{{"schema":1,"repository":"o/r","program":"prog","version":"{version}","tag":"{TAG}","commit":"{sha}","packages":[{{"registry":"crates","name":"thing","file":"{crate_file}","sha256":"{}"}}]}}"#,
            sha256(&krate)
        );
        std::fs::write(spool.join("packages.json"), manifest).unwrap();
        for file in [crate_file.as_str(), "packages.json"] {
            std::fs::set_permissions(spool.join(file), std::fs::Permissions::from_mode(0o644))
                .unwrap();
        }
        Rig {
            fake,
            dir,
            krate,
            from: std::cell::Cell::new(true),
            build_owner: std::cell::Cell::new(me()),
            sha: sha.to_owned(),
        }
    }

    fn creds(&self) -> PathBuf {
        self.dir.path().join("creds")
    }

    /// Put what the build account could write in place of the spool: `files` as `(path, bytes)` and a manifest naming
    /// `packages` as `(registry, name, file)` (the digest is the file's own when it is among `files`).
    fn rewrite_spool(&self, files: &[(&str, &[u8])], packages: &[(&str, &str, &str)]) {
        let spool = self.spool();
        std::fs::remove_dir_all(&spool).unwrap();
        std::fs::create_dir_all(&spool).unwrap();
        std::fs::set_permissions(&spool, std::fs::Permissions::from_mode(0o755)).unwrap();
        let digest_of = |file: &str| {
            files
                .iter()
                .find(|(path, _)| *path == file)
                .map(|(_, bytes)| sha256(bytes))
                .unwrap_or_else(|| "0".repeat(64))
        };
        for (path, bytes) in files {
            let target = spool.join(path);
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            for dir in target
                .ancestors()
                .skip(1)
                .take_while(|d| *d != spool.as_path())
            {
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            std::fs::write(&target, bytes).unwrap();
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        let list: Vec<String> = packages
            .iter()
            .map(|(registry, name, file)| {
                format!(
                    r#"{{"registry":"{registry}","name":"{name}","file":"{file}","sha256":"{}"}}"#,
                    digest_of(file)
                )
            })
            .collect();
        let manifest = format!(
            r#"{{"schema":1,"repository":"o/r","program":"prog","version":"1.2.0","tag":"{TAG}","commit":"{}","packages":[{}]}}"#,
            self.sha,
            list.join(",")
        );
        std::fs::write(spool.join("packages.json"), manifest).unwrap();
        std::fs::set_permissions(
            spool.join("packages.json"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
    }

    fn command(&self, extra: &[&str]) -> Command {
        self.command_for(&self.sha, extra)
    }

    fn command_for(&self, commit: &str, extra: &[&str]) -> Command {
        self.command_at(&self.fake.base(), commit, extra)
    }

    /// The same, for the forge at `base` (the fake's address unless a test says another).
    fn command_at(&self, forge: &str, commit: &str, extra: &[&str]) -> Command {
        let base = self.fake.base();
        let mut command = Command::new(env!("CARGO_BIN_EXE_cidr"));
        command
            .args([
                "release", "publish", "--forge", forge, "--repo", "o/r", "--tag", TAG, "--commit",
                commit,
            ])
            .args(["--signer", "signer", "--permit"])
            .arg(self.dir.path().join("permit.toml"))
            .arg("--state")
            .arg(self.dir.path().join("state"))
            .args([
                "--pace",
                "0",
                "--visible-tries",
                "3",
                "--visible-delay",
                "0",
                "--ci-wait",
                "0",
            ])
            .arg("--endpoint")
            .arg(format!("crates-index={base}/crates-index"))
            .arg("--endpoint")
            .arg(format!("crates-api={base}/crates-api"))
            .arg("--endpoint")
            .arg(format!("jsr={base}/jsr-api"))
            .arg("--endpoint")
            .arg(format!("jsr-registry={base}/jsr-registry"))
            .args(extra)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("CREDENTIALS_DIRECTORY", self.creds());
        if self.from.get() {
            command
                .arg("--from")
                .arg(self.spool().canonicalize().unwrap())
                .args(["--build-owner", &self.build_owner.get().to_string()])
                .args(trusted_above(&self.spool()));
        }
        command
    }

    fn run(&self, extra: &[&str]) -> Output {
        self.command(extra).output().unwrap()
    }

    fn ok(&self, extra: &[&str]) -> String {
        let out = self.run(extra);
        assert!(
            out.status.success(),
            "exit {:?}\n{}\n{}",
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn journal_files(&self) -> Vec<String> {
        self.fake.with(|s| {
            s.packages
                .keys()
                .filter(|k| k.starts_with("cidr-publication/r-v1.2.0/"))
                .cloned()
                .collect()
        })
    }

    fn state(&self) -> PathBuf {
        self.dir.path().join("state")
    }
}

fn me() -> u32 {
    std::fs::metadata("/proc/self").unwrap().uid()
}

/// `--from-trust-above UID` for every directory above the spool that is not the test's own: on a host where root is not uid 0
/// (a user namespace) /tmp is root's under another number.
fn trusted_above(spool: &std::path::Path) -> Vec<String> {
    let real = spool.canonicalize().unwrap();
    let mut args = Vec::new();
    for above in real.ancestors().skip(1) {
        if above.as_os_str().is_empty() {
            continue;
        }
        args.push("--from-trust-above".to_owned());
        args.push(std::fs::metadata(above).unwrap().uid().to_string());
    }
    args
}

fn line_of<'a>(stdout: &'a str, id: &str) -> &'a str {
    stdout
        .lines()
        .find(|l| l.starts_with(&format!("{id}\t")))
        .unwrap_or_else(|| panic!("no line for {id} in\n{stdout}"))
}

#[test]
fn a_release_is_published_to_every_channel_it_declares_and_a_second_start_changes_nothing() {
    let rig = Rig::new();
    let out = rig.ok(&[]);
    assert!(
        line_of(&out, "crates:thing").contains("\tcomplete\tpublished"),
        "{out}"
    );
    assert!(
        line_of(&out, "homebrew:prog").contains("\tcomplete\tpublished"),
        "{out}"
    );
    assert!(
        line_of(&out, "deb:prog:amd64").contains("\tcomplete\tpublished"),
        "{out}"
    );
    rig.fake.with(|s| {
        // crates.io holds exactly the release's .crate, uploaded once.
        assert_eq!(
            s.crates[&("thing".to_owned(), "1.2.0".to_owned())],
            sha256(&rig.krate)
        );
        assert_eq!(s.crate_uploads, 1);
        // The tap holds the generated formula, committed with the tap credential.
        let formula = String::from_utf8(s.tap_files["Formula/prog.rb"].1.clone()).unwrap();
        assert!(
            formula.starts_with("# Generated by cidr from o/r;"),
            "{formula}"
        );
        assert!(
            formula.contains(&sha256(b"linux-binary")) && formula.contains(&sha256(b"mac-binary"))
        );
        assert_eq!(s.tap_commits.len(), 1);
        // The Debian registry serves the release's file.
        assert_eq!(s.debs["prog/1.2.0/amd64"], DEB_BYTES);
        // The commit carries the status of this flow.
        assert_eq!(s.statuses["release-publish"][0].0, "success");
    });
    // One journal record per attempt and one fixed record per complete destination, in the forge, apart from the release.
    let files = rig.journal_files();
    for destination in ["crates_thing", "homebrew_prog", "deb_prog_amd64"] {
        assert!(
            files
                .iter()
                .any(|f| f.contains(&format!("{destination}.complete.json"))),
            "{files:?}"
        );
        assert!(
            files
                .iter()
                .any(|f| f.contains(&format!("/{destination}.")) && !f.ends_with(".complete.json")),
            "{files:?}"
        );
    }
    assert!(rig.state().join("journal.jsonl").is_file());
    let before = files.len();

    // A second start completes what is missing, which is nothing, and changes nothing else.
    let again = rig.ok(&[]);
    for id in ["crates:thing", "homebrew:prog", "deb:prog:amd64"] {
        assert!(
            line_of(&again, id).contains("already there, same bytes"),
            "{again}"
        );
    }
    rig.fake.with(|s| {
        assert_eq!(s.crate_uploads, 1);
        assert_eq!(s.tap_commits.len(), 1);
        assert_eq!(
            s.debs.keys().filter(|k| k.starts_with("pending/")).count(),
            0
        );
    });
    assert_eq!(rig.journal_files().len(), before, "no new journal file");
}

#[test]
fn the_generic_channel_holds_the_assets_and_the_sums_once_and_never_replaces_a_file() {
    let table = TABLE.replace(
        "channels = [\"crates\", \"homebrew\", \"deb\"]",
        "channels = [\"crates\", \"generic\"]",
    );
    let permit = PERMIT.replace(
        "channels = [\"crates\", \"homebrew\", \"deb\"]",
        "channels = [\"crates\", \"generic\"]",
    );
    let rig = Rig::with(&table, &permit, true);
    let out = rig.ok(&[]);
    let files = [
        "prog-v1.2.0-linux-x86_64",
        "prog-v1.2.0-macos-arm64",
        "SHA256SUMS",
    ];
    for file in files {
        assert!(
            line_of(&out, &format!("generic:prog:{file}")).contains("\tcomplete\tpublished"),
            "{out}"
        );
    }
    let held = |rig: &Rig| {
        rig.fake.with(|s| {
            s.packages
                .iter()
                .filter(|(name, _)| name.starts_with("prog/"))
                .map(|(name, bytes)| (name.clone(), bytes.clone()))
                .collect::<Vec<_>>()
        })
    };
    let first = held(&rig);
    // The release's assets and its sums: not the record, not the crate or the deb file that are no assets.
    assert_eq!(
        first.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(),
        [
            "prog/1.2.0/SHA256SUMS",
            "prog/1.2.0/prog-v1.2.0-linux-x86_64",
            "prog/1.2.0/prog-v1.2.0-macos-arm64",
        ]
    );
    assert_eq!(first[1].1, b"linux-binary");
    let again = rig.ok(&[]);
    for file in files {
        assert!(
            line_of(&again, &format!("generic:prog:{file}")).contains("already there, same bytes"),
            "{again}"
        );
    }
    assert_eq!(held(&rig), first);
    // Other bytes under a name: that file stops and stays as it is.
    rig.fake.with(|s| {
        s.packages.insert(
            "prog/1.2.0/prog-v1.2.0-linux-x86_64".into(),
            b"other".to_vec(),
        );
    });
    let other = rig.run(&[]);
    assert_eq!(other.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&other.stdout)
            .contains("generic:prog:prog-v1.2.0-linux-x86_64\tstopped"),
        "{other:?}"
    );
    assert_eq!(held(&rig)[1].1, b"other");
}

#[test]
fn the_gates_refuse_before_any_publication_credential_is_read() {
    // Only the forge's own credential is present: a gate that passed and reached a channel would fail on the missing file, so
    // the message names the gate.
    type Case = (&'static str, Box<dyn Fn(&Rig)>, &'static str);
    let cases: Vec<Case> = vec![
        (
            "an unsigned tag",
            Box::new(|r| r.fake.with(|s| s.annotated.get_mut(TAG).unwrap().1 = false)),
            "does not verify the signature",
        ),
        (
            "a tag of another signer",
            Box::new(|r| {
                r.fake
                    .with(|s| s.annotated.get_mut(TAG).unwrap().2 = "mallory / KEY".into())
            }),
            "is not a key of signer",
        ),
        (
            "a lightweight tag",
            Box::new(|r| {
                r.fake.with(|s| {
                    s.annotated.remove(TAG);
                })
            }),
            "carries no signature",
        ),
        (
            "a commit off main",
            Box::new(|r| {
                r.fake.with(|s| {
                    // Main has moved on and the tagged commit is not behind it.
                    s.branches.insert("main".into(), "f".repeat(40));
                    s.ancestors.clear();
                })
            }),
            "is not on main",
        ),
        (
            "a red CI",
            Box::new(|r| {
                r.fake
                    .with(|s| s.statuses.get_mut("ci").unwrap()[0].0 = "failure".into())
            }),
            "CI of",
        ),
        (
            "a record the sums do not cover",
            Box::new(|r| {
                r.fake.with(|s| {
                    let release = s.releases.iter_mut().find(|x| x.tag == TAG).unwrap();
                    let sums = release
                        .files
                        .iter_mut()
                        .find(|f| f.name == "SHA256SUMS")
                        .unwrap();
                    sums.bytes = sums
                        .bytes
                        .iter()
                        .map(|b| if *b == b'a' { b'b' } else { *b })
                        .collect();
                })
            }),
            "SHA256SUMS",
        ),
        (
            "no release-sums status for a channel whose bytes are release assets",
            Box::new(|r| {
                r.fake.with(|s| {
                    s.statuses.remove(&format!("release-sums/{TAG}"));
                })
            }),
            "has no release-sums/v1.2.0 status",
        ),
        (
            "a release-sums status of another digest",
            Box::new(|r| {
                r.fake.with(|s| {
                    s.statuses.get_mut(&format!("release-sums/{TAG}")).unwrap()[0].1 =
                        format!("sha256:{}", "0".repeat(64))
                })
            }),
            "is not the one that was recorded",
        ),
        (
            "a second release-sums status that conflicts",
            Box::new(|r| {
                r.fake.with(|s| {
                    s.statuses
                        .get_mut(&format!("release-sums/{TAG}"))
                        .unwrap()
                        .push(("success".into(), format!("sha256:{}", "1".repeat(64))))
                })
            }),
            "is not the one that was recorded",
        ),
        (
            "a release-sums status that is not success",
            Box::new(|r| {
                r.fake.with(|s| {
                    s.statuses.get_mut(&format!("release-sums/{TAG}")).unwrap()[0].0 =
                        "failure".into()
                })
            }),
            "is success",
        ),
        (
            "a statuses list the forge counts as longer than what was read",
            Box::new(|r| r.fake.with(|s| s.status_total = Some(500))),
            "may be cut short",
        ),
        (
            "a package spool whose crate changed after its manifest was written",
            Box::new(|r| {
                std::fs::write(r.spool().join("thing-1.2.0.crate"), b"swapped").unwrap();
                std::fs::set_permissions(
                    r.spool().join("thing-1.2.0.crate"),
                    std::fs::Permissions::from_mode(0o644),
                )
                .unwrap();
            }),
            "changed after the manifest",
        ),
        (
            "a package spool built for another commit",
            Box::new(|r| {
                let text = std::fs::read_to_string(r.spool().join("packages.json")).unwrap();
                std::fs::write(
                    r.spool().join("packages.json"),
                    text.replace(SHA, &"e".repeat(40)),
                )
                .unwrap();
            }),
            "built for the commit",
        ),
        (
            "an empty package spool handed to a plan that holds a package channel",
            Box::new(|r| {
                // what `cidr release spool` writes for a table that asks for no package channel
                let mut manifest: serde_json::Value = serde_json::from_slice(
                    &std::fs::read(r.spool().join("packages.json")).unwrap(),
                )
                .unwrap();
                manifest["packages"] = serde_json::json!([]);
                std::fs::write(
                    r.spool().join("packages.json"),
                    serde_json::to_string_pretty(&manifest).unwrap(),
                )
                .unwrap();
            }),
            "it lacks what the release table declares",
        ),
        (
            "a package spool that others can write",
            Box::new(|r| {
                std::fs::set_permissions(r.spool(), std::fs::Permissions::from_mode(0o777)).unwrap()
            }),
            "writable by group or others",
        ),
        (
            "a symlinked crate in the package spool",
            Box::new(|r| {
                let crate_file = r.spool().join("thing-1.2.0.crate");
                std::fs::rename(&crate_file, r.spool().join("real")).unwrap();
                std::os::unix::fs::symlink(r.spool().join("real"), &crate_file).unwrap();
            }),
            "is a symlink",
        ),
        (
            "a draft",
            Box::new(|r| {
                r.fake
                    .with(|s| s.releases.iter_mut().find(|x| x.tag == TAG).unwrap().draft = true)
            }),
            "is a draft",
        ),
    ];
    for (name, change, message) in cases {
        let rig = Rig::new();
        for credential in ["crates-io", "tap-write", "deb-write"] {
            std::fs::remove_file(rig.creds().join(credential)).unwrap();
        }
        change(&rig);
        let out = rig.run(&[]);
        assert_eq!(out.status.code(), Some(1), "{name}");
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(error.contains(message), "{name}: {error}");
        rig.fake.with(|s| {
            assert_eq!(s.crate_uploads, 0, "{name}");
            assert!(
                s.tap_files.is_empty() && s.debs.keys().all(|k| k == "expect-name"),
                "{name}"
            );
        });
    }
}

#[test]
fn a_tag_that_names_another_commit_than_the_unit_was_started_for_is_refused() {
    let rig = Rig::new();
    let out = rig.command_for(&"e".repeat(40), &[]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("the commit this run was started for"));
    assert_eq!(rig.fake.with(|s| s.crate_uploads), 0);
}

#[test]
fn what_the_table_asks_and_the_permit_does_not_allow_refuses_the_run_by_name() {
    let table = TABLE.replace(
        "channels = [\"crates\", \"homebrew\", \"deb\"]",
        "channels = [\"crates\", \"pypi\", \"aur\"]",
    );
    let rig = Rig::with(&table, PERMIT, true);
    let out = rig.run(&[]);
    assert_eq!(out.status.code(), Some(1));
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(
        error.contains("pypi, aur") && error.contains("disagree"),
        "{error}"
    );
    assert_eq!(rig.fake.with(|s| s.crate_uploads), 0);
    // A repository the permit does not know is refused too.
    let rig = Rig::with(TABLE, &PERMIT.replace("o/r", "o/elsewhere"), true);
    let out = rig.run(&[]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("not in the publication permit"));
    // A channel the table asks for and the record has no package for fails by name, and the others go on.
    let table = TABLE.replace(
        "channels = [\"crates\", \"homebrew\", \"deb\"]",
        "channels = [\"crates\", \"npm\"]",
    );
    let permit = PERMIT.replace(
        "[\"crates\", \"homebrew\", \"deb\"]",
        "[\"crates\", \"npm\"]",
    );
    let rig = Rig::with(&table, &permit, true);
    let out = rig.run(&[]);
    assert_eq!(out.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        line_of(&stdout, "npm").contains("no npm package"),
        "{stdout}"
    );
    assert!(
        line_of(&stdout, "crates:thing").contains("\tcomplete\t"),
        "{stdout}"
    );
}

#[test]
fn another_version_of_the_name_unknown_to_the_registry_and_other_bytes_stop_and_upload_nothing() {
    // Other bytes under the release's version: the version is burnt there.
    let rig = Rig::new();
    rig.fake.with(|s| {
        s.crates
            .insert(("thing".into(), "1.2.0".into()), "f".repeat(64));
    });
    let out = rig.run(&[]);
    assert_eq!(out.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        line_of(&stdout, "crates:thing").contains("\tstopped\t")
            && stdout.contains("already holds sha256:ffff"),
        "{stdout}"
    );
    assert_eq!(rig.fake.with(|s| s.crate_uploads), 0);
    // The other channels were published all the same.
    assert!(line_of(&stdout, "homebrew:prog").contains("\tcomplete\t"));
    assert_eq!(
        rig.fake
            .with(|s| s.statuses["release-publish"][0].0.clone()),
        "failure"
    );
    // A name the registry never saw: a first publish is the owner's.
    let rig = Rig::new();
    rig.fake.with(|s| s.crates.clear());
    let out = rig.run(&[]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout).contains("first publish is the owner's"));
    assert_eq!(rig.fake.with(|s| s.crate_uploads), 0);
}

#[test]
fn a_rate_limit_defers_that_registry_alone_and_every_later_start_keeps_the_delay() {
    let rig = Rig::new();
    rig.fake.with(|s| s.crates_rate_limit = true);
    let out = rig.run(&[]);
    assert_eq!(
        out.status.code(),
        Some(75),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        line_of(&stdout, "crates:thing").contains("\tdeferred\t"),
        "{stdout}"
    );
    // The independent registries went through.
    assert!(line_of(&stdout, "homebrew:prog").contains("\tcomplete\t"));
    assert!(line_of(&stdout, "deb:prog:amd64").contains("\tcomplete\t"));
    assert_eq!(
        rig.fake
            .with(|s| s.statuses["release-publish"][0].0.clone()),
        "pending"
    );
    let ledger = std::fs::read_to_string(rig.state().join("ledger/crates.crates-io.json")).unwrap();
    assert!(ledger.contains("\"not_before\""), "{ledger}");
    // The registry is fine again, but its delay holds for this start too: nothing is tried before it ends.
    rig.fake.with(|s| s.crates_rate_limit = false);
    let again = rig.run(&[]);
    assert_eq!(again.status.code(), Some(75));
    assert_eq!(rig.fake.with(|s| s.crate_uploads), 0);
    assert!(String::from_utf8_lossy(&again.stdout).contains("asked to be left alone"));
}

#[test]
fn only_the_flows_own_contexts_are_left_out_of_the_ci_a_name_that_starts_with_release_is_ci() {
    // The release workflow's own jobs and this unit's statuses may be red or pending: they are not CI.
    let rig = Rig::new();
    rig.fake.with(|s| {
        for context in [
            "release / promote (push)",
            "release-prog / preflight (push)",
            "release-publish",
        ] {
            s.statuses
                .insert(context.into(), vec![("failure".into(), String::new())]);
        }
    });
    rig.ok(&["--dry-run"]);
    // A CI job whose name merely starts with "release" is CI, and red.
    let rig = Rig::new();
    rig.fake.with(|s| {
        s.statuses.insert(
            "release-notes / lint (push)".into(),
            vec![("failure".into(), String::new())],
        );
    });
    let out = rig.run(&["--dry-run"]);
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("CI of") && stderr.contains("release-notes / lint (push)=failure"),
        "{stderr}"
    );
}

#[test]
fn a_dry_run_reads_and_plans_and_uploads_nothing_and_needs_no_publication_credential() {
    let rig = Rig::new();
    for credential in ["crates-io", "tap-write", "deb-write"] {
        std::fs::remove_file(rig.creds().join(credential)).unwrap();
    }
    let out = rig.ok(&["--dry-run"]);
    for id in ["crates:thing", "homebrew:prog", "deb:prog:amd64"] {
        assert!(
            line_of(&out, id).contains("\tplanned\twould upload"),
            "{out}"
        );
    }
    rig.fake.with(|s| {
        assert_eq!(s.crate_uploads, 0);
        assert!(s.tap_files.is_empty());
        assert!(!s.statuses.contains_key("release-publish"));
    });
    assert!(rig.journal_files().is_empty());
}

#[test]
fn a_dry_run_over_an_already_published_release_still_writes_no_journal() {
    let rig = Rig::new();
    rig.ok(&[]);
    // Forget what the real run journalled: the dry run must leave the forge and the host as they are.
    let forget = |rig: &Rig| {
        rig.fake.with(|s| {
            s.packages
                .retain(|k, _| !k.starts_with("cidr-publication/"));
        });
        let _ = std::fs::remove_file(rig.state().join("journal.jsonl"));
    };
    forget(&rig);
    // Everything is there with the same bytes: complete by observation, and nothing is written.
    let out = rig.ok(&["--dry-run"]);
    assert!(
        line_of(&out, "crates:thing").contains("\tcomplete\t"),
        "{out}"
    );
    assert!(rig.journal_files().is_empty(), "{:?}", rig.journal_files());
    assert!(!rig.state().join("journal.jsonl").exists());
    // Other bytes at the registry: a stop is reported, and still nothing is written.
    rig.fake.with(|s| {
        s.crates
            .insert(("thing".into(), "1.2.0".into()), "0".repeat(64));
    });
    let out = rig.run(&["--dry-run"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout).contains("\tstopped\t"));
    assert!(rig.journal_files().is_empty(), "{:?}", rig.journal_files());
    assert!(!rig.state().join("journal.jsonl").exists());
}

/// The table and the permit with one more channel, which this cidr has no publisher for (it is planned away, not published):
/// `typst`, a pull request to a repository, not a registry API.
fn with_unsupported_channel() -> Rig {
    Rig::with(
        &TABLE.replace(
            "channels = [\"crates\", \"homebrew\", \"deb\"]",
            "channels = [\"crates\", \"homebrew\", \"deb\", \"typst\"]",
        ),
        &PERMIT.replace(
            "channels = [\"crates\", \"homebrew\", \"deb\"]",
            "channels = [\"crates\", \"homebrew\", \"deb\", \"typst\"]",
        ),
        true,
    )
}

#[test]
fn a_dry_run_writes_no_journal_for_any_channel_not_even_one_that_is_planned_away() {
    let rig = with_unsupported_channel();
    let out = rig.ok(&["--dry-run"]);
    assert!(
        line_of(&out, "typst:prog").contains("\tunsupported\t"),
        "{out}"
    );
    rig.fake.with(|s| {
        assert!(
            !s.packages
                .keys()
                .any(|k| k.starts_with("cidr-publication/")),
            "{:?}",
            s.packages.keys().collect::<Vec<_>>()
        );
        assert!(!s.statuses.contains_key("release-publish"));
    });
    assert!(!rig.state().join("journal.jsonl").exists());
    // A real run leaves the record of the channel it could not publish to.
    let out = rig.ok(&[]);
    assert!(
        line_of(&out, "typst:prog").contains("\tunsupported\t"),
        "{out}"
    );
    assert!(
        rig.journal_files().iter().any(|f| f.contains("typst_prog")),
        "{:?}",
        rig.journal_files()
    );
}

#[test]
fn an_address_that_is_not_https_is_refused_before_any_credential_is_read() {
    let rig = Rig::new();
    // No credentials at all: the refusal comes first, so the error names the address, not the missing directory.
    for (forge, extra, named) in [
        ("http://forge.example", vec![], "--forge"),
        ("ftp://forge.example", vec![], "--forge"),
        (
            "https://forge.example",
            vec!["--endpoint", "npm=http://registry.example"],
            "--endpoint npm",
        ),
        (
            "https://forge.example",
            vec!["--endpoint", "pypi-upload=http://upload.example/legacy/"],
            "--endpoint pypi-upload",
        ),
        (
            "https://forge.example",
            vec!["--endpoint", "aur-push=git://aur.example"],
            "--endpoint aur-push",
        ),
        ("http://127.0.0.1@forge.example", vec![], "--forge"),
    ] {
        let mut command = rig.command_at(forge, SHA, &extra);
        command.env_remove("CREDENTIALS_DIRECTORY");
        let out = command.output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{forge} {extra:?}: {stderr}");
        assert!(
            stderr.contains(named) && stderr.contains("not an https address"),
            "{forge} {extra:?}: {stderr}"
        );
    }
    // https is accepted (it fails later, at the missing credentials), and so is ssh for the AUR push and http on this machine.
    let mut command = rig.command_at(
        "https://forge.example",
        SHA,
        &["--endpoint", "aur-push=ssh://aur@aur.example"],
    );
    command.env_remove("CREDENTIALS_DIRECTORY");
    let out = command.output().unwrap();
    assert!(String::from_utf8_lossy(&out.stderr).contains("CREDENTIALS_DIRECTORY"));
}

#[test]
fn an_aur_channel_over_ssh_needs_the_units_known_hosts() {
    let table = TABLE
        .replace(
            "channels = [\"crates\", \"homebrew\", \"deb\"]",
            "channels = [\"aur\"]",
        )
        .replace(
            CRATES_PACKAGE,
            "packages = [{ registry = \"aur\", name = \"thing\", file = \"PKGBUILD\", srcinfo = \"SRCINFO\" }]\n",
        );
    let permit = r#"
schema = 1

[[repository]]
name = "o/r"
channels = ["aur"]

[repository.aur]
author_name = "Release Bot"
author_email = "bot@example.org"
[repository.aur.sources]
thing = "https://example.org/o/r.git"
"#;
    let rig = Rig::with(&table, permit, true);
    rig.rewrite_spool(
        &[
            ("aur/thing/PKGBUILD", b"pkgname=thing\n"),
            (
                "aur/thing/.SRCINFO",
                b"pkgbase = thing\n\tpkgver = 1.2.0\n\tpkgrel = 1\n",
            ),
        ],
        &[
            ("aur", "thing", "aur/thing/PKGBUILD"),
            ("aur", "thing", "aur/thing/.SRCINFO"),
        ],
    );
    let out = rig.run(&["--dry-run"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(1),
        "{stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout.contains("--aur-known-hosts"),
        "{stdout}|{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // A file without a key is no pin either.
    let empty = rig.dir.path().join("known_hosts");
    std::fs::write(&empty, "# no key\n").unwrap();
    let out = rig.run(&["--dry-run", "--aur-known-hosts", empty.to_str().unwrap()]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{stdout}");
    assert!(stdout.contains("hold no key"), "{stdout}");
    // With a key the channel goes on to the recipe, whose source is not the permit's canonical one.
    std::fs::write(&empty, "aur.archlinux.org ssh-ed25519 AAAA\n").unwrap();
    let out = rig.run(&["--dry-run", "--aur-known-hosts", empty.to_str().unwrap()]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("canonical"), "{stdout}");
}

#[test]
fn a_patch_release_does_not_rewrite_the_formula_without_the_platforms_it_lacks() {
    let rig = Rig::with(TABLE, PERMIT, false);
    let out = rig.ok(&[]);
    assert!(
        line_of(&out, "homebrew:prog").contains("\tskipped\t") && out.contains("macos-arm64"),
        "{out}"
    );
    assert!(rig.fake.with(|s| s.tap_files.is_empty()));
    // The other channels are published.
    assert!(line_of(&out, "crates:thing").contains("\tcomplete\t"));
}

#[test]
fn a_hand_written_formula_is_not_replaced_unless_the_permit_adopts_it() {
    let rig = Rig::new();
    rig.fake.with(|s| {
        s.tap_files.insert(
            "Formula/prog.rb".into(),
            ("blob-0".into(), b"class Prog < Formula\nend\n".to_vec()),
        );
    });
    let out = rig.run(&[]);
    assert_eq!(out.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        line_of(&stdout, "homebrew:prog").contains("\tstopped\t")
            && stdout.contains("did not generate"),
        "{stdout}"
    );
    assert_eq!(rig.fake.with(|s| s.tap_commits.len()), 0);
    let adopt = PERMIT.replace("tap = \"o/tap\"", "tap = \"o/tap\"\nadopt = true");
    let rig = Rig::with(TABLE, &adopt, true);
    rig.fake.with(|s| {
        s.tap_files.insert(
            "Formula/prog.rb".into(),
            ("blob-0".into(), b"class Prog < Formula\nend\n".to_vec()),
        );
    });
    rig.ok(&[]);
    assert_eq!(rig.fake.with(|s| s.tap_commits.len()), 1);
}

#[test]
fn the_credentials_are_files_a_channel_reads_only_its_own_and_none_comes_from_the_environment() {
    // Only the crates credential is missing: that channel fails by name; the others publish.
    let rig = Rig::new();
    std::fs::remove_file(rig.creds().join("crates-io")).unwrap();
    let out = rig.run(&[]);
    assert_eq!(out.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        line_of(&stdout, "crates:thing").contains("\tfailed\t") && stdout.contains("crates-io"),
        "{stdout}"
    );
    assert!(line_of(&stdout, "homebrew:prog").contains("\tcomplete\t"));
    // A token in the environment is not a credential.
    let rig = Rig::new();
    std::fs::remove_file(rig.creds().join("crates-io")).unwrap();
    let mut command = rig.command(&[]);
    command
        .env("CRATES_IO_TOKEN", support::CRATES)
        .env("CARGO_REGISTRY_TOKEN", support::CRATES);
    let out = command.output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(rig.fake.with(|s| s.crate_uploads), 0);
    // No credentials directory at all.
    let mut command = rig.command(&[]);
    command.env_remove("CREDENTIALS_DIRECTORY");
    let out = command.output().unwrap();
    assert!(String::from_utf8_lossy(&out.stderr).contains("CREDENTIALS_DIRECTORY"));
    // Nothing secret is printed.
    for text in [
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    ] {
        assert!(
            !text.contains(support::WRITE)
                && !text.contains(support::TAP)
                && !text.contains(support::CRATES)
        );
    }
}

#[test]
fn a_package_channel_takes_its_bytes_only_from_the_build_units_spool() {
    // No spool given: refused before any credential is read, nothing goes out.
    let rig = Rig::new();
    rig.from.set(false);
    let out = rig.run(&[]);
    assert_eq!(out.status.code(), Some(1));
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(
        error.contains("only from the build unit's spool"),
        "{error}"
    );
    rig.fake.with(|s| {
        assert_eq!(s.crate_uploads, 0);
        assert!(s.tap_files.is_empty());
    });

    // With a spool, the release's own file of the same name (replaced by a job token) is never read: the bytes of the crates.io
    // upload are the spool's.
    let rig = Rig::new();
    rig.ok(&[]);
    rig.fake.with(|s| {
        assert_eq!(
            s.crates[&("thing".to_owned(), "1.2.0".to_owned())],
            sha256(&rig.krate)
        );
        assert_ne!(sha256(b"a replaced crate"), sha256(&rig.krate));
    });

    // A spool owned by neither root nor the build account is refused (skipped for a test run as root).
    if me() != 0 {
        let rig = Rig::new();
        rig.build_owner.set(me() + 1);
        let out = rig.run(&[]);
        assert_eq!(out.status.code(), Some(1));
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(
            error.contains("not by root or the build unit's account"),
            "{error}"
        );
        assert_eq!(rig.fake.with(|s| s.crate_uploads), 0);
    }
}

#[test]
fn only_a_binary_channel_needs_the_release_sums_status() {
    // A table that asks for crates alone (bytes from the spool) goes through without any release-sums status ...
    let table = TABLE.replace(
        "channels = [\"crates\", \"homebrew\", \"deb\"]",
        "channels = [\"crates\"]",
    );
    let rig = Rig::with(&table, PERMIT, true);
    rig.fake.with(|s| {
        s.statuses.remove(&format!("release-sums/{TAG}"));
    });
    let out = rig.ok(&[]);
    assert!(
        line_of(&out, "crates:thing").contains("\tcomplete\t"),
        "{out}"
    );
    // ... and one that asks for a binary channel does not.
    let table = TABLE
        .replace(
            "channels = [\"crates\", \"homebrew\", \"deb\"]",
            "channels = [\"homebrew\"]",
        )
        .replace(CRATES_PACKAGE, "");
    let rig = Rig::with(&table, PERMIT, true);
    rig.fake.with(|s| {
        s.statuses.remove(&format!("release-sums/{TAG}"));
    });
    let out = rig.run(&[]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("has no release-sums/v1.2.0 status"));
    rig.fake.with(|s| assert!(s.tap_files.is_empty()));
}

const SOURCE_TABLE: &str = r#"
schema = 1

[[program]]
name = "prog"
kind = "binary"
version = "Cargo.toml"
platforms = ["linux-x86_64"]
artifacts = { linux-x86_64 = "prog-v{version}-linux-x86_64" }
build = ["sh", "build.sh"]
channels = ["crates"]
packages = [{ registry = "crates", name = "thing", file = "thing-{version}.crate" }]
"#;

const BUILD_SH: &str = "printf linux > \"$CIDR_RELEASE_DIR/prog-v$CIDR_RELEASE_VERSION-linux-x86_64\"\ncp crate.bin \"$CIDR_RELEASE_DIR/thing-$CIDR_RELEASE_VERSION.crate\"\n";

const PERMIT_CRATES: &str =
    "schema = 1\n\n[[repository]]\nname = \"o/r\"\nchannels = [\"crates\"]\n";

/// A real git repository holding the table, the version file and the build script; returns it and the commit.
fn source_repository(table: &str, build_sh: &str) -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    std::fs::create_dir_all(path.join(".ci")).unwrap();
    std::fs::write(path.join(".ci/release.toml"), table).unwrap();
    std::fs::write(
        path.join("Cargo.toml"),
        "[package]\nname = \"thing\"\nversion = \"1.2.0\"\n",
    )
    .unwrap();
    std::fs::write(path.join("build.sh"), build_sh).unwrap();
    std::fs::write(path.join("crate.bin"), krate()).unwrap();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(path)
            .args(args)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["add", "-A"]);
    git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@example.invalid",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-q",
        "-m",
        "release 1.2.0",
    ]);
    let sha = git(&["rev-parse", "HEAD"]);
    (dir, sha)
}

impl Rig {
    /// The build unit's command against this rig's forge and a source repository, writing the spool at `self.spool()`.
    fn spool_command(&self, source: &std::path::Path) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cidr"));
        command
            .args(["release", "spool", "--forge", &self.fake.base()])
            .args(["--repo", "o/r", "--tag", TAG, "--commit", &self.sha])
            .args(["--signer", "signer", "--ci-wait", "0", "--source-url"])
            .arg(format!("file://{}", source.display()))
            .arg("--out")
            .arg(self.spool())
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default());
        command
    }
}

#[test]
fn the_build_unit_writes_the_spool_the_publication_unit_reads_and_the_registry_gets_its_bytes() {
    let (source, sha) = source_repository(SOURCE_TABLE, BUILD_SH);
    let rig = Rig::at(SOURCE_TABLE, PERMIT_CRATES, false, &sha);
    // The rig's own hand-made spool goes: the build unit starts from nothing.
    std::fs::remove_dir_all(rig.spool()).unwrap();
    let out = rig.spool_command(source.path()).output().unwrap();
    assert!(
        out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        stdout.trim(),
        format!("thing-1.2.0.crate\t{}", sha256(&rig.krate))
    );
    // What it wrote: the package, then the manifest, in modes only the build account can change.
    assert_eq!(
        std::fs::read(rig.spool().join("thing-1.2.0.crate")).unwrap(),
        rig.krate
    );
    let manifest = std::fs::read_to_string(rig.spool().join("packages.json")).unwrap();
    assert!(
        manifest.contains(&sha) && manifest.contains("\"tag\": \"v1.2.0\""),
        "{manifest}"
    );
    for (path, bits) in [
        (rig.spool(), 0o755),
        (rig.spool().join("packages.json"), 0o644),
        (rig.spool().join("thing-1.2.0.crate"), 0o644),
    ] {
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777,
            bits,
            "{}",
            path.display()
        );
    }
    // The publication unit takes crates.io's bytes from it, and the release's own same-named asset stays unread.
    let published = rig.ok(&[]);
    assert!(
        line_of(&published, "crates:thing").contains("\tcomplete\tpublished"),
        "{published}"
    );
    rig.fake.with(|s| {
        assert_eq!(
            s.crates[&("thing".to_owned(), "1.2.0".to_owned())],
            sha256(&rig.krate)
        );
    });
}

#[test]
fn a_table_with_no_package_channel_gets_an_empty_spool_that_states_it() {
    // The owner's permit grants no channel and the table asks for none: the build unit has nothing to build, and says so in the
    // spool (a manifest that names no package) instead of leaving a directory a sealing unit could only read as "nothing there".
    let table = SOURCE_TABLE
        .replace("channels = [\"crates\"]\n", "channels = []\n")
        .replace("packages = [{ registry = \"crates\", name = \"thing\", file = \"thing-{version}.crate\" }]\n", "");
    let (source, sha) = source_repository(&table, BUILD_SH);
    let rig = Rig::at(
        &table,
        "schema = 1\n\n[[repository]]\nname = \"o/r\"\nchannels = []\n",
        false,
        &sha,
    );
    std::fs::remove_dir_all(rig.spool()).unwrap();
    let out = rig.spool_command(source.path()).output().unwrap();
    assert!(
        out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).trim().is_empty());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("asks for no package channel"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let names: Vec<String> = std::fs::read_dir(rig.spool())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(names, ["packages.json"]);
    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(rig.spool().join("packages.json")).unwrap()).unwrap();
    assert_eq!(manifest["schema"], 1);
    assert_eq!(manifest["repository"], "o/r");
    assert_eq!(manifest["program"], "prog");
    assert_eq!(manifest["version"], "1.2.0");
    assert_eq!(manifest["commit"], sha.as_str());
    assert_eq!(manifest["tag"], TAG);
    assert_eq!(manifest["packages"], serde_json::json!([]));
    assert_eq!(
        std::fs::metadata(rig.spool().join("packages.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o644
    );
    // The publication unit, given that spool, has no package channel in its plan and does not open it: the run goes through.
    rig.ok(&[]);
}

#[test]
fn the_build_unit_refuses_what_it_must_not_build() {
    let (source, sha) = source_repository(SOURCE_TABLE, BUILD_SH);
    let fresh = || {
        let rig = Rig::at(SOURCE_TABLE, PERMIT_CRATES, false, &sha);
        std::fs::remove_dir_all(rig.spool()).unwrap();
        rig
    };
    let refused = |rig: &Rig, command: &mut Command, message: &str| {
        let out = command.output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{message}");
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(error.contains(message), "{message}: {error}");
        assert!(!rig.spool().join("packages.json").exists(), "{message}");
    };
    // A secret in the environment of the process that would run the repository's code.
    let rig = fresh();
    refused(
        &rig,
        rig.spool_command(source.path())
            .env("CIDR_FORGE_TOKEN", "x"),
        "must run without any forge token",
    );
    // A signature the forge does not verify: the gates run here too, with no credential.
    let rig = fresh();
    rig.fake
        .with(|s| s.annotated.get_mut(TAG).unwrap().1 = false);
    refused(
        &rig,
        &mut rig.spool_command(source.path()),
        "does not verify the signature",
    );
    // A red CI.
    let rig = fresh();
    rig.fake
        .with(|s| s.statuses.get_mut("ci").unwrap()[0].0 = "failure".into());
    refused(&rig, &mut rig.spool_command(source.path()), "CI of");
    // A spool directory that holds something already.
    let rig = fresh();
    std::fs::create_dir_all(rig.spool()).unwrap();
    std::fs::write(rig.spool().join("old"), b"x").unwrap();
    let out = rig.spool_command(source.path()).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("a build starts from nothing"));
    // A source that does not hold the tagged commit.
    let rig = fresh();
    let other = tempfile::tempdir().unwrap();
    let init = Command::new("git")
        .args(["init", "-q", "-b", "main"])
        .arg(other.path())
        .output()
        .unwrap();
    assert!(init.status.success());
    let out = rig.spool_command(other.path()).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(!rig.spool().join("packages.json").exists());
    // A table that asks for a package channel and declares no package for it.
    let table = SOURCE_TABLE.replace("packages = [{ registry = \"crates\", name = \"thing\", file = \"thing-{version}.crate\" }]\n", "");
    let (bare, bare_sha) = source_repository(&table, BUILD_SH);
    let rig = Rig::at(&table, PERMIT_CRATES, false, &bare_sha);
    std::fs::remove_dir_all(rig.spool()).unwrap();
    refused(
        &rig,
        &mut rig.spool_command(bare.path()),
        "declares no package for it",
    );
    // A build that leaves no file of the declared package.
    let (empty, empty_sha) = source_repository(
        SOURCE_TABLE,
        "printf linux > \"$CIDR_RELEASE_DIR/prog-v$CIDR_RELEASE_VERSION-linux-x86_64\"\n",
    );
    let rig = Rig::at(SOURCE_TABLE, PERMIT_CRATES, false, &empty_sha);
    std::fs::remove_dir_all(rig.spool()).unwrap();
    refused(
        &rig,
        &mut rig.spool_command(empty.path()),
        "the build left no thing-1.2.0.crate",
    );
}

#[test]
fn the_build_unit_takes_the_gates_verdicts_from_an_https_forge_only() {
    let (source, sha) = source_repository(SOURCE_TABLE, BUILD_SH);
    let rig = Rig::at(SOURCE_TABLE, PERMIT_CRATES, false, &sha);
    std::fs::remove_dir_all(rig.spool()).unwrap();
    let command = rig.spool_command(source.path());
    let args: Vec<String> = command
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let mut replaced = Command::new(env!("CARGO_BIN_EXE_cidr"));
    let mut next = false;
    for arg in args {
        replaced.arg(if std::mem::take(&mut next) {
            "http://forge.example".to_owned()
        } else {
            next = arg == "--forge";
            arg
        });
    }
    replaced
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default());
    let out = replaced.output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("not an https address"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!rig.spool().exists());
}

#[test]
fn a_repository_or_tag_the_forge_does_not_find_is_a_failure_never_a_quiet_skip() {
    // The repository does not exist (or nobody may see it): exit 1 with the reason, nothing written anywhere.
    let rig = Rig::new();
    rig.fake.with(|s| s.repo_gone = true);
    let out = rig.run(&[]);
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("is not found on the forge") && stderr.contains("cannot read it"),
        "{stderr}"
    );
    assert!(String::from_utf8_lossy(&out.stdout).is_empty());
    assert!(rig.journal_files().is_empty());
    assert_eq!(rig.fake.with(|s| s.crate_uploads), 0);
    // The tag is not there: the same.
    let rig = Rig::new();
    rig.fake.with(|s| {
        s.tags.remove(TAG);
    });
    let out = rig.run(&[]);
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(&format!("has no tag {TAG}")) && stderr.contains("not found"),
        "{stderr}"
    );
    assert_eq!(rig.fake.with(|s| s.crate_uploads), 0);
}

#[test]
fn a_private_repository_is_read_with_the_units_credential_and_the_anonymous_build_unit_fails_by_name(
) {
    // The publication unit reads with forge-write: a private repository releases like any other.
    let rig = Rig::new();
    rig.fake.with(|s| s.private = true);
    let out = rig.ok(&[]);
    assert!(
        line_of(&out, "crates:thing").contains("\tcomplete\t"),
        "{out}"
    );
    // The build unit holds no credential: the forge answers 404 to it, and that is a failure that names the cause.
    let (source, sha) = source_repository(SOURCE_TABLE, BUILD_SH);
    let rig = Rig::at(SOURCE_TABLE, PERMIT_CRATES, false, &sha);
    rig.fake.with(|s| s.private = true);
    std::fs::remove_dir_all(rig.spool()).unwrap();
    let out = rig.spool_command(source.path()).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("is not found on the forge") && stderr.contains("private repository"),
        "{stderr}"
    );
    assert!(!rig.spool().exists());
    // A tag the forge does not know stops the build unit the same way.
    let rig = Rig::at(SOURCE_TABLE, PERMIT_CRATES, false, &sha);
    rig.fake.with(|s| {
        s.tags.remove(TAG);
    });
    std::fs::remove_dir_all(rig.spool()).unwrap();
    let out = rig.spool_command(source.path()).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains(&format!("has no tag {TAG}")),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

impl Rig {
    /// The fetch unit's command: `release source`, with the read credential as a file of its credentials directory.
    fn fetch_command(&self, source: &std::path::Path, out: &std::path::Path) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cidr"));
        command
            .args(["release", "source", "--forge", &self.fake.base()])
            .args(["--repo", "o/r", "--tag", TAG, "--commit", &self.sha])
            .args(["--signer", "signer", "--ci-wait", "0", "--source-url"])
            .arg(format!("file://{}", source.display()))
            .arg("--out")
            .arg(out)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default());
        command
    }

    fn with_read_credential(&self, command: &mut Command) {
        std::fs::write(
            self.creds().join("forge-read"),
            format!("{}\n", support::READ),
        )
        .unwrap();
        command.env("CREDENTIALS_DIRECTORY", self.creds());
    }

    /// The build unit's command over the fetch unit's directory: no forge address, no signer.
    fn build_from_source(&self, fetched: &std::path::Path) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cidr"));
        command
            .args(["release", "spool", "--repo", "o/r", "--tag", TAG])
            .args(["--commit", &self.sha, "--source"])
            .arg(fetched.canonicalize().unwrap())
            .args(["--fetch-owner", &me().to_string()])
            .args(
                trusted_above(fetched)
                    .iter()
                    .map(|a| a.replace("--from-trust-above", "--source-trust-above")),
            )
            .arg("--out")
            .arg(self.spool())
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default());
        command
    }
}

#[test]
fn a_private_repository_is_fetched_with_the_read_credential_and_built_by_a_unit_with_none() {
    let (source, sha) = source_repository(SOURCE_TABLE, BUILD_SH);
    let rig = Rig::at(SOURCE_TABLE, PERMIT_CRATES, false, &sha);
    rig.fake.with(|s| s.private = true);
    std::fs::remove_dir_all(rig.spool()).unwrap();
    let fetched = rig.dir.path().join("fetched");

    // Without a credential the forge answers 404: a failure by name, nothing written.
    let out = rig.fetch_command(source.path(), &fetched).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("is not found on the forge") && stderr.contains("private repository"),
        "{stderr}"
    );
    assert!(!fetched.exists());

    // With the read credential: the bundle, then the manifest, in modes only its account can change.
    let mut command = rig.fetch_command(source.path(), &fetched);
    rig.with_read_credential(&mut command);
    let out = command.output().unwrap();
    assert!(
        out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let manifest = std::fs::read_to_string(fetched.join("source.json")).unwrap();
    assert!(
        manifest.contains(&sha)
            && manifest.contains("\"tag\": \"v1.2.0\"")
            && manifest.contains("\"tree\""),
        "{manifest}"
    );
    for (path, bits) in [
        (fetched.clone(), 0o755),
        (fetched.join("source.json"), 0o644),
        (fetched.join("source.bundle"), 0o644),
    ] {
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777,
            bits,
            "{}",
            path.display()
        );
    }
    // The credential is nowhere in what it wrote.
    for file in ["source.json", "source.bundle"] {
        let bytes = std::fs::read(fetched.join(file)).unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains(support::READ));
    }

    // The build unit holds nothing and asks the forge nothing: the repository may be gone for it.
    rig.fake.with(|s| s.repo_gone = true);
    let out = rig.build_from_source(&fetched).output().unwrap();
    assert!(
        out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        format!("thing-1.2.0.crate\t{}", sha256(&rig.krate))
    );
    // And the publication unit publishes from that spool, reading the private repository with its own credential.
    rig.fake.with(|s| s.repo_gone = false);
    let published = rig.ok(&[]);
    assert!(
        line_of(&published, "crates:thing").contains("\tcomplete\tpublished"),
        "{published}"
    );
}

#[test]
fn the_build_unit_refuses_a_source_directory_that_was_changed_or_is_for_another_release() {
    let (source, sha) = source_repository(SOURCE_TABLE, BUILD_SH);
    let rig = Rig::at(SOURCE_TABLE, PERMIT_CRATES, false, &sha);
    let fetched = rig.dir.path().join("fetched");
    let mut command = rig.fetch_command(source.path(), &fetched);
    rig.with_read_credential(&mut command);
    assert!(command.output().unwrap().status.success());
    let good = std::fs::read_to_string(fetched.join("source.json")).unwrap();
    let json = |text: &str| std::fs::write(fetched.join("source.json"), text).unwrap();
    let bundle = std::fs::read(fetched.join("source.bundle")).unwrap();
    let attempt = |message: &str| {
        std::fs::remove_dir_all(rig.spool()).ok();
        let out = rig.build_from_source(&fetched).output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{message}");
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(error.contains(message), "{message}: {error}");
        assert!(!rig.spool().join("packages.json").exists(), "{message}");
    };
    // Another tag, another commit, another tree, other bytes of the bundle.
    json(&good.replace("v1.2.0", "v9.9.9"));
    attempt("it was fetched for the tag");
    json(&good.replacen(&sha, &"e".repeat(40), 1));
    attempt("it was fetched at");
    let tree = good
        .lines()
        .find(|l| l.contains("\"tree\""))
        .unwrap()
        .split('"')
        .nth(3)
        .unwrap()
        .to_owned();
    json(&good.replace(&tree, &"d".repeat(40)));
    attempt("the tree of");
    json(&good);
    let mut changed = bundle.clone();
    changed.push(0);
    std::fs::write(fetched.join("source.bundle"), &changed).unwrap();
    attempt("changed after the manifest was written");
    // A file that others can write, a symlink in place of the bundle.
    std::fs::write(fetched.join("source.bundle"), &bundle).unwrap();
    std::fs::set_permissions(
        fetched.join("source.bundle"),
        std::fs::Permissions::from_mode(0o666),
    )
    .unwrap();
    attempt("writable by group or others");
    std::fs::remove_file(fetched.join("source.bundle")).unwrap();
    std::fs::write(rig.dir.path().join("real.bundle"), &bundle).unwrap();
    std::os::unix::fs::symlink(
        rig.dir.path().join("real.bundle"),
        fetched.join("source.bundle"),
    )
    .unwrap();
    attempt("is a symlink");
    // The forge flags and the source cannot be mixed: the unit has one source of truth.
    let out = Command::new(env!("CARGO_BIN_EXE_cidr"))
        .args([
            "release",
            "spool",
            "--repo",
            "o/r",
            "--tag",
            TAG,
            "--forge",
            "https://f.example",
        ])
        .args(["--source", "/x", "--fetch-owner", "0", "--out", "/y"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
}

// ---- The manifest of the spool is the build account's own file: what it names is the table's, or the run is refused. ----

/// A run that is refused before anything goes to a registry: exit 1, the message on stderr, no upload and no new version.
fn refused_with(rig: &Rig, message: &str) -> String {
    let out = rig.run(&[]);
    let error = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(out.status.code(), Some(1), "{error}");
    assert!(error.contains(message), "{error}");
    rig.fake.with(|s| {
        assert_eq!(s.crate_uploads, 0, "{error}");
        assert_eq!(
            s.crates.keys().filter(|(_, v)| v == "1.2.0").count(),
            0,
            "{error}"
        );
    });
    error
}

/// The registry knows the crate `victim` (an earlier version of it): its token could publish a new version, which is no first
/// publish and so nothing else refuses it.
fn victim_exists(rig: &Rig) {
    rig.fake.with(|s| {
        s.crates
            .insert(("victim".into(), "1.1.0".into()), "0".repeat(64));
    });
}

#[test]
fn a_spool_that_renames_a_package_cannot_make_the_key_publish_another_crate() {
    let rig = Rig::new();
    victim_exists(&rig);
    // The build rewrote its own spool: a crate of another name that the same token could publish, under the table's version.
    rig.rewrite_spool(
        &[("thing-1.2.0.crate", &krate_of("victim", "1.2.0"))],
        &[("crates", "victim", "thing-1.2.0.crate")],
    );
    let error = refused_with(&rig, "does not match the release table");
    assert!(
        error.contains("victim")
            && error.contains("lacks what the release table declares")
            && error.contains("\"thing\""),
        "{error}"
    );
    // A name that is no crate name at all is refused by its shape.
    rig.rewrite_spool(
        &[("thing-1.2.0.crate", &krate())],
        &[("crates", "../thing", "thing-1.2.0.crate")],
    );
    refused_with(&rig, "with a name or digest that is not valid");
}

#[test]
fn a_spool_that_adds_a_package_to_the_table_s_is_refused_whole() {
    let rig = Rig::new();
    victim_exists(&rig);
    rig.rewrite_spool(
        &[
            ("thing-1.2.0.crate", &krate()),
            ("victim-1.2.0.crate", &krate_of("victim", "1.2.0")),
        ],
        &[
            ("crates", "thing", "thing-1.2.0.crate"),
            ("crates", "victim", "victim-1.2.0.crate"),
        ],
    );
    let error = refused_with(&rig, "it holds what the release table does not declare");
    assert!(error.contains("victim-1.2.0.crate"), "{error}");
    // Not even the package the table does declare goes out.
    rig.fake.with(|s| {
        assert!(!s
            .crates
            .contains_key(&("thing".to_owned(), "1.2.0".to_owned())))
    });
}

#[test]
fn a_spool_that_holds_less_than_the_table_declares_is_refused() {
    let table = TABLE.replace(
        CRATES_PACKAGE,
        "packages = [{ registry = \"crates\", name = \"thing\", file = \"thing-{version}.crate\" }, { registry = \"crates\", name = \"other\", file = \"other-{version}.crate\" }]\n",
    );
    let rig = Rig::with(&table, PERMIT, true);
    let error = refused_with(&rig, "it lacks what the release table declares");
    assert!(error.contains("other-1.2.0.crate"), "{error}");
}

#[test]
fn a_spool_that_changes_the_version_or_the_registry_of_a_package_is_refused() {
    // The file name carries a version the release does not have (the bytes are the release's crate).
    let rig = Rig::new();
    rig.rewrite_spool(
        &[("thing-9.9.9.crate", &krate())],
        &[("crates", "thing", "thing-9.9.9.crate")],
    );
    let error = refused_with(&rig, "does not match the release table");
    assert!(error.contains("thing-9.9.9.crate"), "{error}");
    // The same package filed under another registry.
    let rig = Rig::new();
    rig.rewrite_spool(
        &[("thing-1.2.0.crate", &krate())],
        &[("npm", "thing", "thing-1.2.0.crate")],
    );
    let error = refused_with(&rig, "does not match the release table");
    assert!(error.contains("npm"), "{error}");
}

#[test]
fn a_record_whose_version_is_not_the_signed_tags_is_refused_before_the_spool_is_opened() {
    // The record (a file of the release) says 1.2.1 under the tag v1.2.0, and the build left a matching crate: without the
    // binding that would publish a version nobody signed.
    let rig = Rig::released(TABLE, PERMIT, true, SHA, "1.2.1");
    let error = refused_with(&rig, "the table makes the tag of that version v1.2.1");
    assert!(error.contains("version 1.2.1"), "{error}");
    rig.fake.with(|s| {
        assert!(!s
            .crates
            .contains_key(&("thing".to_owned(), "1.2.1".to_owned())))
    });
    // A table that makes several programs products makes the tag `prog-v1.2.0`, which this record is not.
    let two = format!(
        "{TABLE}\n[[program]]\nname = \"other\"\nkind = \"binary\"\nversion = \"Cargo.toml\"\nplatforms = [\"linux-x86_64\"]\nartifacts = {{ linux-x86_64 = \"other-v{{version}}-linux-x86_64\" }}\nbuild = [\"true\"]\n"
    );
    let rig = Rig::with(&two, PERMIT, true);
    refused_with(&rig, "the table makes the tag of that version prog-v1.2.0");
}

#[test]
fn a_symlink_or_a_dot_dot_in_the_spool_is_refused_before_anything_is_read_through_it() {
    // A file that is a link to another file of the build account.
    let rig = Rig::new();
    let elsewhere = rig.dir.path().join("elsewhere.crate");
    std::fs::write(&elsewhere, rig.krate.clone()).unwrap();
    std::fs::remove_file(rig.spool().join("thing-1.2.0.crate")).unwrap();
    std::os::unix::fs::symlink(&elsewhere, rig.spool().join("thing-1.2.0.crate")).unwrap();
    refused_with(&rig, "is a symlink");
    // A directory of the spool that is a link out of it.
    let rig = Rig::new();
    let outside = rig.dir.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(outside.join("thing-1.2.0.crate"), rig.krate.clone()).unwrap();
    std::os::unix::fs::symlink(&outside, rig.spool().join("aur")).unwrap();
    let digest = sha256(&rig.krate);
    let manifest = format!(
        r#"{{"schema":1,"repository":"o/r","program":"prog","version":"1.2.0","tag":"{TAG}","commit":"{}","packages":[{{"registry":"crates","name":"thing","file":"aur/thing-1.2.0.crate","sha256":"{digest}"}}]}}"#,
        rig.sha
    );
    std::fs::write(rig.spool().join("packages.json"), manifest).unwrap();
    refused_with(&rig, "is a symlink");
    // A path that climbs out of the spool.
    let rig = Rig::new();
    rig.rewrite_spool(
        &[("thing-1.2.0.crate", &krate())],
        &[("crates", "thing", "../thing-1.2.0.crate")],
    );
    refused_with(&rig, "not a plain relative path");
    // The manifest itself a link.
    let rig = Rig::new();
    let real = rig.dir.path().join("manifest.json");
    std::fs::rename(rig.spool().join("packages.json"), &real).unwrap();
    std::os::unix::fs::symlink(&real, rig.spool().join("packages.json")).unwrap();
    refused_with(&rig, "is a symlink");
}

// ---- Library publication: declaration order, the stop, the unsupported channel text, and the spool toolchain check. ----

const LIBRARY_TABLE: &str = r#"
schema = 1

[[program]]
name = "prog"
kind = "library"
version = "Cargo.toml"
build = ["true"]
channels = ["crates", "typst"]
packages = [{ registry = "crates", name = "first", file = "first-{version}.crate" }, { registry = "crates", name = "second", file = "second-{version}.crate" }]
"#;

const LIBRARY_PERMIT: &str = r#"
schema = 1

[[repository]]
name = "o/r"
channels = ["crates", "typst"]
"#;

/// A library rig: the gated record names the two crates (in declaration order) and holds exactly their files; the
/// spool holds them the same way. `first`'s bytes are a real `.crate` of that name.
fn library_rig() -> Rig {
    let rig = Rig::with(LIBRARY_TABLE, LIBRARY_PERMIT, false);
    let first = krate_of("first", "1.2.0");
    let second = krate_of("second", "1.2.0");
    // Rewrite the rig's record and release files to the library's, and its spool likewise.
    let base = rig.fake.base();
    let asset = |name: &str, bytes: &[u8]| Asset {
        name: name.into(),
        platform: None,
        size: bytes.len() as u64,
        sha256: sha256(bytes),
        url: format!("{base}/o/r/releases/download/{TAG}/{name}"),
    };
    let record = Record {
        schema: 1,
        program: "prog".into(),
        product: None,
        repository: "o/r".into(),
        version: "1.2.0".into(),
        class: "minor".into(),
        commit: SHA.into(),
        tag: TAG.into(),
        release_url: format!("{base}/o/r/releases/tag/{TAG}"),
        assets: vec![
            asset("first-1.2.0.crate", &first),
            asset("second-1.2.0.crate", &second),
        ],
        packages: vec![
            Package {
                registry: "crates".into(),
                name: "first".into(),
                file: "first-1.2.0.crate".into(),
                sha256: sha256(&first),
            },
            Package {
                registry: "crates".into(),
                name: "second".into(),
                file: "second-1.2.0.crate".into(),
                sha256: sha256(&second),
            },
        ],
        toolchain: Default::default(),
    };
    let record_bytes = record.to_json().unwrap().into_bytes();
    let mut files: Vec<(String, Vec<u8>)> = vec![
        ("first-1.2.0.crate".into(), first.clone()),
        ("second-1.2.0.crate".into(), second.clone()),
        ("release-record.json".into(), record_bytes),
    ];
    files.sort();
    let sums: String = files
        .iter()
        .map(|(n, b)| format!("{}  {n}\n", sha256(b)))
        .collect();
    let digest = sha256(sums.as_bytes());
    files.push(("SHA256SUMS".into(), sums.into_bytes()));
    rig.fake.with(|s| {
        s.statuses.insert(
            format!("release-sums/{TAG}"),
            vec![("success".into(), format!("sha256:{digest}"))],
        );
        s.crates
            .insert(("first".into(), "1.1.0".into()), "0".repeat(64));
        s.crates
            .insert(("second".into(), "1.1.0".into()), "0".repeat(64));
        let release = s.releases.iter_mut().find(|r| r.tag == TAG).unwrap();
        release.files = files
            .into_iter()
            .enumerate()
            .map(|(i, (name, bytes))| support::StoredFile {
                id: 2000 + i as u64,
                name,
                bytes,
            })
            .collect();
    });
    rig.rewrite_spool(
        &[
            ("first-1.2.0.crate", &first),
            ("second-1.2.0.crate", &second),
        ],
        &[
            ("crates", "first", "first-1.2.0.crate"),
            ("crates", "second", "second-1.2.0.crate"),
        ],
    );
    rig
}

#[test]
fn a_library_publishes_in_declaration_order_and_a_failure_stops_the_later_packages() {
    // Both succeed, in order: the fake records them under the upload order it saw.
    let rig = library_rig();
    let out = rig.ok(&[]);
    let first = line_of(&out, "crates:first");
    let second = line_of(&out, "crates:second");
    assert!(first.contains("\tcomplete\tpublished"), "{out}");
    assert!(second.contains("\tcomplete\tpublished"), "{out}");
    assert!(
        out.find("crates:first").unwrap() < out.find("crates:second").unwrap(),
        "{out}"
    );
    rig.fake.with(|s| {
        assert_eq!(s.crate_uploads, 2);
        assert!(s.crates.contains_key(&("first".into(), "1.2.0".into())));
        assert!(s.crates.contains_key(&("second".into(), "1.2.0".into())));
    });
    // typst has no publisher here: unsupported, and it says so in both the status line and the journal.
    let typst = line_of(&out, "typst:prog");
    assert!(typst.contains("no publisher"), "{out}");
    let journal = rig
        .journal_files()
        .into_iter()
        .find(|f| f.contains("typst_prog"))
        .expect("a typst journal file");
    let bytes = rig.fake.with(|s| s.packages[&journal].clone());
    assert!(
        String::from_utf8_lossy(&bytes).contains("no publisher"),
        "{}",
        String::from_utf8_lossy(&bytes)
    );

    // The first package already holds other bytes: stopped, and the second is never attempted.
    let rig = library_rig();
    rig.fake.with(|s| {
        s.crates
            .insert(("first".into(), "1.2.0".into()), "f".repeat(64));
    });
    let out = rig.run(&[]);
    assert_eq!(out.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        line_of(&stdout, "crates:first").contains("\tstopped\t"),
        "{stdout}"
    );
    assert!(!stdout.contains("crates:second"), "{stdout}");
    rig.fake.with(|s| {
        assert_eq!(s.crate_uploads, 0);
        assert!(!s.crates.contains_key(&("second".into(), "1.2.0".into())));
    });
    // The journal records the one attempt that was made.
    assert!(rig
        .journal_files()
        .iter()
        .any(|f| f.contains("crates_first")));
    assert!(!rig
        .journal_files()
        .iter()
        .any(|f| f.contains("crates_second")));
}

const LIBRARY_SOURCE_TABLE: &str = r#"
schema = 1

[[program]]
name = "prog"
kind = "library"
version = "Cargo.toml"
build = ["sh", "build.sh"]
channels = ["crates"]
packages = [{ registry = "crates", name = "thing", file = "thing-{version}.crate" }]
"#;

/// The build unit refuses a library whose toolchain differs from the gated record's, naming tool and versions,
/// before it builds anything.
#[test]
fn the_build_unit_refuses_a_different_toolchain_before_building() {
    let error = spool_refusal_for_toolchain(cidr::release::record::Toolchain {
        cargo: Some("cargo 0.0.0-nonexistent".into()),
        rustc: None,
        npm: None,
        python: None,
        ccid: None,
        provision: Default::default(),
    });
    assert!(
        error.contains("cargo")
            && error.contains("0.0.0-nonexistent")
            && error.contains("toolchain differs"),
        "{error}"
    );
}

#[test]
fn the_build_unit_refuses_a_different_rustc_before_building() {
    let error = spool_refusal_for_toolchain(cidr::release::record::Toolchain {
        cargo: None,
        rustc: Some("rustc 0.0.0-nonexistent".into()),
        npm: None,
        python: None,
        ccid: None,
        provision: Default::default(),
    });
    // The message names rustc and both versions, in the existing form.
    assert!(
        error.contains("the rustc version on this machine is")
            && error.contains("the release record says rustc 0.0.0-nonexistent")
            && error.contains("toolchain differs"),
        "{error}"
    );
}

/// Run the build unit against a gated library record carrying `toolchain`; it must refuse before building.
/// Returns the unit's stderr.
fn spool_refusal_for_toolchain(toolchain: cidr::release::record::Toolchain) -> String {
    let build_sh = "cp crate.bin \"$CIDR_RELEASE_DIR/thing-$CIDR_RELEASE_VERSION.crate\"\n";
    let (source, sha) = source_repository(LIBRARY_SOURCE_TABLE, build_sh);
    let rig = Rig::at(LIBRARY_SOURCE_TABLE, PERMIT_CRATES, false, &sha);
    // Make the rig's gated record a library record with the given toolchain.
    let base = rig.fake.base();
    let record = Record {
        schema: 1,
        program: "prog".into(),
        product: None,
        repository: "o/r".into(),
        version: "1.2.0".into(),
        class: "minor".into(),
        commit: sha.clone(),
        tag: TAG.into(),
        release_url: format!("{base}/o/r/releases/tag/{TAG}"),
        assets: vec![Asset {
            name: "thing-1.2.0.crate".into(),
            platform: None,
            size: rig.krate.len() as u64,
            sha256: sha256(&rig.krate),
            url: format!("{base}/o/r/releases/download/{TAG}/thing-1.2.0.crate"),
        }],
        packages: vec![Package {
            registry: "crates".into(),
            name: "thing".into(),
            file: "thing-1.2.0.crate".into(),
            sha256: sha256(&rig.krate),
        }],
        toolchain,
    };
    let record_bytes = record.to_json().unwrap().into_bytes();
    let mut files: Vec<(String, Vec<u8>)> = vec![
        ("thing-1.2.0.crate".into(), rig.krate.clone()),
        ("release-record.json".into(), record_bytes),
    ];
    files.sort();
    let sums: String = files
        .iter()
        .map(|(n, b)| format!("{}  {n}\n", sha256(b)))
        .collect();
    let digest = sha256(sums.as_bytes());
    files.push(("SHA256SUMS".into(), sums.into_bytes()));
    rig.fake.with(|s| {
        s.statuses.insert(
            format!("release-sums/{TAG}"),
            vec![("success".into(), format!("sha256:{digest}"))],
        );
        s.repo_files.insert(
            ".ci/release.toml".into(),
            LIBRARY_SOURCE_TABLE.as_bytes().to_vec(),
        );
        let release = s.releases.iter_mut().find(|r| r.tag == TAG).unwrap();
        release.files = files
            .into_iter()
            .enumerate()
            .map(|(i, (name, bytes))| support::StoredFile {
                id: 3000 + i as u64,
                name,
                bytes,
            })
            .collect();
    });
    std::fs::remove_dir_all(rig.spool()).unwrap();
    let out = rig.spool_command(source.path()).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let error = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(!rig.spool().join("packages.json").exists());
    error
}

const FORGE_LIBRARY_TABLE: &str = r#"
schema = 1

[[program]]
name = "prog"
kind = "library"
version = "Cargo.toml"
build = ["true"]
channels = ["crates"]
packages = [{ registry = "crates", name = "thing", file = "thing-{version}.crate" }, { registry = "forge", file = "thing-{version}-py3-none-any.whl" }]
"#;

const FORGE_LIBRARY_PERMIT: &str = r#"
schema = 1

[[repository]]
name = "o/r"
channels = ["crates"]
"#;

/// A library rig with one crates package and one forge-only wheel: the gated record names both, the release holds
/// both, and the spool holds both (the wheel with no registry name).
fn forge_library_rig() -> Rig {
    let rig = Rig::with(FORGE_LIBRARY_TABLE, FORGE_LIBRARY_PERMIT, false);
    let krate = krate_of("thing", "1.2.0");
    let wheel: &[u8] = b"wheel bytes";
    let base = rig.fake.base();
    let asset = |name: &str, bytes: &[u8]| Asset {
        name: name.into(),
        platform: None,
        size: bytes.len() as u64,
        sha256: sha256(bytes),
        url: format!("{base}/o/r/releases/download/{TAG}/{name}"),
    };
    let record = Record {
        schema: 1,
        program: "prog".into(),
        product: None,
        repository: "o/r".into(),
        version: "1.2.0".into(),
        class: "minor".into(),
        commit: SHA.into(),
        tag: TAG.into(),
        release_url: format!("{base}/o/r/releases/tag/{TAG}"),
        assets: vec![
            asset("thing-1.2.0.crate", &krate),
            asset("thing-1.2.0-py3-none-any.whl", wheel),
        ],
        packages: vec![
            Package {
                registry: "crates".into(),
                name: "thing".into(),
                file: "thing-1.2.0.crate".into(),
                sha256: sha256(&krate),
            },
            Package {
                registry: "forge".into(),
                name: String::new(),
                file: "thing-1.2.0-py3-none-any.whl".into(),
                sha256: sha256(wheel),
            },
        ],
        toolchain: Default::default(),
    };
    let record_bytes = record.to_json().unwrap().into_bytes();
    let mut files: Vec<(String, Vec<u8>)> = vec![
        ("thing-1.2.0.crate".into(), krate.clone()),
        ("thing-1.2.0-py3-none-any.whl".into(), wheel.to_vec()),
        ("release-record.json".into(), record_bytes),
    ];
    files.sort();
    let sums: String = files
        .iter()
        .map(|(n, b)| format!("{}  {n}\n", sha256(b)))
        .collect();
    let digest = sha256(sums.as_bytes());
    files.push(("SHA256SUMS".into(), sums.into_bytes()));
    rig.fake.with(|s| {
        s.statuses.insert(
            format!("release-sums/{TAG}"),
            vec![("success".into(), format!("sha256:{digest}"))],
        );
        s.crates
            .insert(("thing".into(), "1.1.0".into()), "0".repeat(64));
        let release = s.releases.iter_mut().find(|r| r.tag == TAG).unwrap();
        release.files = files
            .into_iter()
            .enumerate()
            .map(|(i, (name, bytes))| support::StoredFile {
                id: 4000 + i as u64,
                name,
                bytes,
            })
            .collect();
    });
    rig.rewrite_spool(
        &[
            ("thing-1.2.0.crate", &krate),
            ("thing-1.2.0-py3-none-any.whl", wheel),
        ],
        &[
            ("crates", "thing", "thing-1.2.0.crate"),
            ("forge", "", "thing-1.2.0-py3-none-any.whl"),
        ],
    );
    rig
}

#[test]
fn a_forge_only_package_is_planned_as_forge_only_and_no_credential_is_read_for_it() {
    let rig = forge_library_rig();
    // The wheel gets no credential file of its own (there is no such file): only crates-io exists. A run that
    // read one for the wheel would fail by name.
    std::fs::remove_file(rig.creds().join("forge-write")).unwrap();
    // forge-write is read for the gates; put it back and drop every other credential the rig made.
    std::fs::write(
        rig.creds().join("forge-write"),
        format!("{}\n", support::WRITE),
    )
    .unwrap();
    for name in ["tap-write", "deb-write"] {
        let _ = std::fs::remove_file(rig.creds().join(name));
    }
    let out = rig.ok(&[]);
    assert!(
        line_of(&out, "crates:thing").contains("\tcomplete\tpublished"),
        "{out}"
    );
    let forge_line = line_of(&out, "forge:thing-1.2.0-py3-none-any.whl");
    assert!(
        forge_line.contains("forge only, not published"),
        "{forge_line}"
    );
    assert!(forge_line.contains("skipped"), "{forge_line}");
    rig.fake.with(|s| {
        assert_eq!(s.crate_uploads, 1);
        assert!(s.crates.contains_key(&("thing".into(), "1.2.0".into())));
    });
    // The journal records the wheel as forge-only.
    let journal = rig
        .journal_files()
        .into_iter()
        .find(|f| f.contains("forge_thing-1.2.0-py3-none-any.whl"))
        .expect("a forge journal file");
    let bytes = rig.fake.with(|s| s.packages[&journal].clone());
    assert!(
        String::from_utf8_lossy(&bytes).contains("forge only, not published"),
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    // A dry run plans only crates and shows the wheel the same way, without reading a credential for it either.
    let rig = forge_library_rig();
    let out = rig.ok(&["--dry-run"]);
    assert!(
        line_of(&out, "crates:thing").contains("\tplanned\t"),
        "{out}"
    );
    assert!(
        line_of(&out, "forge:thing-1.2.0-py3-none-any.whl").contains("forge only, not published"),
        "{out}"
    );
    assert!(rig.journal_files().is_empty());
}

#[test]
fn a_forge_only_package_still_opens_the_spool_and_its_bytes_are_checked() {
    // No registry channel in the plan: the wheel alone still makes the spool part of the run, and a wheel whose
    // bytes differ from the record's is refused before anything is published.
    let table = FORGE_LIBRARY_TABLE
        .replace("channels = [\"crates\"]", "channels = []")
        .replace(
            "{ registry = \"crates\", name = \"thing\", file = \"thing-{version}.crate\" }, ",
            "",
        );
    let rig = Rig::with(
        &table,
        "schema = 1\n\n[[repository]]\nname = \"o/r\"\nchannels = []\n",
        false,
    );
    let wheel: &[u8] = b"wheel bytes";
    let base = rig.fake.base();
    let record = Record {
        schema: 1,
        program: "prog".into(),
        product: None,
        repository: "o/r".into(),
        version: "1.2.0".into(),
        class: "minor".into(),
        commit: SHA.into(),
        tag: TAG.into(),
        release_url: format!("{base}/o/r/releases/tag/{TAG}"),
        assets: vec![Asset {
            name: "thing-1.2.0-py3-none-any.whl".into(),
            platform: None,
            size: wheel.len() as u64,
            sha256: sha256(wheel),
            url: format!("{base}/o/r/releases/download/{TAG}/thing-1.2.0-py3-none-any.whl"),
        }],
        packages: vec![Package {
            registry: "forge".into(),
            name: String::new(),
            file: "thing-1.2.0-py3-none-any.whl".into(),
            sha256: sha256(wheel),
        }],
        toolchain: Default::default(),
    };
    let record_bytes = record.to_json().unwrap().into_bytes();
    let mut files: Vec<(String, Vec<u8>)> = vec![
        ("thing-1.2.0-py3-none-any.whl".into(), wheel.to_vec()),
        ("release-record.json".into(), record_bytes),
    ];
    files.sort();
    let sums: String = files
        .iter()
        .map(|(n, b)| format!("{}  {n}\n", sha256(b)))
        .collect();
    let digest = sha256(sums.as_bytes());
    files.push(("SHA256SUMS".into(), sums.into_bytes()));
    rig.fake.with(|s| {
        s.statuses.insert(
            format!("release-sums/{TAG}"),
            vec![("success".into(), format!("sha256:{digest}"))],
        );
        let release = s.releases.iter_mut().find(|r| r.tag == TAG).unwrap();
        release.files = files
            .into_iter()
            .enumerate()
            .map(|(i, (name, bytes))| support::StoredFile {
                id: 5000 + i as u64,
                name,
                bytes,
            })
            .collect();
    });
    rig.rewrite_spool(
        &[("thing-1.2.0-py3-none-any.whl", wheel)],
        &[("forge", "", "thing-1.2.0-py3-none-any.whl")],
    );
    let out = rig.ok(&[]);
    let forge_line = line_of(&out, "forge:thing-1.2.0-py3-none-any.whl");
    assert!(forge_line.contains("forge only, not published"), "{out}");
    // Other bytes in the spool are refused: the byte check covers the forge file.
    rig.rewrite_spool(
        &[("thing-1.2.0-py3-none-any.whl", b"other bytes")],
        &[("forge", "", "thing-1.2.0-py3-none-any.whl")],
    );
    let out = rig.run(&[]);
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("rebuilt with other bytes"), "{stderr}");
}

/// A library source repository that declares `[runtime]`, committed, for the provisioned-spool tests.
fn library_source_with_runtime() -> (tempfile::TempDir, String) {
    let build_sh = "cp crate.bin \"$CIDR_RELEASE_DIR/thing-$CIDR_RELEASE_VERSION.crate\"\n";
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    std::fs::create_dir_all(path.join(".ci")).unwrap();
    std::fs::write(path.join(".ci/release.toml"), LIBRARY_SOURCE_TABLE).unwrap();
    std::fs::write(
        path.join(".ci/ccid.toml"),
        "schema = 1\nproject = \"p\"\n[runtime]\ntools = [\"python3\"]\n",
    )
    .unwrap();
    std::fs::write(
        path.join("Cargo.toml"),
        "[package]\nname = \"thing\"\nversion = \"1.2.0\"\n",
    )
    .unwrap();
    std::fs::write(path.join("build.sh"), build_sh).unwrap();
    std::fs::write(path.join("crate.bin"), krate()).unwrap();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(path)
            .args(args)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["add", "-A"]);
    git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@example.invalid",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-q",
        "-m",
        "release 1.2.0",
    ]);
    let sha = git(&["rev-parse", "HEAD"]);
    (dir, sha)
}

/// A fake `ccid` printing `capabilities` for `ccid capabilities` and delegating `runtime-run` to its
/// arguments (for the provisioned-spool tests); the directory holding it is returned.
fn fake_ccid(dir: &std::path::Path, capabilities: &str) -> PathBuf {
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let ccid = bin.join("ccid");
    let quoted = capabilities.replace('\\', "\\\\").replace('\'', "'\\''");
    let script = format!(
        "#!/bin/sh\ncase \"$1\" in\ncapabilities) printf '%s\\n' '{quoted}' ;;\nruntime-run) shift 4; exec \"$@\" ;;\n*) exit 9 ;;\nesac\n"
    );
    support::write_executable(&ccid, &script);
    bin
}

/// The gated library record + rig for one provisioned-spool run; returns the rig and the source.
fn rig_with_toolchain(
    toolchain: cidr::release::record::Toolchain,
) -> (Rig, tempfile::TempDir, String) {
    let (source, sha) = library_source_with_runtime();
    let rig = Rig::at(LIBRARY_SOURCE_TABLE, PERMIT_CRATES, false, &sha);
    let base = rig.fake.base();
    let record = Record {
        schema: 1,
        program: "prog".into(),
        product: None,
        repository: "o/r".into(),
        version: "1.2.0".into(),
        class: "minor".into(),
        commit: sha.clone(),
        tag: TAG.into(),
        release_url: format!("{base}/o/r/releases/tag/{TAG}"),
        assets: vec![Asset {
            name: "thing-1.2.0.crate".into(),
            platform: None,
            size: rig.krate.len() as u64,
            sha256: sha256(&rig.krate),
            url: format!("{base}/o/r/releases/download/{TAG}/thing-1.2.0.crate"),
        }],
        packages: vec![Package {
            registry: "crates".into(),
            name: "thing".into(),
            file: "thing-1.2.0.crate".into(),
            sha256: sha256(&rig.krate),
        }],
        toolchain,
    };
    let record_bytes = record.to_json().unwrap().into_bytes();
    let mut files: Vec<(String, Vec<u8>)> = vec![
        ("thing-1.2.0.crate".into(), rig.krate.clone()),
        ("release-record.json".into(), record_bytes),
    ];
    files.sort();
    let sums: String = files
        .iter()
        .map(|(n, b)| format!("{}  {n}\n", sha256(b)))
        .collect();
    let digest = sha256(sums.as_bytes());
    files.push(("SHA256SUMS".into(), sums.into_bytes()));
    rig.fake.with(|s| {
        s.statuses.insert(
            format!("release-sums/{TAG}"),
            vec![("success".into(), format!("sha256:{digest}"))],
        );
        s.repo_files.insert(
            ".ci/release.toml".into(),
            LIBRARY_SOURCE_TABLE.as_bytes().to_vec(),
        );
        let release = s.releases.iter_mut().find(|r| r.tag == TAG).unwrap();
        release.files = files
            .into_iter()
            .enumerate()
            .map(|(i, (name, bytes))| support::StoredFile {
                id: 3000 + i as u64,
                name,
                bytes,
            })
            .collect();
    });
    std::fs::remove_dir_all(rig.spool()).unwrap();
    (rig, source, sha)
}

#[test]
fn the_provisioned_spool_refuses_a_ccid_without_runtime_toolchain_when_provision_is_named() {
    let mut provision = std::collections::BTreeMap::new();
    provision.insert("cargo".to_owned(), "rustup:1.98.0".to_owned());
    let toolchain = cidr::release::record::Toolchain {
        cargo: Some("cargo 1.98.0".into()),
        rustc: None,
        npm: None,
        python: None,
        ccid: None,
        provision,
    };
    let (rig, source, _sha) = rig_with_toolchain(toolchain);
    let work = tempfile::tempdir().unwrap();
    let provisioned_dir = work.path().join("provisioned");
    std::fs::create_dir_all(&provisioned_dir).unwrap();
    // A ccid with the offline mode but without the toolchain provision.
    let bin = fake_ccid(
        work.path(),
        "runtime-run\nruntime-provision\nruntime-provisioned\n",
    );
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let out = rig
        .spool_command(source.path())
        .env("PATH", path)
        .env("CIDR_SPOOL_RUNTIME", "provisioned")
        .env("CCID_RUNTIME_PROVISIONED", provisioned_dir.as_os_str())
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(
        error.contains("this ccid cannot provide the record's toolchain"),
        "{error}"
    );
    assert!(error.contains("runtime-toolchain"), "{error}");
    assert!(!rig.spool().join("packages.json").exists());
}

#[test]
fn the_provisioned_spool_does_not_ask_for_runtime_toolchain_when_provision_is_empty() {
    let toolchain = cidr::release::record::Toolchain {
        cargo: None,
        rustc: None,
        npm: None,
        python: None,
        ccid: None,
        provision: Default::default(),
    };
    let (rig, source, _sha) = rig_with_toolchain(toolchain);
    let work = tempfile::tempdir().unwrap();
    let provisioned_dir = work.path().join("provisioned");
    std::fs::create_dir_all(&provisioned_dir).unwrap();
    // No ccid on PATH at all: with an empty provision the spool must not ask for the toolchain provision,
    // and the offline-mode check (which does ask) is the only refusal it can reach - named below by the
    // missing ccid, never by the toolchain gate.
    let empty_bin = work.path().join("empty-bin");
    std::fs::create_dir_all(&empty_bin).unwrap();
    let out = rig
        .spool_command(source.path())
        .env("PATH", empty_bin.as_os_str())
        .env("CIDR_SPOOL_RUNTIME", "provisioned")
        .env("CCID_RUNTIME_PROVISIONED", provisioned_dir.as_os_str())
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        !error.contains("cannot provide the record's toolchain"),
        "an empty provision asks nothing: {error}"
    );
}

// ---- JSR publication: a package channel like the others, through the management API. ----

/// A `deno publish` tarball of `@team/thing` at 1.2.0, and its file name in the release.
fn jsr_tarball() -> Vec<u8> {
    jsr_tarball_of(b"export const x = 1;\n")
}

fn jsr_tarball_of(module: &[u8]) -> Vec<u8> {
    let config = r#"{"name":"@team/thing","version":"1.2.0","exports":"./mod.ts"}"#;
    let mut tar = tar::Builder::new(Vec::new());
    for (path, bytes) in [
        ("deno.json", config.as_bytes().to_vec()),
        ("mod.ts", module.to_vec()),
    ] {
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        tar.append_data(&mut header, path, &bytes[..]).unwrap();
    }
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(&tar.into_inner().unwrap()).unwrap();
    gz.finish().unwrap()
}

const JSR_FILE: &str = "team-thing-1.2.0.jsr.tar.gz";

const JSR_TABLE: &str = r#"
schema = 1

[[program]]
name = "prog"
kind = "library"
version = "Cargo.toml"
build = ["true"]
channels = ["crates", "jsr"]
packages = [{ registry = "crates", name = "thing", file = "thing-{version}.crate" }, { registry = "jsr", name = "@team/thing", file = "team-thing-{version}.jsr.tar.gz" }]
"#;

const JSR_PERMIT: &str = r#"
schema = 1

[[repository]]
name = "o/r"
channels = ["crates", "jsr"]
"#;

/// The per-file checksums of a tarball, as the fake registry records them.
fn jsr_manifest(bytes: &[u8]) -> std::collections::BTreeMap<String, String> {
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(bytes));
    let mut out = std::collections::BTreeMap::new();
    for entry in archive.entries().unwrap() {
        let mut entry = entry.unwrap();
        let path = entry.path().unwrap().to_string_lossy().into_owned();
        let mut contents = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut contents).unwrap();
        out.insert(path, sha256(&contents));
    }
    out
}

/// A library rig whose packages are a crate and a JSR tarball, in that order; JSR knows the package, not the version.
fn jsr_rig() -> Rig {
    let tarball = jsr_tarball();
    let rig = Rig::with(JSR_TABLE, JSR_PERMIT, false);
    let krate = rig.krate.clone();
    let base = rig.fake.base();
    let asset = |name: &str, bytes: &[u8]| Asset {
        name: name.into(),
        platform: None,
        size: bytes.len() as u64,
        sha256: sha256(bytes),
        url: format!("{base}/o/r/releases/download/{TAG}/{name}"),
    };
    let record = Record {
        schema: 1,
        program: "prog".into(),
        product: None,
        repository: "o/r".into(),
        version: "1.2.0".into(),
        class: "minor".into(),
        commit: SHA.into(),
        tag: TAG.into(),
        release_url: format!("{base}/o/r/releases/tag/{TAG}"),
        assets: vec![
            asset("thing-1.2.0.crate", &krate),
            asset(JSR_FILE, &tarball),
        ],
        packages: vec![
            Package {
                registry: "crates".into(),
                name: "thing".into(),
                file: "thing-1.2.0.crate".into(),
                sha256: sha256(&krate),
            },
            Package {
                registry: "jsr".into(),
                name: "@team/thing".into(),
                file: JSR_FILE.into(),
                sha256: sha256(&tarball),
            },
        ],
        toolchain: Default::default(),
    };
    let record_bytes = record.to_json().unwrap().into_bytes();
    let mut files: Vec<(String, Vec<u8>)> = vec![
        ("thing-1.2.0.crate".into(), krate.clone()),
        (JSR_FILE.into(), tarball.clone()),
        ("release-record.json".into(), record_bytes),
    ];
    files.sort();
    let sums: String = files
        .iter()
        .map(|(n, b)| format!("{}  {n}\n", sha256(b)))
        .collect();
    let digest = sha256(sums.as_bytes());
    files.push(("SHA256SUMS".into(), sums.into_bytes()));
    rig.fake.with(|s| {
        s.statuses.insert(
            format!("release-sums/{TAG}"),
            vec![("success".into(), format!("sha256:{digest}"))],
        );
        s.crates
            .insert(("thing".into(), "1.1.0".into()), "0".repeat(64));
        s.jsr_packages.insert(("team".into(), "thing".into()));
        s.jsr_task_waits = 1;
        let release = s.releases.iter_mut().find(|r| r.tag == TAG).unwrap();
        release.files = files
            .into_iter()
            .enumerate()
            .map(|(i, (name, bytes))| support::StoredFile {
                id: 4000 + i as u64,
                name,
                bytes,
            })
            .collect();
    });
    rig.rewrite_spool(
        &[("thing-1.2.0.crate", &krate), (JSR_FILE, &tarball)],
        &[
            ("crates", "thing", "thing-1.2.0.crate"),
            ("jsr", "@team/thing", JSR_FILE),
        ],
    );
    rig
}

#[test]
fn a_first_jsr_publish_uploads_polls_the_task_and_is_then_served() {
    let rig = jsr_rig();
    let out = rig.ok(&[]);
    assert!(
        line_of(&out, "crates:thing").contains("\tcomplete\tpublished"),
        "{out}"
    );
    assert!(
        line_of(&out, "jsr:@team/thing").contains("\tcomplete\tpublished"),
        "{out}"
    );
    // crates first, jsr after it (declaration order).
    assert!(
        out.find("crates:thing").unwrap() < out.find("jsr:@team/thing").unwrap(),
        "{out}"
    );
    rig.fake.with(|s| {
        assert_eq!(s.jsr_uploads, 1);
        let held = s
            .jsr_versions
            .get(&("team".into(), "thing".into(), "1.2.0".into()))
            .expect("the version is served");
        assert_eq!(*held, jsr_manifest(&jsr_tarball()));
    });
    // A second start changes nothing: already there, same bytes, and no second upload.
    let out = rig.ok(&[]);
    assert!(
        line_of(&out, "jsr:@team/thing").contains("already there, same bytes"),
        "{out}"
    );
    rig.fake.with(|s| assert_eq!(s.jsr_uploads, 1));
}

#[test]
fn jsr_with_other_bytes_and_an_unknown_package_stop_and_upload_nothing() {
    // Other bytes under this version.
    let rig = jsr_rig();
    rig.fake.with(|s| {
        s.jsr_versions.insert(
            ("team".into(), "thing".into(), "1.2.0".into()),
            jsr_manifest(&jsr_tarball_of(b"export const x = 2;\n")),
        );
    });
    let out = rig.run(&[]);
    assert_eq!(out.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        line_of(&stdout, "jsr:@team/thing").contains("\tstopped\t"),
        "{stdout}"
    );
    rig.fake.with(|s| assert_eq!(s.jsr_uploads, 0));

    // A package JSR has never seen: a first publish is the owner's.
    let rig = jsr_rig();
    rig.fake.with(|s| {
        s.jsr_packages.clear();
    });
    let out = rig.run(&[]);
    assert_eq!(out.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let line = line_of(&stdout, "jsr:@team/thing");
    assert!(
        line.contains("\tstopped\t") && line.contains("first publish is the owner"),
        "{line}"
    );
    rig.fake.with(|s| assert_eq!(s.jsr_uploads, 0));
}

#[test]
fn a_jsr_rate_limit_is_deferred_with_its_delay_and_the_credential_is_never_read_in_a_dry_run() {
    let rig = jsr_rig();
    rig.fake.with(|s| s.jsr_rate_limit = true);
    let out = rig.run(&[]);
    assert_eq!(
        out.status.code(),
        Some(75),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        line_of(&stdout, "jsr:@team/thing").contains("\tdeferred\t"),
        "{stdout}"
    );

    // Dry run: the credential file is gone and nothing is asked for it; the plan is reported only.
    let rig = jsr_rig();
    std::fs::remove_file(rig.creds().join("jsr")).unwrap();
    let out = rig.ok(&["--dry-run"]);
    assert!(
        line_of(&out, "jsr:@team/thing").contains("\tplanned\t"),
        "{out}"
    );
    rig.fake.with(|s| assert_eq!(s.jsr_uploads, 0));
    // And already complete in a dry run needs no credential either.
    let rig = jsr_rig();
    rig.fake.with(|s| {
        s.jsr_versions.insert(
            ("team".into(), "thing".into(), "1.2.0".into()),
            jsr_manifest(&jsr_tarball()),
        );
    });
    std::fs::remove_file(rig.creds().join("jsr")).unwrap();
    let out = rig.ok(&["--dry-run"]);
    assert!(
        line_of(&out, "jsr:@team/thing").contains("already there, same bytes"),
        "{out}"
    );
}

#[test]
fn a_jsr_upload_whose_answer_is_lost_is_read_again_and_never_repeated() {
    let rig = jsr_rig();
    rig.fake.with(|s| s.jsr_lose_answer = true);
    let out = rig.ok(&[]);
    assert!(
        line_of(&out, "jsr:@team/thing").contains("\tcomplete\tpublished"),
        "{out}"
    );
    rig.fake.with(|s| assert_eq!(s.jsr_uploads, 1));
}

#[test]
fn jsr_after_a_failed_crate_is_never_attempted_and_its_credential_is_never_read() {
    let rig = jsr_rig();
    rig.fake.with(|s| {
        s.crates
            .insert(("thing".into(), "1.2.0".into()), "f".repeat(64));
    });
    // Crates stops (other bytes): the later jsr package is left alone, unrecorded, credential unread.
    std::fs::remove_file(rig.creds().join("jsr")).unwrap();
    let out = rig.run(&[]);
    assert_eq!(out.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        line_of(&stdout, "crates:thing").contains("\tstopped\t"),
        "{stdout}"
    );
    assert!(!stdout.contains("jsr:@team/thing"), "{stdout}");
    rig.fake.with(|s| {
        assert_eq!(s.jsr_uploads, 0);
        assert!(!s
            .jsr_versions
            .contains_key(&("team".into(), "thing".into(), "1.2.0".into())));
    });
    assert!(
        !rig.journal_files()
            .iter()
            .any(|f| f.contains("jsr_team_thing")),
        "{:?}",
        rig.journal_files()
    );
}
