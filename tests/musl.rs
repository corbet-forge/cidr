//! `release builtin-cargo-musl` with stand-in tools: the programs of the pinned nixpkgs are started, never another of the
//! same name in `$CARGO_HOME/bin`. Real cargo and rustc; `nix` and the three tools are stand-ins.
#![cfg(unix)]

use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

fn script(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, format!("#!/bin/sh\nset -eu\n{text}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn run(command: &mut Command) {
    assert!(command.status().unwrap().success(), "{command:?}");
}

#[test]
fn the_pinned_tools_build_and_nothing_in_the_cargo_home_does() {
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path().canonicalize().unwrap();
    let repo = root.join("repo");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"tool\"\nversion = \"1.2.3\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(repo.join("src/main.rs"), "fn main() {}\n").unwrap();
    let cargo = env!("CARGO");
    run(Command::new(cargo)
        .current_dir(&repo)
        .args(["generate-lockfile", "--offline"]));
    for words in [
        &["init", "-q"][..],
        &["add", "-A"],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "c",
        ],
    ] {
        run(Command::new("git").current_dir(&repo).args(words));
    }

    // A static x86_64 ELF header without program headers, which the static check passes.
    let mut elf = vec![0u8; 64];
    elf[..6].copy_from_slice(b"\x7fELF\x02\x01");
    (elf[18], elf[32], elf[54]) = (62, 64, 56);
    let built = root.join("built");
    fs::write(&built, &elf).unwrap();
    let said = root.join("said");
    let pinned = root.join("store");
    script(&pinned.join("zig/bin/zig"), "exit 1");
    script(&pinned.join("cmake/bin/cmake"), "exit 1");
    script(
        &pinned.join("cargo-zigbuild/bin/cargo-zigbuild"),
        &format!(
            "[ \"$1\" = zigbuild ]\nprintf '%s\\n' \"$CARGO_ZIGBUILD_ZIG_PATH\" \"$CMAKE\" > '{}'\nmkdir -p \"$CARGO_TARGET_DIR/x86_64-unknown-linux-musl/release\"\ncp '{}' \"$CARGO_TARGET_DIR/x86_64-unknown-linux-musl/release/tool\"",
            said.display(),
            built.display()
        ),
    );
    let stand_ins = root.join("bin");
    script(
        &stand_ins.join("nix"),
        &format!(
            "printf '%s\\n' '{0}/zig' '{0}/cargo-zigbuild' '{0}/cmake'",
            pinned.display()
        ),
    );
    let home = root.join("cargo-home");
    let stray = root.join("stray");
    script(
        &home.join("bin/cargo-zigbuild"),
        &format!(": > '{}'\nexit 1", stray.display()),
    );
    let out = root.join("out");
    fs::create_dir(&out).unwrap();
    let toolchain = Path::new(cargo).parent().unwrap();
    let path = std::env::join_paths(
        [stand_ins.as_path(), toolchain]
            .into_iter()
            .map(Path::to_owned)
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();

    let result = Command::new(env!("CARGO_BIN_EXE_cidr"))
        .current_dir(&repo)
        .args([
            "release",
            "builtin-cargo-musl",
            "--manifest",
            "Cargo.toml",
            "--program",
            "tool",
            "--package",
            "tool",
            "--artifact",
            "tool-linux",
        ])
        .env("PATH", path)
        .env("CARGO_HOME", &home)
        .env("TMPDIR", &root)
        .env("CIDR_RELEASE_DIR", &out)
        .env("CIDR_RELEASE_VERSION", "1.2.3")
        .env_remove("RUSTC")
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&result.stderr);
    assert!(
        !stray.exists(),
        "the cargo home's cargo-zigbuild ran: {log}"
    );
    assert!(result.status.success(), "{log}");
    assert!(log.contains("built, never started"), "{log}");
    assert_eq!(fs::read(out.join("tool-linux")).unwrap(), elf);
    let said = fs::read_to_string(said).unwrap();
    assert_eq!(
        said,
        format!("{0}/zig/bin/zig\n{0}/cmake/bin/cmake\n", pinned.display())
    );
}
