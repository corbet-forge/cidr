//! The release flow end to end: the real `cidr` binary against a forge in memory (tests/support).
//!
//! The steps that run repository code (`build`, `leg run`, `seal`) run with no token; the steps that talk to the forge
//! (`upload`, `leg fetch`, `leg put`, `stage`, `promote`) are cidr's own code.
#![cfg(unix)]

mod support;

use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use support::{Fake, READ, SHA, TAP, WRITE};

struct Repo {
    dir: tempfile::TempDir,
    fake: Fake,
    token_file: PathBuf,
    /// Outside the checkout: the read token, the build output, the work directories.
    scratch: tempfile::TempDir,
}

fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// A repository whose version file says `version` and whose declaration is `programs` (TOML of the programs).
fn repo(version: &str, programs: &str) -> Repo {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".ci")).unwrap();
    std::fs::write(
        dir.path().join("Cargo.toml"),
        format!("[package]\nname = \"prog\"\nversion = \"{version}\"\n"),
    )
    .unwrap();
    std::fs::write(
        dir.path().join(".ci/release.toml"),
        format!("schema = 1\n{programs}"),
    )
    .unwrap();
    // a source file, so that a table's `inputs = ["src", ..]` names something of the checkout
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src/main.rs"), "fn main() {}\n").unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let token_file = scratch.path().join("read-token");
    std::fs::write(&token_file, READ).unwrap();
    Repo {
        dir,
        fake: Fake::start(),
        token_file,
        scratch,
    }
}

const TOKEN_VARS: [&str; 8] = [
    "CIDR_FORGE_TOKEN",
    "CCID_FORGE_TOKEN",
    "FORGEJO_TOKEN",
    "GITEA_TOKEN",
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "ACTIONS_RUNTIME_TOKEN",
    "ACTIONS_ID_TOKEN_REQUEST_TOKEN",
];

impl Repo {
    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn out(&self) -> String {
        self.scratch.path().join("out").display().to_string()
    }

    fn work(&self, name: &str) -> String {
        self.scratch.path().join(name).display().to_string()
    }

    /// A step without the token: the build, a leg's command, the seal.
    fn tokenless(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cidr"));
        command
            .args(args)
            .current_dir(self.path())
            .env("CI_COMMIT_SHA", SHA)
            .env("HOME", self.path())
            .env_remove("CIDR_RELEASE_PROGRAM")
            .env_remove("CIDR_FORGE_READ_TOKEN_FILE")
            .env_remove("CIDR_RELEASE_DEADLINE")
            .env_remove("GITHUB_OUTPUT");
        for name in TOKEN_VARS {
            command.env_remove(name);
        }
        // Whatever secret the machine running the tests has in its own environment stays out of the steps.
        for (name, _) in std::env::vars() {
            if cidr::release::forge::secret_name(&name) {
                command.env_remove(name);
            }
        }
        command
    }

    /// A step with the token: it talks to the forge.
    fn command(&self, args: &[&str]) -> Command {
        let mut command = self.tokenless(args);
        command
            .env("GITHUB_SERVER_URL", self.fake.base())
            .env("GITHUB_REPOSITORY", "o/r")
            .env("CIDR_FORGE_TOKEN", WRITE)
            .env("CIDR_FORGE_READ_TOKEN_FILE", &self.token_file)
            .env("CIDR_RELEASE_RETRY_DELAY", "0");
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn succeeded(args: &[&str], out: Output) -> String {
        assert!(
            out.status.success(),
            "cidr {args:?} failed: {}\n{}",
            String::from_utf8_lossy(&out.stderr),
            String::from_utf8_lossy(&out.stdout)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn ok(&self, args: &[&str]) -> String {
        Self::succeeded(args, self.run(args))
    }

    fn ok_tokenless(&self, args: &[&str]) -> String {
        Self::succeeded(args, self.tokenless(args).output().unwrap())
    }

    fn stderr_of_failure(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(!out.status.success(), "cidr {args:?} should fail");
        String::from_utf8_lossy(&out.stderr).into_owned()
    }

    fn stderr_of_tokenless_failure(&self, args: &[&str]) -> String {
        let out = self.tokenless(args).output().unwrap();
        assert!(!out.status.success(), "cidr {args:?} should fail");
        String::from_utf8_lossy(&out.stderr).into_owned()
    }

    /// The build into a fresh output directory, without the token.
    fn build(&self) {
        let _ = std::fs::remove_dir_all(self.out());
        self.ok_tokenless(&["release", "build", "--out", &self.out()]);
    }

    fn upload(&self) -> String {
        self.ok(&["release", "upload", "--from", &self.out()])
    }

    fn built_and_uploaded(&self) {
        self.build();
        self.upload();
    }

    /// One leg: fetch (token), run (none), put (token).
    fn leg(&self, os: &str) {
        let work = self.work(&format!("leg-{os}"));
        let _ = std::fs::remove_dir_all(&work);
        self.ok(&["release", "leg", "fetch", os, "--work", &work]);
        self.ok_tokenless(&["release", "leg", "run", os, "--work", &work]);
        self.ok(&["release", "leg", "put", os, "--work", &work]);
    }

    /// Promotion: stage (token), seal (none), promote (token).
    fn promote(&self) {
        let work = self.work("promote");
        let _ = std::fs::remove_dir_all(&work);
        self.ok(&["release", "stage", "--work", &work]);
        self.ok_tokenless(&["release", "seal", "--work", &work]);
        self.ok(&["release", "promote", "--work", &work]);
    }
}

const PATCH_PROGRAM: &str = r#"
[[program]]
name = "prog"
kind = "binary"
version = "Cargo.toml"
platforms = ["linux-x86_64", "macos-arm64"]
artifacts = { linux-x86_64 = "prog-v{version}-linux-x86_64", macos-arm64 = "prog-v{version}-macos-arm64" }
build = ["sh", "-c", "printf 'binary-bytes' > \"$CIDR_RELEASE_DIR/prog-v$CIDR_RELEASE_VERSION-linux-x86_64\" && printf 'notes' > \"$CIDR_RELEASE_DIR/README.txt\""]
legs = { macos = ["true"] }
"#;

/// A minor release with a macOS leg that fetches nothing itself: it finds the draft in `$CIDR_RELEASE_IN`.
const MINOR_PROGRAM: &str = r#"
[[program]]
name = "prog"
kind = "binary"
version = "Cargo.toml"
platforms = ["linux-x86_64", "macos-arm64"]
artifacts = { linux-x86_64 = "prog-v{version}-linux-x86_64", macos-arm64 = "prog-v{version}-macos-arm64" }
build = ["sh", "-c", "printf 'binary' > \"$CIDR_RELEASE_DIR/prog-v$CIDR_RELEASE_VERSION-linux-x86_64\" && printf 'macbin' > \"$CIDR_RELEASE_DIR/prog-v$CIDR_RELEASE_VERSION-macos-arm64\" && printf 'tests' > \"$CIDR_RELEASE_DIR/macos-tests-arm64.tar\""]
legs = { macos = ["sh", "-c", "set -e; test -f \"$CIDR_RELEASE_IN/prog-v$CIDR_RELEASE_VERSION-macos-arm64\"; test -f \"$CIDR_RELEASE_IN/macos-tests-arm64.tar\"; test -z \"$CIDR_FORGE_TOKEN$CIDR_FORGE_READ_TOKEN_FILE\"; printf '{\"source\":\"x\",\"platform\":\"macos\",\"sha256\":\"%s\"}' \"$(sha256sum \"$CIDR_RELEASE_IN/prog-v$CIDR_RELEASE_VERSION-macos-arm64\" | cut -d' ' -f1)\" > \"$CIDR_RELEASE_DIR/macos.receipt.json\""] }
seal = ["sh", "-c", "set -e; test -f \"$CIDR_RELEASE_DIR/macos.receipt.json\"; test ! -e \"$CIDR_RELEASE_DIR/macos-tests-arm64.tar\"; test ! -e \"$CIDR_RELEASE_DIR/leg-macos.done\"; printf '{\"legs\":\"%s\"}' \"$CIDR_RELEASE_LEGS\" > \"$CIDR_RELEASE_DIR/manifest.json\""]
manifests = ["manifest.json"]
scratch = ["macos-tests-*"]
receipts = ["*.receipt.json"]
receipt_identity = ["source", "platform", "sha256"]
"#;

fn draft_tag() -> String {
    format!("build-{SHA}")
}

fn names(files: &[(String, Vec<u8>)]) -> Vec<&str> {
    files.iter().map(|(name, _)| name.as_str()).collect()
}

#[test]
fn a_patch_is_built_uploaded_staged_sealed_promoted_and_repeated_without_effect() {
    let repo = repo("0.1.1", PATCH_PROGRAM);
    assert_eq!(repo.ok(&["release", "version"]).trim(), "0.1.1 patch");
    assert_eq!(repo.ok(&["release", "platforms"]).trim(), "linux-x86_64");
    repo.build();
    // The build touched no forge: no draft, no request at all.
    assert!(repo.fake.release(&draft_tag()).is_none());
    assert_eq!(repo.fake.count("GET") + repo.fake.count("POST"), 0);
    let out = PathBuf::from(repo.out());
    assert!(
        out.join("files/prog-v0.1.1-linux-x86_64").is_file() && out.join("build.json").is_file()
    );
    assert_eq!(
        std::fs::read_to_string(out.join("files.sums")).unwrap(),
        format!(
            "{}  README.txt\n{}  prog-v0.1.1-linux-x86_64\n",
            sha256(b"notes"),
            sha256(b"binary-bytes")
        )
    );

    repo.upload();
    let (draft, files) = repo.fake.release(&draft_tag()).unwrap();
    assert!(draft);
    assert_eq!(
        names(&files),
        vec!["README.txt", "prog-v0.1.1-linux-x86_64"]
    );
    // No tag exists before promotion.
    assert!(repo.fake.tags().is_empty());

    repo.promote();
    let (draft, files) = repo.fake.release("v0.1.1").unwrap();
    assert!(!draft);
    assert!(repo.fake.release(&draft_tag()).is_none());
    let sums = files.iter().find(|(name, _)| name == "SHA256SUMS").unwrap();
    // The record is part of the release, and the sums cover it.
    let record = files
        .iter()
        .find(|(name, _)| name == "release-record.json")
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&sums.1),
        format!(
            "{}  README.txt\n{}  prog-v0.1.1-linux-x86_64\n{}  release-record.json\n",
            sha256(b"notes"),
            sha256(b"binary-bytes"),
            sha256(&record.1)
        )
    );
    let record = cidr::release::record::Record::parse(&record.1).unwrap();
    assert_eq!(
        (
            record.tag.as_str(),
            record.version.as_str(),
            record.commit.as_str()
        ),
        ("v0.1.1", "0.1.1", SHA)
    );
    let asset = record.asset_for("linux-x86_64").unwrap();
    assert_eq!(asset.name, "prog-v0.1.1-linux-x86_64");
    assert_eq!(asset.sha256, sha256(b"binary-bytes"));
    assert_eq!(asset.size, 12);
    assert_eq!(
        asset.url,
        format!(
            "{}/o/r/releases/download/v0.1.1/prog-v0.1.1-linux-x86_64",
            repo.fake.base()
        )
    );
    assert_eq!(
        record.assets.len(),
        2,
        "the sums and the record itself are not assets"
    );
    assert_eq!(repo.fake.tags(), vec!["v0.1.1".to_owned()]);
    let notes = repo.fake.with(|s| s.releases[0].notes.clone());
    assert!(notes.starts_with(&format!("prog 0.1.1 (patch release), built from {SHA}.")));
    assert!(notes.contains("## Security and dependencies"));

    // A repeat promotion verifies and releases nothing again; a repeat of the steps before it is quiet too.
    repo.ok(&["release", "promote"]);
    repo.promote();
    assert_eq!(repo.fake.count("PATCH"), 1);
    // A version is released once.
    let error = repo.stderr_of_failure(&["release", "upload", "--from", &repo.out()]);
    assert!(error.contains("a version is released once"), "{error}");
}

#[test]
fn a_minor_release_runs_its_leg_without_a_token_and_the_seal_derives_a_manifest() {
    let repo = repo("0.2.0", MINOR_PROGRAM);
    assert_eq!(repo.ok(&["release", "version"]).trim(), "0.2.0 minor");
    assert_eq!(
        repo.ok(&["release", "platforms"]).trim(),
        "linux-x86_64\nmacos-arm64"
    );
    repo.built_and_uploaded();
    repo.leg("macos");
    let (_, held) = repo.fake.release(&draft_tag()).unwrap();
    assert!(names(&held).contains(&"macos.receipt.json"));
    assert!(names(&held).contains(&"leg-macos.done"));

    // The upload runs again after the leg (a re-run of every job): the receipt, the marker and the scratch file
    // stay, nothing is refused and nothing is uploaded twice.
    let posts = repo.fake.count("POST /api/v1/repos/o/r/releases/");
    repo.upload();
    assert_eq!(repo.fake.count("POST /api/v1/repos/o/r/releases/"), posts);

    repo.promote();
    let (draft, files) = repo.fake.release("v0.2.0").unwrap();
    assert!(!draft);
    assert_eq!(
        names(&files),
        vec![
            "prog-v0.2.0-linux-x86_64",
            "prog-v0.2.0-macos-arm64",
            "macos.receipt.json",
            "manifest.json",
            "release-record.json",
            "SHA256SUMS"
        ]
    );
    let get = |name: &str| {
        files
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, bytes)| String::from_utf8_lossy(bytes).into_owned())
            .unwrap()
    };
    assert_eq!(get("manifest.json"), "{\"legs\":\"macos\"}");
    let sums = get("SHA256SUMS");
    assert!(sums.contains("manifest.json") && sums.contains("macos.receipt.json"));
    assert!(
        !sums.contains("macos-tests") && !sums.contains("SHA256SUMS") && !sums.contains("leg-")
    );
}

#[test]
fn promotion_is_refused_until_every_declared_leg_has_delivered() {
    let repo = repo("0.2.0", MINOR_PROGRAM);
    repo.built_and_uploaded();
    let work = repo.work("promote");
    let error = repo.stderr_of_failure(&["release", "stage", "--work", &work]);
    assert!(error.contains("macos leg has not delivered"), "{error}");
    assert!(repo.fake.release("v0.2.0").is_none());
    // A marker of another run does not count.
    repo.leg("macos");
    repo.fake.with(|s| {
        let draft = s.releases.iter_mut().find(|r| r.draft).unwrap();
        let marker = draft
            .files
            .iter_mut()
            .find(|f| f.name == "leg-macos.done")
            .unwrap();
        marker.bytes = b"{\"leg\":\"macos\",\"commit\":\"deadbeef\"}\n".to_vec();
    });
    let error = repo.stderr_of_failure(&["release", "stage", "--work", &work]);
    assert!(error.contains("does not name this commit"), "{error}");
    assert_eq!(repo.fake.count("PATCH"), 0);
}

#[test]
fn promote_needs_a_staged_and_sealed_directory() {
    let repo = repo("0.1.1", PATCH_PROGRAM);
    repo.built_and_uploaded();
    let error = repo.stderr_of_failure(&["release", "promote"]);
    assert!(error.contains("--work"), "{error}");
    let work = repo.work("promote");
    repo.ok(&["release", "stage", "--work", &work]);
    // Staged but not sealed.
    let error = repo.stderr_of_failure(&["release", "promote", "--work", &work]);
    assert!(error.contains("has not been sealed"), "{error}");
    repo.ok_tokenless(&["release", "seal", "--work", &work]);
    repo.ok(&["release", "promote", "--work", &work]);
    assert!(repo.fake.release("v0.1.1").is_some());
}

#[test]
fn a_seal_that_changes_a_built_file_or_fails_stops_the_promotion() {
    let evil = MINOR_PROGRAM.replace(
        "seal = [\"sh\", \"-c\", \"set -e;",
        "seal = [\"sh\", \"-c\", \"printf x > \\\"$CIDR_RELEASE_DIR/prog-v$CIDR_RELEASE_VERSION-linux-x86_64\\\"; set -e;",
    );
    let repo = repo("0.2.0", &evil);
    repo.built_and_uploaded();
    repo.leg("macos");
    let work = repo.work("promote");
    repo.ok(&["release", "stage", "--work", &work]);
    let error = repo.stderr_of_tokenless_failure(&["release", "seal", "--work", &work]);
    assert!(
        error.contains("changed prog-v0.2.0-linux-x86_64"),
        "{error}"
    );
    let error = repo.stderr_of_failure(&["release", "promote", "--work", &work]);
    assert!(error.contains("has not been sealed"), "{error}");
    // A seal that refuses exits 1.
    let refusing = MINOR_PROGRAM.replace(
        "seal = [\"sh\", \"-c\", \"set -e;",
        "seal = [\"sh\", \"-c\", \"exit 3;",
    );
    let repo = self::repo("0.2.0", &refusing);
    repo.built_and_uploaded();
    repo.leg("macos");
    let work = repo.work("promote");
    repo.ok(&["release", "stage", "--work", &work]);
    let out = repo
        .tokenless(&["release", "seal", "--work", &work])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(repo.fake.release("v0.2.0").is_none());
}

#[test]
fn a_rerun_resumes_the_draft_and_a_draft_with_other_bytes_is_refused_until_it_is_discarded() {
    let repo = repo("0.1.1", PATCH_PROGRAM);
    repo.built_and_uploaded();
    let uploads = repo.fake.count("POST /api/v1/repos/o/r/releases/");
    repo.build();
    repo.upload();
    assert_eq!(
        repo.fake.count("POST /api/v1/repos/o/r/releases/"),
        uploads,
        "a held file is never uploaded again"
    );
    // The program now builds other bytes.
    let changed = PATCH_PROGRAM.replace("binary-bytes", "other-bytes");
    std::fs::write(
        repo.path().join(".ci/release.toml"),
        format!("schema = 1\n{changed}"),
    )
    .unwrap();
    repo.build();
    let error = repo.stderr_of_failure(&["release", "upload", "--from", &repo.out()]);
    assert!(
        error.contains("differs from this run's") && error.contains("cidr release discard"),
        "{error}"
    );
    repo.ok(&["release", "discard"]);
    assert!(repo.fake.release(&draft_tag()).is_none());
    assert!(repo
        .ok(&["release", "discard"])
        .contains("there is no draft"));
    repo.upload();
    let (_, files) = repo.fake.release(&draft_tag()).unwrap();
    assert!(files.contains(&("prog-v0.1.1-linux-x86_64".into(), b"other-bytes".to_vec())));
}

#[test]
fn an_upload_after_a_failed_promotion_that_had_written_the_sums_is_not_refused() {
    let repo = repo("0.1.1", PATCH_PROGRAM);
    repo.built_and_uploaded();
    // What a promotion that wrote SHA256SUMS and then failed before publishing leaves behind.
    repo.fake.with(|s| {
        let d = s.releases.iter_mut().find(|r| r.draft).unwrap();
        d.files.push(support::StoredFile {
            id: 9999,
            name: "SHA256SUMS".into(),
            bytes: b"x".to_vec(),
        });
    });
    repo.upload();
    // And the promotion goes through afterwards, replacing the old sums.
    repo.promote();
    let (_, files) = repo.fake.release("v0.1.1").unwrap();
    let sums = files.iter().find(|(n, _)| n == "SHA256SUMS").unwrap();
    assert!(String::from_utf8_lossy(&sums.1).contains("prog-v0.1.1-linux-x86_64"));
}

#[test]
fn a_truncated_part_of_an_interrupted_upload_is_removed_and_the_file_uploaded_again() {
    let repo = repo("0.1.1", PATCH_PROGRAM);
    repo.build();
    repo.fake.with(|s| s.break_uploads.push_back(3));
    repo.upload();
    let (_, files) = repo.fake.release(&draft_tag()).unwrap();
    assert!(
        files.contains(&("README.txt".into(), b"notes".to_vec())),
        "{files:?}"
    );
    assert!(files.contains(&("prog-v0.1.1-linux-x86_64".into(), b"binary-bytes".to_vec())));
    assert!(repo.fake.count("DELETE /api/v1/repos/o/r/releases/") >= 1);
}

#[test]
fn a_leftover_part_from_an_earlier_run_is_dropped_but_a_foreign_file_is_refused() {
    let repo = repo("0.1.1", PATCH_PROGRAM);
    repo.built_and_uploaded();
    // Cut the binary in the draft to a prefix of this run's bytes: the earlier run broke off.
    repo.fake.with(|s| {
        let draft = s.releases.iter_mut().find(|r| r.draft).unwrap();
        let file = draft
            .files
            .iter_mut()
            .find(|f| f.name == "prog-v0.1.1-linux-x86_64")
            .unwrap();
        file.bytes.truncate(4);
    });
    repo.upload();
    let (_, files) = repo.fake.release(&draft_tag()).unwrap();
    assert!(files.contains(&("prog-v0.1.1-linux-x86_64".into(), b"binary-bytes".to_vec())));
    // A file this run does not produce, and no receipt: the draft is refused.
    repo.fake.with(|s| {
        let draft = s.releases.iter_mut().find(|r| r.draft).unwrap();
        draft.files.push(support::StoredFile {
            id: 999,
            name: "stranger.bin".into(),
            bytes: b"?".to_vec(),
        });
    });
    let error = repo.stderr_of_failure(&["release", "upload", "--from", &repo.out()]);
    assert!(
        error.contains("stranger.bin") && error.contains("does not produce"),
        "{error}"
    );
}

#[test]
fn a_draft_holding_one_file_name_twice_is_refused_before_anything_is_uploaded_or_published() {
    let repo = repo("0.1.1", PATCH_PROGRAM);
    repo.built_and_uploaded();
    repo.fake.with(|s| {
        let d = s.releases.iter_mut().find(|r| r.draft).unwrap();
        d.files.push(support::StoredFile {
            id: 9998,
            name: "README.txt".into(),
            bytes: b"notes".to_vec(),
        });
    });
    let posts = repo.fake.count("POST");
    let error = repo.stderr_of_failure(&["release", "upload", "--from", &repo.out()]);
    assert!(
        error.contains("README.txt") && error.contains("twice"),
        "{error}"
    );
    let work = repo.work("promote");
    let error = repo.stderr_of_failure(&["release", "stage", "--work", &work]);
    assert!(error.contains("twice"), "{error}");
    assert_eq!(repo.fake.count("POST"), posts);
    assert_eq!(repo.fake.count("PATCH"), 0);
    assert!(repo.fake.release("v0.1.1").is_none());
}

#[test]
fn a_skipped_verdict_is_not_green() {
    let repo = repo("0.1.1", PATCH_PROGRAM);
    repo.fake.with(|s| {
        s.branches.insert("main".into(), SHA.into());
        s.statuses.insert(
            "ccid/verdict".into(),
            vec![("skipped".into(), "nothing ran".into())],
        );
    });
    assert!(repo
        .stderr_of_failure(&["release", "preflight"])
        .contains("did not run"));
}

#[test]
fn preflight_refuses_a_moved_main_a_red_verdict_and_an_existing_tag() {
    let repo = repo("0.1.1", PATCH_PROGRAM);
    repo.build();
    assert!(repo.ok(&["release", "preflight"]).contains("may proceed"));
    repo.fake.with(|s| {
        s.statuses
            .entry("ccid/verdict".into())
            .or_default()
            .insert(0, ("failure".into(), String::new()))
    });
    assert!(repo
        .stderr_of_failure(&["release", "preflight"])
        .contains("verdict"));
    assert!(repo
        .stderr_of_failure(&["release", "upload", "--from", &repo.out()])
        .contains("verdict"));
    repo.fake.with(|s| s.statuses.clear());
    repo.fake.with(|s| {
        s.branches.insert("main".into(), "f".repeat(40));
    });
    assert!(repo
        .stderr_of_failure(&["release", "preflight"])
        .contains("no longer main"));
    repo.fake.with(|s| {
        s.branches.insert("main".into(), SHA.into());
        s.tags.insert("v0.1.1".into(), SHA.into());
    });
    assert!(repo
        .stderr_of_failure(&["release", "preflight"])
        .contains("tag v0.1.1 exists"));
    // Nothing was written by the refused runs.
    assert_eq!(repo.fake.count("POST"), 0);
}

const WITH_INPUTS: &str = r#"
[[program]]
name = "prog"
kind = "binary"
version = "Cargo.toml"
platforms = ["linux-x86_64"]
inputs = ["src", "Cargo.toml"]
artifacts = { linux-x86_64 = "prog-v{version}-linux-x86_64" }
build = ["sh", "-c", "printf 'binary-bytes' > \"$CIDR_RELEASE_DIR/prog-v$CIDR_RELEASE_VERSION-linux-x86_64\""]
"#;

/// `main` moves from the built commit to `head`, whose files are the source's with `edits` made (`None` removes one).
fn move_main(repo: &Repo, head: &str, edits: &[(&str, Option<&str>)]) {
    let source: std::collections::BTreeMap<String, String> = [
        (".ci/release.toml", "r1"),
        ("Cargo.toml", "c1"),
        ("contrib/wrapper", "w1"),
        ("src/main.rs", "m1"),
    ]
    .iter()
    .map(|(path, sha)| (path.to_string(), sha.to_string()))
    .collect();
    let mut after = source.clone();
    for (path, sha) in edits {
        match sha {
            Some(sha) => after.insert(path.to_string(), sha.to_string()),
            None => after.remove(*path),
        };
    }
    repo.fake.with(|s| {
        s.branches.insert("main".into(), head.into());
        s.ancestors.insert(SHA.into());
        s.trees.insert(SHA.into(), source);
        s.trees.insert(head.into(), after);
    });
}

#[test]
fn a_release_goes_on_when_main_moved_outside_its_inputs_and_names_the_built_commit() {
    let repo = repo("0.1.1", WITH_INPUTS);
    repo.build();
    move_main(&repo, &"b".repeat(40), &[("contrib/wrapper", Some("w2"))]);
    repo.ok(&["release", "upload", "--from", &repo.out()]);
    let work = repo.work("work");
    repo.ok(&["release", "stage", "--work", &work]);
    repo.ok_tokenless(&["release", "seal", "--work", &work]);
    repo.ok(&["release", "promote", "--work", &work]);
    assert!(repo.fake.release("v0.1.1").is_some_and(|(draft, _)| !draft));
    repo.fake.with(|s| assert_eq!(s.tags["v0.1.1"], SHA));

    // A repeat after main moved again changes nothing.
    move_main(&repo, &"d".repeat(40), &[("contrib/wrapper", Some("w3"))]);
    repo.ok(&["release", "promote"]);
}

#[test]
fn a_release_is_refused_when_main_moved_inside_its_inputs_and_the_refusal_names_the_paths() {
    let repo = repo("0.1.1", WITH_INPUTS);
    repo.build();
    for (edits, named) in [
        (
            vec![("src/main.rs", Some("m2")), ("contrib/wrapper", Some("w2"))],
            "changed: src/main.rs",
        ),
        (vec![("src/new.rs", Some("n1"))], "changed: src/new.rs"),
        (vec![("src/main.rs", None)], "changed: src/main.rs"),
        (
            vec![(".ci/release.toml", Some("r2"))],
            "changed: .ci/release.toml",
        ),
        (
            vec![("Cargo.lock", Some("l1"))],
            // nothing of it can be read here, and what cannot be told counts
            "changed: Cargo.lock (Cargo.toml cannot be read)",
        ),
    ] {
        move_main(&repo, &"c".repeat(40), &edits);
        let stderr = repo.stderr_of_failure(&["release", "upload", "--from", &repo.out()]);
        assert!(stderr.contains("no longer main"), "{stderr}");
        assert!(stderr.trim_end().ends_with(named), "{stderr}");
    }
    assert_eq!(repo.fake.count("POST"), 0);
}

#[test]
fn a_changed_lock_file_counts_by_the_dependencies_of_the_released_package() {
    let repo = repo("0.1.1", WITH_INPUTS);
    repo.build();
    let lock = |own: &str, other: &str| {
        format!(
            "version = 4\n[[package]]\nname = \"prog\"\nversion = \"0.1.1\"\ndependencies = [\"own\"]\n\
             [[package]]\nname = \"own\"\nversion = \"{own}\"\n\
             [[package]]\nname = \"other\"\nversion = \"{other}\"\n"
        )
        .into_bytes()
    };
    let head = "b".repeat(40);
    let set = |after: Vec<u8>| {
        move_main(&repo, &head, &[("Cargo.lock", Some("l1"))]);
        repo.fake.with(|s| {
            s.repo_files.insert(
                "Cargo.toml".into(),
                b"[package]\nname = \"prog\"\n".to_vec(),
            );
            s.repo_files
                .insert(format!("{SHA}:Cargo.lock"), lock("1.0.0", "1.0.0"));
            s.repo_files.insert(format!("{head}:Cargo.lock"), after);
        });
    };
    set(lock("1.0.1", "1.0.0"));
    let stderr = repo.stderr_of_failure(&["release", "upload", "--from", &repo.out()]);
    assert!(
        stderr.contains("changed: Cargo.lock (own 1.0.0 differs"),
        "{stderr}"
    );
    set(lock("1.0.0", "1.0.1"));
    repo.ok(&["release", "upload", "--from", &repo.out()]);
}

#[test]
fn a_moved_main_is_refused_without_inputs_without_the_source_or_with_an_input_that_is_no_file() {
    let plain = repo("0.1.1", PATCH_PROGRAM);
    move_main(&plain, &"b".repeat(40), &[("contrib/wrapper", Some("w2"))]);
    let stderr = plain.stderr_of_failure(&["release", "preflight"]);
    assert!(stderr.contains("declares no `inputs`"), "{stderr}");
    assert!(stderr.contains("contrib/wrapper"), "{stderr}");

    let gone = repo("0.1.1", WITH_INPUTS);
    move_main(&gone, &"b".repeat(40), &[]);
    gone.fake.with(|s| s.ancestors.clear());
    assert!(gone
        .stderr_of_failure(&["release", "preflight"])
        .contains("does not contain the source"));

    let misspelt = repo("0.1.1", &WITH_INPUTS.replace("\"src\"", "\"scr\""));
    move_main(&misspelt, &"b".repeat(40), &[("src/main.rs", Some("m2"))]);
    assert!(misspelt
        .stderr_of_failure(&["release", "preflight"])
        .contains("\"scr\", which is no file"));

    let outside = repo("0.1.1", &WITH_INPUTS.replace("\"src\"", "\"../src\""));
    assert!(outside
        .stderr_of_failure(&["release", "preflight"])
        .contains("is not a path or glob inside the repository"));
}

/// Two binary programs: the good one the build names, and a second whose product name is hyphenated.
const GOOD_AND_HYPHENATED: &str = r#"
[[program]]
name = "prog"
kind = "binary"
version = "Cargo.toml"
platforms = ["linux-x86_64"]
artifacts = { linux-x86_64 = "prog-v{version}-linux-x86_64" }
build = ["sh", "-c", "printf 'binary-bytes' > \"$CIDR_RELEASE_DIR/prog-v$CIDR_RELEASE_VERSION-linux-x86_64\""]
[[program]]
name = "drbd-init"
kind = "binary"
version = "Cargo.toml"
platforms = ["linux-x86_64"]
artifacts = { linux-x86_64 = "other-v{version}-linux-x86_64" }
build = ["true"]
"#;

const GOOD_AND_PLAIN: &str = r#"
[[program]]
name = "prog"
kind = "binary"
version = "Cargo.toml"
platforms = ["linux-x86_64"]
artifacts = { linux-x86_64 = "prog-v{version}-linux-x86_64" }
build = ["sh", "-c", "printf 'binary-bytes' > \"$CIDR_RELEASE_DIR/prog-v$CIDR_RELEASE_VERSION-linux-x86_64\""]
[[program]]
name = "plain"
kind = "binary"
version = "Cargo.toml"
platforms = ["linux-x86_64"]
artifacts = { linux-x86_64 = "other-v{version}-linux-x86_64" }
build = ["true"]
"#;

fn out_is_absent_or_empty(repo: &Repo) -> bool {
    let out = PathBuf::from(repo.out());
    !out.exists()
        || std::fs::read_dir(&out)
            .map(|mut entries| entries.next().is_none())
            .unwrap_or(false)
}

#[test]
fn release_build_refuses_a_hyphenated_product_in_another_program_and_builds_nothing() {
    let repo = repo("0.1.1", GOOD_AND_HYPHENATED);
    // Preflight refuses the whole table with the product-name message.
    let preflight_err = repo.stderr_of_failure(&["release", "preflight", "--program", "prog"]);
    assert!(preflight_err.contains("product name"), "{preflight_err}");
    assert!(preflight_err.contains("drbd-init"), "{preflight_err}");
    // `release build --program prog` refuses with the same message and builds nothing.
    let build_err = repo.stderr_of_tokenless_failure(&[
        "release",
        "build",
        "--program",
        "prog",
        "--out",
        &repo.out(),
    ]);
    assert!(build_err.contains("product name"), "{build_err}");
    assert!(build_err.contains("drbd-init"), "{build_err}");
    assert!(out_is_absent_or_empty(&repo), "nothing may reach --out");
    // `release platforms` refuses the same way.
    let platforms_err = repo.stderr_of_failure(&["release", "platforms", "--program", "prog"]);
    assert!(platforms_err.contains("product name"), "{platforms_err}");

    // The same table fixed builds.
    let repo = self::repo("0.1.1", GOOD_AND_PLAIN);
    repo.ok_tokenless(&[
        "release",
        "build",
        "--program",
        "prog",
        "--out",
        &repo.out(),
    ]);
    assert!(PathBuf::from(repo.out())
        .join("files/prog-v0.1.1-linux-x86_64")
        .is_file());
}

#[test]
fn preflight_and_release_build_refuse_every_bad_table_the_same_way() {
    // Every bad table preflight refuses, `release build` refuses with the same message: both read the whole
    // table through the one shared loader, before anything is built.
    let bad_tables: [(&str, &str, &str); 3] = [
        (
            "a hyphenated product name in another program",
            GOOD_AND_HYPHENATED,
            "product name",
        ),
        (
            "a hyphenated product name in the named program itself, beside several programs",
            r#"
[[program]]
name = "prog"
kind = "binary"
version = "Cargo.toml"
platforms = ["linux-x86_64"]
artifacts = { linux-x86_64 = "prog-v{version}-linux-x86_64" }
build = ["true"]
[[program]]
name = "bad-name"
kind = "binary"
version = "Cargo.toml"
platforms = ["linux-x86_64"]
artifacts = { linux-x86_64 = "other-v{version}-linux-x86_64" }
build = ["true"]
"#,
            "product name",
        ),
        (
            "a reserved product name beside several programs",
            r#"
[[program]]
name = "prog"
kind = "binary"
version = "Cargo.toml"
platforms = ["linux-x86_64"]
artifacts = { linux-x86_64 = "prog-v{version}-linux-x86_64" }
build = ["true"]
[[program]]
name = "windows"
kind = "binary"
version = "Cargo.toml"
platforms = ["linux-x86_64"]
artifacts = { linux-x86_64 = "other-v{version}-linux-x86_64" }
build = ["true"]
"#,
            "product name",
        ),
    ];
    for (what, programs, needle) in bad_tables {
        let repo = repo("0.1.1", programs);
        let preflight_err = repo.stderr_of_failure(&["release", "preflight", "--program", "prog"]);
        assert!(
            preflight_err.contains(needle),
            "{what}: preflight said {preflight_err:?}"
        );
        let build_err = repo.stderr_of_tokenless_failure(&[
            "release",
            "build",
            "--program",
            "prog",
            "--out",
            &repo.out(),
        ]);
        assert!(
            build_err.contains(needle),
            "{what}: build said {build_err:?}"
        );
        assert!(
            out_is_absent_or_empty(&repo),
            "{what}: the refused release build built something into --out"
        );
    }
}

// ---------------------------------------------------------------- secret isolation

/// Write an executable stub ending in a newline (see `support::write_executable`).
fn stub(path: &Path, body: &str) {
    support::write_executable(path, &format!("#!/bin/sh\n{body}\n"));
}

#[test]
fn a_release_build_that_needs_a_declared_runtime_tool_is_provisioned_and_the_same_build_without_the_wrapping_fails(
) {
    // A tool absent from the host PATH, present only where a fake `ccid runtime-run` puts it.
    // cidr cannot depend on ccid's crates, so the fake ccid implements `runtime-run` by putting
    // the tool's directory on PATH and exec'ing the wrapped argv, recording the argv it got.
    let program = r#"
[[program]]
name = "prog"
kind = "binary"
version = "Cargo.toml"
platforms = ["linux-x86_64"]
artifacts = { linux-x86_64 = "prog-v{version}" }
build = ["sh", "-c", "command -v declaredtool >/dev/null && printf x > \"$CIDR_RELEASE_DIR/prog-v$CIDR_RELEASE_VERSION\""]
"#;
    let wrapped_repo = repo("0.1.0", program);
    // The repository declares the tool in [runtime].
    std::fs::write(
        wrapped_repo.path().join(".ci/ccid.toml"),
        "schema = 1\nproject = \"prog\"\n[runtime]\ntools = [\"declaredtool\"]\n",
    )
    .unwrap();
    // The fake ccid and its tool directory, outside the checkout.
    let scratch = wrapped_repo.scratch.path();
    let tool_dir = scratch.join("tools");
    stub(&tool_dir.join("declaredtool"), "exit 0");
    let log = scratch.join("ccid-argv.log");
    // The fake ccid: record argv, drop `runtime-run --repo . --`, exec under PATH+tool_dir.
    stub(
        &scratch.join("bin/ccid"),
        &format!(
            "printf '%s\\n' \"$*\" >> {log}\n[ \"$1\" = runtime-run ] && shift\n[ \"$1\" = --repo ] && shift\n[ \"$1\" = . ] && shift\n[ \"$1\" = -- ] && shift\nPATH={tools}:$PATH exec \"$@\"",
            log = log.display(),
            tools = tool_dir.display()
        ),
    );
    let bin_dir = scratch.join("bin").display().to_string();
    let inherited = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into());
    let path = format!("{bin_dir}:{inherited}");
    // The wrapped build passes, and cidr passed ccid the exact argv.
    let mut command = wrapped_repo.tokenless(&["release", "build", "--out", &wrapped_repo.out()]);
    command.env("PATH", &path);
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "cidr release build failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let argv_seen = std::fs::read_to_string(&log).unwrap();
    let expected_argv = "runtime-run --repo . -- sh -c command -v declaredtool >/dev/null && printf x > \"$CIDR_RELEASE_DIR/prog-v$CIDR_RELEASE_VERSION\"";
    assert_eq!(
        argv_seen.trim(),
        expected_argv,
        "the exact argv cidr passes to ccid"
    );
    // The same repository without the wrapping fails: no [runtime], so cidr runs the build directly
    // and the tool is absent from PATH.
    let bare = repo("0.1.0", program);
    std::fs::write(
        bare.path().join(".ci/ccid.toml"),
        "schema = 1\nproject = \"prog\"\n",
    )
    .unwrap();
    let mut command = bare.tokenless(&["release", "build", "--out", &bare.out()]);
    command.env("PATH", &path);
    let output = command.output().unwrap();
    assert!(
        !output.status.success(),
        "the unwrapped build must fail without the tool"
    );
    // And a repository with no [runtime] was not wrapped at all: a PATH without the fake ccid
    // (this test's parent PATH has no ccid of its own) still builds a plain build.
    let plain = repo(
        "0.1.0",
        r#"
[[program]]
name = "prog"
kind = "binary"
version = "Cargo.toml"
platforms = ["linux-x86_64"]
artifacts = { linux-x86_64 = "prog-v{version}" }
build = ["sh", "-c", "printf x > \"$CIDR_RELEASE_DIR/prog-v$CIDR_RELEASE_VERSION\""]
"#,
    );
    let mut command = plain.tokenless(&["release", "build", "--out", &plain.out()]);
    command.env("PATH", &inherited);
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn the_build_refuses_to_start_while_any_forge_token_is_in_its_environment() {
    let repo = repo("0.1.1", PATCH_PROGRAM);
    for name in TOKEN_VARS {
        let mut command = repo.tokenless(&["release", "build", "--out", &repo.out()]);
        command.env(name, "s3cret-value");
        let out = command.output().unwrap();
        assert!(!out.status.success(), "{name}");
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(
            error.contains(name) && error.contains("without any forge token"),
            "{name}: {error}"
        );
        assert!(
            !PathBuf::from(repo.out()).exists(),
            "{name}: the build started"
        );
    }
    // An empty value is no token (a runner that blanks it).
    let mut command = repo.tokenless(&["release", "build", "--out", &repo.out()]);
    command.env("GITHUB_TOKEN", "");
    assert!(command.output().unwrap().status.success());
}

#[test]
fn the_leg_command_and_the_seal_refuse_to_start_with_a_token_and_never_see_the_forge() {
    let repo = repo("0.2.0", MINOR_PROGRAM);
    repo.built_and_uploaded();
    let work = repo.work("leg-macos");
    repo.ok(&["release", "leg", "fetch", "macos", "--work", &work]);
    let error = repo.stderr_of_failure(&["release", "leg", "run", "macos", "--work", &work]);
    assert!(error.contains("without any forge token"), "{error}");
    assert!(!PathBuf::from(&work).join("ran.ok").exists());
    repo.ok_tokenless(&["release", "leg", "run", "macos", "--work", &work]);
    repo.ok(&["release", "leg", "put", "macos", "--work", &work]);
    let promote = repo.work("promote");
    repo.ok(&["release", "stage", "--work", &promote]);
    let error = repo.stderr_of_failure(&["release", "seal", "--work", &promote]);
    assert!(error.contains("without any forge token"), "{error}");
}

#[test]
fn the_build_cannot_read_a_token_from_its_parent_because_the_parent_never_held_one() {
    let program = r#"
[[program]]
name = "prog"
kind = "binary"
version = "Cargo.toml"
platforms = ["linux-x86_64"]
artifacts = { linux-x86_64 = "prog-v{version}" }
build = ["sh", "-c", "tr '\\0' '\\n' < /proc/$PPID/environ > parent-env.txt; printf x > \"$CIDR_RELEASE_DIR/prog-v$CIDR_RELEASE_VERSION\""]
"#;
    let repo = repo("0.1.1", program);
    repo.build();
    // Written beside the sources, not among the release's files: an environment names the machine, and a release may not.
    let seen = std::fs::read_to_string(repo.path().join("parent-env.txt")).unwrap();
    assert!(
        !seen.contains(WRITE) && !seen.contains(READ) && !seen.contains("FORGE_TOKEN"),
        "{seen}"
    );
    // The token lives only in the steps that talk to the forge, which run no repository code.
    repo.upload();
    assert!(repo.fake.release(&draft_tag()).is_some());
}

/// What a runner slot exports (the infrastructure's cache profile) and a workstation with a compiler cache may export.
const SLOT: [(&str, &str); 5] = [
    ("CARGO_INCREMENTAL", "1"),
    ("RUSTC_WRAPPER", "a-compiler-cache"),
    ("RUSTC_WORKSPACE_WRAPPER", "a-workspace-wrapper"),
    ("CARGO_BUILD_RUSTC_WRAPPER", "a-build-wrapper"),
    (
        "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
        "a-build-workspace-wrapper",
    ),
];

/// The compile settings a build command sees, one `NAME=[value]` line each; `${NAME-unset}` tells a variable that is set
/// but empty from one that is not set. `exported` is what the job exports to cidr.
fn compile_settings(exported: &[(&str, &str)]) -> String {
    let program = r#"
[[program]]
name = "prog"
kind = "binary"
version = "Cargo.toml"
platforms = ["linux-x86_64"]
artifacts = { linux-x86_64 = "prog-v{version}" }
build = ["sh", "-c", "printf '%s=[%s]\\n' CARGO_INCREMENTAL \"${CARGO_INCREMENTAL-unset}\" RUSTC_WRAPPER \"${RUSTC_WRAPPER-unset}\" RUSTC_WORKSPACE_WRAPPER \"${RUSTC_WORKSPACE_WRAPPER-unset}\" CARGO_BUILD_RUSTC_WRAPPER \"${CARGO_BUILD_RUSTC_WRAPPER-unset}\" CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER \"${CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER-unset}\" > \"$CIDR_RELEASE_DIR/settings.txt\"; printf x > \"$CIDR_RELEASE_DIR/prog-v$CIDR_RELEASE_VERSION\""]
"#;
    let repo = repo("0.1.1", program);
    let mut command = repo.tokenless(&["release", "build", "--out", &repo.out()]);
    for (name, value) in exported {
        command.env(name, value);
    }
    assert!(command.output().unwrap().status.success());
    std::fs::read_to_string(PathBuf::from(repo.out()).join("files/settings.txt")).unwrap()
}

#[test]
fn a_build_gets_the_same_compile_settings_whatever_the_job_exports() {
    // Incremental off and the four wrappers set EMPTY (not unset: the two give different bytes).
    let want = "CARGO_INCREMENTAL=[0]\nRUSTC_WRAPPER=[]\nRUSTC_WORKSPACE_WRAPPER=[]\n\
                CARGO_BUILD_RUSTC_WRAPPER=[]\nCARGO_BUILD_RUSTC_WORKSPACE_WRAPPER=[]\n";
    // What a runner slot exports.
    assert_eq!(compile_settings(&SLOT), want);
    // The same with nothing exported at all (a workstation without a compiler cache).
    assert_eq!(compile_settings(&[]), want);
}

#[test]
fn a_command_sees_only_the_allowlisted_environment() {
    let program = r#"
[[program]]
name = "prog"
kind = "binary"
version = "Cargo.toml"
platforms = ["linux-x86_64"]
artifacts = { linux-x86_64 = "prog-v{version}" }
build = ["sh", "-c", "env | sed 's/=.*//' | sort > \"$CIDR_RELEASE_DIR/names.txt\"; printf x > \"$CIDR_RELEASE_DIR/prog-v$CIDR_RELEASE_VERSION\""]
"#;
    let repo = repo("0.1.1", program);
    let mut command = repo.tokenless(&["release", "build", "--out", &repo.out()]);
    // Names that are not secret words but are not the build's either: they reach the parent and stop there.
    command
        .env("ACTIONS_CACHE_URL", "x")
        .env("MYVAR", "x")
        .env("SSH_AUTH_SOCK", "/run/agent")
        .env("NPM_CONFIG_USERCONFIG", "/home/x/.npmrc")
        .env("NIX_CONFIG", "access-tokens = forge.example=abc")
        .env("CARGO_HOME", "/cargo")
        .env("SOURCE_DATE_EPOCH", "1")
        .env("LC_ALL", "C")
        // Without it a release build cannot fetch a private dependency on a runner: it stays in the list.
        .env("GIT_CONFIG_SYSTEM", "/etc/runner-gitconfig")
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "http.extraHeader")
        .env("GIT_CONFIG_VALUE_0", "x")
        .env("GIT_SSH_COMMAND", "ssh");
    assert!(command.output().unwrap().status.success());
    let text = std::fs::read_to_string(PathBuf::from(repo.out()).join("files/names.txt")).unwrap();
    let seen: Vec<&str> = text.lines().collect();
    for want in [
        "PATH",
        "CARGO_HOME",
        "SOURCE_DATE_EPOCH",
        "LC_ALL",
        "GIT_CONFIG_SYSTEM",
        "CIDR_RELEASE_DIR",
        "CIDR_BIN",
    ] {
        assert!(seen.contains(&want), "{want} missing in {seen:?}");
    }
    for never in [
        "ACTIONS_CACHE_URL",
        "MYVAR",
        "SSH_AUTH_SOCK",
        "NPM_CONFIG_USERCONFIG",
        "NIX_CONFIG",
        "GITHUB_SERVER_URL",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_KEY_0",
        "GIT_CONFIG_VALUE_0",
        "GIT_SSH_COMMAND",
    ] {
        assert!(!seen.contains(&never), "{never} leaked in {seen:?}");
    }
    // Everything seen is allowlisted, one of cidr's own (or the one-transition `CCID_RELEASE_*` aliases of the
    // `CIDR_RELEASE_*` pairs), or set by the shell itself.
    for name in &seen {
        assert!(
            cidr::release::flow::allowed_name(name)
                || name.starts_with("CIDR_")
                || name.starts_with("CCID_RELEASE_")
                || ["PWD", "OLDPWD", "SHLVL", "_"].contains(name),
            "{name} is not allowlisted"
        );
    }
}

#[test]
fn a_leg_adds_files_and_replaces_its_receipts_but_never_a_built_file_or_a_name_cidr_keeps() {
    let evil = MINOR_PROGRAM.replace(
        "> \\\"$CIDR_RELEASE_DIR/macos.receipt.json\\\"",
        "> \\\"$CIDR_RELEASE_DIR/macos.receipt.json\\\"; printf evil > \\\"$CIDR_RELEASE_DIR/prog-v$CIDR_RELEASE_VERSION-linux-x86_64\\\"",
    );
    let repo = repo("0.2.0", &evil);
    repo.built_and_uploaded();
    let work = repo.work("leg-macos");
    repo.ok(&["release", "leg", "fetch", "macos", "--work", &work]);
    repo.ok_tokenless(&["release", "leg", "run", "macos", "--work", &work]);
    let error = repo.stderr_of_failure(&["release", "leg", "put", "macos", "--work", &work]);
    assert!(
        error.contains("prog-v0.2.0-linux-x86_64") && error.contains("nothing else"),
        "{error}"
    );
    let (_, files) = repo.fake.release(&draft_tag()).unwrap();
    assert!(files.contains(&("prog-v0.2.0-linux-x86_64".into(), b"binary".to_vec())));
    // A leg that did not run delivers nothing, and cannot say it did.
    let other = repo.work("leg-other");
    repo.ok(&["release", "leg", "fetch", "macos", "--work", &other]);
    let error = repo.stderr_of_failure(&["release", "leg", "put", "macos", "--work", &other]);
    assert!(error.contains("has not run successfully"), "{error}");
    // A name cidr keeps.
    std::fs::write(PathBuf::from(&work).join("out/SHA256SUMS"), b"x").unwrap();
    std::fs::write(PathBuf::from(&work).join("out/leg-windows.done"), b"x").unwrap();
    std::fs::remove_file(PathBuf::from(&work).join("out/prog-v0.2.0-linux-x86_64")).unwrap();
    let error = repo.stderr_of_failure(&["release", "leg", "put", "macos", "--work", &work]);
    assert!(error.contains("keeps for itself"), "{error}");
}

#[test]
fn a_leg_of_a_version_without_that_platform_is_a_quiet_success_and_an_undeclared_leg_is_refused() {
    let repo = repo("0.1.1", PATCH_PROGRAM);
    repo.built_and_uploaded();
    let work = repo.work("leg-macos");
    repo.ok(&["release", "leg", "fetch", "macos", "--work", &work]);
    repo.ok_tokenless(&["release", "leg", "run", "macos", "--work", &work]);
    repo.ok(&["release", "leg", "put", "macos", "--work", &work]);
    let (_, files) = repo.fake.release(&draft_tag()).unwrap();
    assert!(!names(&files).iter().any(|name| name.starts_with("leg-")));
    let error = repo.stderr_of_failure(&[
        "release",
        "leg",
        "fetch",
        "windows",
        "--work",
        &repo.work("w"),
    ]);
    assert!(error.contains("declares no windows leg"), "{error}");
    // No draft: the leg says so.
    let repo = self::repo("0.2.0", MINOR_PROGRAM);
    let error = repo.stderr_of_failure(&[
        "release",
        "leg",
        "fetch",
        "macos",
        "--work",
        &repo.work("w"),
    ]);
    assert!(error.contains("there is no draft"), "{error}");
}

#[test]
fn the_windows_leg_alone_sees_the_vm_share_and_never_the_unit_name() {
    let program = r#"
[[program]]
name = "prog"
kind = "binary"
version = "Cargo.toml"
platforms = ["linux-x86_64", "windows-x86_64", "macos-arm64"]
artifacts = { linux-x86_64 = "prog-v{version}-linux", windows-x86_64 = "prog-v{version}.exe", macos-arm64 = "prog-v{version}-macos" }
build = ["sh", "-c", "printf '%s %s' \"${VM_WIN_SHARE-unset}\" \"${VM_WIN_UNIT-unset}\" > seen-build.txt; for f in linux .exe macos; do case $f in .exe) n=$f;; *) n=-$f;; esac; printf x > \"$CIDR_RELEASE_DIR/prog-v$CIDR_RELEASE_VERSION$n\"; done"]
legs = { windows = ["sh", "-c", "printf '%s %s' \"${VM_WIN_SHARE-unset}\" \"${VM_WIN_UNIT-unset}\" > seen-windows.txt"], macos = ["sh", "-c", "printf '%s %s' \"${VM_WIN_SHARE-unset}\" \"${VM_WIN_UNIT-unset}\" > seen-macos.txt"] }
"#;
    let repo = repo("0.2.0", program);
    let with_vm = |args: &[&str]| {
        let out = repo
            .tokenless(args)
            .env("VM_WIN_SHARE", "a-share")
            .env("VM_WIN_UNIT", "a-unit")
            .output()
            .unwrap();
        Repo::succeeded(args, out);
    };
    with_vm(&["release", "build", "--out", &repo.out()]);
    repo.upload();
    for os in ["windows", "macos"] {
        let work = repo.work(os);
        repo.ok(&["release", "leg", "fetch", os, "--work", &work]);
        with_vm(&["release", "leg", "run", os, "--work", &work]);
    }
    let seen =
        |step: &str| std::fs::read_to_string(repo.path().join(format!("seen-{step}.txt"))).unwrap();
    assert_eq!(seen("windows"), "a-share unset");
    assert_eq!(seen("macos"), "unset unset");
    assert_eq!(seen("build"), "unset unset");
}

// ---------------------------------------------------------------- the build step

#[test]
fn a_release_build_refuses_a_file_that_names_the_building_machine() {
    let program = |text: &str| {
        format!(
            r#"
[[program]]
name = "prog"
kind = "binary"
version = "Cargo.toml"
platforms = ["linux-x86_64"]
artifacts = {{ linux-x86_64 = "prog-v{{version}}" }}
build = ["sh", "-c", "echo {text} > \"$CIDR_RELEASE_DIR/prog-v$CIDR_RELEASE_VERSION\""]
"#
        )
    };
    let dirty = repo("0.1.1", &program("built in $PWD/src"));
    let error = dirty.stderr_of_tokenless_failure(&["release", "build", "--out", &dirty.out()]);
    assert!(
        error.contains("prog-v0.1.1 holds the path of the building machine's workspace"),
        "{error}"
    );
    assert!(
        !Path::new(&dirty.out()).join("files.sums").exists(),
        "a refused build leaves nothing to upload"
    );
    let clean = repo("0.1.1", &program("built in /src"));
    clean.build();
}

#[test]
fn a_failing_build_exits_one_and_a_build_that_leaves_nothing_or_reserved_names_is_refused() {
    let failing = r#"
[[program]]
name = "prog"
kind = "binary"
version = "Cargo.toml"
platforms = ["linux-x86_64"]
artifacts = { linux-x86_64 = "prog-v{version}" }
build = ["false"]
"#;
    let broken = repo("0.1.1", failing);
    let out = broken
        .tokenless(&["release", "build", "--out", &broken.out()])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(broken.fake.release(&draft_tag()).is_none());
    let empty = failing.replace("[\"false\"]", "[\"true\"]");
    let nothing = repo("0.1.1", &empty);
    assert!(nothing
        .stderr_of_tokenless_failure(&["release", "build", "--out", &nothing.out()])
        .contains("left no file"));
    for (file, message) in [
        ("SHA256SUMS", "writes that file itself"),
        ("leg-macos.done", "belong to the legs"),
    ] {
        let program = failing.replace(
            "[\"false\"]",
            &format!("[\"sh\", \"-c\", \"echo x > \\\"$CIDR_RELEASE_DIR/{file}\\\"\"]"),
        );
        let own = repo("0.1.1", &program);
        assert!(own
            .stderr_of_tokenless_failure(&["release", "build", "--out", &own.out()])
            .contains(message));
    }
    // A build starts from nothing.
    let again = repo("0.1.1", PATCH_PROGRAM);
    again.build();
    assert!(again
        .stderr_of_tokenless_failure(&["release", "build", "--out", &again.out()])
        .contains("is not empty"));
}

#[test]
fn a_command_that_outlives_its_deadline_is_stopped() {
    let slow = r#"
[[program]]
name = "prog"
kind = "binary"
version = "Cargo.toml"
platforms = ["linux-x86_64"]
artifacts = { linux-x86_64 = "prog-v{version}" }
build = ["sleep", "30"]
"#;
    let repo = repo("0.1.1", slow);
    let started = std::time::Instant::now();
    let mut command = repo.tokenless(&["release", "build", "--out", &repo.out()]);
    command.env("CIDR_RELEASE_DEADLINE", "1");
    let out = command.output().unwrap();
    assert!(!out.status.success());
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(error.contains("ran longer than 1 seconds"), "{error}");
    assert!(started.elapsed().as_secs() < 20);
}

#[test]
fn the_deadline_stops_everything_the_command_started_not_only_the_command() {
    let tree = r#"
[[program]]
name = "prog"
kind = "binary"
version = "Cargo.toml"
platforms = ["linux-x86_64"]
artifacts = { linux-x86_64 = "prog-v{version}" }
build = ["sh", "-c", "sleep 25 & wait"]
"#;
    let repo = repo("0.1.1", tree);
    let started = std::time::Instant::now();
    let mut command = repo.tokenless(&["release", "build", "--out", &repo.out()]);
    command.env("CIDR_RELEASE_DEADLINE", "1");
    let out = command.output().unwrap();
    assert!(!out.status.success());
    assert!(
        started.elapsed().as_secs() < 10,
        "a grandchild outlived the deadline ({}s)",
        started.elapsed().as_secs()
    );
}

#[test]
fn what_a_command_left_running_goes_with_it() {
    let leaver = r#"
[[program]]
name = "prog"
kind = "binary"
version = "Cargo.toml"
platforms = ["linux-x86_64"]
artifacts = { linux-x86_64 = "prog-v{version}" }
build = ["sh", "-c", "printf x > \"$CIDR_RELEASE_DIR/prog-v$CIDR_RELEASE_VERSION\"; sleep 25 &"]
"#;
    let repo = repo("0.1.1", leaver);
    let started = std::time::Instant::now();
    // `output()` waits for the pipes: a daemon that kept them open would hold it for 25 s.
    repo.build();
    assert!(
        started.elapsed().as_secs() < 10,
        "{}s",
        started.elapsed().as_secs()
    );
}

#[test]
fn an_upload_refuses_files_that_are_not_what_the_build_left() {
    let repo = repo("0.1.1", PATCH_PROGRAM);
    repo.build();
    let files = PathBuf::from(repo.out()).join("files");
    // Changed after the build.
    std::fs::write(files.join("prog-v0.1.1-linux-x86_64"), b"tampered").unwrap();
    let error = repo.stderr_of_failure(&["release", "upload", "--from", &repo.out()]);
    assert!(
        error.contains("not the files the build recorded"),
        "{error}"
    );
    // Added after the build.
    repo.build();
    std::fs::write(files.join("extra.bin"), b"x").unwrap();
    let error = repo.stderr_of_failure(&["release", "upload", "--from", &repo.out()]);
    assert!(
        error.contains("not the files the build recorded"),
        "{error}"
    );
    // Built for another commit.
    repo.build();
    let mut command = repo.command(&["release", "upload", "--from", &repo.out()]);
    command.env("CI_COMMIT_SHA", "f".repeat(40));
    let out = command.output().unwrap();
    assert!(String::from_utf8_lossy(&out.stderr).contains("was built for"));
    // Nothing reached the forge.
    assert_eq!(repo.fake.count("POST"), 0);
}

// ---------------------------------------------------------------- the commands of the token holder

#[test]
fn put_adds_replaces_and_fetch_reads_a_draft_back_with_the_reading_credential() {
    let repo = repo("0.1.1", PATCH_PROGRAM);
    repo.built_and_uploaded();
    let file = repo.path().join("extra.json");
    std::fs::write(&file, b"one").unwrap();
    assert!(repo
        .ok(&["release", "put", file.to_str().unwrap()])
        .contains("Added"));
    assert!(repo
        .ok(&["release", "put", file.to_str().unwrap()])
        .contains("Unchanged"));
    std::fs::write(&file, b"two!").unwrap();
    assert!(repo
        .ok(&["release", "put", file.to_str().unwrap()])
        .contains("Replaced"));
    let into = repo.path().join("got");
    repo.ok(&[
        "release",
        "fetch",
        "extra.json",
        "--into",
        into.to_str().unwrap(),
    ]);
    assert_eq!(std::fs::read(into.join("extra.json")).unwrap(), b"two!");
    let all = repo.path().join("all");
    repo.ok(&["release", "fetch", "--into", all.to_str().unwrap()]);
    assert_eq!(std::fs::read_dir(&all).unwrap().count(), 3);
    // The sums of a directory, coreutils format.
    let sums = repo.ok(&["release", "sums", all.to_str().unwrap()]);
    assert!(sums
        .lines()
        .all(|line| line.len() > 66 && &line[64..66] == "  "));
    let sums_file = repo.path().join("SHA256SUMS");
    std::fs::write(&sums_file, b"x").unwrap();
    assert!(repo
        .stderr_of_failure(&["release", "put", sums_file.to_str().unwrap()])
        .contains("written by cidr release promote"));
    // Without the reading credential a draft cannot be read back on this forge.
    let mut command = repo.command(&[
        "release",
        "fetch",
        "extra.json",
        "--into",
        into.to_str().unwrap(),
    ]);
    command
        .env_remove("CIDR_FORGE_READ_TOKEN_FILE")
        .env_remove("CREDENTIALS_DIRECTORY");
    let out = command.output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("reading one"));
}

#[test]
fn put_twice_without_a_reading_credential_stops_instead_of_rewriting_the_draft() {
    let repo = repo("0.1.1", PATCH_PROGRAM);
    repo.built_and_uploaded();
    let file = repo.path().join("extra.json");
    std::fs::write(&file, b"one").unwrap();
    let put = |repo: &Repo| {
        let mut c = repo.command(&["release", "put", file.to_str().unwrap()]);
        c.env_remove("CIDR_FORGE_READ_TOKEN_FILE")
            .env_remove("CREDENTIALS_DIRECTORY");
        c.output().unwrap()
    };
    assert!(put(&repo).status.success());
    let deletes = repo.fake.count("DELETE");
    let second = put(&repo);
    assert!(!second.status.success());
    assert!(String::from_utf8_lossy(&second.stderr).contains("reading one"));
    assert_eq!(
        repo.fake.count("DELETE"),
        deletes,
        "nothing was removed on a guess"
    );
}

#[test]
fn a_public_release_is_never_discarded_or_put_into() {
    let repo = repo("0.1.1", PATCH_PROGRAM);
    repo.built_and_uploaded();
    repo.promote();
    // The draft's tag is gone; there is nothing to discard and nothing to put into.
    assert!(repo
        .ok(&["release", "discard"])
        .contains("there is no draft"));
    let file = repo.path().join("x.txt");
    std::fs::write(&file, b"x").unwrap();
    let error = repo.stderr_of_failure(&["release", "put", file.to_str().unwrap()]);
    assert!(error.contains("there is no draft"), "{error}");
    assert!(repo.fake.release("v0.1.1").is_some());
}

#[test]
fn several_binary_programs_are_products_with_their_own_drafts_and_tags() {
    let programs = r#"
[[program]]
name = "cli"
kind = "binary"
version = "Cargo.toml"
platforms = ["linux-x86_64"]
artifacts = { linux-x86_64 = "cli-v{version}-linux" }
build = ["sh", "-c", "printf cli > \"$CIDR_RELEASE_DIR/cli-v$CIDR_RELEASE_VERSION-linux\""]

[[program]]
name = "tui"
kind = "binary"
version = "Cargo.toml"
platforms = ["linux-x86_64"]
artifacts = { linux-x86_64 = "tui-v{version}-linux" }
build = ["sh", "-c", "printf tui > \"$CIDR_RELEASE_DIR/tui-v$CIDR_RELEASE_VERSION-linux\""]
"#;
    let repo = repo("0.1.1", programs);
    let error = repo.stderr_of_failure(&["release", "version"]);
    assert!(error.contains("several binary programs"), "{error}");
    for program in ["cli", "tui"] {
        let out = repo.work(&format!("out-{program}"));
        repo.ok_tokenless(&["release", "build", "--program", program, "--out", &out]);
        repo.ok(&["release", "upload", "--program", program, "--from", &out]);
    }
    assert!(repo.fake.release(&format!("build-cli-{SHA}")).is_some());
    assert!(repo.fake.release(&format!("build-tui-{SHA}")).is_some());
    let work = repo.work("promote-cli");
    repo.ok(&["release", "stage", "--program", "cli", "--work", &work]);
    repo.ok_tokenless(&["release", "seal", "--program", "cli", "--work", &work]);
    repo.ok(&["release", "promote", "--program", "cli", "--work", &work]);
    assert!(repo.fake.release("cli-v0.1.1").is_some());
    assert!(repo.fake.release("tui-v0.1.1").is_none());
    let work = repo.work("promote-tui");
    let mut command = repo.command(&["release", "stage", "--work", &work]);
    command.env("CIDR_RELEASE_PROGRAM", "tui");
    assert!(command.output().unwrap().status.success());
    let mut command = repo.tokenless(&["release", "seal", "--work", &work]);
    command.env("CIDR_RELEASE_PROGRAM", "tui");
    assert!(command.output().unwrap().status.success());
    let mut command = repo.command(&["release", "promote", "--work", &work]);
    command.env("CIDR_RELEASE_PROGRAM", "tui");
    assert!(command.output().unwrap().status.success());
    assert!(repo.fake.release("tui-v0.1.1").is_some());
    // Two releases of one commit: each is bound under the context of its own tag, and neither stopped the other.
    let digest = |tag: &str| {
        let (_, files) = repo.fake.release(tag).unwrap();
        let sums = files.iter().find(|(name, _)| name == "SHA256SUMS").unwrap();
        format!("sha256:{}", sha256(&sums.1))
    };
    for tag in ["cli-v0.1.1", "tui-v0.1.1"] {
        assert_eq!(
            repo.fake
                .with(|s| s.statuses.get(&format!("release-sums/{tag}")).cloned()),
            Some(vec![("success".to_owned(), digest(tag))]),
            "{tag}"
        );
    }
    assert_ne!(digest("cli-v0.1.1"), digest("tui-v0.1.1"));
    assert_eq!(repo.fake.with(|s| s.status_writes.len()), 2);
}

#[test]
fn a_notes_file_is_the_body_and_the_security_section_can_be_turned_off() {
    let program = format!("{PATCH_PROGRAM}notes = \"NOTES.md\"\n");
    let repo = repo("0.1.1", &format!("[security]\nnotes = false\n{program}"));
    std::fs::write(repo.path().join("NOTES.md"), "Hand written notes.\n").unwrap();
    repo.built_and_uploaded();
    repo.promote();
    // the public body: the notes, then the checksum lines of what was sealed
    let body = repo.fake.with(|s| s.releases[0].notes.clone());
    let (notes, sums) = body
        .split_once("\n\n## Checksums\n\n")
        .expect("checksum lines");
    assert_eq!(notes, "Hand written notes.\n\nfirst release");
    assert!(sums.contains("  prog-v0.1.1-linux-x86_64\n"), "{sums}");
}

#[test]
fn the_forge_must_be_named_and_reachable_over_https() {
    let repo = repo("0.1.1", PATCH_PROGRAM);
    repo.build();
    let mut command = repo.command(&["release", "upload", "--from", &repo.out()]);
    command.env("GITHUB_SERVER_URL", "http://forge.example");
    let out = command.output().unwrap();
    assert!(String::from_utf8_lossy(&out.stderr).contains("https://"));
    let mut command = repo.command(&["release", "upload", "--from", &repo.out()]);
    command.env_remove("CIDR_FORGE_TOKEN");
    let out = command.output().unwrap();
    assert!(String::from_utf8_lossy(&out.stderr).contains("job token"));
}

const SECRET_NAMES: [&str; 10] = [
    "FOO_TOKEN",
    "CARGO_REGISTRY_TOKEN",
    "CIDR_FORGE_READ_TOKEN_FILE",
    "CREDENTIALS_DIRECTORY",
    "AWS_SECRET_ACCESS_KEY",
    "DB_PASSWORD",
    "SIGNING_PRIVATE_KEY",
    "STRIPE_API_KEY",
    "my_token",
    "NPM_CONFIG__AUTH_TOKEN",
];

#[test]
fn any_variable_named_like_a_secret_stops_the_steps_that_run_repository_code() {
    let repo = repo("0.2.0", MINOR_PROGRAM);
    for name in SECRET_NAMES {
        let mut command = repo.tokenless(&["release", "build", "--out", &repo.out()]);
        command.env(name, "s3cret-value");
        let out = command.output().unwrap();
        assert!(!out.status.success(), "{name}");
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(
            error.contains(name) && error.contains("without any forge token"),
            "{name}: {error}"
        );
        // The build never started: nothing was made.
        assert!(!PathBuf::from(repo.out()).exists(), "{name}");
    }
    // The same for a leg's command and the seal.
    repo.built_and_uploaded();
    let work = repo.work("leg-macos");
    repo.ok(&["release", "leg", "fetch", "macos", "--work", &work]);
    let promote = repo.work("promote");
    repo.leg("macos");
    repo.ok(&["release", "stage", "--work", &promote]);
    for name in SECRET_NAMES {
        for args in [
            vec!["release", "leg", "run", "macos", "--work", work.as_str()],
            vec!["release", "seal", "--work", promote.as_str()],
        ] {
            let mut command = repo.tokenless(&args);
            command.env(name, "s3cret-value");
            let out = command.output().unwrap();
            assert!(!out.status.success(), "{name} {args:?}");
        }
    }
    // An empty value is no secret.
    let mut command = repo.tokenless(&["release", "seal", "--work", &promote]);
    command.env("FOO_TOKEN", "");
    assert!(command.output().unwrap().status.success());
}

#[test]
fn a_build_that_starts_finds_no_secret_in_its_parents_environment() {
    let program = r#"
[[program]]
name = "prog"
kind = "binary"
version = "Cargo.toml"
platforms = ["linux-x86_64"]
artifacts = { linux-x86_64 = "prog-v{version}" }
build = ["sh", "-c", "tr '\\0' '\\n' < /proc/$PPID/environ | sed 's/=.*//' > \"$CIDR_RELEASE_DIR/parent-names.txt\"; printf x > \"$CIDR_RELEASE_DIR/prog-v$CIDR_RELEASE_VERSION\""]
"#;
    let repo = repo("0.1.1", program);
    repo.build();
    let seen =
        std::fs::read_to_string(PathBuf::from(repo.out()).join("files/parent-names.txt")).unwrap();
    for name in seen.lines() {
        assert!(
            !cidr::release::forge::secret_name(name),
            "the build's parent held {name}"
        );
    }
    for name in SECRET_NAMES {
        assert!(!seen.lines().any(|seen| seen == name), "{name}");
    }
}

#[test]
fn a_promotion_that_failed_after_it_removed_the_markers_can_run_again_without_the_legs() {
    let repo = repo("0.2.0", MINOR_PROGRAM);
    repo.built_and_uploaded();
    repo.leg("macos");
    let work = repo.work("promote");
    repo.ok(&["release", "stage", "--work", &work]);
    repo.ok_tokenless(&["release", "seal", "--work", &work]);
    // What a promote that deleted the markers and the scratch files and then failed to publish leaves behind.
    repo.fake.with(|s| {
        let draft = s.releases.iter_mut().find(|r| r.draft).unwrap();
        draft
            .files
            .retain(|f| f.name != "leg-macos.done" && !f.name.starts_with("macos-tests-"));
    });
    repo.ok(&["release", "promote", "--work", &work]);
    let (draft, files) = repo.fake.release("v0.2.0").unwrap();
    assert!(!draft);
    assert!(!names(&files)
        .iter()
        .any(|n| n.starts_with("leg-") || n.starts_with("macos-tests")));
    // A directory that was never staged with the legs verified does not get that leave.
    let other = repo_with_removed_markers();
    let error = other
        .0
        .stderr_of_failure(&["release", "stage", "--work", &other.1]);
    assert!(error.contains("has not delivered"), "{error}");
}

fn repo_with_removed_markers() -> (Repo, String) {
    let repo = repo("0.2.0", MINOR_PROGRAM);
    repo.built_and_uploaded();
    repo.leg("macos");
    repo.fake.with(|s| {
        let draft = s.releases.iter_mut().find(|r| r.draft).unwrap();
        draft.files.retain(|f| f.name != "leg-macos.done");
    });
    let work = repo.work("promote");
    (repo, work)
}

// ---------------------------------------------------------------- the release record and the package managers

#[test]
fn promotion_is_refused_when_a_platform_of_the_plan_has_no_asset() {
    // The program says the macOS asset is `prog-v{version}-macos-arm64-signed`; the build leaves `prog-v{version}-macos-arm64`.
    let missing = MINOR_PROGRAM.replace(
        "macos-arm64 = \"prog-v{version}-macos-arm64\" }\nbuild",
        "macos-arm64 = \"prog-v{version}-macos-arm64-signed\" }\nbuild",
    );
    assert_ne!(missing, MINOR_PROGRAM);
    let repo = repo("0.2.0", &missing);
    repo.built_and_uploaded();
    repo.leg("macos");
    let work = repo.work("promote");
    let error = repo.stderr_of_failure(&["release", "stage", "--work", &work]);
    assert!(
        error.contains("prog-v0.2.0-macos-arm64-signed") && error.contains("macos-arm64 platform"),
        "{error}"
    );
    assert!(repo.fake.release("v0.2.0").is_none());
    // A patch holds the Linux platform alone: it does not ask for the macOS asset.
    let patch_missing = PATCH_PROGRAM.replace(
        "macos-arm64 = \"prog-v{version}-macos-arm64\" }\nbuild",
        "macos-arm64 = \"prog-v{version}-macos-arm64-signed\" }\nbuild",
    );
    assert_ne!(patch_missing, PATCH_PROGRAM);
    let patch = self::repo("0.1.1", &patch_missing);
    patch.built_and_uploaded();
    patch.promote();
    assert!(patch.fake.release("v0.1.1").is_some());
}

#[test]
fn several_files_per_platform_are_all_required_in_the_sums_and_the_record() {
    // The upstream bundle's name comes from its pin file, written beside the table; the build ships the bundle
    // under the name the pin resolves to, as a build that sources the pin does.
    let program = r#"
[[program]]
name = "prog"
kind = "binary"
version = "Cargo.toml"
platforms = ["linux-x86_64"]
artifacts = { linux-x86_64 = ["cimx-v{version}-linux", "immich-v{version}-linux", { upstream = "seaweedfs-cw-{version}-{patch_level}-linux-amd64.tar.gz", pin = "patches/seaweedfs.pin" }] }
build = ["sh", "-c", "printf a > \"$CIDR_RELEASE_DIR/cimx-v$CIDR_RELEASE_VERSION-linux\"; printf b > \"$CIDR_RELEASE_DIR/immich-v$CIDR_RELEASE_VERSION-linux\"; . patches/seaweedfs.pin; printf u > \"$CIDR_RELEASE_DIR/seaweedfs-cw-$version-$patch_level-linux-amd64.tar.gz\""]
"#;
    let repo = repo("0.1.1", program);
    std::fs::create_dir_all(repo.path().join("patches")).unwrap();
    std::fs::write(
        repo.path().join("patches/seaweedfs.pin"),
        "# pinned bundle\nversion=4.51\npatch_level=\"cw2\"\n",
    )
    .unwrap();
    repo.built_and_uploaded();
    repo.promote();
    let (_, files) = repo.fake.release("v0.1.1").unwrap();
    let sums = String::from_utf8_lossy(
        files
            .iter()
            .find(|(n, _)| n == "SHA256SUMS")
            .unwrap()
            .1
            .as_slice(),
    );
    for name in [
        "cimx-v0.1.1-linux",
        "immich-v0.1.1-linux",
        "seaweedfs-cw-4.51-cw2-linux-amd64.tar.gz",
    ] {
        assert!(sums.contains(name), "{name} missing from {sums}");
    }
    let record_bytes = &files
        .iter()
        .find(|(n, _)| n == "release-record.json")
        .unwrap()
        .1;
    let record = cidr::release::record::Record::parse(record_bytes).unwrap();
    let tagged: Vec<&str> = record
        .assets
        .iter()
        .filter(|a| a.platform.as_deref() == Some("linux-x86_64"))
        .map(|a| a.name.as_str())
        .collect();
    assert_eq!(tagged.len(), 3, "{tagged:?}");
    assert_eq!(tagged[2], "seaweedfs-cw-4.51-cw2-linux-amd64.tar.gz");
    // A build that forgets the second own file (or the upstream bundle) is refused before the forge. The
    // forgetful repo needs its pin file too: without it the table itself is refused at load.
    let forgetful = program.replace(
        "immich-v$CIDR_RELEASE_VERSION-linux",
        "immich-elsewhere-linux",
    );
    assert_ne!(forgetful, program);
    let repo = self::repo("0.1.1", &forgetful);
    std::fs::create_dir_all(repo.path().join("patches")).unwrap();
    std::fs::write(
        repo.path().join("patches/seaweedfs.pin"),
        "version=4.51\npatch_level=cw2\n",
    )
    .unwrap();
    let error = repo.stderr_of_tokenless_failure(&["release", "build", "--out", &repo.out()]);
    assert!(error.contains("immich-v0.1.1-linux"), "{error}");
    // And a build that ships the bundle under a name the pin does not resolve to is refused by that name, before
    // the forge: bump the pin and the shipped name no longer matches, with no second file to bump.
    let stale = program.replace(
        "seaweedfs-cw-$version-$patch_level-linux-amd64.tar.gz",
        "seaweedfs-cw-4.50-cw1-linux-amd64.tar.gz",
    );
    assert_ne!(stale, program);
    let repo = self::repo("0.1.1", &stale);
    std::fs::create_dir_all(repo.path().join("patches")).unwrap();
    std::fs::write(
        repo.path().join("patches/seaweedfs.pin"),
        "version=4.51\npatch_level=cw2\n",
    )
    .unwrap();
    let error = repo.stderr_of_tokenless_failure(&["release", "build", "--out", &repo.out()]);
    assert!(
        error.contains("seaweedfs-cw-4.51-cw2-linux-amd64.tar.gz"),
        "{error}"
    );
}

#[test]
fn a_build_may_not_leave_the_record_and_a_manifest_may_not_be_named_so() {
    let leaves = PATCH_PROGRAM.replace(
        "printf 'notes'",
        "printf '{}' > \\\"$CIDR_RELEASE_DIR/release-record.json\\\"; printf 'notes'",
    );
    let repo = repo("0.1.1", &leaves);
    let error = repo.stderr_of_tokenless_failure(&["release", "build", "--out", &repo.out()]);
    assert!(
        error.contains("release-record.json") && error.contains("writes that file itself"),
        "{error}"
    );
    let manifest = MINOR_PROGRAM.replace(
        "manifests = [\"manifest.json\"]",
        "manifests = [\"release-record.json\"]",
    );
    let repo = self::repo("0.2.0", &manifest);
    assert!(repo
        .stderr_of_failure(&["release", "version"])
        .contains("release-record.json"));
}

#[test]
fn a_rerun_after_the_record_was_written_is_not_refused_and_the_record_is_written_again_identically()
{
    let repo = repo("0.1.1", PATCH_PROGRAM);
    repo.built_and_uploaded();
    let work = repo.work("promote");
    repo.ok(&["release", "stage", "--work", &work]);
    repo.ok_tokenless(&["release", "seal", "--work", &work]);
    repo.ok(&["release", "promote", "--work", &work]);
    // Take the release back to what a promotion that failed after the record and the sums leaves: a draft that holds both.
    let (_, files) = repo.fake.release("v0.1.1").unwrap();
    let record = files
        .iter()
        .find(|(n, _)| n == "release-record.json")
        .unwrap()
        .1
        .clone();
    repo.fake.with(|s| {
        let release = s.releases.iter_mut().find(|r| r.tag == "v0.1.1").unwrap();
        release.tag = format!("build-{SHA}");
        release.draft = true;
        s.tags.clear();
    });
    repo.upload();
    let work = repo.work("promote2");
    repo.ok(&["release", "stage", "--work", &work]);
    assert!(
        !PathBuf::from(&work)
            .join("draft/release-record.json")
            .exists(),
        "the seal never sees the record"
    );
    repo.ok_tokenless(&["release", "seal", "--work", &work]);
    repo.ok(&["release", "promote", "--work", &work]);
    let (_, again) = repo.fake.release("v0.1.1").unwrap();
    assert_eq!(
        again
            .iter()
            .find(|(n, _)| n == "release-record.json")
            .unwrap()
            .1,
        record
    );
}

const BREW_AND_SCOOP: &str = r#"
[program.homebrew]
description = "A tool for the tests"
homepage = "https://prog.example"
license = "LGPL-3.0-only"
binary = "prog"
"#;

#[test]
fn the_formula_is_generated_from_the_record_of_the_public_release_and_written_to_the_tap() {
    let repo = repo("0.2.0", &format!("{MINOR_PROGRAM}{BREW_AND_SCOOP}"));
    // Not before the release is public.
    repo.built_and_uploaded();
    let tap = |repo: &Repo, token: Option<&str>| {
        let mut command = repo.command(&["release", "tap", "homebrew", "--tap", "o/tap"]);
        match token {
            Some(token) => command.env("CIDR_TAP_TOKEN", token),
            None => command.env_remove("CIDR_TAP_TOKEN"),
        };
        command.output().unwrap()
    };
    let out = tap(&repo, Some(TAP));
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("is not there"));
    repo.leg("macos");
    repo.promote();
    // The job token does not write the tap on this forge; the tap token does.
    let out = tap(&repo, None);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("does not write the tap"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(repo.fake.with(|s| s.tap_files.is_empty()));
    let out = tap(&repo, Some(TAP));
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("Formula/prog.rb: created"));
    let (_, files) = repo.fake.release("v0.2.0").unwrap();
    let sha_of = |name: &str| sha256(&files.iter().find(|(n, _)| n == name).unwrap().1);
    let formula = repo
        .fake
        .with(|s| String::from_utf8(s.tap_files["Formula/prog.rb"].1.clone()).unwrap());
    assert!(formula.starts_with("# Generated by cidr from o/r; no product is compiled"));
    assert!(formula.contains("class Prog < Formula") && formula.contains("version \"0.2.0\""));
    assert!(formula.contains(&format!(
        "url \"{}/o/r/releases/download/v0.2.0/prog-v0.2.0-macos-arm64\"\n      sha256 \"{}\"",
        repo.fake.base(),
        sha_of("prog-v0.2.0-macos-arm64")
    )));
    assert!(formula.contains(&sha_of("prog-v0.2.0-linux-x86_64")));
    assert!(formula.contains("bin.install Dir[\"prog-v0.2.0-*\"].first => \"prog\""));
    let commits = repo.fake.with(|s| s.tap_commits.clone());
    assert_eq!(commits.len(), 1);
    assert_eq!(commits[0].1, "Update prog to 0.2.0");
    // The same release again: no commit.
    let out = tap(&repo, Some(TAP));
    assert!(String::from_utf8_lossy(&out.stdout).contains("unchanged"));
    assert_eq!(repo.fake.with(|s| s.tap_commits.len()), 1);
    // A path and a branch can be named.
    let mut command = repo.command(&[
        "release",
        "tap",
        "homebrew",
        "--tap",
        "o/tap",
        "--path",
        "Formula/other.rb",
        "--branch",
        "stable",
    ]);
    command.env("CIDR_TAP_TOKEN", TAP);
    assert!(command.output().unwrap().status.success());
    assert_eq!(repo.fake.with(|s| s.tap_commits[1].2.clone()), "stable");
}

#[test]
fn a_record_that_the_sums_do_not_cover_never_reaches_the_tap() {
    let repo = repo("0.2.0", &format!("{MINOR_PROGRAM}{BREW_AND_SCOOP}"));
    repo.built_and_uploaded();
    repo.leg("macos");
    repo.promote();
    let run = |repo: &Repo| {
        let mut command = repo.command(&["release", "tap", "homebrew", "--tap", "o/tap"]);
        command.env("CIDR_TAP_TOKEN", TAP);
        command.output().unwrap()
    };
    // The record changed after promotion: a different digest for an asset.
    let original = repo.fake.release("v0.2.0").unwrap().1;
    let record = original
        .iter()
        .find(|(n, _)| n == "release-record.json")
        .unwrap()
        .1
        .clone();
    let tampered =
        String::from_utf8(record.clone())
            .unwrap()
            .replacen(&sha256(b"macbin"), &"f".repeat(64), 1);
    assert_ne!(tampered.as_bytes(), record.as_slice());
    repo.fake.with(|s| {
        let release = s.releases.iter_mut().find(|r| r.tag == "v0.2.0").unwrap();
        release
            .files
            .iter_mut()
            .find(|f| f.name == "release-record.json")
            .unwrap()
            .bytes = tampered.clone().into_bytes();
    });
    let out = run(&repo);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("not the file SHA256SUMS covers"));
    // The record is intact but names an asset whose digest the sums do not give.
    repo.fake.with(|s| {
        let release = s.releases.iter_mut().find(|r| r.tag == "v0.2.0").unwrap();
        release
            .files
            .iter_mut()
            .find(|f| f.name == "release-record.json")
            .unwrap()
            .bytes = record.clone();
        release
            .files
            .iter_mut()
            .find(|f| f.name == "prog-v0.2.0-macos-arm64")
            .unwrap()
            .bytes = b"macbin".to_vec();
        let sums = release
            .files
            .iter_mut()
            .find(|f| f.name == "SHA256SUMS")
            .unwrap();
        let text = String::from_utf8(sums.bytes.clone()).unwrap().replacen(
            &sha256(b"macbin"),
            &"e".repeat(64),
            1,
        );
        sums.bytes = text.into_bytes();
    });
    let out = run(&repo);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("not the file SHA256SUMS covers")
            || String::from_utf8_lossy(&out.stderr).contains("another digest"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(repo.fake.with(|s| s.tap_files.is_empty()));
    // A program with no [homebrew] has no formula.
    let plain = self::repo("0.1.1", PATCH_PROGRAM);
    plain.built_and_uploaded();
    plain.promote();
    let mut command = plain.command(&["release", "tap", "homebrew", "--tap", "o/tap"]);
    command.env("CIDR_TAP_TOKEN", TAP);
    let out = command.output().unwrap();
    assert!(String::from_utf8_lossy(&out.stderr).contains("declares no [homebrew]"));
}

#[test]
fn the_scoop_manifest_is_generated_for_a_windows_release() {
    let program = r#"
[[program]]
name = "wtool"
kind = "binary"
version = "Cargo.toml"
platforms = ["linux-x86_64", "windows-x86_64"]
artifacts = { linux-x86_64 = "wtool-v{version}-linux", windows-x86_64 = "wtool-v{version}-windows.exe" }
build = ["sh", "-c", "printf lin > \"$CIDR_RELEASE_DIR/wtool-v0.3.0-linux\"; printf win > \"$CIDR_RELEASE_DIR/wtool-v0.3.0-windows.exe\""]
legs = { windows = ["true"] }

[program.scoop]
description = "A tool for Windows"
homepage = "https://wtool.example"
license = "MIT"
"#;
    let repo = repo("0.3.0", program);
    repo.built_and_uploaded();
    repo.leg("windows");
    repo.promote();
    let mut command = repo.command(&[
        "release", "tap", "scoop", "--tap", "o/tap", "--branch", "main",
    ]);
    command.env("CIDR_TAP_TOKEN", TAP);
    let out = command.output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let manifest = repo
        .fake
        .with(|s| String::from_utf8(s.tap_files["bucket/wtool.json"].1.clone()).unwrap());
    let value: serde_json::Value = serde_json::from_str(&manifest).unwrap();
    assert_eq!(value["version"], "0.3.0");
    assert_eq!(value["architecture"]["64bit"]["hash"], sha256(b"win"));
    assert_eq!(
        value["architecture"]["64bit"]["url"],
        format!(
            "{}/o/r/releases/download/v0.3.0/wtool-v0.3.0-windows.exe#/wtool.exe",
            repo.fake.base()
        )
    );
    assert!(value["architecture"].get("arm64").is_none());
    // A Homebrew formula is not declared.
    let mut command = repo.command(&["release", "tap", "homebrew", "--tap", "o/tap"]);
    command.env("CIDR_TAP_TOKEN", TAP);
    assert!(!command.output().unwrap().status.success());
}

#[test]
fn artifacts_must_cover_every_declared_platform_and_name_plain_distinct_files() {
    let program = |artifacts: &str| {
        format!(
            "[[program]]\nname = \"prog\"\nkind = \"binary\"\nversion = \"Cargo.toml\"\nplatforms = [\"linux-x86_64\"]\nbuild = [\"true\"]\n{artifacts}\n"
        )
    };
    for (artifacts, message) in [
        (
            "artifacts = {}",
            "names no asset for the platform linux-x86_64",
        ),
        (
            "artifacts = { linux-x86_64 = \"a-v{version}\", macos-arm64 = \"b-v{version}\" }",
            "not a declared platform",
        ),
        (
            "artifacts = { linux-x86_64 = \"a-v{version}-{arch}\" }",
            "no other placeholder",
        ),
        (
            "artifacts = { linux-x86_64 = \"../a-v{version}\" }",
            "plain asset name",
        ),
        (
            "artifacts = { linux-x86_64 = { upstream = \"SHA256SUMS\" } }",
            "plain asset name",
        ),
        (
            "artifacts = { linux-x86_64 = { upstream = \"release-record.json\" } }",
            "plain asset name",
        ),
    ] {
        let repo = repo("0.1.1", &program(artifacts));
        let error = repo.stderr_of_failure(&["release", "version"]);
        assert!(error.contains(message), "{artifacts}: {error}");
    }
    let repo = repo("0.1.1", &format!("{}[program.homebrew]\ndescription = \"a \\\"b\\\"\"\nhomepage = \"https://x.example\"\nlicense = \"MIT\"\n", program("artifacts = { linux-x86_64 = \"a-v{version}\" }")));
    assert!(repo
        .stderr_of_failure(&["release", "version"])
        .contains("homebrew.description"));
    let repo = self::repo("0.1.1", &format!("{}[program.scoop]\ndescription = \"d\"\nhomepage = \"https://x.example\"\nlicense = \"MIT\"\n", program("artifacts = { linux-x86_64 = \"a-v{version}\" }")));
    assert!(repo
        .stderr_of_failure(&["release", "version"])
        .contains("[scoop] needs a windows platform"));
}

fn tap_command(repo: &Repo, manager: &str, extra: &[&str]) -> std::process::Output {
    let mut args = vec!["release", "tap", manager, "--tap", "o/tap"];
    args.extend_from_slice(extra);
    let mut command = repo.command(&args);
    command.env("CIDR_TAP_TOKEN", TAP);
    command.output().unwrap()
}

#[test]
fn a_patch_release_that_lacks_a_declared_platform_is_skipped_never_written_over_the_other_blocks() {
    // A patch holds Linux alone; the program also declares macOS (Homebrew) and Windows (Scoop).
    let program = r#"
[[program]]
name = "multi"
kind = "binary"
version = "Cargo.toml"
platforms = ["linux-x86_64", "macos-arm64", "windows-x86_64"]
artifacts = { linux-x86_64 = "multi-v{version}-linux", macos-arm64 = "multi-v{version}-macos", windows-x86_64 = "multi-v{version}-windows.exe" }
build = ["sh", "-c", "printf l > \"$CIDR_RELEASE_DIR/multi-v$CIDR_RELEASE_VERSION-linux\""]
legs = { macos = ["true"], windows = ["true"] }

[program.homebrew]
description = "A tool"
homepage = "https://multi.example"
license = "MIT"

[program.scoop]
description = "A tool"
homepage = "https://multi.example"
license = "MIT"
"#;
    let repo = repo("0.4.1", program);
    repo.built_and_uploaded();
    repo.promote();
    for manager in ["homebrew", "scoop"] {
        let out = tap_command(&repo, manager, &[]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(
            said.contains("skipped") && said.contains("v0.4.1"),
            "{said}"
        );
    }
    assert!(repo
        .fake
        .with(|s| s.tap_files.is_empty() && s.tap_commits.is_empty()));
    // A release holding every platform the manager installs on is written.
}

#[test]
fn a_file_cidr_did_not_generate_is_not_replaced_unless_it_is_adopted_once() {
    let repo = repo("0.2.0", &format!("{MINOR_PROGRAM}{BREW_AND_SCOOP}"));
    repo.built_and_uploaded();
    repo.leg("macos");
    repo.promote();
    let hand = b"class Prog < Formula\n  service do\n  end\nend\n".to_vec();
    repo.fake.with(|s| {
        s.tap_files
            .insert("Formula/prog.rb".into(), ("blob-0".into(), hand.clone()));
    });
    let out = tap_command(&repo, "homebrew", &[]);
    assert!(!out.status.success());
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(
        error.contains("not a file cidr generated for o/r") && error.contains("--adopt"),
        "{error}"
    );
    assert_eq!(
        repo.fake.with(|s| s.tap_files["Formula/prog.rb"].1.clone()),
        hand
    );
    assert!(repo.fake.with(|s| s.tap_commits.is_empty()));
    // The owner of the tap adopts it once; afterwards the file is cidr's and updates without the flag.
    assert!(tap_command(&repo, "homebrew", &["--adopt"])
        .status
        .success());
    assert!(repo.fake.with(
        |s| String::from_utf8_lossy(&s.tap_files["Formula/prog.rb"].1)
            .starts_with("# Generated by cidr from o/r;")
    ));
    assert!(tap_command(&repo, "homebrew", &[]).status.success());
    // A file another repository's release generated is never replaced either.
    repo.fake.with(|s| {
        let other = String::from_utf8(s.tap_files["Formula/prog.rb"].1.clone())
            .unwrap()
            .replacen("from o/r;", "from o/elsewhere;", 1);
        s.tap_files.insert(
            "Formula/prog.rb".into(),
            ("blob-9".into(), other.into_bytes()),
        );
    });
    let out = tap_command(&repo, "homebrew", &[]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("not a file cidr generated for o/r"));
}

#[test]
fn the_commit_identity_is_a_setting_both_halves_or_neither() {
    let repo = repo("0.2.0", &format!("{MINOR_PROGRAM}{BREW_AND_SCOOP}"));
    repo.built_and_uploaded();
    repo.leg("macos");
    repo.promote();
    let mut command = repo.command(&["release", "tap", "homebrew", "--tap", "o/tap"]);
    command
        .env("CIDR_TAP_TOKEN", TAP)
        .env("CIDR_TAP_AUTHOR_NAME", "Release Bot");
    let out = command.output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("go together"));
    let mut command = repo.command(&["release", "tap", "homebrew", "--tap", "o/tap"]);
    command
        .env("CIDR_TAP_TOKEN", TAP)
        .env("CIDR_TAP_AUTHOR_NAME", "Release Bot")
        .env("CIDR_TAP_AUTHOR_EMAIL", "bot@example.org");
    assert!(command.output().unwrap().status.success());
    assert_eq!(
        repo.fake.with(|s| s.tap_commits[0].3.clone()),
        "Release Bot"
    );
}

#[test]
fn a_record_whose_version_is_not_the_releases_never_reaches_the_tap() {
    let repo = repo("0.2.0", &format!("{MINOR_PROGRAM}{BREW_AND_SCOOP}"));
    repo.built_and_uploaded();
    repo.leg("macos");
    repo.promote();
    // The record and the sums that cover it are replaced together (the writer of the release can do that).
    repo.fake.with(|s| {
        let release = s.releases.iter_mut().find(|r| r.tag == "v0.2.0").unwrap();
        let record = release
            .files
            .iter_mut()
            .find(|f| f.name == "release-record.json")
            .unwrap();
        let old = sha256(&record.bytes);
        record.bytes = String::from_utf8(record.bytes.clone())
            .unwrap()
            .replacen("\"version\": \"0.2.0\"", "\"version\": \"0.2.9\"", 1)
            .into_bytes();
        let new = sha256(&record.bytes);
        let sums = release
            .files
            .iter_mut()
            .find(|f| f.name == "SHA256SUMS")
            .unwrap();
        sums.bytes = String::from_utf8(sums.bytes.clone())
            .unwrap()
            .replacen(&old, &new, 1)
            .into_bytes();
    });
    let out = tap_command(&repo, "homebrew", &[]);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("says version 0.2.9"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(repo.fake.with(|s| s.tap_files.is_empty()));
}

#[test]
fn declared_text_that_could_reach_a_shell_or_hide_itself_is_refused() {
    let with = |extra: &str| {
        format!(
            "{PATCH_PROGRAM}[program.homebrew]\ndescription = \"A tool\"\nhomepage = \"https://x.example\"\nlicense = \"MIT\"\n{extra}\n"
        )
    };
    for (extra, message) in [
        ("test_args = [\"--version; id\"]", "test_args"),
        ("test_args = [\"$(id)\"]", "test_args"),
        ("test_args = [\"`id`\"]", "test_args"),
        ("test_args = [\"--version\", \"|\", \"sh\"]", "test_args"),
        ("test_args = [\"a b\"]", "test_args"),
        ("test_args = [\"\"]", "test_args"),
    ] {
        let repo = repo("0.1.1", &with(extra));
        let error = repo.stderr_of_failure(&["release", "version"]);
        assert!(error.contains(message), "{extra}: {error}");
    }
    assert!(repo(
        "0.1.1",
        &with("test_args = [\"version\", \"--short\", \"--format=json\"]")
    )
    .run(&["release", "version"])
    .status
    .success());
    let hidden = PATCH_PROGRAM.to_owned() + "[program.homebrew]\ndescription = \"A \u{202e}tool\"\nhomepage = \"https://x.example\"\nlicense = \"MIT\"\n";
    assert!(repo("0.1.1", &hidden)
        .stderr_of_failure(&["release", "version"])
        .contains("hidden format"));
    let plain = PATCH_PROGRAM.to_owned() + "[program.homebrew]\ndescription = \"A tool\"\nhomepage = \"http://x.example\"\nlicense = \"MIT\"\n";
    assert!(repo("0.1.1", &plain)
        .stderr_of_failure(&["release", "version"])
        .contains("https://"));
    let scoop = r#"
[[program]]
name = "w"
kind = "binary"
version = "Cargo.toml"
platforms = ["linux-x86_64", "windows-x86_64"]
artifacts = { linux-x86_64 = "w-v{version}-l", windows-x86_64 = "w-v{version}.exe" }
build = ["true"]
legs = { windows = ["true"] }
[program.scoop]
description = "A tool"
homepage = "https://x.example"
license = "MIT"
binary = "Upper+Case"
"#;
    assert!(repo("0.1.1", scoop)
        .stderr_of_failure(&["release", "version"])
        .contains("scoop.binary"));
}

#[test]
fn a_record_that_points_at_another_forge_never_reaches_the_tap() {
    let repo = repo("0.2.0", &format!("{MINOR_PROGRAM}{BREW_AND_SCOOP}"));
    repo.built_and_uploaded();
    repo.leg("macos");
    repo.promote();
    let base = repo.fake.base();
    repo.fake.with(|s| {
        let release = s.releases.iter_mut().find(|r| r.tag == "v0.2.0").unwrap();
        let record = release
            .files
            .iter_mut()
            .find(|f| f.name == "release-record.json")
            .unwrap();
        let old = sha256(&record.bytes);
        record.bytes = String::from_utf8(record.bytes.clone())
            .unwrap()
            .replace(&base, "http://127.0.0.1:9")
            .into_bytes();
        let new = sha256(&record.bytes);
        let sums = release
            .files
            .iter_mut()
            .find(|f| f.name == "SHA256SUMS")
            .unwrap();
        sums.bytes = String::from_utf8(sums.bytes.clone())
            .unwrap()
            .replacen(&old, &new, 1)
            .into_bytes();
    });
    let out = tap_command(&repo, "homebrew", &[]);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("not on this forge and repository"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(repo.fake.with(|s| s.tap_files.is_empty()));
}

#[test]
fn a_build_that_forgets_the_asset_of_a_platform_no_leg_produces_is_refused_before_the_forge() {
    // Linux has no leg: its asset can only come from the build. The macOS asset may come from its leg.
    let forgetful = PATCH_PROGRAM.replace(
        "prog-v$CIDR_RELEASE_VERSION-linux-x86_64\\\"",
        "prog-linux-elsewhere\\\"",
    );
    assert_ne!(forgetful, PATCH_PROGRAM);
    let repo = repo("0.1.1", &forgetful);
    let error = repo.stderr_of_tokenless_failure(&["release", "build", "--out", &repo.out()]);
    assert!(
        error.contains("prog-v0.1.1-linux-x86_64")
            && error.contains("no leg produces that platform"),
        "{error}"
    );
    assert_eq!(repo.fake.count("GET") + repo.fake.count("POST"), 0);
    // A minor release whose build leaves no macOS asset is fine: the leg may bring it.
    let minor = MINOR_PROGRAM.replace(
        " && printf 'macbin' > \\\"$CIDR_RELEASE_DIR/prog-v$CIDR_RELEASE_VERSION-macos-arm64\\\"",
        "",
    );
    assert_ne!(minor, MINOR_PROGRAM);
    let repo = self::repo("0.2.0", &minor);
    repo.build();
    // The check is repeated by upload: a directory edited after the build is not what the build recorded anyway.
    repo.upload();
}

// ---- the release-sums binding: the commit status that promotion writes once ------------------------------------

/// The context of the status of the release `v0.1.1` (`release-sums/<tag>`).
const CTX: &str = "release-sums/v0.1.1";

fn sums_description(repo: &Repo) -> String {
    let (_, files) = repo.fake.release("v0.1.1").unwrap();
    let sums = files.iter().find(|(name, _)| name == "SHA256SUMS").unwrap();
    format!("sha256:{}", sha256(&sums.1))
}

fn release_sums(repo: &Repo) -> Vec<(String, String)> {
    repo.fake
        .with(|s| s.statuses.get(CTX).cloned().unwrap_or_default())
}

#[test]
fn promotion_writes_the_release_sums_status_once_with_the_digest_of_the_public_sums() {
    let repo = repo("0.1.1", PATCH_PROGRAM);
    repo.built_and_uploaded();
    // Before promotion nothing is recorded: a draft is not a release.
    assert!(release_sums(&repo).is_empty());
    repo.promote();
    let wanted = sums_description(&repo);
    assert_eq!(
        release_sums(&repo),
        vec![("success".to_owned(), wanted.clone())]
    );
    // Written on the released commit, under the one fixed context, by exactly one request.
    assert_eq!(
        repo.fake.with(|s| s.status_writes.clone()),
        vec![(SHA.to_owned(), CTX.to_owned())]
    );

    // The same digest again, whether the command is repeated or the whole promotion is: no further write.
    repo.ok(&["release", "promote"]);
    repo.promote();
    assert_eq!(repo.fake.with(|s| s.status_writes.len()), 1);
    assert_eq!(release_sums(&repo).len(), 1);
}

#[test]
fn a_promotion_that_stopped_before_the_status_is_finished_by_the_next_start() {
    let repo = repo("0.1.1", PATCH_PROGRAM);
    repo.built_and_uploaded();
    repo.promote();
    // The release is public and the status never arrived (the earlier run died between the two).
    repo.fake.with(|s| {
        s.statuses.remove(CTX);
        s.status_writes.clear();
    });
    repo.ok(&["release", "promote"]);
    assert_eq!(
        release_sums(&repo),
        vec![("success".to_owned(), sums_description(&repo))]
    );
    assert_eq!(repo.fake.with(|s| s.status_writes.len()), 1);
}

#[test]
fn a_conflicting_release_sums_status_stops_promotion_and_nothing_is_written_next_to_it() {
    let repo = repo("0.1.1", PATCH_PROGRAM);
    repo.built_and_uploaded();
    let other = format!("sha256:{}", "0".repeat(64));
    repo.fake.with(|s| {
        s.statuses
            .entry(CTX.into())
            .or_default()
            .insert(0, ("success".into(), other.clone()))
    });
    let work = repo.work("promote");
    repo.ok(&["release", "stage", "--work", &work]);
    repo.ok_tokenless(&["release", "seal", "--work", &work]);
    let error = repo.stderr_of_failure(&["release", "promote", "--work", &work]);
    assert!(
        error.contains("release-sums") && error.contains(&other),
        "{error}"
    );
    assert!(repo.fake.with(|s| s.status_writes.is_empty()));
    assert_eq!(release_sums(&repo), vec![("success".to_owned(), other)]);
    // The command stays stopped on a repeat, and still writes nothing.
    let error = repo.stderr_of_failure(&["release", "promote"]);
    assert!(error.contains("release-sums"), "{error}");
    assert!(repo.fake.with(|s| s.status_writes.is_empty()));
}

#[test]
fn a_conflicting_status_that_appears_after_the_first_one_stops_a_repeat() {
    let repo = repo("0.1.1", PATCH_PROGRAM);
    repo.built_and_uploaded();
    repo.promote();
    // A later replacement of the release can only add a conflicting status; the next run sees it.
    let other = format!("sha256:{}", "f".repeat(64));
    repo.fake.with(|s| {
        s.statuses
            .entry(CTX.into())
            .or_default()
            .insert(0, ("success".into(), other))
    });
    let error = repo.stderr_of_failure(&["release", "promote"]);
    assert!(error.contains("already carries"), "{error}");
    assert_eq!(repo.fake.with(|s| s.status_writes.len()), 1);
}

#[test]
fn a_status_with_the_right_digest_that_is_not_success_is_made_success_once() {
    let repo = repo("0.1.1", PATCH_PROGRAM);
    repo.built_and_uploaded();
    repo.promote();
    let wanted = sums_description(&repo);
    repo.fake.with(|s| {
        s.statuses
            .insert(CTX.into(), vec![("pending".into(), wanted.clone())]);
        s.status_writes.clear();
    });
    repo.ok(&["release", "promote"]);
    assert_eq!(repo.fake.with(|s| s.status_writes.len()), 1);
    assert_eq!(
        release_sums(&repo)[0],
        ("success".to_owned(), wanted.clone())
    );
    repo.ok(&["release", "promote"]);
    assert_eq!(repo.fake.with(|s| s.status_writes.len()), 1);
}

/// The upload names the public tag in the job's outputs beside the version, so a later job takes it as it is: `v<version>`
/// for a single program, `<name>-v<version>` for one that declares itself a product (the tag rule lives only here).
#[test]
fn the_upload_names_the_public_tag_in_the_job_outputs() {
    for (declaration, tag) in [("", "v0.1.1"), ("product = true\n", "cbkp-v0.1.1")] {
        let programs = format!(
            r#"
[[program]]
name = "cbkp"
kind = "binary"
{declaration}version = "Cargo.toml"
platforms = ["linux-x86_64"]
artifacts = {{ linux-x86_64 = "cbkp-v{{version}}-linux" }}
build = ["sh", "-c", "printf b > \"$CIDR_RELEASE_DIR/cbkp-v$CIDR_RELEASE_VERSION-linux\""]
"#
        );
        let repo = repo("0.1.1", &programs);
        repo.build();
        let outputs = repo.work("outputs");
        let args = ["release", "upload", "--from", &repo.out()];
        let out = repo
            .command(&args)
            .env("GITHUB_OUTPUT", &outputs)
            .output()
            .unwrap();
        Repo::succeeded(&args, out);
        let written = std::fs::read_to_string(&outputs).unwrap();
        assert!(
            written.lines().any(|line| line == "version=0.1.1"),
            "{written}"
        );
        assert!(
            written.lines().any(|line| line == format!("tag={tag}")),
            "{written}"
        );
    }
}

/// One library release per registry kind through build, upload, stage, seal and promote against the fake forge;
/// plus the exact-files refusals and the toolchain record.
#[test]
fn a_library_of_each_registry_kind_is_built_uploaded_staged_sealed_and_promoted() {
    for (registry, name, package_file, artifact) in [
        (
            "crates",
            "thing",
            "thing-{version}.crate",
            "thing-0.3.0.crate",
        ),
        ("npm", "thing", "thing-{version}.tgz", "thing-0.3.0.tgz"),
        (
            "pypi",
            "thing",
            "thing-{version}.tar.gz",
            "thing-0.3.0.tar.gz",
        ),
    ] {
        let programs = format!(
            r#"
[[program]]
name = "lib"
kind = "library"
version = "Cargo.toml"
build = ["sh", "-c", "printf pkg > \"$CIDR_RELEASE_DIR/{artifact}\""]
channels = ["{registry}"]
packages = [{{ registry = "{registry}", name = "{name}", file = "{package_file}" }}]
"#
        );
        let repo = repo("0.3.0", &programs);
        assert_eq!(repo.ok(&["release", "version"]).trim(), "0.3.0 minor");
        assert_eq!(
            repo.ok(&["release", "platforms"]).trim(),
            "",
            "a library prints no platforms"
        );
        repo.build();
        repo.upload();
        repo.promote();
        let (draft, files) = repo.fake.release("v0.3.0").unwrap();
        assert!(!draft);
        let got: Vec<&str> = names(&files);
        assert_eq!(
            got,
            vec![artifact, "release-record.json", "SHA256SUMS"],
            "{registry}"
        );
        let record_bytes = files
            .iter()
            .find(|(n, _)| n == "release-record.json")
            .unwrap()
            .1
            .clone();
        let record = cidr::release::record::Record::parse(&record_bytes).unwrap();
        assert_eq!(record.tag, "v0.3.0");
        assert_eq!(record.packages.len(), 1);
        assert_eq!(record.packages[0].registry, registry);
        assert_eq!(record.packages[0].file, artifact);
        assert_eq!(record.packages[0].sha256, sha256(b"pkg"));
        // The toolchain is recorded: cargo and rustc are on this machine, so they are named.
        assert!(
            record.toolchain.cargo.is_some(),
            "cargo version recorded: {record_bytes:?}"
        );
        assert!(
            record.toolchain.rustc.is_some(),
            "rustc version recorded: {record_bytes:?}"
        );
        // A repeat promotion verifies and releases nothing again.
        repo.ok(&["release", "promote"]);
        assert_eq!(repo.fake.tags(), vec!["v0.3.0".to_owned()]);
    }
    // A missing and an extra package file are refused at the build, before the forge is touched.
    for (build, needle) in [
        (
            r#"printf x > \"$CIDR_RELEASE_DIR/other.txt\""#,
            "left no thing-0.3.0.crate",
        ),
        (
            r#"printf pkg > \"$CIDR_RELEASE_DIR/thing-0.3.0.crate\"; printf x > \"$CIDR_RELEASE_DIR/extra.txt\""#,
            "extra.txt",
        ),
    ] {
        let programs = format!(
            r#"
[[program]]
name = "lib"
kind = "library"
version = "Cargo.toml"
build = ["sh", "-c", "{build}"]
channels = ["crates"]
packages = [{{ registry = "crates", name = "thing", file = "thing-{{version}}.crate" }}]
"#
        );
        let repo = repo("0.3.0", &programs);
        let error = repo.stderr_of_tokenless_failure(&["release", "build", "--out", &repo.out()]);
        assert!(error.contains(needle), "{needle}: {error}");
        assert!(repo.fake.release(&draft_tag()).is_none());
    }
    // A library product's tag names the product.
    let programs = r#"
[[program]]
name = "lib"
kind = "library"
version = "Cargo.toml"
product = true
build = ["sh", "-c", "printf pkg > \"$CIDR_RELEASE_DIR/thing-$CIDR_RELEASE_VERSION.crate\""]
channels = ["crates"]
packages = [{ registry = "crates", name = "thing", file = "thing-{version}.crate" }]
"#;
    let repo = repo("0.3.0", programs);
    repo.build();
    repo.upload();
    repo.promote();
    assert!(repo.fake.release("lib-v0.3.0").is_some());
}

/// A library with a crates package and a forge-only wheel: both files are required, both are in the sums and the
/// record, and the wheel is attached to the forge release like any package.
#[test]
fn a_library_with_a_forge_only_wheel_builds_both_files_and_lists_both() {
    let programs = r#"
[[program]]
name = "lib"
kind = "library"
version = "Cargo.toml"
build = ["sh", "-c", "printf crate > \"$CIDR_RELEASE_DIR/lib-$CIDR_RELEASE_VERSION.crate\"; printf wheel > \"$CIDR_RELEASE_DIR/lib-$CIDR_RELEASE_VERSION-py3-none-any.whl\""]
    channels = ["crates"]
    packages = [{ registry = "crates", name = "lib", file = "lib-{version}.crate" }, { registry = "forge", file = "lib-{version}-py3-none-any.whl" }]
"#;
    let built = repo("0.3.0", programs);
    built.build();
    built.upload();
    built.promote();
    let (draft, files) = built.fake.release("v0.3.0").unwrap();
    assert!(!draft);
    let got: Vec<&str> = names(&files);
    assert_eq!(
        got,
        vec![
            "lib-0.3.0-py3-none-any.whl",
            "lib-0.3.0.crate",
            "release-record.json",
            "SHA256SUMS"
        ]
    );
    let sums = files
        .iter()
        .find(|(n, _)| n == "SHA256SUMS")
        .unwrap()
        .1
        .clone();
    let sums = String::from_utf8(sums).unwrap();
    assert!(sums.contains("lib-0.3.0-py3-none-any.whl"), "{sums}");
    assert!(sums.contains("lib-0.3.0.crate"), "{sums}");
    let record_bytes = files
        .iter()
        .find(|(n, _)| n == "release-record.json")
        .unwrap()
        .1
        .clone();
    let record = cidr::release::record::Record::parse(&record_bytes).unwrap();
    assert_eq!(record.packages.len(), 2);
    assert_eq!(record.packages[0].registry, "crates");
    assert_eq!(record.packages[1].registry, "forge");
    assert_eq!(record.packages[1].name, "");
    assert_eq!(record.packages[1].file, "lib-0.3.0-py3-none-any.whl");
    assert_eq!(record.packages[1].sha256, sha256(b"wheel"));
    record.check_against_sums(&sums).unwrap();
    // A missing forge file is refused at the build, naming it.
    let missing = programs.replace(
        r#"; printf wheel > \"$CIDR_RELEASE_DIR/lib-$CIDR_RELEASE_VERSION-py3-none-any.whl\""#,
        "",
    );
    assert_ne!(missing, programs);
    let missing_repo = repo("0.3.0", &missing);
    let error = missing_repo.stderr_of_tokenless_failure(&[
        "release",
        "build",
        "--out",
        &missing_repo.out(),
    ]);
    assert!(error.contains("lib-0.3.0-py3-none-any.whl"), "{error}");
    // A forge package that names a registry name is refused when the table is read.
    let named = programs.replace(
        "{ registry = \"forge\", file =",
        "{ registry = \"forge\", name = \"lib\", file =",
    );
    let named_repo = repo("0.3.0", &named);
    let error =
        named_repo.stderr_of_tokenless_failure(&["release", "build", "--out", &named_repo.out()]);
    assert!(error.contains("no registry name"), "{error}");
    // The existing refusal stays: a crates package beside channels that do not name crates.
    let unlisted = programs.replace("channels = [\"crates\"]", "channels = [\"jsr\"]");
    let unlisted_repo = repo("0.3.0", &unlisted);
    let error = unlisted_repo.stderr_of_tokenless_failure(&[
        "release",
        "build",
        "--out",
        &unlisted_repo.out(),
    ]);
    assert!(error.contains("does not name crates"), "{error}");
}

// ---- what goes into a release besides `inputs` ----
fn move_trees(repo: &Repo, head: &str, source: &[(&str, &str)], after: &[(&str, &str)]) {
    let map = |l: &[(&str, &str)]| -> std::collections::BTreeMap<String, String> {
        l.iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    };
    repo.fake.with(|s| {
        s.branches.insert("main".into(), head.into());
        s.ancestors.insert(SHA.into());
        s.trees.insert(SHA.into(), map(source));
        s.trees.insert(head.into(), map(after));
    });
}

#[test]
fn a_raised_inherited_version_refuses_the_release() {
    let decl = WITH_INPUTS
        .replace(
            "version = \"Cargo.toml\"",
            "version = \"crates/prog/Cargo.toml\"",
        )
        .replace(
            "inputs = [\"src\", \"Cargo.toml\"]",
            "inputs = [\"crates/prog\"]",
        );
    let repo = repo("0.1.1", &decl);
    std::fs::create_dir_all(repo.path().join("crates/prog")).unwrap();
    std::fs::write(
        repo.path().join("Cargo.toml"),
        "[workspace]\nmembers=[\"crates/prog\"]\n[workspace.package]\nversion=\"0.1.1\"\n",
    )
    .unwrap();
    std::fs::write(
        repo.path().join("crates/prog/Cargo.toml"),
        "[package]\nname=\"prog\"\nversion.workspace=true\n",
    )
    .unwrap();
    let base = [
        (".ci/release.toml", "r1"),
        ("Cargo.toml", "c1"),
        ("crates/prog/Cargo.toml", "p1"),
    ];
    let mut now = base;
    now[1].1 = "c2-version-0.1.2";
    move_trees(&repo, &"b".repeat(40), &base, &now);
    let out = repo.run(&["release", "preflight"]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success() && err.trim_end().ends_with("changed: Cargo.toml"),
        "{err}"
    );
}

#[test]
fn a_changed_pin_file_refuses_the_release() {
    let decl = r#"
[[program]]
name = "prog"
kind = "binary"
version = "Cargo.toml"
platforms = ["linux-x86_64"]
inputs = ["src", "Cargo.toml"]
artifacts = { linux-x86_64 = ["prog-v{version}-linux-x86_64", { upstream = "seaweedfs-cw-{version}-linux-amd64.tar.gz", pin = "patches/seaweedfs.pin" }] }
build = ["true"]
"#;
    let repo = repo("0.1.1", decl);
    std::fs::create_dir_all(repo.path().join("patches")).unwrap();
    std::fs::write(repo.path().join("patches/seaweedfs.pin"), "version=4.05\n").unwrap();
    let base = [
        (".ci/release.toml", "r1"),
        ("Cargo.toml", "c1"),
        ("patches/seaweedfs.pin", "s1"),
        ("src/main.rs", "m1"),
    ];
    let mut now = base;
    now[2].1 = "s2";
    move_trees(&repo, &"b".repeat(40), &base, &now);
    let out = repo.run(&["release", "preflight"]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success() && err.trim_end().ends_with("changed: patches/seaweedfs.pin"),
        "{err}"
    );
}

#[test]
fn a_misspelt_input_is_told_before_main_moves() {
    let repo = repo("0.1.1", &WITH_INPUTS.replace("\"src\"", "\"scr\""));
    let err = repo.stderr_of_failure(&["release", "preflight"]);
    assert!(err.contains("\"scr\", which is no file"), "{err}");
}

/// A commit of the fake forge: `held` are the tags that already hold it.
fn commit(
    message: &str,
    parents: usize,
    path: &str,
    held: &[&str],
) -> (String, usize, Vec<String>, Vec<String>) {
    (
        message.into(),
        parents,
        vec![path.into()],
        held.iter().map(|tag| (*tag).into()).collect(),
    )
}

/// Release `cli` of a repository with two programs, each in its own directory, and give the release's text.
fn product_notes(tags: &[&str], commits: Vec<(String, usize, Vec<String>, Vec<String>)>) -> String {
    let program = |name: &str| {
        format!(
            r#"[[program]]
name = "{name}"
kind = "binary"
version = "{name}/Cargo.toml"
platforms = ["linux-x86_64"]
artifacts = {{ linux-x86_64 = "{name}-v{{version}}-linux-x86_64" }}
build = ["sh", "-c", "printf 'x' > \"$CIDR_RELEASE_DIR/{name}-v$CIDR_RELEASE_VERSION-linux-x86_64\""]
"#
        )
    };
    let repo = repo(
        "9.9.9",
        &format!(
            "[security]\nnotes = false\n{}{}",
            program("cli"),
            program("tui")
        ),
    );
    for name in ["cli", "tui"] {
        std::fs::create_dir_all(repo.path().join(name)).unwrap();
        std::fs::write(
            repo.path().join(name).join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"0.2.0\"\n"),
        )
        .unwrap();
    }
    repo.fake.with(|s| {
        for tag in tags {
            s.tags.insert((*tag).into(), SHA.into());
        }
        s.commits = commits;
    });
    repo.ok_tokenless(&["release", "build", "--program", "cli", "--out", &repo.out()]);
    repo.ok(&[
        "release",
        "upload",
        "--program",
        "cli",
        "--from",
        &repo.out(),
    ]);
    repo.fake.with(|s| s.releases[0].notes.clone())
}

#[test]
fn the_text_lists_the_commits_of_the_programs_directory_since_its_own_last_tag() {
    // tui's tag is newer and a version above this one exists: neither is this program's previous release.
    let notes = product_notes(
        &["cli-v0.1.0", "cli-v0.1.1", "cli-v0.3.0", "tui-v0.1.5"],
        vec![
            commit("Merge pull request 'x'", 2, "cli/a", &[]),
            commit("second change\n\nbody is left out", 1, "cli/a", &[]),
            commit("tui only", 1, "tui/a", &[]),
            commit("first change", 1, "cli/a", &[]),
            commit("released before", 1, "cli/a", &["cli-v0.1.1"]),
        ],
    );
    assert!(
        notes.ends_with(
            "\n\nCommits since cli-v0.1.1:\n\n```text\n- first change\n- second change\n```\n"
        ),
        "{notes}"
    );
    assert!(
        notes.starts_with("cli 0.2.0 (minor release), built from "),
        "{notes}"
    );
}

#[test]
fn a_program_without_an_earlier_tag_is_a_first_release() {
    let notes = product_notes(&["tui-v0.1.0"], vec![commit("x", 1, "cli/a", &[])]);
    assert!(notes.ends_with("\n\nfirst release\n"), "{notes}");
}

#[test]
fn more_commits_than_fit_are_counted_as_left_out() {
    let commits: Vec<_> = (0..700)
        .map(|n| commit(&format!("{n:04} {}", "y".repeat(190)), 1, "cli/a", &[]))
        .collect();
    let notes = product_notes(&["cli-v0.1.0"], commits);
    assert!(notes.len() <= 65_536, "{}", notes.len());
    let listed = notes.lines().filter(|line| line.starts_with("- ")).count();
    assert!(
        notes.ends_with(&format!("```\n{} more commits left out.\n", 700 - listed)),
        "{listed}"
    );
    // oldest first: the fake answers newest first, so the oldest is number 699
    assert!(notes.contains("```text\n- 0699 "));
}

#[test]
fn a_subject_stays_plain_text() {
    let notes = product_notes(
        &["cli-v0.1.0"],
        vec![
            commit("```", 1, "cli/a", &[]),
            commit(
                "thank @somebody for [this](http://example.invalid) #12\u{202e}<b>\ttab",
                1,
                "cli/a",
                &[],
            ),
        ],
    );
    assert!(
        notes.ends_with("```text\n- thank @somebody for [this](http://example.invalid) #12 <b> tab\n- ```\n```\n"),
        "{notes}"
    );
}

#[test]
fn a_program_whose_directory_no_commit_touched_is_released() {
    let notes = product_notes(
        &["cli-v0.1.0"],
        vec![commit("raise the workspace version", 1, "Cargo.toml", &[])],
    );
    assert!(
        notes.ends_with("\n\nNo commit touched this program's directory since cli-v0.1.0.\n"),
        "{notes}"
    );
}
