//! The release flow end to end: the real `cidr` binary against a forge in memory (tests/support).
mod support;

use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use support::{Fake, READ, SHA, WRITE};

struct Repo {
    dir: tempfile::TempDir,
    fake: Fake,
    token_file: PathBuf,
    _secrets: tempfile::TempDir,
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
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
    // The token file stays out of the release's checkout.
    let secrets = tempfile::tempdir().unwrap();
    let token_file = secrets.path().join("read-token");
    std::fs::write(&token_file, READ).unwrap();
    Repo {
        dir,
        fake: Fake::start(),
        token_file,
        _secrets: secrets,
    }
}

impl Repo {
    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cidr"));
        command
            .args(args)
            .current_dir(self.path())
            .env("GITHUB_SERVER_URL", self.fake.base())
            .env("GITHUB_REPOSITORY", "o/r")
            .env("CIDR_FORGE_TOKEN", WRITE)
            .env("CIDR_FORGE_READ_TOKEN_FILE", &self.token_file)
            .env("CIDR_RELEASE_RETRY_DELAY", "0")
            .env("CI_COMMIT_SHA", SHA)
            .env_remove("CIDR_RELEASE_PROGRAM")
            .env_remove("CCID_FORGE_TOKEN")
            .env_remove("FORGEJO_TOKEN")
            .env_remove("GITHUB_TOKEN")
            .env_remove("GITHUB_OUTPUT")
            .env("HOME", self.path());
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "cidr {args:?} failed: {}\n{}",
            String::from_utf8_lossy(&out.stderr),
            String::from_utf8_lossy(&out.stdout)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn stderr_of_failure(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(!out.status.success(), "cidr {args:?} should fail");
        String::from_utf8_lossy(&out.stderr).into_owned()
    }
}

const PATCH_PROGRAM: &str = r#"
[[program]]
name = "prog"
kind = "binary"
version = "Cargo.toml"
platforms = ["linux-x86_64", "macos-arm64"]
build = ["sh", "-c", "printf 'binary-bytes' > \"$CIDR_RELEASE_DIR/prog-linux-x86_64\" && printf 'notes' > \"$CIDR_RELEASE_DIR/README.txt\""]
legs = { macos = ["true"] }
"#;

fn draft_tag() -> String {
    format!("build-{SHA}")
}

#[test]
fn a_patch_is_built_into_a_draft_promoted_and_repeated_without_effect() {
    let repo = repo("0.1.1", PATCH_PROGRAM);
    assert_eq!(repo.ok(&["release", "version"]).trim(), "0.1.1 patch");
    assert_eq!(repo.ok(&["release", "platforms"]).trim(), "linux-x86_64");
    repo.ok(&["release", "build"]);
    let (draft, files) = repo.fake.release(&draft_tag()).unwrap();
    assert!(draft);
    let names: Vec<&str> = files.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, vec!["README.txt", "prog-linux-x86_64"]);
    // No tag exists before promotion.
    assert!(repo.fake.tags().is_empty());

    repo.ok(&["release", "promote"]);
    let (draft, files) = repo.fake.release("v0.1.1").unwrap();
    assert!(!draft);
    assert!(repo.fake.release(&draft_tag()).is_none());
    let sums = files.iter().find(|(name, _)| name == "SHA256SUMS").unwrap();
    assert_eq!(
        String::from_utf8_lossy(&sums.1),
        format!(
            "{}  README.txt\n{}  prog-linux-x86_64\n",
            sha256(b"notes"),
            sha256(b"binary-bytes")
        )
    );
    assert_eq!(repo.fake.tags(), vec!["v0.1.1".to_owned()]);
    let notes = repo.fake.with(|s| s.releases[0].notes.clone());
    assert!(notes.starts_with(&format!("prog 0.1.1 (patch release), built from {SHA}.")));
    assert!(notes.contains("## Security and dependencies"));

    // A repeat promotion verifies and releases nothing again.
    repo.ok(&["release", "promote"]);
    assert_eq!(repo.fake.count("PATCH"), 1);
    // A version is released once.
    let error = repo.stderr_of_failure(&["release", "build"]);
    assert!(error.contains("a version is released once"), "{error}");
}

#[test]
fn a_minor_release_runs_its_leg_and_the_seal_derives_a_manifest_and_scratch_never_ships() {
    let program = r#"
[[program]]
name = "prog"
kind = "binary"
version = "Cargo.toml"
platforms = ["linux-x86_64", "macos-arm64"]
build = ["sh", "-c", "printf 'binary' > \"$CIDR_RELEASE_DIR/prog-linux-x86_64\" && printf 'macbin' > \"$CIDR_RELEASE_DIR/prog-macos-arm64\" && printf 'tests' > \"$CIDR_RELEASE_DIR/macos-tests-arm64.tar\""]
legs = { macos = ["sh", "-c", "set -e; \"$CIDR_BIN\" release fetch prog-macos-arm64 --into \"$CIDR_RELEASE_DIR\"; printf '{\"source\":\"x\",\"platform\":\"macos\",\"sha256\":\"%s\"}' \"$(sha256sum \"$CIDR_RELEASE_DIR/prog-macos-arm64\" | cut -d' ' -f1)\" > \"$CIDR_RELEASE_DIR/macos.receipt.json\"; \"$CIDR_BIN\" release put \"$CIDR_RELEASE_DIR/macos.receipt.json\""] }
seal = ["sh", "-c", "set -e; test -f \"$CIDR_RELEASE_DIR/macos.receipt.json\"; test ! -e \"$CIDR_RELEASE_DIR/macos-tests-arm64.tar\"; printf '{\"legs\":\"%s\"}' \"$CIDR_RELEASE_LEGS\" > \"$CIDR_RELEASE_DIR/manifest.json\""]
manifests = ["manifest.json"]
scratch = ["macos-tests-*"]
receipts = ["*.receipt.json"]
receipt_identity = ["source", "platform", "sha256"]
"#;
    let repo = repo("0.2.0", program);
    assert_eq!(repo.ok(&["release", "version"]).trim(), "0.2.0 minor");
    assert_eq!(
        repo.ok(&["release", "platforms"]).trim(),
        "linux-x86_64\nmacos-arm64"
    );
    repo.ok(&["release", "build"]);
    repo.ok(&["release", "leg", "macos"]);
    let (_, held) = repo.fake.release(&draft_tag()).unwrap();
    assert!(held.iter().any(|(name, _)| name == "macos.receipt.json"));

    // The build resumed after the leg: the receipt (not the build's) and the scratch file stay, nothing is refused.
    repo.ok(&["release", "build"]);

    repo.ok(&["release", "promote"]);
    let (draft, files) = repo.fake.release("v0.2.0").unwrap();
    assert!(!draft);
    let names: Vec<&str> = files.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "prog-linux-x86_64",
            "prog-macos-arm64",
            "macos.receipt.json",
            "manifest.json",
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
    assert!(!sums.contains("macos-tests") && !sums.contains("SHA256SUMS"));
}

#[test]
fn a_rerun_resumes_the_draft_and_a_draft_with_other_bytes_is_refused_until_it_is_discarded() {
    let repo = repo("0.1.1", PATCH_PROGRAM);
    repo.ok(&["release", "build"]);
    let uploads = repo.fake.count("POST /api/v1/repos/o/r/releases/");
    repo.ok(&["release", "build"]);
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
    let error = repo.stderr_of_failure(&["release", "build"]);
    assert!(
        error.contains("differs from this run's") && error.contains("cidr release discard"),
        "{error}"
    );
    repo.ok(&["release", "discard"]);
    assert!(repo.fake.release(&draft_tag()).is_none());
    assert!(repo
        .ok(&["release", "discard"])
        .contains("there is no draft"));
    repo.ok(&["release", "build"]);
    let (_, files) = repo.fake.release(&draft_tag()).unwrap();
    assert!(files.contains(&("prog-linux-x86_64".into(), b"other-bytes".to_vec())));
}

#[test]
fn a_truncated_part_of_an_interrupted_upload_is_removed_and_the_file_uploaded_again() {
    let repo = repo("0.1.1", PATCH_PROGRAM);
    repo.fake.with(|s| s.break_uploads.push_back(3));
    repo.ok(&["release", "build"]);
    let (_, files) = repo.fake.release(&draft_tag()).unwrap();
    assert!(
        files.contains(&("README.txt".into(), b"notes".to_vec())),
        "{files:?}"
    );
    assert!(files.contains(&("prog-linux-x86_64".into(), b"binary-bytes".to_vec())));
    assert!(repo.fake.count("DELETE /api/v1/repos/o/r/releases/") >= 1);
}

#[test]
fn a_leftover_part_from_an_earlier_run_is_dropped_but_a_foreign_file_is_refused() {
    let repo = repo("0.1.1", PATCH_PROGRAM);
    repo.ok(&["release", "build"]);
    // Cut the binary in the draft to a prefix of this run's bytes: the earlier run broke off.
    repo.fake.with(|s| {
        let draft = s.releases.iter_mut().find(|r| r.draft).unwrap();
        let file = draft
            .files
            .iter_mut()
            .find(|f| f.name == "prog-linux-x86_64")
            .unwrap();
        file.bytes.truncate(4);
    });
    repo.ok(&["release", "build"]);
    let (_, files) = repo.fake.release(&draft_tag()).unwrap();
    assert!(files.contains(&("prog-linux-x86_64".into(), b"binary-bytes".to_vec())));
    // A file this run does not produce, and no receipt: the draft is refused.
    repo.fake.with(|s| {
        let draft = s.releases.iter_mut().find(|r| r.draft).unwrap();
        draft.files.push(support::StoredFile {
            id: 999,
            name: "stranger.bin".into(),
            bytes: b"?".to_vec(),
        });
    });
    let error = repo.stderr_of_failure(&["release", "build"]);
    assert!(
        error.contains("stranger.bin") && error.contains("does not produce"),
        "{error}"
    );
}

#[test]
fn preflight_refuses_a_moved_main_a_red_verdict_and_an_existing_tag() {
    let repo = repo("0.1.1", PATCH_PROGRAM);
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
        .stderr_of_failure(&["release", "build"])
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

#[test]
fn the_build_runs_without_credentials_and_its_failure_leaves_no_draft() {
    let program = PATCH_PROGRAM.replace(
        "build = [\"sh\", \"-c\", \"printf",
        "build = [\"sh\", \"-c\", \"test -z \\\"$CIDR_FORGE_TOKEN$CIDR_FORGE_READ_TOKEN_FILE$FORGEJO_TOKEN\\\" && printf",
    );
    let repo = repo("0.1.1", &program);
    repo.ok(&["release", "build"]);
    // A failing build: exit 1, no draft.
    let failing = r#"
[[program]]
name = "prog"
kind = "binary"
version = "Cargo.toml"
platforms = ["linux-x86_64"]
build = ["false"]
"#;
    let broken = self::repo("0.1.1", failing);
    let out = broken.run(&["release", "build"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(broken.fake.release(&draft_tag()).is_none());
    // A build that leaves nothing, or a SHA256SUMS of its own, is refused.
    let empty = failing.replace("[\"false\"]", "[\"true\"]");
    let nothing = self::repo("0.1.1", &empty);
    assert!(nothing
        .stderr_of_failure(&["release", "build"])
        .contains("left no file"));
    let sums = failing.replace(
        "[\"false\"]",
        "[\"sh\", \"-c\", \"echo x > \\\"$CIDR_RELEASE_DIR/SHA256SUMS\\\"\"]",
    );
    let own = self::repo("0.1.1", &sums);
    assert!(own
        .stderr_of_failure(&["release", "build"])
        .contains("writes that file itself"));
}

#[test]
fn a_command_that_outlives_its_deadline_is_stopped() {
    let slow = r#"
[[program]]
name = "prog"
kind = "binary"
version = "Cargo.toml"
platforms = ["linux-x86_64"]
build = ["sleep", "30"]
"#;
    let repo = repo("0.1.1", slow);
    let started = std::time::Instant::now();
    let error = {
        let mut command = repo.command(&["release", "build"]);
        command.env("CIDR_RELEASE_DEADLINE", "1");
        let out = command.output().unwrap();
        assert!(!out.status.success());
        String::from_utf8_lossy(&out.stderr).into_owned()
    };
    assert!(error.contains("ran longer than 1 seconds"), "{error}");
    assert!(started.elapsed().as_secs() < 20);
}

#[test]
fn a_public_release_is_never_discarded_or_put_into() {
    let repo = repo("0.1.1", PATCH_PROGRAM);
    repo.ok(&["release", "build"]);
    repo.ok(&["release", "promote"]);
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
fn put_adds_replaces_and_fetch_reads_a_draft_back_with_the_reading_credential() {
    let repo = repo("0.1.1", PATCH_PROGRAM);
    repo.ok(&["release", "build"]);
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
    // Without the reading credential a draft cannot be read back.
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
fn several_binary_programs_are_products_with_their_own_drafts_and_tags() {
    let programs = r#"
[[program]]
name = "cli"
kind = "binary"
version = "Cargo.toml"
platforms = ["linux-x86_64"]
build = ["sh", "-c", "printf cli > \"$CIDR_RELEASE_DIR/cli-linux\""]

[[program]]
name = "tui"
kind = "binary"
version = "Cargo.toml"
platforms = ["linux-x86_64"]
build = ["sh", "-c", "printf tui > \"$CIDR_RELEASE_DIR/tui-linux\""]
"#;
    let repo = repo("0.1.1", programs);
    let error = repo.stderr_of_failure(&["release", "version"]);
    assert!(error.contains("several binary programs"), "{error}");
    repo.ok(&["release", "build", "--program", "cli"]);
    repo.ok(&["release", "build", "--program", "tui"]);
    assert!(repo.fake.release(&format!("build-cli-{SHA}")).is_some());
    assert!(repo.fake.release(&format!("build-tui-{SHA}")).is_some());
    repo.ok(&["release", "promote", "--program", "cli"]);
    assert!(repo.fake.release("cli-v0.1.1").is_some());
    assert!(repo.fake.release("tui-v0.1.1").is_none());
    let mut command = repo.command(&["release", "promote"]);
    command.env("CIDR_RELEASE_PROGRAM", "tui");
    assert!(command.output().unwrap().status.success());
    assert!(repo.fake.release("tui-v0.1.1").is_some());
}

#[test]
fn a_leg_that_does_not_run_for_this_version_and_a_missing_draft_are_told_apart() {
    let repo = repo("0.1.1", PATCH_PROGRAM);
    // A patch holds no macOS platform: its leg is a quiet success.
    assert!(repo.run(&["release", "leg", "macos"]).status.success());
    let error = repo.stderr_of_failure(&["release", "leg", "windows"]);
    assert!(error.contains("declares no windows leg"), "{error}");
    let minor = repo.path().join(".ci/release.toml");
    std::fs::write(
        repo.path().join("Cargo.toml"),
        "[package]\nname = \"p\"\nversion = \"0.3.0\"\n",
    )
    .unwrap();
    let _ = minor;
    let error = repo.stderr_of_failure(&["release", "leg", "macos"]);
    assert!(error.contains("there is no draft"), "{error}");
}

#[test]
fn a_notes_file_is_the_body_and_the_security_section_can_be_turned_off() {
    let program = format!("{PATCH_PROGRAM}notes = \"NOTES.md\"\n");
    let repo = repo("0.1.1", &format!("[security]\nnotes = false\n{program}"));
    std::fs::write(repo.path().join("NOTES.md"), "Hand written notes.\n").unwrap();
    repo.ok(&["release", "build"]);
    repo.ok(&["release", "promote"]);
    assert_eq!(
        repo.fake.with(|s| s.releases[0].notes.clone()),
        "Hand written notes.\n"
    );
}

#[test]
fn the_forge_must_be_named_and_reachable_over_https() {
    let repo = repo("0.1.1", PATCH_PROGRAM);
    let mut command = repo.command(&["release", "build"]);
    command.env("GITHUB_SERVER_URL", "http://forge.example");
    let out = command.output().unwrap();
    assert!(String::from_utf8_lossy(&out.stderr).contains("https://"));
    let mut command = repo.command(&["release", "build"]);
    command.env_remove("CIDR_FORGE_TOKEN");
    let out = command.output().unwrap();
    assert!(String::from_utf8_lossy(&out.stderr).contains("job token"));
}
