//! What `cidr worker build` leaves in its output directory is the spool `cidd` reads: three files for one commit and
//! program, deterministic, regular, one link, nobody but the build account can write them. `cidd`'s own suite opens the
//! same release (`cidr::fixture`) with its real spool checks.
#![cfg(unix)]
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::Command;

use cidr::fixture::{build_into, write_repository, COMMIT, PROGRAM, WORKER};
use cidr::worker::pack::sha256_hex;
use serde_json::Value;

fn read(dir: &Path, name: &str) -> Vec<u8> {
    fs::read(dir.join(name)).unwrap()
}

#[test]
fn the_output_is_exactly_the_three_files_of_one_commit_and_program() {
    let tmp = tempfile::tempdir().unwrap();
    let out = tmp.path().join("spool");
    let release = build_into(&out).unwrap();

    let mut names: Vec<String> = fs::read_dir(&out)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, ["SHA256SUMS", "bundle.tar.gz", "release.json"]);

    let json: Value = serde_json::from_slice(&read(&out, "release.json")).unwrap();
    assert_eq!(json["commit"], COMMIT);
    assert_eq!(json["program"], PROGRAM);
    assert_eq!(json["worker_name"], WORKER);
    assert_eq!(release.commit, COMMIT);

    // The sums list the release and the bundle and nothing else, and they are right.
    let sums = String::from_utf8(read(&out, "SHA256SUMS")).unwrap();
    let lines: Vec<&str> = sums.lines().collect();
    assert_eq!(lines.len(), 2, "{sums}");
    assert_eq!(
        lines[0],
        format!(
            "{}  bundle.tar.gz",
            sha256_hex(&read(&out, "bundle.tar.gz"))
        )
    );
    assert_eq!(
        lines[1],
        format!("{}  release.json", sha256_hex(&read(&out, "release.json")))
    );
}

#[test]
fn the_files_are_regular_single_link_and_not_writable_by_group_or_others() {
    let tmp = tempfile::tempdir().unwrap();
    let out = tmp.path().join("spool");
    build_into(&out).unwrap();
    for name in ["SHA256SUMS", "bundle.tar.gz", "release.json"] {
        let meta = fs::symlink_metadata(out.join(name)).unwrap();
        assert!(meta.is_file(), "{name} is a regular file");
        assert_eq!(meta.nlink(), 1, "{name}");
        assert_eq!(
            meta.mode() & 0o022,
            0,
            "{name} is not group or world writable"
        );
        assert_ne!(
            meta.mode() & 0o044,
            0,
            "{name} is readable by the delivery account"
        );
    }
    assert_eq!(fs::metadata(&out).unwrap().mode() & 0o022, 0);
}

#[test]
fn the_same_commit_gives_the_same_bytes_in_two_directories_and_a_second_build_into_one() {
    let tmp = tempfile::tempdir().unwrap();
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    build_into(&a).unwrap();
    build_into(&b).unwrap();
    for name in ["SHA256SUMS", "bundle.tar.gz", "release.json"] {
        assert_eq!(read(&a, name), read(&b, name), "{name}");
    }
    // Building again into the same directory replaces the three files with the same bytes.
    let before = read(&a, "SHA256SUMS");
    build_into(&a).unwrap();
    assert_eq!(read(&a, "SHA256SUMS"), before);
}

#[test]
fn the_command_writes_the_spool_into_the_directory_it_is_given() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    write_repository(&repo).unwrap();
    let out = tmp.path().join("given/spool");
    let run = Command::new(env!("CARGO_BIN_EXE_cidr"))
        .args(["worker", "build", "--repo-root"])
        .arg(&repo)
        .args(["--program", PROGRAM, "--commit", COMMIT, "--out"])
        .arg(&out)
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let reference = tmp.path().join("reference");
    build_into(&reference).unwrap();
    for name in ["SHA256SUMS", "bundle.tar.gz", "release.json"] {
        assert_eq!(read(&out, name), read(&reference, name), "{name}");
    }
}

#[test]
fn a_symlink_for_the_directory_is_refused_and_nothing_is_written_through_it() {
    let tmp = tempfile::tempdir().unwrap();
    let real = tmp.path().join("real");
    fs::create_dir(&real).unwrap();
    let link = tmp.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let error = build_into(&link).unwrap_err().to_string();
    assert!(error.contains("symlink"), "{error}");
    assert!(fs::read_dir(&real).unwrap().next().is_none());
}
