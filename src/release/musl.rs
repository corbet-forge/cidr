//! The built-in release build `build = "cargo-musl"`: one static x86_64 Linux program (musl) from a Cargo package, the
//! same bytes from the same commit. cidr runs it as it runs a declared command (`release builtin-cargo-musl`, in the
//! repository's runtime when it declares one), and it does what each repository's own script did:
//!
//! - builds an export of the commit (`git archive HEAD`), never the working tree;
//! - takes zig, cargo-zigbuild and cmake from a pinned nixpkgs (the C code of a dependency needs a musl C compiler);
//! - fetches the locked sources first, so that every directory the build reads from exists when its path prefix is mapped;
//! - no compiler wrapper, no incremental build, no `RUSTFLAGS` or release profile setting of the job's environment;
//! - maps the export, the toolchain and the cargo home to neutral prefixes, in Rust and in C;
//! - refuses a program that asks for an interpreter or a shared library, or that holds a path of this machine.

use crate::release::paths::{require_no_build_paths, Needles};
use crate::{Error, Result};
use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

/// The platform the built-in builds, and the Rust target it builds it with.
pub const PLATFORM: &str = "linux-x86_64";
const TARGET: &str = "x86_64-unknown-linux-musl";
/// The nixpkgs the C toolchain comes from: substituted, never built.
const NIXPKGS: &str = "github:NixOS/nixpkgs/ffb3c9b700e759be2ef13237c9d8f953b32a1e46";
const TOOLS: [&str; 3] = ["zig", "cargo-zigbuild", "cmake"];

/// What one build takes: the arguments of `release builtin-cargo-musl`.
pub struct Request {
    /// The version file of the program, a `Cargo.toml` inside the repository.
    pub manifest: String,
    /// The program's name, which picks the binary of a package that has several.
    pub program: String,
    pub package: String,
    pub features: Vec<String>,
    /// The file name of the released program.
    pub artifact: String,
}

fn failed(message: impl Into<String>) -> Error {
    Error::Failed(message.into())
}

fn refused(message: impl Into<String>) -> Error {
    Error::Refused(message.into())
}

/// Run `command`; its error output goes to the log. The standard output when it passed.
fn output(command: &mut Command) -> Result<Vec<u8>> {
    let name = command.get_program().to_string_lossy().into_owned();
    let result = command
        .stderr(std::process::Stdio::inherit())
        .output()
        .map_err(|error| failed(format!("cannot run {name}: {error}")))?;
    if !result.status.success() {
        return Err(failed(format!("{name} failed: {}", result.status)));
    }
    Ok(result.stdout)
}

fn run(command: &mut Command) -> Result<()> {
    let name = command.get_program().to_string_lossy().into_owned();
    let status = command
        .status()
        .map_err(|error| failed(format!("cannot run {name}: {error}")))?;
    if !status.success() {
        return Err(failed(format!("{name} failed: {status}")));
    }
    Ok(())
}

/// The package's version must be the released one; its binary is the only one it has, else the one named `program`.
fn binary_of(metadata: &[u8], request: &Request, version: &str) -> Result<String> {
    let document: serde_json::Value = serde_json::from_slice(metadata)
        .map_err(|error| failed(format!("cargo metadata is not JSON: {error}")))?;
    let package = &request.package;
    let found = document["packages"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|held| held["name"] == package.as_str())
        .ok_or_else(|| {
            refused(format!(
                "{} holds no package {package:?} ([program.cargo] package names it)",
                request.manifest
            ))
        })?;
    if found["version"] != version {
        return Err(refused(format!(
            "package {package} has version {}, not the released {version}",
            found["version"]
        )));
    }
    let binaries: Vec<&str> = found["targets"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|target| {
            target["kind"]
                .as_array()
                .is_some_and(|kinds| kinds.iter().any(|kind| kind == "bin"))
        })
        .filter_map(|target| target["name"].as_str())
        .collect();
    match binaries.as_slice() {
        [only] => Ok((*only).to_owned()),
        many if many.contains(&request.program.as_str()) => Ok(request.program.clone()),
        _ => Err(refused(format!(
            "package {package} has the binaries {binaries:?}: none, or several and none named {}",
            request.program
        ))),
    }
}

/// A repository that keeps a changelog names the released version in it: a heading `## <version>`. The changelog is the
/// one beside the version file, else the one at the root.
fn check_changelog(root: &Path, manifest: &str, version: &str) -> Result<()> {
    let beside = Path::new(manifest)
        .parent()
        .map_or_else(|| root.to_owned(), |folder| root.join(folder));
    let Some(file) = [beside.join("CHANGELOG.md"), root.join("CHANGELOG.md")]
        .into_iter()
        .find(|file| file.is_file())
    else {
        return Ok(());
    };
    let text = fs::read_to_string(file)?;
    let heading = format!("## {version}");
    let named = text.lines().any(|line| {
        line.strip_prefix(&heading)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
    });
    if named {
        Ok(())
    } else {
        Err(refused(format!(
            "CHANGELOG.md has no section `{heading}` for the released version"
        )))
    }
}

/// The directories a build reads sources from: each registry's and the git checkouts.
fn source_roots(cargo_home: &Path) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = fs::read_dir(cargo_home.join("registry/src"))
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.is_dir())
        .collect();
    roots.sort();
    let git = cargo_home.join("git/checkouts");
    if git.is_dir() {
        roots.push(git);
    }
    roots
}

/// The Rust and the C flags that replace every local prefix.
fn flags(export: &Path, sysroot: &Path, sources: &[PathBuf]) -> Result<(String, String)> {
    let text = |path: &Path| {
        path.to_str()
            .filter(|text| !text.contains(char::is_whitespace))
            .map(str::to_owned)
            .ok_or_else(|| {
                refused(format!(
                    "the path {} holds white space or is not UTF-8: the compiler flags cannot name it",
                    path.display()
                ))
            })
    };
    let mut rust = vec![
        "-C".to_owned(),
        "target-feature=+crt-static".to_owned(),
        "-C".to_owned(),
        "strip=symbols".to_owned(),
        format!("--remap-path-prefix={}=/src", text(export)?),
        format!("--remap-path-prefix={}=/rustc", text(sysroot)?),
    ];
    let mut c = vec![format!("-ffile-prefix-map={}=/src", text(export)?)];
    for source in sources {
        rust.push(format!("--remap-path-prefix={}=/cargo", text(source)?));
        c.push(format!("-ffile-prefix-map={}=/cargo", text(source)?));
    }
    Ok((rust.join(" "), c.join(" ")))
}

/// Refuse a file that is not a 64-bit x86_64 ELF program that runs alone: no program interpreter, no needed library.
fn require_static(bytes: &[u8]) -> Result<()> {
    let bad = |why: &str| Err(refused(format!("the built program {why}")));
    let number = |at: usize, size: usize| -> Option<u64> {
        let held = bytes.get(at..at.checked_add(size)?)?;
        let mut value = [0u8; 8];
        value[..size].copy_from_slice(held);
        Some(u64::from_le_bytes(value))
    };
    if bytes.get(..6) != Some(b"\x7fELF\x02\x01") || number(18, 2) != Some(62) {
        return bad("is not a 64-bit x86_64 ELF file");
    }
    let (Some(table), Some(size), Some(count)) = (number(32, 8), number(54, 2), number(56, 2))
    else {
        return bad("has a cut ELF header");
    };
    for index in 0..count {
        let at = usize::try_from(table.saturating_add(index * size)).unwrap_or(usize::MAX);
        let Some(kind) = number(at, 4) else {
            return bad("has a cut program header");
        };
        // PT_INTERP
        if kind == 3 {
            return bad("asks for a program interpreter: it is not static");
        }
        // PT_DYNAMIC, where a static PIE keeps its own relocations: it must need no library.
        if kind == 2 {
            let (Some(start), Some(length)) = (number(at + 8, 8), number(at + 32, 8)) else {
                return bad("has a cut program header");
            };
            for entry in 0..length / 16 {
                let at = usize::try_from(start.saturating_add(entry * 16)).unwrap_or(usize::MAX);
                match number(at, 8) {
                    // DT_NEEDED
                    Some(1) => return bad("needs a shared library: it is not static"),
                    // DT_NULL
                    Some(0) => break,
                    Some(_) => {}
                    None => return bad("has a cut dynamic section"),
                }
            }
        }
    }
    Ok(())
}

fn variable(name: &str) -> Result<String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            refused(format!(
                "{name} is not set: cidr runs this in a release build"
            ))
        })
}

/// Build the program of `request` from the commit of the repository in `repo` into `$CIDR_RELEASE_DIR`.
pub fn build(repo: &Path, request: &Request) -> Result<()> {
    let out = PathBuf::from(variable("CIDR_RELEASE_DIR")?);
    let version = variable("CIDR_RELEASE_VERSION")?;
    let work = tempfile::Builder::new().prefix("cidr-musl-").tempdir()?;
    let export = work.path().canonicalize()?.join("src");
    fs::create_dir(&export)?;
    let archive = work.path().join("source.tar");
    run(Command::new("git")
        .current_dir(repo)
        .args(["archive", "--format=tar", "--output"])
        .arg(&archive)
        .arg("HEAD"))?;
    run(Command::new("tar")
        .arg("-xf")
        .arg(&archive)
        .arg("-C")
        .arg(&export))?;
    check_changelog(&export, &request.manifest, &version)?;

    let found = output(
        Command::new("nix")
            .args(["build", "--no-link", "--print-out-paths"])
            .args(TOOLS.map(|tool| format!("{NIXPKGS}#{tool}"))),
    )?;
    let mut path: Vec<PathBuf> = String::from_utf8_lossy(&found)
        .lines()
        .map(|line| Path::new(line).join("bin"))
        .collect();
    path.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    let path: OsString = std::env::join_paths(path)
        .map_err(|error| failed(format!("cannot put the tools on PATH: {error}")))?;

    let target_dir = export.join("target");
    let settings: BTreeMap<&str, OsString> = [
        ("PATH", path),
        ("CARGO_TARGET_DIR", target_dir.clone().into()),
        ("CARGO_NET_GIT_FETCH_WITH_CLI", "true".into()),
        ("CARGO_INCREMENTAL", "0".into()),
        ("RUSTC_WRAPPER", "".into()),
        ("RUSTC_WORKSPACE_WRAPPER", "".into()),
        ("CARGO_BUILD_RUSTC_WRAPPER", "".into()),
        ("CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER", "".into()),
    ]
    .into();
    // What the job's environment could change the bytes with.
    let foreign: Vec<OsString> = std::env::vars_os()
        .map(|(name, _)| name)
        .filter(|name| {
            name.to_str().is_some_and(|name| {
                matches!(
                    name,
                    "RUSTFLAGS" | "CARGO_ENCODED_RUSTFLAGS" | "CARGO_BUILD_TARGET"
                ) || name.starts_with("CARGO_PROFILE_RELEASE_")
            })
        })
        .collect();
    let program = |name: &str| {
        // Looked up on the PATH given here, not this process's.
        let mut command = Command::new(name);
        command.current_dir(&export).envs(&settings);
        for name in &foreign {
            command.env_remove(name);
        }
        command
    };
    let cargo = |words: &[&str]| {
        let mut command = program("cargo");
        command
            .args(words)
            .arg("--manifest-path")
            .arg(export.join(&request.manifest));
        command
    };
    let binary = binary_of(
        &output(&mut cargo(&[
            "metadata",
            "--no-deps",
            "--format-version",
            "1",
        ]))?,
        request,
        &version,
    )?;
    run(&mut cargo(&["fetch", "--locked", "--target", TARGET]))?;
    let sysroot = output(program("rustc").args(["--print", "sysroot"]))?;
    let sysroot = PathBuf::from(String::from_utf8_lossy(&sysroot).trim());
    let cargo_home = std::env::var_os("CARGO_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cargo")))
        .ok_or_else(|| refused("neither CARGO_HOME nor HOME is set"))?;
    let (rust, c) = flags(&export, &sysroot, &source_roots(&cargo_home))?;
    // The toolchain is part of what the checksum means: say which one made this file.
    run(program("rustc").arg("-vV"))?;
    let mut build = cargo(&["zigbuild", "--locked", "--release", "--target", TARGET]);
    build
        .args(["--package", &request.package, "--bin", &binary])
        .env("CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS", rust)
        .env("CFLAGS_x86_64_unknown_linux_musl", c);
    if !request.features.is_empty() {
        build.args(["--features", &request.features.join(",")]);
    }
    run(&mut build)?;

    let built = target_dir.join(TARGET).join("release").join(&binary);
    require_static(&fs::read(&built)?)?;
    let released = out.join(&request.artifact);
    fs::copy(&built, &released)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&released, fs::Permissions::from_mode(0o755))?;
    }
    // cidr looks for its own workspace's paths after this; the export and the toolchain are known only here.
    let mut needles = Needles::new(&export, |name| std::env::var_os(name));
    needles.also(&sysroot, "Rust toolchain");
    needles.also(&cargo_home, "CARGO_HOME");
    require_no_build_paths(&[(request.artifact.clone(), released)].into(), &needles)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(package: &str) -> Request {
        Request {
            manifest: "Cargo.toml".into(),
            program: "tool".into(),
            package: package.into(),
            features: Vec::new(),
            artifact: "tool-linux".into(),
        }
    }

    #[test]
    fn the_package_has_the_released_version_and_its_binary_is_clear() {
        let metadata = |binaries: &[&str]| {
            let targets: Vec<String> = binaries
                .iter()
                .map(|name| format!(r#"{{"name":"{name}","kind":["bin"]}}"#))
                .chain([r#"{"name":"tool","kind":["lib"]}"#.to_owned()])
                .collect();
            format!(
                r#"{{"packages":[{{"name":"p","version":"0.1.0","targets":[{}]}}]}}"#,
                targets.join(",")
            )
        };
        let of = |binaries: &[&str], package: &str, version: &str| {
            binary_of(metadata(binaries).as_bytes(), &request(package), version)
        };
        assert_eq!(of(&["other"], "p", "0.1.0").unwrap(), "other");
        assert_eq!(of(&["other", "tool"], "p", "0.1.0").unwrap(), "tool");
        assert!(of(&["a", "b"], "p", "0.1.0").is_err());
        assert!(of(&[], "p", "0.1.0").is_err());
        assert!(of(&["tool"], "p", "0.1.1").is_err());
        assert!(of(&["tool"], "q", "0.1.0").is_err());
    }

    #[test]
    fn a_changelog_that_exists_names_the_version() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        fs::create_dir(root.join("app")).unwrap();
        let check = |version: &str| check_changelog(root, "app/Cargo.toml", version);
        check("0.1.0").unwrap();
        fs::write(
            root.join("CHANGELOG.md"),
            "# Changes\n\n## 0.1.10\n\n## 0.2.0 - today\n",
        )
        .unwrap();
        check("0.2.0").unwrap();
        check("0.1.10").unwrap();
        assert!(check("0.1.1").is_err());
        fs::write(root.join("app/CHANGELOG.md"), "## 0.1.1\n").unwrap();
        check("0.1.1").unwrap();
        assert!(check("0.2.0").is_err());
    }

    #[test]
    fn every_local_prefix_is_mapped_and_a_path_with_a_space_is_refused() {
        let home = tempfile::tempdir().unwrap();
        for folder in [
            "registry/src/index-b",
            "registry/src/index-a",
            "git/checkouts",
        ] {
            fs::create_dir_all(home.path().join(folder)).unwrap();
        }
        let sources = source_roots(home.path());
        assert_eq!(sources.len(), 3);
        let (rust, c) = flags(Path::new("/w/src"), Path::new("/t"), &sources).unwrap();
        assert!(rust.contains("--remap-path-prefix=/w/src=/src"), "{rust}");
        assert!(rust.contains("--remap-path-prefix=/t=/rustc"), "{rust}");
        assert_eq!(rust.matches("=/cargo").count(), 3, "{rust}");
        assert_eq!(c.matches("-ffile-prefix-map=").count(), 4, "{c}");
        assert!(flags(Path::new("/w x"), Path::new("/t"), &[]).is_err());
    }

    /// An x86_64 ELF header with the program headers `kinds`; a `PT_DYNAMIC` one points at `dynamic`.
    fn elf(kinds: &[u32], dynamic: &[u64]) -> Vec<u8> {
        let mut bytes = vec![0u8; 64];
        bytes[..6].copy_from_slice(b"\x7fELF\x02\x01");
        bytes[18] = 62;
        bytes[32] = 64;
        bytes[54] = 56;
        bytes[56] = kinds.len() as u8;
        let data = 64 + 56 * kinds.len();
        for kind in kinds {
            let mut header = [0u8; 56];
            header[..4].copy_from_slice(&kind.to_le_bytes());
            header[8..16].copy_from_slice(&(data as u64).to_le_bytes());
            header[32..40].copy_from_slice(&(16 * dynamic.len() as u64).to_le_bytes());
            bytes.extend(header);
        }
        for tag in dynamic {
            bytes.extend(tag.to_le_bytes());
            bytes.extend([0u8; 8]);
        }
        bytes
    }

    #[test]
    fn a_program_that_needs_an_interpreter_or_a_library_is_refused() {
        require_static(&elf(&[1], &[])).unwrap();
        require_static(&elf(&[1, 2], &[30, 0, 1])).unwrap();
        assert!(require_static(&elf(&[1, 3], &[])).is_err());
        assert!(require_static(&elf(&[2], &[30, 1, 0])).is_err());
        assert!(require_static(b"#!/bin/sh\n").is_err());
        assert!(require_static(&elf(&[1], &[])[..40]).is_err());
    }
}
