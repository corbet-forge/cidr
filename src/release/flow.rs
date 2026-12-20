//! The steps of the release flow: `build` (the release job), `leg` (one platform leg) and `promote`, and the commands a
//! leg's script uses (`put`, `fetch`, `discard`, `sums`, `preflight`, `version`, `platforms`).
//!
//! Each runs in the checkout of the exact commit the runner staged, with the forge's job token in the environment.
//! Nothing here polls the forge: the workflow's `needs` order the jobs.

use super::binding;
use super::forge::{require_tokenless, Forge};
use super::settle::settle_existing;
use super::{
    entry_name, package_file, record, security, version, Config, Plan, RECORD, SUMS, TOOLCHAIN_FILE,
};
use crate::{Error, Result};
use cidf::draft::{self, snapshot, sums_text, valid_sha};
use cidf::StatusState;
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

/// The compile settings every command of a release gets, whatever the job's own environment says, so that the bytes of a
/// release do not depend on the machine that builds them: the same commit gives the same file on a runner slot and on a
/// workstation, and a reviewer's rebuild compares equal. A slot's environment carries `CARGO_INCREMENTAL=1` (incremental
/// compilation cuts the code into other codegen units) and a compiler-cache `RUSTC_WRAPPER` (which rewrites the source
/// paths that end up in the binary); a workstation has neither. The wrappers are set EMPTY, not removed: cargo reads an
/// empty `RUSTC_WORKSPACE_WRAPPER` as a wrapper setting, so empty and unset give different (both deterministic) bytes, and
/// a build "without a wrapper" must always take the empty form. All four spellings are named: the two environment
/// variables and the two `[build]` config keys cargo reads from the environment (`CARGO_BUILD_RUSTC_WRAPPER`,
/// `CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER`). Taken from ccid's `Release::environment` (ccid ed60561a).
const REPRODUCIBLE_BUILD: [(&str, &str); 5] = [
    ("CARGO_INCREMENTAL", "0"),
    ("RUSTC_WRAPPER", ""),
    ("RUSTC_WORKSPACE_WRAPPER", ""),
    ("CARGO_BUILD_RUSTC_WRAPPER", ""),
    ("CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER", ""),
];
/// The commit status that says a commit passed its per-commit checks.
const VERDICT: &str = "ccid/verdict";
/// The branch a release is cut from.
const BRANCH: &str = "main";
/// The seconds a command of a release may run: a release builds everything on a cold cache and cross compiles, so two
/// hours (`CIDR_RELEASE_DEADLINE` seconds overrides it).
const COMMAND_DEADLINE: u64 = 7_200;

fn refused(message: impl Into<String>) -> Error {
    Error::Refused(message.into())
}

fn failed(message: impl Into<String>) -> Error {
    Error::Failed(message.into())
}

/// The environment variable that names the program of a repository that declares several binary programs.
pub const PROGRAM_ENV: &str = "CIDR_RELEASE_PROGRAM";

/// Names of ccid's former release flow, exported with the same values for one transition (F14): removed once no
/// repository uses ccid's `[release]`.
const TRANSITION_ALIASES: [&str; 7] = [
    "DIR",
    "VERSION",
    "CLASS",
    "COMMIT",
    "PLATFORMS",
    "LEGS",
    "MANIFESTS",
];

/// One release of one program of one repository at one commit.
pub struct Job {
    pub repo: PathBuf,
    pub config: Config,
    pub plan: Plan,
    pub sha: String,
    /// The release notes end with the security and dependency section.
    pub security: bool,
    /// Which dependency sentence the notes carry.
    pub dependencies: security::Dependencies,
    /// How a build-shaped command meets the repository's `[runtime]` ([`BuildRuntime::Wrap`] unless the publish host
    /// chose otherwise).
    pub runtime: BuildRuntime,
}

/// How a build-shaped command (the release build, a leg's command) meets the repository's `[runtime]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildRuntime {
    /// A release run on a runner: wrapped in `ccid runtime-run` when [`wraps_build`] holds.
    Wrap,
    /// The publish host's explicit `CIDR_SPOOL_RUNTIME=bare`: never wrapped, as cidr 0.1.3 built.
    Bare,
    /// The publish host's `CIDR_SPOOL_RUNTIME=provisioned`: wrapped when [`wraps_build`] holds, and the wrapped command
    /// gets `CI_REPOSITORY_URL` (the spool's checkout has no origin to key the state by); ccid then uses only the
    /// runtime provisioned in `CCID_RUNTIME_PROVISIONED` and never runs nix.
    Provisioned { repository_url: String },
}

impl BuildRuntime {
    /// Whether a build-shaped command of `repo` runs inside `ccid runtime-run`.
    fn wraps(&self, repo: &Path) -> bool {
        *self != BuildRuntime::Bare && wraps_build(repo, cfg!(unix))
    }

    /// What the wrapped command gets beyond the allowlisted environment.
    fn extra_environment(&self) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
        match self {
            BuildRuntime::Provisioned { repository_url } => {
                vec![("CI_REPOSITORY_URL".into(), repository_url.into())]
            }
            _ => Vec::new(),
        }
    }
}

/// The publish host's setting for a repository that declares `[runtime]`: `CIDR_SPOOL_RUNTIME`.
pub const SPOOL_RUNTIME_ENV: &str = "CIDR_SPOOL_RUNTIME";
/// The directory the prep step provisioned runtimes into (read by ccid's `runtime-run`).
pub const RUNTIME_PROVISIONED_ENV: &str = "CCID_RUNTIME_PROVISIONED";

/// The runtime a spool build of `repo` uses, from the publish host's explicit setting (`setting` is
/// `CIDR_SPOOL_RUNTIME`, `provisioned` is `CCID_RUNTIME_PROVISIONED`, `ccid` asks the `ccid` on `PATH` what it prints for
/// `ccid capabilities`, `None` when there is none: [`ccid_capabilities`]; asked only for `provisioned`). A repository whose build would not be wrapped
/// builds as it always did. One that declares `[runtime]` needs the setting: `bare` builds without the runtime, as cidr
/// 0.1.3 did; `provisioned` wraps it and needs the provisioned directory and a ccid that reports the offline mode
/// ([`OFFLINE_CAPABILITY`]), so an older ccid is refused before anything is built; without the setting, or with another
/// value, the spool refuses and names the variable. The choice is printed.
pub fn spool_runtime(
    repo: &Path,
    repository_url: &str,
    setting: Option<&str>,
    provisioned: Option<&str>,
    ccid: impl FnOnce() -> Option<String>,
) -> Result<BuildRuntime> {
    let setting = setting.filter(|value| !value.is_empty());
    let declared = wraps_build(repo, cfg!(unix));
    match setting {
        None if !declared => Ok(BuildRuntime::Bare),
        None => Err(refused(format!(
            "the repository declares [runtime] and {SPOOL_RUNTIME_ENV} is not set: set {SPOOL_RUNTIME_ENV}=bare to build without the runtime (as cidr 0.1.3), or {SPOOL_RUNTIME_ENV}=provisioned with {RUNTIME_PROVISIONED_ENV}=<the prep step's directory>"
        ))),
        Some("bare") => {
            if declared {
                eprintln!(
                    "cidr release spool: {SPOOL_RUNTIME_ENV}=bare: the build runs without the repository's [runtime], as cidr 0.1.3 built"
                );
            }
            Ok(BuildRuntime::Bare)
        }
        Some("provisioned") => {
            if !declared {
                return Ok(BuildRuntime::Bare);
            }
            let Some(directory) = provisioned.filter(|value| !value.is_empty()) else {
                return Err(refused(format!(
                    "{SPOOL_RUNTIME_ENV}=provisioned needs {RUNTIME_PROVISIONED_ENV}, the directory the prep step provisioned the runtime into"
                )));
            };
            if !Path::new(directory).is_dir() {
                return Err(refused(format!(
                    "{SPOOL_RUNTIME_ENV}=provisioned: {RUNTIME_PROVISIONED_ENV}={directory} is not a directory (the prep step provisions into it)"
                )));
            }
            let Some(capabilities) = ccid() else {
                return Err(refused(format!(
                    "{SPOOL_RUNTIME_ENV}=provisioned needs a ccid on PATH that reports the offline mode ({OFFLINE_CAPABILITY})"
                )));
            };
            if !capabilities
                .lines()
                .any(|line| line.trim() == OFFLINE_CAPABILITY)
            {
                return Err(refused(format!(
                    "{SPOOL_RUNTIME_ENV}=provisioned: the ccid on PATH does not report the offline mode (`ccid capabilities` names no {OFFLINE_CAPABILITY}); it needs a ccid with `ccid runtime-provision` and {RUNTIME_PROVISIONED_ENV}"
                )));
            }
            eprintln!(
                "cidr release spool: {SPOOL_RUNTIME_ENV}=provisioned: the build runs in the runtime provisioned in {directory}"
            );
            Ok(BuildRuntime::Provisioned {
                repository_url: repository_url.to_owned(),
            })
        }
        Some(other) => Err(refused(format!(
            "{SPOOL_RUNTIME_ENV} is {other:?}: it is bare or provisioned"
        ))),
    }
}

/// The line `ccid capabilities` prints when ccid can run a provisioned runtime without nix (`CCID_RUNTIME_PROVISIONED`).
pub const OFFLINE_CAPABILITY: &str = "runtime-provisioned";

/// The first executable file named `program` in the directories of `path` (a `PATH` value).
fn find_on(path: Option<&std::ffi::OsStr>, program: &str) -> Option<std::path::PathBuf> {
    std::env::split_paths(path?)
        .map(|directory| directory.join(program))
        .find(|candidate| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::metadata(candidate)
                    .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
            }
            #[cfg(not(unix))]
            {
                candidate.is_file()
            }
        })
}

/// What the `ccid` found on `path` (a `PATH` value) prints for `ccid capabilities`: `None` when there is no ccid or it
/// cannot be started, an empty list when it fails (a ccid older than the subcommand), else its output.
pub fn ccid_capabilities(path: Option<&std::ffi::OsStr>) -> Option<String> {
    let ccid = find_on(path, "ccid")?;
    // Started as every other command of cidr: only the allowlisted environment, nothing that carries a secret.
    let output = Command::new(ccid)
        .env_clear()
        .envs(allowed_environment())
        .arg("capabilities")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    Some(if output.status.success() {
        String::from_utf8_lossy(&output.stdout).into_owned()
    } else {
        String::new()
    })
}

fn git_head(repo: &Path) -> Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-parse", "HEAD"])
        .output()
        .map_err(|error| failed(format!("cannot run git: {error}")))?;
    if !output.status.success() {
        return Err(failed(
            "git rev-parse HEAD failed: name the commit with --commit or CI_COMMIT_SHA",
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// The binary program a command works on: the one `program` names, else the only one the declaration holds.
pub fn select_program(
    repo: &Path,
    program: Option<&str>,
) -> Result<(Config, crate::decl::SecurityDecl)> {
    let release = crate::decl::load(repo)?;
    let binaries: Vec<&Config> = release
        .programs
        .iter()
        .filter_map(|program| program.binary.as_ref())
        .collect();
    let chosen = match (program, binaries.as_slice()) {
        (Some(name), _) => binaries
            .iter()
            .find(|binary| binary.name == name)
            .copied()
            .ok_or_else(|| refused(format!("release.toml declares no binary program {name}")))?,
        (None, [only]) => only,
        (None, []) => return Err(refused("release.toml declares no binary program")),
        (None, _) => {
            return Err(refused(format!(
                "release.toml declares several binary programs: name one with --program or {PROGRAM_ENV}"
            )))
        }
    };
    Ok((chosen.clone(), release.security))
}

impl Job {
    /// The release `repo`'s declaration holds for `program`, at `commit` (default `CI_COMMIT_SHA`, else the checkout's HEAD).
    pub fn load(repo: &Path, program: Option<&str>, commit: Option<&str>) -> Result<Job> {
        let (config, security) = select_program(repo, program)?;
        let version = version::read(repo, &config.version)?;
        let sha = match commit {
            Some(commit) => commit.to_owned(),
            None => match std::env::var("CI_COMMIT_SHA")
                .ok()
                .filter(|value| !value.is_empty())
            {
                Some(sha) => sha,
                None => git_head(repo)?,
            },
        };
        if !valid_sha(&sha) {
            return Err(refused(format!("{sha:?} is not a full commit id")));
        }
        Ok(Job {
            repo: repo.to_owned(),
            plan: config.plan_here(version)?,
            security: security.notes,
            dependencies: security.dependencies,
            config,
            sha,
            runtime: BuildRuntime::Wrap,
        })
    }

    pub fn public_tag(&self) -> String {
        self.config.public_tag(&self.plan.version)
    }

    /// The tag of this release's draft.
    pub fn draft_tag(&self) -> String {
        draft::tag_of(&self.config.draft_prefix(), &self.sha)
    }

    fn title(&self) -> String {
        format!("{} (draft of {})", self.plan.version, &self.sha[..12])
    }

    /// The body of the release: the notes file when `notes` names one, else one line, then the security and dependency
    /// section built from the data at the released commit.
    pub fn notes(&self) -> Result<String> {
        let base = self.base_notes()?;
        if !self.security {
            return Ok(base);
        }
        let section = security::release_section(self.dependencies);
        Ok(format!("{}\n\n{section}", base.trim_end()))
    }

    fn base_notes(&self) -> Result<String> {
        match &self.config.notes {
            Some(file) => {
                let text = fs::read_to_string(self.repo.join(file)).map_err(|error| {
                    failed(format!("cannot read the release notes {file}: {error}"))
                })?;
                if text.len() > 65_536 {
                    return Err(refused(format!(
                        "the release notes {file} are longer than 64 KiB"
                    )));
                }
                Ok(text)
            }
            None => Ok(format!(
                "{} {} ({} release), built from {}.",
                self.config.name, self.plan.version, self.plan.class, self.sha
            )),
        }
    }

    /// What a command of this release sees on top of the allowlisted environment.
    pub fn environment(&self, dir: &Path) -> Vec<(String, String)> {
        let exe = std::env::current_exe()
            .map(|path| path.display().to_string())
            .unwrap_or_default();
        let mut environment = vec![
            ("CIDR_RELEASE_DIR".into(), dir.display().to_string()),
            ("CIDR_RELEASE_VERSION".into(), self.plan.version.to_string()),
            ("CIDR_RELEASE_CLASS".into(), self.plan.class.to_string()),
            ("CIDR_RELEASE_COMMIT".into(), self.sha.clone()),
            (
                "CIDR_RELEASE_PLATFORMS".into(),
                self.plan.platforms.join(" "),
            ),
            ("CIDR_RELEASE_LEGS".into(), self.plan.legs.join(" ")),
            (
                "CIDR_RELEASE_MANIFESTS".into(),
                self.config.manifests.join(" "),
            ),
            (PROGRAM_ENV.into(), self.config.name.clone()),
            ("CIDR_BIN".into(), exe),
        ];
        environment.extend(transition_aliases(&environment, self.config.library));
        environment.extend(
            REPRODUCIBLE_BUILD
                .iter()
                .map(|(name, value)| ((*name).into(), (*value).into())),
        );
        environment
    }

    /// Run a declared command (argv, no shell) in the repository root. The command sees the allowlisted environment
    /// ([`allowed_environment`]) and the release variables, never a credential, and runs in its own process group: the
    /// deadline, and the end of the command, stop everything it started. `true` when it passed.
    ///
    /// A build command (the release build, and a leg's command, which run the same way) is wrapped in
    /// `ccid runtime-run --repo . -- <argv...>` when the repository's `.ci/ccid.toml` declares a non-empty
    /// `[runtime]` (`tools`) or a `[toolchain]`, so the tools the repository declares are provisioned for the
    /// release exactly as for verify and are never re-declared in a release script (see [`runtime_wrapped`]).
    /// The seal command is not wrapped: it edits the staged draft's manifests, it does not build.
    fn run_command(&self, argv: &[String], extra: &[(String, String)]) -> Result<bool> {
        self.run_command_wrapped(argv, extra, false)
    }

    /// [`Job::run_command`] for the build-shaped commands (the release build and a leg's command): wrapped in
    /// `ccid runtime-run` when the repository declares `[runtime]` and this host is unix ([`wraps_build`]).
    fn run_build_command(&self, argv: &[String], extra: &[(String, String)]) -> Result<bool> {
        self.run_command_wrapped(argv, extra, true)
    }

    fn run_command_wrapped(
        &self,
        argv: &[String],
        extra: &[(String, String)],
        build: bool,
    ) -> Result<bool> {
        let deadline = std::env::var("CIDR_RELEASE_DEADLINE")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(COMMAND_DEADLINE);
        let wrapped;
        let wrap = build && self.runtime.wraps(&self.repo);
        let argv = if wrap {
            wrapped = runtime_run_argv(argv);
            &wrapped
        } else {
            argv
        };
        let (program, arguments) = argv
            .split_first()
            .ok_or_else(|| refused("a release command is empty"))?;
        let mut command = Command::new(program);
        command
            .current_dir(&self.repo)
            .args(arguments)
            .env_clear()
            .envs(allowed_environment())
            .envs(extra.iter().cloned())
            .stdin(Stdio::null());
        if wrap {
            command.envs(self.runtime.extra_environment());
        }
        own_group(&mut command);
        let mut child = command
            .spawn()
            .map_err(|error| failed(format!("cannot run {program}: {error}")))?;
        let group = child.id();
        let limit = Instant::now() + Duration::from_secs(deadline);
        loop {
            if let Some(status) = child
                .try_wait()
                .map_err(|error| failed(format!("cannot wait for {program}: {error}")))?
            {
                // Whatever the command left running in its group goes with it (on Windows the tree of a finished
                // command is no longer reachable by its id).
                #[cfg(unix)]
                kill_group(group);
                return Ok(status.success());
            }
            if Instant::now() >= limit {
                kill_group(group);
                let _ = child.kill();
                let _ = child.wait();
                return Err(failed(format!(
                    "{program} ran longer than {deadline} seconds and was stopped"
                )));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// One transition (F14): every `CIDR_RELEASE_<X>` pair whose `<X>` is in [`TRANSITION_ALIASES`] also as
/// `CCID_RELEASE_<X>` with the same value, plus `CCID_RELEASE_KIND` naming the program's kind. Pairs
/// `environment()` did not build (its `PROGRAM` and `CIDR_BIN` lines included) get no alias, and no other
/// `CCID_` name is produced.
fn transition_aliases(pairs: &[(String, String)], library: bool) -> Vec<(String, String)> {
    let mut aliases: Vec<(String, String)> = pairs
        .iter()
        .filter_map(|(name, value)| {
            let suffix = name.strip_prefix("CIDR_RELEASE_")?;
            TRANSITION_ALIASES
                .contains(&suffix)
                .then(|| (format!("CCID_RELEASE_{suffix}"), value.clone()))
        })
        .collect();
    aliases.push((
        "CCID_RELEASE_KIND".into(),
        if library { "library" } else { "binary" }.into(),
    ));
    aliases
}

/// Whether a build command is wrapped in `ccid runtime-run`: the repository declares `[runtime]` and the host
/// running the command is unix. `runtime-run`, like the runtime itself, exists on unix only, so a leg on another
/// host runs its command unchanged; `unix` is `cfg!(unix)` of the cidr that runs it (a parameter for the tests).
fn wraps_build(repo: &Path, unix: bool) -> bool {
    unix && declares_runtime(repo)
}

/// Whether the repository's `.ci/ccid.toml` declares a `[runtime]` table: exactly the condition on which `job-run`
/// and `runtime-run` provision (a `[runtime]` without `tools` still gets its state, locks and fleet rules; a
/// `[toolchain]` without `[runtime]` is not read by either), so cidr's decision cannot drift from what ccid does.
/// A manifest that does not parse as TOML is not wrapped: the build runs as it always did, and ccid (which reads the
/// same file) reports a malformed manifest when it runs.
fn declares_runtime(repo: &Path) -> bool {
    let Ok(text) = fs::read_to_string(repo.join(".ci/ccid.toml")) else {
        return false;
    };
    let Ok(document) = text.parse::<toml::Table>() else {
        return false;
    };
    document.get("runtime").is_some_and(toml::Value::is_table)
}

/// The argv a wrapped build command runs: `ccid runtime-run --repo . -- <build argv...>`.
fn runtime_run_argv(argv: &[String]) -> Vec<String> {
    let mut wrapped = vec![
        "ccid".to_owned(),
        "runtime-run".to_owned(),
        "--repo".to_owned(),
        ".".to_owned(),
        "--".to_owned(),
    ];
    wrapped.extend(argv.iter().cloned());
    wrapped
}

/// The command leads a process group of its own (Unix), so that what it starts can be stopped with it.
#[cfg(unix)]
fn own_group(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    command.process_group(0);
}

#[cfg(not(unix))]
fn own_group(_command: &mut Command) {}

/// Stop every process of a process group.
#[cfg(unix)]
fn kill_group(group: u32) {
    let _ = Command::new("kill")
        .args(["-KILL", "--"])
        .arg(format!("-{group}"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Stop a command and everything it started (Windows: the tree under its id, while the command still runs).
#[cfg(not(unix))]
fn kill_group(pid: u32) {
    let _ = Command::new("taskkill")
        .args(["/T", "/F", "/PID"])
        .arg(pid.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// The variables a build, a leg or a seal command may see: the toolchain's and the locale's, nothing that carries a
/// secret. Everything else of the process environment is dropped (an allowlist, never a list of names to strip).
/// The channel copies are paths, no secret: a check the build runs (`ccid check`) reads fleet data from them to float
/// branch-tracking first-party git dependencies, and fails closed without them (cidr run 46).
/// `CI_CACHE_ROOT`, `CI_TOOLCHAIN_ROOT` (the runner's state and toolchains, so a wrapped build's
/// runtime is the one verify uses), `CI_TIMEOUT` (its lock wait, a number) and `CI_REPOSITORY_URL` (the URL
/// `job-run` keys the repository's state by, so `runtime-run` keys it the same way and not by the checkout's
/// `origin` text): runner paths, a number and a URL, no credential. `CCID_SCRATCH_ROOT` (the owner-only scratch root a
/// runner slot provides, a path) reaches the checks a build runs, so ccid's job scratch lands there and not under a
/// world-writable `/tmp`. `CCID_RUNTIME_PROVISIONED` (the publish host's provisioned runtimes, a path) reaches a wrapped
/// spool build, whose `ccid runtime-run` then uses only what is provisioned there.
const ALLOWED_NAMES: [&str; 24] = [
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "LANGUAGE",
    "TZ",
    "TERM",
    "TMPDIR",
    "TMP",
    "TEMP",
    "SOURCE_DATE_EPOCH",
    "CI",
    "CI_CACHE_ROOT",
    "CI_TOOLCHAIN_ROOT",
    "CI_TIMEOUT",
    "CI_REPOSITORY_URL",
    "CCID_SCRATCH_ROOT",
    "CCID_RUNTIME_PROVISIONED",
    "XDG_CACHE_HOME",
    "CIDR_CHANNEL_FILE",
    "CCID_CHANNEL_FILE",
    "CCID_FLEET_FILE",
];
const ALLOWED_PREFIXES: [&str; 6] = ["LC_", "CARGO_", "RUSTUP_", "RUST_", "RUSTC_", "NIX_"];

/// Whether a variable of the process environment is passed on to a command of the release.
pub fn allowed_name(name: &str) -> bool {
    let secret = super::forge::secret_name(name) || name == "NIX_CONFIG";
    !secret
        && (ALLOWED_NAMES.contains(&name)
            || name == "RUSTFLAGS"
            || ALLOWED_PREFIXES
                .iter()
                .any(|prefix| name.starts_with(prefix)))
}

/// The allowlisted part of this process's environment.
pub fn allowed_environment() -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    std::env::vars_os()
        .filter(|(name, _)| name.to_str().is_some_and(allowed_name))
        .collect()
}

/// Append `key=value` lines to the job's outputs (`$GITHUB_OUTPUT`), when the runner provides the file.
fn outputs(pairs: &[(&str, String)]) {
    let Some(path) = std::env::var_os("GITHUB_OUTPUT").filter(|path| !path.is_empty()) else {
        return;
    };
    if let Ok(mut file) = fs::OpenOptions::new().append(true).create(true).open(path) {
        for (key, value) in pairs {
            let _ = writeln!(file, "{key}={value}");
        }
    }
}

/// A version is released once: no release (draft or public) and no tag may carry it yet.
pub fn version_is_free(forge: &Forge, tag: &str) -> Result<()> {
    if forge.release(tag)?.is_some() {
        return Err(refused(format!(
            "release {tag} exists: a version is released once, raise the version for a new release"
        )));
    }
    if forge.tag_commit(tag)?.is_some() {
        return Err(refused(format!(
            "a tag {tag} exists already: a version is released once"
        )));
    }
    Ok(())
}

fn require_current(forge: &Forge, job: &Job) -> Result<()> {
    let head = forge.branch_head(BRANCH)?;
    if head == job.sha {
        Ok(())
    } else {
        Err(refused(format!(
            "source {} is no longer {BRANCH} (now {head}); the release is refused",
            job.sha
        )))
    }
}

/// Refuse a release that must not start: another source than main, a version already released, a red verdict.
pub fn preflight(job: &Job, forge: &Forge) -> Result<()> {
    // The public tag names the `release-sums/<tag>` status written at the end: a tag that cannot is refused now, not after
    // the release is public.
    binding::context(&job.public_tag())?;
    require_current(forge, job)?;
    version_is_free(forge, &job.public_tag())?;
    match forge.context_status(&job.sha, VERDICT)? {
        Some(StatusState::Failure | StatusState::Error) => Err(refused(format!(
            "the verdict of {} is red ({VERDICT}); a release is made of a green commit",
            job.sha
        ))),
        Some(_) => Ok(()),
        None => {
            eprintln!("cidr release: the commit has no {VERDICT} status (not red); the build command proves it");
            Ok(())
        }
    }
}

fn describe(job: &Job) -> String {
    format!(
        "{} {} ({} release) of {}",
        job.config.name,
        job.plan.version,
        job.plan.class,
        &job.sha[..12]
    )
}

// ---- build and upload --------------------------------------------------------------------------------------------

/// What `build` records beside the files it leaves, so that `upload` can tell what it is handed.
#[derive(serde::Serialize, serde::Deserialize)]
struct BuildInfo {
    program: String,
    version: String,
    commit: String,
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let bytes = fs::read(path)
        .map_err(|error| failed(format!("cannot read {}: {error}", path.display())))?;
    serde_json::from_slice(&bytes).map_err(|error| {
        refused(format!(
            "{} is not what cidr wrote: {error}",
            path.display()
        ))
    })
}

fn write_json<T: serde::Serialize>(path: &Path, value: &T) -> Result<()> {
    let mut text = serde_json::to_string_pretty(value)?;
    text.push('\n');
    fs::write(path, text)?;
    Ok(())
}

/// Run `tool <flag>` with `environment` and return its first line, trimmed; `None` when the tool is absent or fails.
fn tool_version_in(
    tool: &str,
    flag: &str,
    environment: &[(std::ffi::OsString, std::ffi::OsString)],
) -> Option<String> {
    let output = Command::new(tool)
        .arg(flag)
        .env_clear()
        .envs(environment.iter().cloned())
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text.lines().next()?.trim();
    (!line.is_empty()).then(|| line.to_owned())
}

/// The toolchain a library build runs with, recorded beside its packages for `promote` (and compared by `release
/// spool`): each tool only when present, and ccid's version when the build command starts with it. When the build is
/// wrapped in `ccid runtime-run` ([`wraps_build`]) the tools are probed through the same wrapper, so the record names
/// the runtime's tools that build the packages, not the host's; ccid itself is the wrapper and is probed directly.
pub fn toolchain_of(repo: &Path, build: &[String], runtime: &BuildRuntime) -> record::Toolchain {
    let mut environment = allowed_environment();
    environment.extend(runtime.extra_environment());
    toolchain_with(repo, build, runtime.wraps(repo), environment)
}

/// [`toolchain_of`] with the wrap decision and the environment named (tests).
fn toolchain_with(
    repo: &Path,
    build: &[String],
    wrapped: bool,
    environment: Vec<(std::ffi::OsString, std::ffi::OsString)>,
) -> record::Toolchain {
    let ccid = if build.first().map(String::as_str) == Some("ccid") {
        tool_version_in("ccid", "source-revision", &environment)
            .or_else(|| tool_version_in("ccid", "--version", &environment))
    } else {
        None
    };
    if wrapped {
        let mut found = versions_in_runtime(repo, &environment);
        return record::Toolchain {
            cargo: found.remove("cargo"),
            rustc: found.remove("rustc"),
            npm: found.remove("npm"),
            python: found.remove("python3"),
            ccid,
        };
    }
    record::Toolchain {
        cargo: tool_version_in("cargo", "--version", &environment),
        rustc: tool_version_in("rustc", "--version", &environment),
        npm: tool_version_in("npm", "--version", &environment),
        python: tool_version_in("python3", "--version", &environment),
        ccid,
    }
}

/// The probe [`versions_in_runtime`] runs inside `ccid runtime-run`: one `<tool>\t<first line>` per tool whose
/// `--version` succeeds, nothing for one that is absent or fails (as [`tool_version`]).
/// Only sh builtins: the runtime's PATH may hold no coreutils (a NixOS runner's /usr/bin holds only env), so the first
/// line is cut by parameter expansion, not `head`.
const RUNTIME_PROBE: &str = r#"for tool in cargo rustc npm python3; do
  if version=$("$tool" --version 2>/dev/null); then
    printf '%s\t%s\n' "$tool" "${version%%
*}"
  fi
done"#;

/// `cargo`, `rustc`, `npm` and `python3` versions as the wrapped build sees them: one `ccid runtime-run` of
/// [`RUNTIME_PROBE`] in the repository (a single extra runtime preparation). A failed run names no tool.
fn versions_in_runtime(
    repo: &Path,
    environment: &[(std::ffi::OsString, std::ffi::OsString)],
) -> std::collections::BTreeMap<String, String> {
    let argv = runtime_run_argv(&["sh".into(), "-c".into(), RUNTIME_PROBE.into()]);
    let Some((program, arguments)) = argv.split_first() else {
        return Default::default();
    };
    let Ok(output) = Command::new(program)
        .args(arguments)
        .current_dir(repo)
        .env_clear()
        .envs(environment.iter().cloned())
        .stdin(Stdio::null())
        .output()
    else {
        return Default::default();
    };
    if !output.status.success() {
        return Default::default();
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let (tool, version) = line.split_once('\t')?;
            let version = version.trim();
            (!version.is_empty()).then(|| (tool.to_owned(), version.to_owned()))
        })
        .collect()
}

/// Write the toolchain file a library build leaves beside its packages (draft-only, like a scratch file).
fn write_toolchain(dir: &Path, toolchain: &record::Toolchain) -> Result<()> {
    let mut text = serde_json::to_string_pretty(toolchain)?;
    text.push('\n');
    fs::write(dir.join(TOOLCHAIN_FILE), text)?;
    Ok(())
}

/// Read the toolchain file a library build left; a missing or malformed one is refused, naming the file.
pub fn read_toolchain(dir: &Path) -> Result<record::Toolchain> {
    let path = dir.join(TOOLCHAIN_FILE);
    let bytes = fs::read(&path).map_err(|error| {
        refused(format!(
            "the build left no readable {TOOLCHAIN_FILE} ({}): {error}",
            path.display()
        ))
    })?;
    serde_json::from_slice(&bytes).map_err(|error| {
        refused(format!(
            "{TOOLCHAIN_FILE} is not a toolchain record: {error}"
        ))
    })
}

fn collect(dir: &Path) -> Result<BTreeMap<String, PathBuf>> {
    let names = snapshot(dir)?;
    if names.is_empty() {
        return Err(refused(format!(
            "the build command left no file in {}: a release is made of the files it leaves in $CIDR_RELEASE_DIR",
            dir.display()
        )));
    }
    if names.contains_key(SUMS) {
        return Err(refused(format!(
            "the build left a {SUMS}: cidr writes that file itself"
        )));
    }
    if names.contains_key(RECORD) {
        return Err(refused(format!(
            "the build left a {RECORD}: cidr writes that file itself when the release is promoted"
        )));
    }
    if let Some(name) = names.keys().find(|name| is_marker(name)) {
        return Err(refused(format!(
            "the build left {name}: names of the form leg-<os>.done belong to the legs"
        )));
    }
    Ok(names
        .into_keys()
        .map(|name| {
            let path = dir.join(&name);
            (name, path)
        })
        .collect())
}

/// The files a library build must leave and may leave: exactly the declared package files (with the version put
/// in), plus cidr's own toolchain file beside them. A missing or an extra file is refused.
pub fn library_files(job: &Job) -> Result<Vec<String>> {
    let version = job.plan.version.to_string();
    let mut out: Vec<String> = job
        .config
        .packages
        .iter()
        .map(|package| package_file(&package.file, &version))
        .collect();
    if job.config.packages.iter().any(|p| p.registry == "aur") {
        // The AUR's recipe sits beside its sources as PKGBUILD and .SRCINFO in the spool; in the release the
        // declared file names are the assets, so nothing extra is expected here.
    }
    out.push(TOOLCHAIN_FILE.to_owned());
    Ok(out)
}

/// [`library_files`]' check on what `collect` found: exactly the declared package files and the toolchain file.
fn require_library_files(job: &Job, files: &BTreeMap<String, PathBuf>) -> Result<()> {
    let expected = library_files(job)?;
    for name in &expected {
        if name != TOOLCHAIN_FILE && !files.contains_key(name) {
            return Err(refused(format!(
                "the build left no {name}, a package file this library release holds: a missing package file is refused"
            )));
        }
    }
    for name in files.keys() {
        if !expected.contains(name) {
            return Err(refused(format!(
                "the build left {name}, which this library release does not hold: the assets are exactly the declared package files, plus {SUMS} and {RECORD}"
            )));
        }
    }
    Ok(())
}

/// The platforms of the plan are resolved before anything is built (`Job::load`); what the build must leave is every asset
/// of a platform that no leg produces: an OS with a leg gets its asset from the leg (or the build), the others only from
/// the build, so a build that forgets one is refused here, before anything reaches the forge.
fn require_built_assets(job: &Job, files: &BTreeMap<String, PathBuf>) -> Result<()> {
    if job.config.library {
        return require_library_files(job, files);
    }
    for platform in &job.plan.platforms {
        if job.config.legs.contains_key(super::os_of(platform)) {
            continue;
        }
        for name in artifacts_of(job, platform)? {
            if !files.contains_key(&name) {
                return Err(refused(format!(
                    "the build left no {name}, the asset of the {platform} platform of this release, and no leg produces that platform"
                )));
            }
        }
    }
    Ok(())
}

/// `cidr release build --out DIR`: the program's build command, with no forge and no token. The files it leaves are
/// `DIR/files`, their sums `DIR/files.sums`, what they were built from `DIR/build.json`; `upload` is the step that
/// takes them to the forge.
pub fn build(repo: &Path, program: Option<&str>, out: &Path) -> Result<ExitCode> {
    Ok(if build_files(repo, program, out)? {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    })
}

/// [`build`] for a caller that is not the command line: `true` when the build command passed and left its files.
pub fn build_files(repo: &Path, program: Option<&str>, out: &Path) -> Result<bool> {
    build_files_with(repo, program, out, BuildRuntime::Wrap)
}

/// [`build_files`] with the runtime the build meets named (the publish host's spool: [`spool_runtime`]).
pub fn build_files_with(
    repo: &Path,
    program: Option<&str>,
    out: &Path,
    runtime: BuildRuntime,
) -> Result<bool> {
    require_tokenless()?;
    let mut job = Job::load(repo, program, None)?;
    job.runtime = runtime;
    eprintln!("cidr release: {}", describe(&job));
    if out.exists() && fs::read_dir(out)?.next().is_some() {
        return Err(refused(format!(
            "{} is not empty: a build starts from nothing",
            out.display()
        )));
    }
    let files_dir = out.join("files");
    fs::create_dir_all(&files_dir)?;
    let extra = job.environment(&files_dir);
    // A library's toolchain is taken before its build runs, as the build sees it (inside the runtime when the build
    // is wrapped), so the record can name it.
    let toolchain = job
        .config
        .library
        .then(|| toolchain_of(&job.repo, &job.config.build, &job.runtime));
    if !job.run_build_command(&job.config.build, &extra)? {
        return Ok(false);
    }
    if let Some(toolchain) = &toolchain {
        write_toolchain(&files_dir, toolchain)?;
    }
    let files = collect(&files_dir)?;
    require_built_assets(&job, &files)?;
    fs::write(out.join("files.sums"), sums_text(&snapshot(&files_dir)?))?;
    write_json(
        &out.join("build.json"),
        &BuildInfo {
            program: job.config.name.clone(),
            version: job.plan.version.to_string(),
            commit: job.sha.clone(),
        },
    )?;
    eprintln!(
        "cidr release: {} files built into {}",
        files.len(),
        out.display()
    );
    Ok(true)
}

/// The files of a build directory, after checking that they are what `build` left: the commit, the program and the
/// version it was built for, and exactly the files and sums it recorded.
fn checked_build(job: &Job, from: &Path) -> Result<BTreeMap<String, PathBuf>> {
    let info: BuildInfo = read_json(&from.join("build.json"))?;
    if info.commit != job.sha
        || info.program != job.config.name
        || info.version != job.plan.version.to_string()
    {
        return Err(refused(format!(
            "{} was built for {} {} at {}, not for {} {} at {}",
            from.display(),
            info.program,
            info.version,
            info.commit,
            job.config.name,
            job.plan.version,
            job.sha
        )));
    }
    let files_dir = from.join("files");
    let held = sums_text(&snapshot(&files_dir)?);
    let recorded = fs::read_to_string(from.join("files.sums"))
        .map_err(|error| failed(format!("cannot read the sums of the build: {error}")))?;
    if held != recorded {
        return Err(refused(format!(
            "the files in {} are not the files the build recorded (changed, added or removed since)",
            files_dir.display()
        )));
    }
    let files = collect(&files_dir)?;
    require_built_assets(job, &files)?;
    Ok(files)
}

/// `cidr release upload --from DIR`: preflight, then the draft with every file of a build, size-checked and resumable.
/// The only code that runs here is cidr's own, on files whose sums it has checked.
pub fn upload(repo: &Path, program: Option<&str>, from: &Path, forge: &Forge) -> Result<ExitCode> {
    let job = Job::load(repo, program, None)?;
    let files = checked_build(&job, from)?;
    eprintln!("cidr release: {}", describe(&job));
    preflight(&job, forge)?;
    let mut draft = forge.ensure_draft(
        &job.config.draft_prefix(),
        &job.sha,
        &job.title(),
        &job.notes()?,
    )?;
    settle_existing(&mut draft, &files, &job.config)?;
    draft.upload_missing(&files)?;
    for (name, path) in &files {
        let size = fs::metadata(path)?.len();
        // A manifest or a receipt the legs added to may legitimately differ in size (settle_existing judged it).
        let evolves = job.config.manifests.contains(name) || job.config.is_receipt(name);
        let held = draft.release().file(name).map(|file| file.size);
        if held != Some(size) && !(evolves && held.is_some()) {
            return Err(refused(format!(
                "the draft does not hold {name} as it should"
            )));
        }
    }
    eprintln!(
        "cidr release: {} files in the draft {}; platform legs: {}",
        files.len(),
        draft.release().tag,
        if job.plan.legs.is_empty() {
            "none".to_owned()
        } else {
            job.plan.legs.join(", ")
        }
    );
    outputs(&[
        ("released", "true".into()),
        ("legs", job.plan.legs.join(" ")),
        ("version", job.plan.version.to_string()),
        // The public tag the release will carry: the one rule (`v<version>`, or `<product>-v<version>`) lives here, and a
        // later job (the hand-off to the publication unit) takes the tag as it is instead of deriving it again.
        ("tag", job.public_tag()),
        ("class", job.plan.class.to_string()),
    ]);
    Ok(ExitCode::SUCCESS)
}

// ---- legs ------------------------------------------------------------------------------------------------------
//
// A leg is three steps on its label. `leg fetch` and `leg put` are cidr's own code and hold the token; `leg run` runs
// the repository's command and holds none: it finds the draft's files in `$CIDR_RELEASE_IN`, leaves what it makes in
// `$CIDR_RELEASE_DIR`, and cidr delivers that.

/// The name of the file a finished leg leaves in the draft: promotion refuses a release whose declared leg has not left it.
pub fn marker_name(os: &str) -> String {
    format!("leg-{os}.done")
}

pub fn is_marker(name: &str) -> bool {
    name.strip_prefix("leg-")
        .and_then(|rest| rest.strip_suffix(".done"))
        .is_some_and(|os| !os.is_empty())
}

fn marker_text(os: &str, sha: &str) -> String {
    format!("{{\"leg\":\"{os}\",\"commit\":\"{sha}\"}}\n")
}

#[derive(serde::Serialize, serde::Deserialize)]
struct LegInfo {
    os: String,
    commit: String,
    /// The version holds no platform of this OS: nothing to do in the next steps.
    skip: bool,
}

fn leg_info(work: &Path, job: &Job, os: &str) -> Result<LegInfo> {
    let info: LegInfo = read_json(&work.join("leg.json"))?;
    if info.os != os || info.commit != job.sha {
        return Err(refused(format!(
            "{} was staged for the {} leg at {}, not for {os} at {}",
            work.display(),
            info.os,
            info.commit,
            job.sha
        )));
    }
    Ok(info)
}

fn leg_command(job: &Job, os: &str) -> Result<Vec<String>> {
    if job.config.library {
        return Err(refused(format!(
            "library program {} has no legs: a library is one build with no platform legs",
            job.config.name
        )));
    }
    job.config
        .legs
        .get(os)
        .cloned()
        .ok_or_else(|| refused(format!("the program declares no {os} leg")))
}

/// `cidr release leg fetch <os> --work DIR`: the draft's files into `DIR/in`, an empty `DIR/out`.
pub fn leg_fetch(
    repo: &Path,
    program: Option<&str>,
    os: &str,
    work: &Path,
    forge: &Forge,
) -> Result<ExitCode> {
    let job = Job::load(repo, program, None)?;
    leg_command(&job, os)?;
    fs::create_dir_all(work)?;
    if !job.plan.legs.contains(&os) {
        eprintln!(
            "cidr release: {} is a {} release: it has no {os} leg",
            job.plan.version, job.plan.class
        );
        write_json(
            &work.join("leg.json"),
            &LegInfo {
                os: os.into(),
                commit: job.sha.clone(),
                skip: true,
            },
        )?;
        return Ok(ExitCode::SUCCESS);
    }
    let draft = forge
        .draft(&job.config.draft_prefix(), &job.sha)?
        .ok_or_else(|| {
            refused(format!(
                "there is no draft {}: the release run has not left one",
                job.draft_tag()
            ))
        })?;
    draft.require_draft()?;
    require_current(forge, &job)?;
    for sub in ["in", "out"] {
        let dir = work.join(sub);
        if dir.exists() && fs::read_dir(&dir)?.next().is_some() {
            return Err(refused(format!("{} is not empty", dir.display())));
        }
        fs::create_dir_all(&dir)?;
    }
    draft.fetch_all(&work.join("in"))?;
    write_json(
        &work.join("leg.json"),
        &LegInfo {
            os: os.into(),
            commit: job.sha.clone(),
            skip: false,
        },
    )?;
    Ok(ExitCode::SUCCESS)
}

/// `cidr release leg run <os> --work DIR`: the declared leg command, with no token. It reads `$CIDR_RELEASE_IN`, writes
/// `$CIDR_RELEASE_DIR`.
pub fn leg_run(repo: &Path, program: Option<&str>, os: &str, work: &Path) -> Result<ExitCode> {
    require_tokenless()?;
    let job = Job::load(repo, program, None)?;
    let argv = leg_command(&job, os)?;
    let info = leg_info(work, &job, os)?;
    if info.skip {
        return Ok(ExitCode::SUCCESS);
    }
    let mut extra = job.environment(&work.join("out"));
    extra.push((
        "CIDR_RELEASE_IN".into(),
        work.join("in").display().to_string(),
    ));
    if !job.run_build_command(&argv, &extra)? {
        return Ok(ExitCode::from(1));
    }
    fs::write(work.join("ran.ok"), marker_text(os, &job.sha))?;
    Ok(ExitCode::SUCCESS)
}

/// `cidr release leg put <os> --work DIR`: what the leg left in `DIR/out` into the draft, then the leg's marker. A leg
/// adds files and replaces its receipts and the declared manifests; it never replaces a built file.
pub fn leg_put(
    repo: &Path,
    program: Option<&str>,
    os: &str,
    work: &Path,
    forge: &Forge,
) -> Result<ExitCode> {
    let job = Job::load(repo, program, None)?;
    leg_command(&job, os)?;
    let info = leg_info(work, &job, os)?;
    if info.skip {
        return Ok(ExitCode::SUCCESS);
    }
    let expected = marker_text(os, &job.sha);
    if fs::read_to_string(work.join("ran.ok")).ok().as_deref() != Some(expected.as_str()) {
        return Err(refused(format!(
            "the {os} leg has not run successfully in {}: nothing is delivered",
            work.display()
        )));
    }
    let out = work.join("out");
    let files = snapshot(&out)?;
    let mut draft = forge
        .draft(&job.config.draft_prefix(), &job.sha)?
        .ok_or_else(|| refused(format!("there is no draft {}", job.draft_tag())))?;
    draft.require_draft()?;
    for name in files.keys() {
        if name == SUMS || is_marker(name) {
            return Err(refused(format!(
                "the {os} leg left {name}, a name cidr keeps for itself"
            )));
        }
        let evidence = job.config.is_receipt(name) || job.config.manifests.contains(name);
        if draft.release().file(name).is_some() && !evidence {
            return Err(refused(format!(
                "the {os} leg left {name}, which the draft holds already: a leg adds files and replaces its receipts and the manifests, nothing else"
            )));
        }
    }
    for name in files.keys() {
        let outcome = draft.put(&out.join(name))?;
        println!("{name}: {outcome:?}");
    }
    let marker = work.join(marker_name(os));
    fs::write(&marker, &expected)?;
    draft.put(&marker)?;
    Ok(ExitCode::SUCCESS)
}

/// What a seal command may have changed: nothing but the declared manifests (and the sums file).
pub fn verify_seal(
    before: &BTreeMap<String, String>,
    after: &BTreeMap<String, String>,
    manifests: &[String],
) -> Result<()> {
    let free = |name: &str| name == SUMS || manifests.iter().any(|m| m == name);
    for (name, sha) in before {
        match after.get(name) {
            Some(now) if now == sha => {}
            Some(_) if free(name) => {}
            Some(_) => {
                return Err(refused(format!(
                    "the seal changed {name}: it may replace the declared manifests only"
                )))
            }
            // The checksum file is derived again by cidr; any other file stays.
            None if name == SUMS => {}
            None => {
                return Err(refused(format!(
                    "the seal removed {name}: a release loses no file"
                )))
            }
        }
    }
    for name in after.keys() {
        if !before.contains_key(name) && !free(name) {
            return Err(refused(format!(
                "the seal added {name}, which is not a declared manifest"
            )));
        }
    }
    Ok(())
}

// ---- promote ---------------------------------------------------------------------------------------------------
//
// Promotion is three steps. `stage` (token) checks that every declared leg delivered and downloads the draft; `seal`
// (no token) runs the repository's seal command on the download; `promote` (token) writes the manifests and
// `SHA256SUMS` and renames the draft to its public tag.

#[derive(serde::Serialize, serde::Deserialize)]
struct Staged {
    /// The public release exists already: the next steps do nothing.
    public: bool,
    /// The sha256 of every downloaded file, as the draft held it.
    before: BTreeMap<String, String>,
    commit: String,
    /// The legs whose markers `stage` found, naming this commit: a `promote` that failed after it removed the markers
    /// can be run again without running the legs again.
    #[serde(default)]
    legs_verified: Vec<String>,
}

fn staged(work: &Path, job: &Job) -> Result<Staged> {
    let staged: Staged = read_json(&work.join("staged.json"))?;
    if staged.commit != job.sha {
        return Err(refused(format!(
            "{} was staged at {}, not at {}",
            work.display(),
            staged.commit,
            job.sha
        )));
    }
    Ok(staged)
}

/// The assets a user installs on `platform` in this release.
fn artifacts_of(job: &Job, platform: &str) -> Result<Vec<String>> {
    let entries = job.config.artifacts.get(platform).ok_or_else(|| {
        refused(format!(
            "program {}: artifacts names no asset for the platform {platform}",
            job.config.name
        ))
    })?;
    Ok(entries
        .iter()
        .map(|entry| entry_name(entry, &job.plan.version.to_string()))
        .collect())
}

/// Every declared leg has left its marker in the draft, naming this commit. A marker that is gone is accepted only for a
/// leg that `stage` verified (`verified`): promotion removes the markers just before it publishes. Returns the legs seen.
fn require_legs(
    draft: &cidf::draft::Draft<'_>,
    job: &Job,
    verified: &[String],
) -> Result<Vec<String>> {
    let mut seen = Vec::new();
    for os in &job.plan.legs {
        let name = marker_name(os);
        let Some(file) = draft.release().file(&name) else {
            if verified.contains(&(*os).to_owned()) {
                seen.push((*os).to_owned());
                continue;
            }
            return Err(refused(format!(
                "the {os} leg has not delivered its files: nothing is promoted until every declared leg has run (cidr release leg fetch, run and put)"
            )));
        };
        if draft.download(file)? != marker_text(os, &job.sha).as_bytes() {
            return Err(refused(format!(
                "the marker {name} does not name this commit: the {os} leg ran for another run"
            )));
        }
        seen.push((*os).to_owned());
    }
    Ok(seen)
}

fn verify_public(
    forge: &Forge,
    job: &Job,
    public: &str,
    release: &cidf::ReleaseInfo,
) -> Result<Vec<u8>> {
    if release.draft {
        return Err(refused(format!(
            "release {public} is a draft of another run; nothing is promoted"
        )));
    }
    check_public(forge, job, public)?;
    cidf::draft::no_duplicates(release)?;
    let work = tempfile::tempdir()?;
    for file in &release.files {
        fs::write(work.path().join(&file.name), forge.download(file)?)?;
    }
    let held = snapshot(work.path())?;
    let expected = sums_text(&held);
    let sums = fs::read(work.path().join(SUMS)).unwrap_or_default();
    if sums != expected.as_bytes() {
        return Err(refused(format!(
            "the {SUMS} of {public} does not cover its files"
        )));
    }
    if job.config.library {
        // A repeat must still hold exactly the declared package files.
        let names: Vec<String> = release.files.iter().map(|f| f.name.clone()).collect();
        for name in library_files(job)? {
            if name != TOOLCHAIN_FILE && !names.contains(&name) {
                return Err(refused(format!(
                    "the public release {public} does not hold {name}, a package file of this library release"
                )));
            }
        }
        for name in &names {
            if name != SUMS
                && name != RECORD
                && !library_files(job)?.iter().any(|expected| expected == name)
            {
                return Err(refused(format!(
                    "the public release {public} holds {name}, which this library release does not"
                )));
            }
        }
    }
    Ok(sums)
}

/// Record the digest of the public release's `SHA256SUMS` as the commit status `release-sums` of the released commit
/// (once; a conflicting status stops the command). The units that read the release later require it.
fn bind(forge: &Forge, job: &Job, public: &str, sums: &[u8]) -> Result<()> {
    let url = format!(
        "{}/{}/{}/releases/tag/{public}",
        forge.base(),
        forge.repo.owner,
        forge.repo.name
    );
    let context = binding::context(public)?;
    match binding::record(&*forge.api, &forge.repo, &job.sha, public, sums, Some(url))? {
        binding::Recorded::Written => eprintln!(
            "cidr release: recorded {context} on {} for {public}",
            job.sha
        ),
        binding::Recorded::Unchanged => {
            eprintln!("cidr release: {context} on {} says so already", job.sha)
        }
    }
    Ok(())
}

/// The bytes of the public release's `SHA256SUMS`, read back from the forge.
fn public_sums(forge: &Forge, public: &str) -> Result<Vec<u8>> {
    let release = forge
        .release(public)?
        .ok_or_else(|| refused(format!("release {public} is not there")))?;
    let file = release
        .file(SUMS)
        .ok_or_else(|| refused(format!("release {public} holds no {SUMS}")))?;
    forge.download(file)
}

/// `cidr release stage --work DIR`: check that every declared leg delivered, and download the draft into `DIR/draft`
/// (without the legs' markers and the scratch files, which only the legs needed).
pub fn stage(repo: &Path, program: Option<&str>, work: &Path, forge: &Forge) -> Result<ExitCode> {
    let job = Job::load(repo, program, None)?;
    let public = job.public_tag();
    eprintln!("cidr release: staging {}", describe(&job));
    require_current(forge, &job)?;
    fs::create_dir_all(work)?;
    if let Some(release) = forge.release(&public)? {
        verify_public(forge, &job, &public, &release)?;
        eprintln!("cidr release: {public} is public already");
        write_json(
            &work.join("staged.json"),
            &Staged {
                public: true,
                before: BTreeMap::new(),
                commit: job.sha.clone(),
                legs_verified: Vec::new(),
            },
        )?;
        return Ok(ExitCode::SUCCESS);
    }
    let draft = forge
        .draft(&job.config.draft_prefix(), &job.sha)?
        .ok_or_else(|| {
            refused(format!(
                "there is no release {} to promote",
                job.draft_tag()
            ))
        })?;
    draft.require_draft()?;
    let legs_verified = require_legs(&draft, &job, &[])?;
    for platform in &job.plan.platforms {
        for name in artifacts_of(&job, platform)? {
            if draft.release().file(&name).is_none() {
                return Err(refused(format!(
                    "the draft does not hold {name}, the asset of the {platform} platform of this release: nothing is promoted"
                )));
            }
        }
    }
    if job.config.library {
        // The draft must hold exactly the declared package files and the toolchain file, nothing else.
        let held: Vec<&str> = draft
            .release()
            .files
            .iter()
            .map(|file| file.name.as_str())
            .collect();
        for name in library_files(&job)? {
            if !held.contains(&name.as_str()) {
                return Err(refused(format!(
                    "the draft does not hold {name}, a package file of this library release: nothing is promoted"
                )));
            }
        }
        for name in &held {
            if !library_files(&job)?
                .iter()
                .any(|expected| expected == *name)
            {
                return Err(refused(format!(
                    "the draft holds {name}, which this library release does not: the assets are exactly the declared package files"
                )));
            }
        }
    }
    let dir = work.join("draft");
    if dir.exists() && fs::read_dir(&dir)?.next().is_some() {
        return Err(refused(format!("{} is not empty", dir.display())));
    }
    fs::create_dir_all(&dir)?;
    for file in &draft.release().files {
        // The record is cidr's own and is written again by `promote`; the seal never sees it. A library's toolchain
        // file is fetched too (it is scratch, but `promote` reads the toolchain from it).
        if is_marker(&file.name)
            || (job.config.is_scratch(&file.name) && file.name != TOOLCHAIN_FILE)
            || file.name == RECORD
        {
            continue;
        }
        draft.fetch(&file.name, &dir.join(&file.name))?;
    }
    write_json(
        &work.join("staged.json"),
        &Staged {
            public: false,
            before: snapshot(&dir)?,
            commit: job.sha.clone(),
            legs_verified,
        },
    )?;
    Ok(ExitCode::SUCCESS)
}

/// `cidr release seal --work DIR`: the declared seal command on the staged draft, with no token. It may change the
/// declared manifests and nothing else.
pub fn seal(repo: &Path, program: Option<&str>, work: &Path) -> Result<ExitCode> {
    require_tokenless()?;
    let job = Job::load(repo, program, None)?;
    let staged = staged(work, &job)?;
    if staged.public {
        return Ok(ExitCode::SUCCESS);
    }
    let dir = work.join("draft");
    if let Some(argv) = &job.config.seal {
        let extra = job.environment(&dir);
        if !job.run_command(argv, &extra)? {
            eprintln!("cidr release: the seal refused the draft; nothing is promoted");
            return Ok(ExitCode::from(1));
        }
    }
    verify_seal(&staged.before, &snapshot(&dir)?, &job.config.manifests)?;
    fs::write(work.join("sealed.ok"), marker_text("seal", &job.sha))?;
    Ok(ExitCode::SUCCESS)
}

/// `cidr release promote [--work DIR]`: the staged and sealed draft becomes the public release `v<version>`. A repeat,
/// when the public release exists, verifies its `SHA256SUMS` and releases nothing again.
pub fn promote(
    repo: &Path,
    program: Option<&str>,
    work: Option<&Path>,
    forge: &Forge,
) -> Result<ExitCode> {
    let job = Job::load(repo, program, None)?;
    let public = job.public_tag();
    binding::context(&public)?;
    eprintln!("cidr release: promoting {}", describe(&job));
    require_current(forge, &job)?;
    if let Some(release) = forge.release(&public)? {
        // A repeat: it must be this commit's, public and complete.
        let sums = verify_public(forge, &job, &public, &release)?;
        eprintln!("cidr release: {public} is public already");
        // A start that stopped between the publication and the status finishes here; one that finished changes nothing.
        bind(forge, &job, &public, &sums)?;
        return Ok(ExitCode::SUCCESS);
    }
    let work = work.ok_or_else(|| {
        refused("promote needs the staged and sealed directory of this release: --work DIR")
    })?;
    let staged = staged(work, &job)?;
    if staged.public {
        return Err(refused(format!(
            "{} was staged when {public} was public, and it is not now",
            work.display()
        )));
    }
    if fs::read_to_string(work.join("sealed.ok")).ok().as_deref()
        != Some(marker_text("seal", &job.sha).as_str())
    {
        return Err(refused(format!(
            "{} has not been sealed: run cidr release seal first",
            work.display()
        )));
    }
    let dir = work.join("draft");
    let mut draft = forge
        .draft(&job.config.draft_prefix(), &job.sha)?
        .ok_or_else(|| {
            refused(format!(
                "there is no release {} to promote",
                job.draft_tag()
            ))
        })?;
    draft.require_draft()?;
    require_legs(&draft, &job, &staged.legs_verified)?;
    let before = staged.before;
    let after = snapshot(&dir)?;
    verify_seal(&before, &after, &job.config.manifests)?;
    for name in &job.config.manifests {
        if after.contains_key(name) && before.get(name) != after.get(name) {
            eprintln!(
                "cidr release: the draft's {name} is not what its evidence says; replacing it"
            );
            draft.put(&dir.join(name))?;
        }
    }
    // The record of the release: every file as it is now, and the asset of every platform of the plan. A
    // library's toolchain file is draft-only: it feeds the record's toolchain and is not an asset.
    let mut files = record::Files::new();
    for (name, sha) in &after {
        if name != SUMS && name != RECORD && !(job.config.library && name == TOOLCHAIN_FILE) {
            files.insert(
                name.clone(),
                (fs::metadata(dir.join(name))?.len(), sha.clone()),
            );
        }
    }
    for platform in &job.plan.platforms {
        artifacts_of(&job, platform)?;
    }
    let repository = format!("{}/{}", forge.repo.owner, forge.repo.name);
    let toolchain = if job.config.library {
        read_toolchain(&dir)?
    } else {
        record::Toolchain::default()
    };
    let release_record = record::build_with_toolchain(
        &job.config,
        &job.plan,
        &job.sha,
        forge.base(),
        &repository,
        &files,
        toolchain,
    )?;
    fs::write(dir.join(RECORD), release_record.to_json()?)?;
    draft.put(&dir.join(RECORD))?;
    let after = snapshot(&dir)?;
    // The checksum file covers every file as it is now, so it comes last. A library's toolchain file is not
    // covered: it leaves the draft with the scratch files before the release is public.
    let sums_map: BTreeMap<String, String> = after
        .iter()
        .filter(|(name, _)| !(job.config.library && *name == TOOLCHAIN_FILE))
        .map(|(name, sha)| (name.clone(), sha.clone()))
        .collect();
    let sums = sums_text(&sums_map);
    let sums_path = dir.join(SUMS);
    fs::write(&sums_path, &sums)?;
    let current = draft::sha256_file(&sums_path)?;
    if before.get(SUMS) != Some(&current) {
        eprintln!("cidr release: writing {SUMS}");
        draft.put(&sums_path)?;
    }
    draft.reload()?;
    let mut expected: BTreeMap<String, u64> = BTreeMap::new();
    for name in after.keys().chain([&SUMS.to_owned()]) {
        // A library's toolchain file is draft-only: it fed the record and leaves with the scratch files.
        if job.config.library && name == TOOLCHAIN_FILE {
            continue;
        }
        expected.insert(name.clone(), fs::metadata(dir.join(name))?.len());
    }
    // The legs' markers and the scratch files are in the draft, and not in the release.
    let leaves = |name: &str| is_marker(name) || job.config.is_scratch(name);
    let held: BTreeMap<String, u64> = draft
        .release()
        .files
        .iter()
        .filter(|file| !leaves(&file.name))
        .map(|file| (file.name.clone(), file.size))
        .collect();
    if held != expected {
        return Err(refused(
            "the draft does not hold exactly the sealed files; nothing is promoted",
        ));
    }
    version_is_free(forge, &public)?;
    require_current(forge, &job)?;
    let going: Vec<String> = draft
        .release()
        .files
        .iter()
        .map(|file| file.name.clone())
        .filter(|name| leaves(name))
        .collect();
    for name in &going {
        eprintln!("cidr release: removing {name} from the draft");
        draft.delete_file(name)?;
    }
    draft.publish(&public, &job.plan.version.to_string(), &job.notes()?)?;
    check_public(forge, &job, &public)?;
    eprintln!("cidr release: promoted {} as {public}", job.draft_tag());
    // What the forge now serves as SHA256SUMS must be what this run wrote: that is the digest the status records.
    let served = public_sums(forge, &public)?;
    if served != sums.as_bytes() {
        return Err(refused(format!(
            "the {SUMS} that {public} serves is not the one this run wrote; no {} status is recorded",
            binding::CONTEXT_PREFIX
        )));
    }
    bind(forge, &job, &public, &served)?;
    Ok(ExitCode::SUCCESS)
}

/// The public release `tag` is public and its tag names this commit.
fn check_public(forge: &Forge, job: &Job, tag: &str) -> Result<()> {
    let release = forge
        .release(tag)?
        .ok_or_else(|| refused(format!("release {tag} is not there")))?;
    if release.draft {
        return Err(refused(format!("release {tag} is still a draft")));
    }
    match forge.tag_commit(tag)? {
        Some(commit) if commit == job.sha => Ok(()),
        Some(commit) => Err(refused(format!(
            "the tag {tag} names {commit}, not {}",
            job.sha
        ))),
        None => Err(refused(format!("the tag {tag} does not exist"))),
    }
}

// ---- the commands for scripts ----------------------------------------------------------------------------------

/// `cidr release preflight`.
pub fn preflight_command(
    repo: &Path,
    program: Option<&str>,
    commit: Option<&str>,
    forge: &Forge,
) -> Result<ExitCode> {
    let job = Job::load(repo, program, commit)?;
    preflight(&job, forge)?;
    if job.config.library {
        println!("{} may proceed. It has no platforms.", describe(&job));
    } else {
        println!(
            "{} may proceed. Platforms: {}.",
            describe(&job),
            job.plan.platforms.join(" ")
        );
    }
    Ok(ExitCode::SUCCESS)
}

/// `cidr release put FILE...`: files into the draft of the commit, added or replaced (a draft only).
pub fn put(
    repo: &Path,
    program: Option<&str>,
    commit: Option<&str>,
    files: &[PathBuf],
    forge: &Forge,
) -> Result<ExitCode> {
    let job = Job::load(repo, program, commit)?;
    let mut draft = forge
        .draft(&job.config.draft_prefix(), &job.sha)?
        .ok_or_else(|| refused(format!("there is no draft {}", job.draft_tag())))?;
    for file in files {
        if file.file_name().and_then(|name| name.to_str()) == Some(SUMS) {
            return Err(refused(format!(
                "{SUMS} is written by cidr release promote"
            )));
        }
        let outcome = draft.put(file)?;
        println!("{}: {outcome:?}", file.display());
    }
    Ok(ExitCode::SUCCESS)
}

/// `cidr release fetch NAME... --into DIR` (no names: every file).
pub fn fetch(
    repo: &Path,
    program: Option<&str>,
    commit: Option<&str>,
    names: &[String],
    into: &Path,
    forge: &Forge,
) -> Result<ExitCode> {
    let job = Job::load(repo, program, commit)?;
    let draft = forge
        .draft(&job.config.draft_prefix(), &job.sha)?
        .ok_or_else(|| refused(format!("there is no release {}", job.draft_tag())))?;
    fs::create_dir_all(into)?;
    if names.is_empty() {
        draft.fetch_all(into)?;
    }
    for name in names {
        if !super::plain_asset_name(name) {
            return Err(refused(format!("{name:?} is not a file name")));
        }
        draft.fetch(name, &into.join(name))?;
    }
    Ok(ExitCode::SUCCESS)
}

/// `cidr release discard`: delete the draft of the commit (never a public release).
pub fn discard(
    repo: &Path,
    program: Option<&str>,
    commit: Option<&str>,
    forge: &Forge,
) -> Result<ExitCode> {
    let job = Job::load(repo, program, commit)?;
    match forge.draft(&job.config.draft_prefix(), &job.sha)? {
        Some(draft) => {
            draft.discard()?;
            println!("deleted the draft {}", job.draft_tag());
        }
        None => println!("there is no draft {}", job.draft_tag()),
    }
    Ok(ExitCode::SUCCESS)
}

/// `cidr release sums DIR`: the checksum file of a directory's files, on standard output.
pub fn sums(dir: &Path) -> Result<ExitCode> {
    print!("{}", sums_text(&snapshot(dir)?));
    Ok(ExitCode::SUCCESS)
}

/// `cidr release version` and `cidr release platforms`. A library has no platforms: `platforms` prints nothing for
/// it (the least surprising shape: an empty platform list, not an error).
pub fn describe_version(repo: &Path, program: Option<&str>, platforms: bool) -> Result<ExitCode> {
    let (config, _) = select_program(repo, program)?;
    let plan = config.plan_here(version::read(repo, &config.version)?)?;
    if platforms {
        for platform in &plan.platforms {
            println!("{platform}");
        }
    } else {
        println!("{} {}", plan.version, plan.class);
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(items: &[(&str, &str)]) -> BTreeMap<String, String> {
        items
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn a_seal_may_replace_a_declared_manifest_and_the_sums_only() {
        let manifests = vec!["manifest.json".to_owned()];
        let before = map(&[("a.bin", "1"), ("manifest.json", "2")]);
        assert!(verify_seal(
            &before,
            &map(&[("a.bin", "1"), ("manifest.json", "3")]),
            &manifests
        )
        .is_ok());
        assert!(verify_seal(
            &before,
            &map(&[("a.bin", "1"), ("manifest.json", "2"), (SUMS, "9")]),
            &manifests
        )
        .is_ok());
        let changed = verify_seal(
            &before,
            &map(&[("a.bin", "9"), ("manifest.json", "2")]),
            &manifests,
        );
        assert!(changed.unwrap_err().to_string().contains("changed a.bin"));
        let removed = verify_seal(&before, &map(&[("manifest.json", "2")]), &manifests);
        assert!(removed.unwrap_err().to_string().contains("removed a.bin"));
        let added = verify_seal(
            &before,
            &map(&[("a.bin", "1"), ("manifest.json", "2"), ("x", "1")]),
            &manifests,
        );
        assert!(added.unwrap_err().to_string().contains("added x"));
    }

    #[test]
    fn a_seal_may_delete_the_checksum_file_it_will_not_see_again_but_no_other_file() {
        let manifests = vec!["manifest.json".to_owned()];
        let before = map(&[("a.bin", "1"), ("manifest.json", "2"), (SUMS, "9")]);
        assert!(verify_seal(
            &before,
            &map(&[("a.bin", "1"), ("manifest.json", "2")]),
            &manifests
        )
        .is_ok());
        let manifest = verify_seal(&before, &map(&[("a.bin", "1"), (SUMS, "9")]), &manifests);
        assert!(manifest
            .unwrap_err()
            .to_string()
            .contains("removed manifest.json"));
    }

    #[test]
    fn a_manifest_the_draft_lacks_may_be_added_by_the_seal() {
        let manifests = vec!["manifest.json".to_owned()];
        let before = map(&[("a.bin", "1")]);
        assert!(verify_seal(
            &before,
            &map(&[("a.bin", "1"), ("manifest.json", "2")]),
            &manifests
        )
        .is_ok());
    }

    #[test]
    fn scratch_files_are_gone_before_the_sums_are_computed() {
        let config: Config = toml::from_str(
            "name = \"p\"\nkind = \"binary\"\nversion = \"Cargo.toml\"\nbuild = [\"b\"]\nartifacts = {}\nscratch = [\"macos-tests-*\"]\n",
        )
        .unwrap();
        let mut held = map(&[("a.bin", "1"), ("macos-tests-x86_64.tar.gz", "2")]);
        held.retain(|name, _| !config.is_scratch(name));
        let sums = sums_text(&held);
        assert!(sums.contains("a.bin") && !sums.contains("macos-tests"));
    }

    #[test]
    fn a_command_gets_the_toolchain_and_the_locale_and_never_a_secret() {
        for name in [
            "PATH",
            "HOME",
            "LANG",
            "LC_ALL",
            "CARGO_HOME",
            "CARGO_TARGET_DIR",
            "RUSTUP_TOOLCHAIN",
            "RUSTFLAGS",
            "SOURCE_DATE_EPOCH",
            "XDG_CACHE_HOME",
            "CIDR_CHANNEL_FILE",
            "CCID_CHANNEL_FILE",
            "CCID_FLEET_FILE",
            "CI_CACHE_ROOT",
            "CI_TOOLCHAIN_ROOT",
            "CI_TIMEOUT",
            "CI_REPOSITORY_URL",
            "CCID_SCRATCH_ROOT",
            "CCID_RUNTIME_PROVISIONED",
        ] {
            assert!(allowed_name(name), "{name}");
        }
        for name in [
            "CREDENTIALS_DIRECTORY",
            "CIDR_FORGE_TOKEN",
            "GITHUB_TOKEN",
            "ACTIONS_RUNTIME_TOKEN",
            "CARGO_REGISTRY_TOKEN",
            "RUST_TOKEN",
            "AWS_SECRET_ACCESS_KEY",
            "GITHUB_SERVER_URL",
            "SSH_AUTH_SOCK",
            "NPM_CONFIG_USERCONFIG",
            "KEY_PASSWORD",
            "NIX_CONFIG",
        ] {
            assert!(!allowed_name(name), "{name}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_spool_runtime_is_the_publish_hosts_explicit_setting() {
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("plain");
        let declared = dir.path().join("declared");
        for (repo, body) in [
            (&plain, ""),
            (&declared, "[runtime]\ntools = [\"python3\"]\n"),
        ] {
            std::fs::create_dir_all(repo.join(".ci")).unwrap();
            std::fs::write(
                repo.join(".ci/ccid.toml"),
                format!("schema = 1\nproject = \"p\"\n{body}"),
            )
            .unwrap();
        }
        let url = "https://forge.example/o/p.git";
        let refusal = |result: Result<BuildRuntime>| match result {
            Err(crate::Error::Refused(message)) => message,
            other => panic!("expected a refusal, got {other:?}"),
        };
        let full = || Some("runtime-run\nruntime-provision\nruntime-provisioned\n".to_owned());
        let unasked = || -> Option<String> { panic!("ccid is asked only for provisioned") };
        // A repository whose build is never wrapped builds as it always did, whatever the setting.
        assert_eq!(
            spool_runtime(&plain, url, None, None, unasked).unwrap(),
            BuildRuntime::Bare
        );
        assert_eq!(
            spool_runtime(&plain, url, Some("provisioned"), None, unasked).unwrap(),
            BuildRuntime::Bare
        );
        // One that declares [runtime] needs the explicit setting: no silent fallback.
        let message = refusal(spool_runtime(&declared, url, None, None, full));
        assert!(
            message.contains("CIDR_SPOOL_RUNTIME is not set"),
            "{message}"
        );
        assert!(message.contains("CIDR_SPOOL_RUNTIME=bare"), "{message}");
        let message = refusal(spool_runtime(&declared, url, Some(""), None, full));
        assert!(
            message.contains("CIDR_SPOOL_RUNTIME is not set"),
            "{message}"
        );
        assert_eq!(
            spool_runtime(&declared, url, Some("bare"), None, unasked).unwrap(),
            BuildRuntime::Bare
        );
        let message = refusal(spool_runtime(
            &declared,
            url,
            Some("provisioned"),
            None,
            full,
        ));
        assert!(
            message.contains("needs CCID_RUNTIME_PROVISIONED"),
            "{message}"
        );
        // The provisioned directory must be one.
        let provisioned_dir = dir.path().join("provisioned");
        let message = refusal(spool_runtime(
            &declared,
            url,
            Some("provisioned"),
            provisioned_dir.to_str(),
            full,
        ));
        assert!(message.contains("is not a directory"), "{message}");
        std::fs::create_dir_all(&provisioned_dir).unwrap();
        let p = provisioned_dir.to_str();
        // The ccid on PATH, asked through `ccid capabilities`: fakes that stand for no ccid, a ccid older than the
        // subcommand (it fails), one without the offline mode, and one with it.
        let fake = |name: &str, script: &str| {
            let bin = dir.path().join(name);
            std::fs::create_dir_all(&bin).unwrap();
            let ccid = bin.join("ccid");
            std::fs::write(&ccid, format!("#!/bin/sh\n{script}\n")).unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&ccid, std::fs::Permissions::from_mode(0o755)).unwrap();
            // A test running in parallel may fork while the script is still open for writing here: the start then
            // fails with ETXTBSY until that child execs, so a fake that cannot start yet is asked again.
            (0..100).find_map(|_| {
                let answer = ccid_capabilities(Some(bin.as_os_str()));
                if answer.is_none() {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                answer
            })
        };
        let empty = dir.path().join("no-ccid");
        std::fs::create_dir_all(&empty).unwrap();
        assert_eq!(ccid_capabilities(Some(empty.as_os_str())), None);
        assert_eq!(ccid_capabilities(None), None);
        let message = refusal(spool_runtime(
            &declared,
            url,
            Some("provisioned"),
            p,
            || None,
        ));
        assert!(
            message.contains(
                "needs a ccid on PATH that reports the offline mode (runtime-provisioned)"
            ),
            "{message}"
        );
        let old = fake(
            "old",
            "echo \"error: unrecognized subcommand '$1'\" >&2; exit 2",
        );
        assert_eq!(old.as_deref(), Some(""));
        let without = fake(
            "without",
            "[ \"$1\" = capabilities ] || exit 9; printf 'runtime-run\\nruntime-provision\\n'",
        );
        for capabilities in [old, without] {
            let message = refusal(spool_runtime(
                &declared,
                url,
                Some("provisioned"),
                p,
                || capabilities.clone(),
            ));
            assert!(
                message.contains("does not report the offline mode"),
                "{message}"
            );
        }
        let with = fake(
            "with",
            "[ \"$1\" = capabilities ] || exit 9; printf 'runtime-run\\nruntime-provision\\nruntime-provisioned\\n'",
        );
        assert_eq!(
            spool_runtime(&declared, url, Some("provisioned"), p, || with).unwrap(),
            BuildRuntime::Provisioned {
                repository_url: url.into()
            }
        );
        // Another value is refused by name, also where nothing would be wrapped.
        for repo in [&plain, &declared] {
            let message = refusal(spool_runtime(repo, url, Some("wrap"), None, unasked));
            assert!(
                message.contains("CIDR_SPOOL_RUNTIME is \"wrap\""),
                "{message}"
            );
        }
        // Bare never wraps; the other two wrap a declared repository, and only a provisioned one hands over its URL.
        assert!(!BuildRuntime::Bare.wraps(&declared));
        assert!(BuildRuntime::Wrap.wraps(&declared));
        let provisioned = BuildRuntime::Provisioned {
            repository_url: url.into(),
        };
        assert!(provisioned.wraps(&declared));
        assert!(!provisioned.wraps(&plain));
        assert_eq!(
            provisioned.extra_environment(),
            vec![("CI_REPOSITORY_URL".into(), url.into())]
        );
        assert!(BuildRuntime::Wrap.extra_environment().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_wrapped_librarys_toolchain_is_probed_inside_the_runtime() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        let runtime_tools = dir.path().join("runtime-tools");
        let repo = dir.path().join("repo");
        for d in [&bin, &runtime_tools, &repo] {
            std::fs::create_dir_all(d).unwrap();
        }
        let script = |path: &Path, body: &str| {
            std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        // Stub npm and rustc exist only where the fake ccid's runtime puts it; the fake ccid implements
        // `runtime-run --repo . -- argv` by running argv with that directory first on PATH, and logs the call.
        script(
            &runtime_tools.join("npm"),
            "echo 10.9.9-runtime; echo a second line",
        );
        script(
            &runtime_tools.join("rustc"),
            "echo rustc 9.9.9-runtime; echo a second line",
        );
        let log = dir.path().join("ccid.log");
        script(
            &bin.join("ccid"),
            &format!(
                "printf '%s\\n' \"$1 $2 $3 $4\" >> {log}\n[ \"$1\" = runtime-run ] || exit 9\nshift 4\nPATH={tools}:$PATH exec \"$@\"",
                log = log.display(),
                tools = runtime_tools.display()
            ),
        );
        // No coreutils on PATH, as on a NixOS runner (/usr/bin holds only env): the probe must need nothing but sh.
        let sh_only = dir.path().join("sh-only");
        std::fs::create_dir_all(&sh_only).unwrap();
        std::os::unix::fs::symlink("/bin/sh", sh_only.join("sh")).unwrap();
        let environment = vec![(
            std::ffi::OsString::from("PATH"),
            std::ffi::OsString::from(format!("{}:{}", bin.display(), sh_only.display())),
        )];
        let build = vec!["sh".to_owned(), "build.sh".into()];
        let wrapped = toolchain_with(&repo, &build, true, environment.clone());
        assert_eq!(
            wrapped.npm.as_deref(),
            Some("10.9.9-runtime"),
            "the runtime's npm is recorded"
        );
        assert_eq!(
            wrapped.rustc.as_deref(),
            Some("rustc 9.9.9-runtime"),
            "the runtime's rustc is recorded"
        );
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "runtime-run --repo . --\n",
            "one runtime-run for all probes"
        );
        // Unwrapped, the same tools are the host's: the runtime's npm is not seen.
        let host = toolchain_with(&repo, &build, false, environment.clone());
        assert_ne!(
            host.npm.as_deref(),
            Some("10.9.9-runtime"),
            "the host's npm, not the runtime's"
        );
        assert_ne!(
            host.rustc.as_deref(),
            Some("rustc 9.9.9-runtime"),
            "the host's rustc, not the runtime's"
        );
        // A runtime-run that fails names no tool (the build would fail the same way).
        script(&bin.join("ccid"), "exit 1");
        let failed = toolchain_with(&repo, &build, true, environment);
        assert_eq!(
            (failed.cargo, failed.rustc, failed.npm, failed.python),
            (None, None, None, None)
        );
    }

    #[test]
    fn a_build_is_wrapped_in_runtime_run_exactly_when_ccid_provisions_a_runtime() {
        // The exact argv cidr passes to ccid for a wrapped build.
        assert_eq!(
            runtime_run_argv(&["cargo".into(), "build".into()]),
            vec!["ccid", "runtime-run", "--repo", ".", "--", "cargo", "build"]
        );
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        let manifest = |body: &str| {
            std::fs::write(
                repo.join(".ci/ccid.toml"),
                format!("schema = 1\nproject = \"p\"\n{body}"),
            )
            .unwrap();
        };
        assert!(!wraps_build(repo, true), "no manifest: unwrapped");
        std::fs::create_dir_all(repo.join(".ci")).unwrap();
        // (body, wrapped): `[runtime]` is the condition, as for job-run's provisioning.
        for (body, wrapped) in [
            ("", false),
            ("[toolchain]\nnightly = true\n", false),
            ("[runtime]\n", true),
            ("[runtime]\ntools = []\n", true),
            ("[runtime]\ntools = [\"python3\"]\n", true),
            (
                "[runtime]\ntools = [\"python3\"]\n[toolchain]\nnightly = true\n",
                true,
            ),
            ("runtime = \"python3\"\n", false),
        ] {
            manifest(body);
            assert_eq!(wraps_build(repo, true), wrapped, "unix, {body:?}");
            // A host without runtime-run (not unix) never wraps.
            assert!(!wraps_build(repo, false), "not unix, {body:?}");
        }
        std::fs::write(repo.join(".ci/ccid.toml"), "not toml [[[").unwrap();
        assert!(!wraps_build(repo, true), "unparseable: unwrapped");
    }

    #[test]
    fn a_legs_marker_has_its_own_name_and_text() {
        assert_eq!(marker_name("macos"), "leg-macos.done");
        assert!(is_marker("leg-macos.done") && is_marker("leg-windows.done"));
        assert!(!is_marker("leg-.done") && !is_marker("prog-leg.done") && !is_marker("leg-macos"));
        assert_eq!(
            marker_text("macos", &"a".repeat(40)),
            format!("{{\"leg\":\"macos\",\"commit\":\"{}\"}}\n", "a".repeat(40))
        );
    }

    #[test]
    fn a_release_also_exports_ccids_former_names_with_the_same_values() {
        let pairs: Vec<(String, String)> = [
            ("CIDR_RELEASE_DIR", "/out"),
            ("CIDR_RELEASE_VERSION", "1.2.3"),
            ("CIDR_RELEASE_CLASS", "minor"),
            ("CIDR_RELEASE_COMMIT", "abc"),
            ("CIDR_RELEASE_PLATFORMS", "linux-x86_64 macos-arm64"),
            ("CIDR_RELEASE_LEGS", "macos"),
            ("CIDR_RELEASE_MANIFESTS", "manifest.json"),
            ("CIDR_RELEASE_PROGRAM", "prog"),
            ("CIDR_BIN", "/usr/bin/cidr"),
            ("CIDR_RELEASE_IN", "/in"),
            ("CARGO_INCREMENTAL", "0"),
        ]
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
        let aliases = transition_aliases(&pairs, false);
        assert_eq!(
            transition_aliases(&pairs, true)
                .iter()
                .find(|(name, _)| name == "CCID_RELEASE_KIND"),
            Some(&("CCID_RELEASE_KIND".to_owned(), "library".to_owned()))
        );
        let held: BTreeMap<String, String> = pairs.iter().cloned().collect();
        // Every alias carries its `CIDR_RELEASE_*` value, `KIND` is `binary`, and nothing else appears.
        for suffix in TRANSITION_ALIASES {
            let alias = format!("CCID_RELEASE_{suffix}");
            let expected = held[&format!("CIDR_RELEASE_{suffix}")].clone();
            assert_eq!(
                aliases.iter().find(|(name, _)| name == &alias),
                Some(&(alias.clone(), expected)),
                "{alias}"
            );
        }
        let mut names: Vec<&str> = aliases.iter().map(|(name, _)| name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(
            names,
            [
                "CCID_RELEASE_CLASS",
                "CCID_RELEASE_COMMIT",
                "CCID_RELEASE_DIR",
                "CCID_RELEASE_KIND",
                "CCID_RELEASE_LEGS",
                "CCID_RELEASE_MANIFESTS",
                "CCID_RELEASE_PLATFORMS",
                "CCID_RELEASE_VERSION",
            ]
        );
        assert_eq!(
            aliases.iter().find(|(name, _)| name == "CCID_RELEASE_KIND"),
            Some(&("CCID_RELEASE_KIND".to_owned(), "binary".to_owned()))
        );
        // No alias is a secret name (the tokenless refusal is unaffected), and none is allowlisted: they reach a
        // command only through `environment()`, like the `CIDR_RELEASE_*` pairs they mirror.
        for (name, _) in &aliases {
            assert!(
                !crate::release::forge::secret_name(name) && !allowed_name(name),
                "{name}"
            );
        }
    }

    #[test]
    fn the_release_never_pushes_or_moves_locks() {
        // A release builds the committed locks; nothing in this module may push.
        let source = include_str!("flow.rs");
        let code = source.split("#[cfg(test)]").next().unwrap();
        assert!(!code.contains("\"push\""), "the release flow must not push");
        assert!(
            !code.contains("lock-refresh"),
            "the release flow must not refresh locks"
        );
    }
}
