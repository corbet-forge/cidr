//! `cidr worker publish --to-release`: a Worker bundle as a prerelease of the product repository, with the job token alone.
#![cfg(unix)]
mod support;

use sha2::{Digest, Sha256};
use std::path::Path;
use std::process::{Command, Output};
use support::{Fake, SHA, WRITE};

const TAG: &str = "delivery-ui-0123456789abcdef0123456789abcdef01234567";

fn sha(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// A built release in `dir`: the three files `cidr worker build` writes.
fn built(dir: &Path, bundle: &[u8], program: &str, commit: &str) {
    let record = format!(
        "{{\"schema\":1,\"kind\":\"worker\",\"program\":\"{program}\",\"commit\":\"{commit}\"}}\n"
    )
    .into_bytes();
    std::fs::write(dir.join("bundle.tar.gz"), bundle).unwrap();
    std::fs::write(dir.join("release.json"), &record).unwrap();
    std::fs::write(
        dir.join("SHA256SUMS"),
        format!(
            "{}  bundle.tar.gz\n{}  release.json\n",
            sha(bundle),
            sha(&record)
        ),
    )
    .unwrap();
}

struct Rig {
    fake: Fake,
    dir: tempfile::TempDir,
}

impl Rig {
    fn new() -> Rig {
        let rig = Rig {
            fake: Fake::start(),
            dir: tempfile::tempdir().unwrap(),
        };
        std::fs::create_dir_all(rig.out()).unwrap();
        built(&rig.out(), b"bundle-bytes", "ui", SHA);
        std::fs::write(rig.dir.path().join("token"), format!("{WRITE}\n")).unwrap();
        rig
    }

    fn out(&self) -> std::path::PathBuf {
        self.dir.path().join("out")
    }

    fn command(&self, extra: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cidr"));
        command
            .args(["worker", "publish", "--to-release", "--out"])
            .arg(self.out())
            .args([
                "--forge",
                &self.fake.base(),
                "--repo",
                "o/r",
                "--program",
                "ui",
                "--commit",
                SHA,
            ])
            .arg("--token-file")
            .arg(self.dir.path().join("token"))
            .args(extra)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("CIDR_RELEASE_RETRY_DELAY", "0");
        command
    }

    fn run(&self) -> Output {
        self.command(&[]).output().unwrap()
    }
}

fn names(files: &support::Files) -> Vec<&str> {
    let mut names: Vec<&str> = files.iter().map(|(n, _)| n.as_str()).collect();
    names.sort_unstable();
    names
}

#[test]
fn the_bundle_becomes_a_prerelease_of_its_own_tag_and_a_second_start_changes_nothing() {
    let rig = Rig::new();
    let out = rig.run();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let (draft, files) = rig.fake.release(TAG).expect("the release exists");
    assert!(!draft);
    assert_eq!(
        names(&files),
        ["SHA256SUMS", "bundle.tar.gz", "release.json"]
    );
    for (name, bytes) in &files {
        assert_eq!(
            bytes,
            &std::fs::read(rig.out().join(name)).unwrap(),
            "{name}"
        );
    }
    rig.fake.with(|s| {
        let release = s.releases.iter().find(|r| r.tag == TAG).unwrap();
        assert!(release.prerelease && !release.draft && release.target == SHA);
        assert_eq!(s.tags[TAG], SHA);
    });
    let uploads = rig.fake.count("POST /api/v1/repos/o/r/releases/");
    assert_eq!(uploads, 3);
    // Nothing else was asked of the forge: no package was written.
    assert_eq!(rig.fake.count("PUT /api/packages"), 0);

    let again = rig.run();
    assert!(
        again.status.success(),
        "{}",
        String::from_utf8_lossy(&again.stderr)
    );
    assert!(String::from_utf8_lossy(&again.stdout).contains(": same"));
    assert_eq!(rig.fake.count("POST /api/v1/repos/o/r/releases/"), uploads);
    assert_eq!(rig.fake.with(|s| s.releases.len()), 1);
}

#[test]
fn other_bytes_under_an_existing_tag_are_refused_and_the_release_is_left_alone() {
    let rig = Rig::new();
    assert!(rig.run().status.success());
    built(&rig.out(), b"another-bundle", "ui", SHA);
    let out = rig.run();
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("other bytes")
            || String::from_utf8_lossy(&out.stderr).contains("another")
    );
    let (_, files) = rig.fake.release(TAG).unwrap();
    let bundle = files.iter().find(|(n, _)| n == "bundle.tar.gz").unwrap();
    assert_eq!(bundle.1, b"bundle-bytes");
}

#[test]
fn an_interrupted_start_leaves_a_draft_that_the_next_start_finishes() {
    let rig = Rig::new();
    // A draft that holds a truncated bundle and nothing else.
    rig.fake.with(|s| {
        s.next += 1;
        let id = s.next;
        s.releases.push(support::StoredRelease {
            id,
            tag: TAG.into(),
            target: SHA.into(),
            draft: true,
            prerelease: false,
            title: String::new(),
            notes: String::new(),
            files: vec![support::StoredFile {
                id: 500,
                name: "bundle.tar.gz".into(),
                bytes: b"bundle-b".to_vec(),
            }],
        });
    });
    let out = rig.run();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let (draft, files) = rig.fake.release(TAG).unwrap();
    assert!(!draft);
    assert_eq!(
        names(&files),
        ["SHA256SUMS", "bundle.tar.gz", "release.json"]
    );
    assert_eq!(
        files.iter().find(|(n, _)| n == "bundle.tar.gz").unwrap().1,
        b"bundle-bytes"
    );
    assert_eq!(rig.fake.with(|s| s.releases.len()), 1);
}

#[test]
fn what_the_release_would_not_hold_is_refused_before_the_forge_is_asked() {
    // The record of another commit, a sums file with a third file, a program a tag cannot carry.
    type Case = (&'static str, Box<dyn Fn(&Rig)>);
    let cases: Vec<Case> = vec![
        (
            "names the program",
            Box::new(|r| built(&r.out(), b"x", "ui", &"e".repeat(40))),
        ),
        (
            "nothing else",
            Box::new(|r| {
                std::fs::write(r.out().join("extra.txt"), b"x").unwrap();
                let mut sums = std::fs::read_to_string(r.out().join("SHA256SUMS")).unwrap();
                sums.push_str(&format!("{}  extra.txt\n", sha(b"x")));
                std::fs::write(r.out().join("SHA256SUMS"), sums).unwrap();
            }),
        ),
        (
            "cannot name a delivery release",
            Box::new(|r| {
                built(&r.out(), b"x", "Ui_Tool", SHA);
            }),
        ),
    ];
    for (message, change) in cases {
        let rig = Rig::new();
        change(&rig);
        let mut command = rig.command(&[]);
        if message.starts_with("cannot") {
            command = Command::new(env!("CARGO_BIN_EXE_cidr"));
            command
                .args(["worker", "publish", "--to-release", "--out"])
                .arg(rig.out())
                .args([
                    "--forge",
                    &rig.fake.base(),
                    "--repo",
                    "o/r",
                    "--program",
                    "Ui_Tool",
                    "--commit",
                    SHA,
                ])
                .arg("--token-file")
                .arg(rig.dir.path().join("token"))
                .env_clear();
        }
        let out = command.output().unwrap();
        assert!(!out.status.success(), "{message}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(message),
            "{message}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            rig.fake.count("POST /api/v1/repos/o/r/releases"),
            0,
            "{message}"
        );
        assert_eq!(rig.fake.with(|s| s.releases.len()), 0, "{message}");
    }
}

#[test]
fn the_release_destination_needs_its_repository_and_excludes_the_package_owner() {
    let rig = Rig::new();
    let no_repo = Command::new(env!("CARGO_BIN_EXE_cidr"))
        .args(["worker", "publish", "--to-release", "--out"])
        .arg(rig.out())
        .args([
            "--forge",
            &rig.fake.base(),
            "--program",
            "ui",
            "--commit",
            SHA,
        ])
        .arg("--token-file")
        .arg(rig.dir.path().join("token"))
        .env_clear()
        .output()
        .unwrap();
    assert!(!no_repo.status.success());
    let both = rig.command(&["--owner", "o"]).output().unwrap();
    assert!(!both.status.success());
    assert_eq!(rig.fake.with(|s| s.releases.len()), 0);
}

// ---- the release-sums binding: the status the delivery tool requires for a release it reads from the forge ----

/// The context of the status of the release `TAG` (`release-sums/<tag>`).
const CTX: &str = "release-sums/delivery-ui-0123456789abcdef0123456789abcdef01234567";

fn sums_of(rig: &Rig) -> String {
    format!(
        "sha256:{}",
        sha(&std::fs::read(rig.out().join("SHA256SUMS")).unwrap())
    )
}

fn recorded(rig: &Rig) -> Vec<(String, String)> {
    rig.fake
        .with(|s| s.statuses.get(CTX).cloned().unwrap_or_default())
}

#[test]
fn the_release_sums_status_is_written_once_on_the_commit_and_a_second_start_changes_nothing() {
    let rig = Rig::new();
    assert!(rig.run().status.success());
    assert_eq!(
        recorded(&rig),
        vec![("success".to_owned(), sums_of(&rig))],
        "the digest of the SHA256SUMS that the release holds"
    );
    assert_eq!(
        rig.fake.with(|s| s.status_writes.clone()),
        vec![(SHA.to_owned(), CTX.to_owned())]
    );
    let again = rig.run();
    assert!(again.status.success());
    assert_eq!(rig.fake.with(|s| s.status_writes.len()), 1);
    assert_eq!(recorded(&rig).len(), 1);
}

#[test]
fn a_start_that_stopped_between_the_release_and_the_status_writes_the_status_and_no_second_release()
{
    let rig = Rig::new();
    assert!(rig.run().status.success());
    rig.fake.with(|s| {
        s.statuses.remove(CTX);
        s.status_writes.clear();
    });
    let uploads = rig.fake.count("POST /api/v1/repos/o/r/releases/");
    assert!(rig.run().status.success());
    assert_eq!(recorded(&rig), vec![("success".to_owned(), sums_of(&rig))]);
    assert_eq!(rig.fake.count("POST /api/v1/repos/o/r/releases/"), uploads);
}

#[test]
fn a_conflicting_release_sums_status_stops_the_command_and_nothing_is_written_next_to_it() {
    let rig = Rig::new();
    let other = format!("sha256:{}", "0".repeat(64));
    rig.fake.with(|s| {
        s.statuses
            .entry(CTX.into())
            .or_default()
            .insert(0, ("success".into(), other.clone()))
    });
    let out = rig.run();
    assert!(!out.status.success());
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(
        error.contains("release-sums") && error.contains(&other),
        "{error}"
    );
    assert!(rig.fake.with(|s| s.status_writes.is_empty()));
    assert_eq!(recorded(&rig), vec![("success".to_owned(), other)]);
    // The release itself was published before the status was judged; a repeat stays stopped.
    assert!(!rig.run().status.success());
    assert!(rig.fake.with(|s| s.status_writes.is_empty()));
}

#[test]
fn a_program_whose_tag_cannot_name_a_status_context_is_refused_before_the_forge_is_asked() {
    // delivery-<program>-<40 hex> must fit `release-sums/<tag>` in 255 characters; it is refused, never cut short.
    let rig = Rig::new();
    let program = "a".repeat(220);
    built(&rig.out(), b"x", &program, SHA);
    let out = Command::new(env!("CARGO_BIN_EXE_cidr"))
        .args(["worker", "publish", "--to-release", "--out"])
        .arg(rig.out())
        .args(["--forge", &rig.fake.base(), "--repo", "o/r", "--program"])
        .arg(&program)
        .args(["--commit", SHA, "--token-file"])
        .arg(rig.dir.path().join("token"))
        .env_clear()
        .output()
        .unwrap();
    assert!(!out.status.success());
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(
        error.contains("too long") && error.contains("255"),
        "{error}"
    );
    assert_eq!(rig.fake.count("POST"), 0);
    assert_eq!(rig.fake.with(|s| s.releases.len()), 0);
}
