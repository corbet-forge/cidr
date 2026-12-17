//! Reader for the using repository's `.ci/release.toml`.
//!
//! Only the `worker` program kind is understood by this version. Programs of
//! any other kind are skipped and reported; unknown keys inside a `worker`
//! program are refused.

use std::collections::HashSet;
use std::path::{Component, Path};

use serde::Deserialize;

use crate::{Error, Result};

/// The declaration of one `worker` program.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerDecl {
    /// Package name on the forge and release name.
    pub name: String,
    /// Program kind; always `"worker"` here.
    pub kind: String,
    /// Directory holding the wrangler configuration, relative to the repo root.
    pub dir: String,
    /// Wrangler configuration file name, relative to `dir`.
    #[serde(default = "default_config")]
    pub config: String,
    /// Optional wrangler environment.
    #[serde(default)]
    pub env: Option<String>,
    /// Optional build command run in `dir` before bundling (argv, no shell).
    #[serde(default)]
    pub build: Option<Vec<String>>,
    /// How to run the repository's own wrangler.
    #[serde(default = "default_wrangler")]
    pub wrangler: Vec<String>,
}

fn default_config() -> String {
    "wrangler.toml".to_owned()
}

fn default_wrangler() -> Vec<String> {
    vec!["bunx".to_owned(), "wrangler".to_owned()]
}

/// Result of looking up a program in `.ci/release.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Loaded {
    /// The requested worker program.
    pub worker: WorkerDecl,
    /// One line per ignored program of another kind.
    pub skipped: Vec<String>,
}

/// The declared programs in `.ci/release.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseDecl {
    /// Declaration schema version.
    pub schema: u32,
    /// Every declared program in file order.
    pub programs: Vec<ProgramDecl>,
}

/// One program declared in `.ci/release.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgramDecl {
    /// Program name.
    pub name: String,
    /// Program kind.
    pub kind: String,
    /// Parsed worker declaration when `kind` is `"worker"`.
    pub worker: Option<WorkerDecl>,
}

#[derive(Debug, Deserialize)]
struct RawFile {
    schema: u32,
    #[serde(default)]
    program: Vec<toml::Value>,
}

fn read_raw(repo_root: &Path) -> Result<RawFile> {
    let path = repo_root.join(".ci").join("release.toml");
    let text = std::fs::read_to_string(&path)
        .map_err(|err| Error::Failed(format!("cannot read {}: {err}", path.display())))?;
    let raw: RawFile = toml::from_str(&text)?;
    if raw.schema != 1 {
        return Err(Error::Refused(format!(
            "unsupported release.toml schema {} (expected 1)",
            raw.schema
        )));
    }
    Ok(raw)
}

/// Read `<repo_root>/.ci/release.toml` and return every declared program.
///
/// Worker programs are validated like [`load_worker`]; programs of other kinds
/// keep only their name and kind.
pub fn load(repo_root: &Path) -> Result<ReleaseDecl> {
    let raw = read_raw(repo_root)?;
    let mut seen = HashSet::new();
    let mut programs = Vec::with_capacity(raw.program.len());
    for (index, value) in raw.program.iter().enumerate() {
        let table = value.as_table().ok_or_else(|| {
            Error::Refused(format!("program #{index} in release.toml is not a table"))
        })?;
        let name = table
            .get("name")
            .and_then(toml::Value::as_str)
            .ok_or_else(|| {
                Error::Refused(format!(
                    "program #{index} in release.toml has no string name"
                ))
            })?;
        let kind = table
            .get("kind")
            .and_then(toml::Value::as_str)
            .ok_or_else(|| {
                Error::Refused(format!("program {name} in release.toml has no string kind"))
            })?;
        if !seen.insert(name.to_owned()) {
            return Err(Error::Refused(format!(
                "program {name} is declared more than once in release.toml"
            )));
        }
        let worker = if kind == "worker" {
            let worker: WorkerDecl = value.clone().try_into().map_err(|err| {
                Error::Refused(format!(
                    "invalid worker program {name} in release.toml: {err}"
                ))
            })?;
            validate(&worker)?;
            Some(worker)
        } else {
            None
        };
        programs.push(ProgramDecl {
            name: name.to_owned(),
            kind: kind.to_owned(),
            worker,
        });
    }
    Ok(ReleaseDecl {
        schema: raw.schema,
        programs,
    })
}

/// Read `<repo_root>/.ci/release.toml` and return the named `worker` program.
///
/// Other kinds are ignored and reported in [`Loaded::skipped`]. A missing
/// program or a program of another kind is an error.
pub fn load_worker(repo_root: &Path, requested: &str) -> Result<Loaded> {
    let raw = read_raw(repo_root)?;

    let mut skipped = Vec::new();
    let mut found: Option<&toml::Value> = None;
    for (index, value) in raw.program.iter().enumerate() {
        let table = value.as_table().ok_or_else(|| {
            Error::Refused(format!("program #{index} in release.toml is not a table"))
        })?;
        let name = table
            .get("name")
            .and_then(toml::Value::as_str)
            .ok_or_else(|| {
                Error::Refused(format!(
                    "program #{index} in release.toml has no string name"
                ))
            })?;
        let kind = table
            .get("kind")
            .and_then(toml::Value::as_str)
            .ok_or_else(|| {
                Error::Refused(format!("program {name} in release.toml has no string kind"))
            })?;
        if name == requested {
            if found.is_some() {
                return Err(Error::Refused(format!(
                    "program {requested} is declared more than once in release.toml"
                )));
            }
            found = Some(value);
            if kind != "worker" {
                return Err(Error::Failed(format!(
                    "program {requested} has kind {kind}, not worker"
                )));
            }
            continue;
        }
        if kind != "worker" {
            skipped.push(format!("skipped: kind {kind} is not built by this version"));
        }
    }

    let value = found
        .ok_or_else(|| Error::Failed(format!("program {requested} not found in release.toml")))?;
    let worker: WorkerDecl = value.clone().try_into().map_err(|err| {
        Error::Refused(format!(
            "invalid worker program {requested} in release.toml: {err}"
        ))
    })?;
    validate(&worker)?;
    Ok(Loaded { worker, skipped })
}

fn validate(worker: &WorkerDecl) -> Result<()> {
    if worker.name.is_empty() {
        return Err(Error::Refused(
            "worker program has an empty name".to_owned(),
        ));
    }
    if worker.kind != "worker" {
        return Err(Error::Refused(format!(
            "program {} has kind {}, not worker",
            worker.name, worker.kind
        )));
    }
    check_relative(&worker.dir, "dir", true)?;
    check_relative(&worker.config, "config", false)?;
    if let Some(env) = &worker.env {
        if env.is_empty() {
            return Err(Error::Refused(format!(
                "program {} has an empty env",
                worker.name
            )));
        }
    }
    if let Some(build) = &worker.build {
        check_argv(build, "build", &worker.name)?;
    }
    check_argv(&worker.wrangler, "wrangler", &worker.name)?;
    Ok(())
}

fn check_argv(argv: &[String], key: &str, name: &str) -> Result<()> {
    if argv.is_empty() {
        return Err(Error::Refused(format!(
            "program {name} has an empty {key} command"
        )));
    }
    if argv.iter().any(|part| part.is_empty()) {
        return Err(Error::Refused(format!(
            "program {name} has an empty argument in {key}"
        )));
    }
    Ok(())
}

fn check_relative(path: &str, key: &str, allow_dot: bool) -> Result<()> {
    if path.is_empty() {
        return Err(Error::Refused(format!("{key} must not be empty")));
    }
    let path = Path::new(path);
    if path.is_absolute() {
        return Err(Error::Refused(format!(
            "{key} must be relative to the repository root"
        )));
    }
    for component in path.components() {
        match component {
            Component::Normal(_) => {}
            Component::CurDir if allow_dot => {}
            _ => {
                return Err(Error::Refused(format!(
                    "{key} must not contain parent or root components"
                )));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_release(root: &Path, body: &str) {
        std::fs::create_dir_all(root.join(".ci")).unwrap();
        std::fs::write(root.join(".ci/release.toml"), body).unwrap();
    }

    #[test]
    fn reads_worker_and_defaults() {
        let tmp = tempfile::tempdir().unwrap();
        write_release(
            tmp.path(),
            r#"
schema = 1

[[program]]
name = "site"
kind = "worker"
dir = "apps/site"

[[program]]
name = "nightly"
kind = "cron"
dir = "apps/nightly"
extra = "ignored for other kinds"
"#,
        );
        let loaded = load_worker(tmp.path(), "site").unwrap();
        assert_eq!(loaded.worker.config, "wrangler.toml");
        assert_eq!(loaded.worker.env, None);
        assert_eq!(loaded.worker.build, None);
        assert_eq!(
            loaded.worker.wrangler,
            vec!["bunx".to_owned(), "wrangler".to_owned()]
        );
        assert_eq!(
            loaded.skipped,
            vec!["skipped: kind cron is not built by this version".to_owned()]
        );
    }

    #[test]
    fn loads_every_program_with_worker_declarations() {
        let tmp = tempfile::tempdir().unwrap();
        write_release(
            tmp.path(),
            r#"
schema = 1

[[program]]
name = "site"
kind = "worker"
dir = "apps/site"

[[program]]
name = "nightly"
kind = "cron"
dir = "apps/nightly"
"#,
        );
        let release = load(tmp.path()).unwrap();
        assert_eq!(release.schema, 1);
        assert_eq!(release.programs.len(), 2);
        assert_eq!(release.programs[0].name, "site");
        assert_eq!(release.programs[0].kind, "worker");
        assert_eq!(
            release.programs[0].worker,
            Some(WorkerDecl {
                name: "site".to_owned(),
                kind: "worker".to_owned(),
                dir: "apps/site".to_owned(),
                config: "wrangler.toml".to_owned(),
                env: None,
                build: None,
                wrangler: vec!["bunx".to_owned(), "wrangler".to_owned()],
            })
        );
        assert_eq!(release.programs[1].name, "nightly");
        assert_eq!(release.programs[1].kind, "cron");
        assert_eq!(release.programs[1].worker, None);
    }

    #[test]
    fn refuses_unknown_worker_key() {
        let tmp = tempfile::tempdir().unwrap();
        write_release(
            tmp.path(),
            r#"
schema = 1

[[program]]
name = "site"
kind = "worker"
dir = "apps/site"
surprise = true
"#,
        );
        let err = load_worker(tmp.path(), "site").unwrap_err();
        assert!(err.to_string().contains("surprise"), "{err}");
    }

    #[test]
    fn refuses_program_of_another_kind() {
        let tmp = tempfile::tempdir().unwrap();
        write_release(
            tmp.path(),
            r#"
schema = 1

[[program]]
name = "nightly"
kind = "cron"
dir = "apps/nightly"
"#,
        );
        let err = load_worker(tmp.path(), "nightly").unwrap_err();
        assert!(err.to_string().contains("not worker"), "{err}");
    }

    #[test]
    fn refuses_missing_program_and_bad_schema() {
        let tmp = tempfile::tempdir().unwrap();
        write_release(
            tmp.path(),
            r#"
schema = 2

[[program]]
name = "site"
kind = "worker"
dir = "apps/site"
"#,
        );
        let err = load_worker(tmp.path(), "site").unwrap_err();
        assert!(err.to_string().contains("schema"), "{err}");

        write_release(
            tmp.path(),
            r#"
schema = 1
"#,
        );
        let err = load_worker(tmp.path(), "site").unwrap_err();
        assert!(err.to_string().contains("not found"), "{err}");
    }
}
