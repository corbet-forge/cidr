//! The steps of the release flow: `build` (the release job), `leg` (one platform leg) and `promote`, and the commands a
//! leg's script uses (`put`, `fetch`, `discard`, `sums`, `preflight`, `version`, `platforms`).
//!
//! Each runs in the checkout of the exact commit the runner staged, with the forge's job token in the environment.
//! Nothing here polls the forge: the workflow's `needs` order the jobs.

use super::binding;
use super::changes;
use super::forge::{require_tokenless, Forge};
use super::inputs;
use super::lock;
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

/// The bytes the hand written notes and the commit list of one release may take.
const NOTES_LIMIT: usize = 65_536;
/// The line `ccid capabilities` prints when ccid can run a provisioned runtime without nix (`CCID_RUNTIME_PROVISIONED`).
pub const OFFLINE_CAPABILITY: &str = "runtime-provisioned";
/// The line `ccid capabilities` prints when ccid can provide a release record's toolchain
/// (`ccid runtime-provision --toolchain`).
pub const TOOLCHAIN_CAPABILITY: &str = "runtime-toolchain";

/// Whether `capabilities` (what one `ccid capabilities` prints) names `capability`.
pub fn has_capability(capabilities: &str, capability: &str) -> bool {
    capabilities.lines().any(|line| line.trim() == capability)
}

/// Refuse, before building, a provisioned spool whose record names a toolchain provision when this ccid cannot
/// provide it: `capabilities` is what the `ccid` on `PATH` prints for `ccid capabilities` (`None` when there is
/// none). An empty provision asks nothing.
pub fn require_toolchain_capability(
    provision: &BTreeMap<String, String>,
    capabilities: Option<&str>,
) -> Result<()> {
    if provision.is_empty() {
        return Ok(());
    }
    match capabilities {
        None => Err(refused(format!(
            "this ccid cannot provide the record's toolchain: no ccid on PATH reports {TOOLCHAIN_CAPABILITY} (`ccid capabilities` names no {TOOLCHAIN_CAPABILITY})"
        ))),
        Some(text) if !has_capability(text, TOOLCHAIN_CAPABILITY) => Err(refused(format!(
            "this ccid cannot provide the record's toolchain: the ccid on PATH does not report {TOOLCHAIN_CAPABILITY} (`ccid capabilities` names no {TOOLCHAIN_CAPABILITY})"
        ))),
        Some(_) => Ok(()),
    }
}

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

/// Load and validate the whole release table of `repo`, exactly as preflight does.
///
/// The one shared gate every entry that acts as a dry run of a release passes before it builds or
/// describes anything: [`preflight_command`] (through [`Job::load`]), [`build_files_with`],
/// [`describe_version`] (`release platforms` and `release version`) and `worker build` (through
/// [`crate::decl::load_worker`]) all read the table through [`crate::decl::load`], so a bad program
/// other than the one named — a malformed product name in another program of the table, say — refuses
/// everywhere with preflight's message, not only at preflight. The table is read whole, never only the
/// named program.
pub fn load_release_table(repo: &Path) -> Result<crate::decl::ReleaseDecl> {
    crate::decl::load(repo)
}

/// The binary program a command works on: the one `program` names, else the only one the declaration holds.
pub fn select_program(
    repo: &Path,
    program: Option<&str>,
) -> Result<(Config, crate::decl::SecurityDecl)> {
    let release = load_release_table(repo)?;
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

    /// The body of the release: the notes file when `notes` names one (else one line), the commits since the program's
    /// previous release (see [`changes`]), then the security and dependency section built from the data at the released commit.
    pub fn notes(&self, forge: &Forge) -> Result<String> {
        let base = self.base_notes()?;
        let base = base.trim_end();
        let changes = changes::section(
            forge,
            &self.config.public_tag(&""),
            self.plan.version,
            &self.config.version,
            &self.sha,
            NOTES_LIMIT.saturating_sub(base.len() + 2 + 64),
        )?;
        let text = format!("{base}\n\n{changes}");
        if !self.security {
            return Ok(format!("{text}\n"));
        }
        let section = security::release_section(self.dependencies);
        Ok(format!("{text}\n\n{section}"))
    }

    fn base_notes(&self) -> Result<String> {
        match &self.config.notes {
            Some(file) => {
                let text = fs::read_to_string(self.repo.join(file)).map_err(|error| {
                    failed(format!("cannot read the release notes {file}: {error}"))
                })?;
                if text.len() > NOTES_LIMIT {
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
pub(crate) fn own_group(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    command.process_group(0);
}

#[cfg(not(unix))]
fn own_group(_command: &mut Command) {}

/// Stop every process of a process group.
#[cfg(unix)]
pub(crate) fn kill_group(group: u32) {
    let _ = Command::new("kill")
        .args(["-KILL", "--"])
        .arg(format!("-{group}"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Stop a command and everything it started (Windows: the tree under its id, while the command still runs).
#[cfg(not(unix))]
pub(crate) fn kill_group(pid: u32) {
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
/// spool build, whose `ccid runtime-run` then uses only what is provisioned there. `GIT_CONFIG_SYSTEM` (a path) is how a
/// runner points git's fetches of the forge at a copy of its own, so a private git dependency of a release is fetched as
/// in verify; no other `GIT_` name is passed on (`GIT_CONFIG_COUNT` and its keys can carry a credential header,
/// `GIT_SSH_COMMAND` is a command).
const ALLOWED_NAMES: [&str; 25] = [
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
    "GIT_CONFIG_SYSTEM",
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

/// The release's source is `main`, or `main` moved on from it and nothing that goes into the release changed.
fn require_current(forge: &Forge, job: &Job) -> Result<()> {
    let head = forge.branch_head(BRANCH)?;
    if head == job.sha {
        return Ok(());
    }
    let moved = format!(
        "source {} is no longer {BRANCH} (now {head}); the release is refused",
        job.sha
    );
    if !forge.api.is_ancestor(&forge.repo, &job.sha, &head)? {
        return Err(refused(format!(
            "{moved}: {BRANCH} does not contain the source any more"
        )));
    }
    let built = forge.api.tree(&forge.repo, &job.sha)?;
    let now = forge.api.tree(&forge.repo, &head)?;
    let changed = inputs::changed(&built, &now);
    if job.config.inputs.is_empty() {
        return Err(refused(format!(
            "{moved}: the program declares no `inputs`, so every file goes into the release, and these changed: {}",
            inputs::listed(&changed)
        )));
    }
    // A submodule's commit is not in the listing of files, so its change could not be seen.
    if built
        .iter()
        .chain(&now)
        .any(|file| file.path == ".gitmodules")
    {
        return Err(refused(format!(
            "{moved}: the repository holds submodules, whose changes cannot be read from the forge"
        )));
    }
    if let Some(input) = inputs::unmatched(&job.config.inputs, &built) {
        return Err(refused(format!(
            "{moved}: `inputs` names {input:?}, which is no file of the source"
        )));
    }
    let mut used = inputs::used(&job.config, &changed);
    // A lock file holds the whole workspace's dependencies. When nothing but lock files changed, what counts of them is
    // the tree of the released packages.
    let mut why = String::new();
    if !used.is_empty()
        && used
            .iter()
            .all(|path| inputs::judged_as_lock(&job.config, path))
    {
        match lock_difference(forge, job, &built, &head, &used)? {
            Some(reason) => why = format!(" ({reason})"),
            None => used.clear(),
        }
    }
    if !used.is_empty() {
        return Err(refused(format!(
            "{moved}: what goes into the release changed: {}{why}",
            inputs::listed(&used)
        )));
    }
    eprintln!(
        "cidr release: {BRANCH} moved to {head}, and nothing that goes into the release changed: {} is released",
        job.sha
    );
    Ok(())
}

/// Why the changed lock files `locks` change what the released packages are built from, `None` when they do not.
fn lock_difference(
    forge: &Forge,
    job: &Job,
    built: &[cidf::TreeFile],
    head: &str,
    locks: &[String],
) -> Result<Option<String>> {
    let read = |path: &str, commit: &str| forge.api.file(&forge.repo, path, commit);
    let version = job.config.version.trim_start_matches("./");
    let mut roots = std::collections::BTreeSet::new();
    for manifest in inputs::released_manifests(&job.config, built) {
        let Some(text) = read(&manifest, &job.sha)? else {
            return Ok(Some(format!("{manifest} cannot be read")));
        };
        let Some(table) = std::str::from_utf8(&text)
            .ok()
            .and_then(|text| toml::from_str::<toml::Table>(text).ok())
        else {
            return Ok(Some(format!("{manifest} is no manifest")));
        };
        match table
            .get("package")
            .and_then(|package| package.get("name"))
            .and_then(toml::Value::as_str)
        {
            Some(name) => {
                roots.insert(name.to_owned());
            }
            // A virtual manifest names no package; the version file has to.
            None if manifest != version && table.get("package").is_none() => {}
            None => return Ok(Some(format!("{manifest} names no package"))),
        }
    }
    for path in locks {
        let (Some(before), Some(after)) = (read(path, &job.sha)?, read(path, head)?) else {
            return Ok(Some(format!("{path} was added or removed")));
        };
        if let Some(reason) = lock::difference(&before, &after, &roots) {
            return Ok(Some(reason));
        }
    }
    eprintln!(
        "cidr release: the dependencies of {} are the same under the changed lock file",
        roots.into_iter().collect::<Vec<_>>().join(", ")
    );
    Ok(None)
}

/// Refuse a release that must not start: a source that is no longer what `main` holds, a version already released, a red
/// verdict.
pub fn preflight(job: &Job, forge: &Forge) -> Result<()> {
    // The public tag names the `release-sums/<tag>` status written at the end: a tag that cannot is refused now, not after
    // the release is public.
    binding::context(&job.public_tag())?;
    require_current(forge, job)?;
    if let Some(image) = &job.config.image {
        let repository = forge
            .api
            .repository(&forge.repo)?
            .ok_or_else(|| failed("the forge does not show this repository"))?;
        crate::image::check_visibility(image, repository.private)?;
    }
    if let Some(input) = inputs::unmatched_in_checkout(&job.config.inputs, &job.repo)? {
        return Err(refused(format!(
            "`inputs` names {input:?}, which is no file of the source"
        )));
    }
    version_is_free(forge, &job.public_tag())?;
    match forge.context_status(&job.sha, VERDICT)? {
        Some(StatusState::Failure | StatusState::Error) => Err(refused(format!(
            "the verdict of {} is red ({VERDICT}); a release is made of a green commit",
            job.sha
        ))),
        Some(StatusState::Skipped) => Err(refused(format!(
            "the verdict of {} is skipped ({VERDICT}): a check that did not run proves nothing",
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
    /// The image is put together by `upload`: a file of it cannot be read without a login, and the build holds none.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    image_later: bool,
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

/// The store directory a resolved program is inside a nix store path of: `NIX_STORE_DIR` when the environment
/// names one, else `/nix/store`. The test seam is the environment itself, as the build sees it.
fn nix_store_dir(environment: &[(std::ffi::OsString, std::ffi::OsString)]) -> PathBuf {
    environment
        .iter()
        .find(|(name, _)| name == "NIX_STORE_DIR")
        .and_then(|(_, value)| {
            let value = value.to_str()?;
            (!value.is_empty()).then(|| PathBuf::from(value))
        })
        .unwrap_or_else(|| PathBuf::from("/nix/store"))
}

/// The `nix:<store path>` source of a resolved program path, when it is inside the nix store (symlinks
/// followed by the caller): the store path is the first component below the store directory, the
/// `<hash>-<name>` a program sits in (`/nix/store/<hash>-<name>/bin/<tool>` gives
/// `nix:/nix/store/<hash>-<name>`).
fn nix_source(
    resolved: &Path,
    environment: &[(std::ffi::OsString, std::ffi::OsString)],
) -> Option<String> {
    let store = nix_store_dir(environment);
    let rest = resolved.strip_prefix(&store).ok()?;
    let first = rest.components().next()?;
    if first.as_os_str().is_empty() {
        return None;
    }
    Some(format!("nix:{}", store.join(first).display()))
}

/// Find `rustup` beside the program found on PATH (or on PATH itself), as the probes run them.
fn find_rustup(
    found: &Path,
    environment: &[(std::ffi::OsString, std::ffi::OsString)],
) -> Option<PathBuf> {
    if let Some(dir) = found.parent() {
        let candidate = dir.join("rustup");
        if candidate.is_file() {
            return Some(candidate);
        }
        let candidate = dir.join("rustup.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    let path = environment
        .iter()
        .find(|(name, _)| name == "PATH")
        .map(|(_, value)| value.clone());
    find_on(path.as_deref(), "rustup")
}

/// Run `rustup <args>` in `environment` and return its stdout on success.
fn rustup_output(
    rustup: &Path,
    args: &[&str],
    environment: &[(std::ffi::OsString, std::ffi::OsString)],
) -> Option<Vec<u8>> {
    let output = Command::new(rustup)
        .args(args)
        .env_clear()
        .envs(environment.iter().cloned())
        .stdin(Stdio::null())
        .output()
        .ok()?;
    output.status.success().then_some(output.stdout)
}

/// The exact toolchain name a `rustc -vV` release line names, when it names one installable exactly:
/// `X.Y.Z` for a stable compiler. A beta's release is `X.Y.Z-beta.N`, not installable as such, and a
/// nightly's is `X.Y.Z-nightly` with no date: both record nothing here (a dated beta or nightly is
/// named by the active toolchain, above).
fn rustup_name_from_release(release: &str) -> Option<String> {
    let release = release.trim();
    if release.is_empty() || release.contains("-nightly") || release.contains("-beta") {
        return None;
    }
    Some(release.to_owned())
}

/// The `rustup:<toolchain>` source for cargo/rustc in the host environment, when it can be named exactly:
/// the program as found on PATH is the rustup proxy itself (a file named `cargo`/`rustc` that is rustup, or
/// a symlink to it - checked on the path as found, before canonicalization), or `rustup which <tool>` works
/// in this environment. The toolchain is named from the active toolchain when that is a dated nightly, else
/// from `rustc -vV`'s release line for a stable compiler; a bare `nightly` (or any nightly the active
/// toolchain does not date) records nothing. Rustup is asked with the same allowlisted environment.
fn host_rustup_source(
    tool: &str,
    found: &Path,
    environment: &[(std::ffi::OsString, std::ffi::OsString)],
) -> Option<String> {
    let is_proxy = found
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name == "rustup" || name == "rustup.exe")
        || std::fs::canonicalize(found)
            .ok()
            .and_then(|resolved| {
                resolved
                    .file_name()
                    .and_then(|name| name.to_str())
                    .map(str::to_owned)
            })
            .is_some_and(|name| name == "rustup" || name == "rustup.exe");
    let rustup = find_rustup(found, environment)?;
    if !is_proxy && rustup_output(&rustup, &["which", tool], environment).is_none() {
        return None;
    }
    // A dated nightly or beta is named by the active toolchain; a bare `nightly`/`beta` names nothing, and
    // never falls through to a release name a ccid would refuse (`rustup:nightly`).
    if let Some(out) = rustup_output(&rustup, &["show", "active-toolchain"], environment) {
        let text = String::from_utf8_lossy(&out);
        if let Some(name) = text
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().next())
        {
            if name == "nightly" || name == "nightly-" || name == "beta" || name == "beta-" {
                return None;
            }
            if name.starts_with("nightly-") || name.starts_with("beta-") {
                if exact_rustup_toolchain(name) {
                    return Some(format!("rustup:{name}"));
                }
                return None;
            }
        }
    }
    // Stable: the release version of `rustc -vV`.
    let rustc = if tool == "rustc" {
        found.to_path_buf()
    } else {
        let path = environment
            .iter()
            .find(|(name, _)| name == "PATH")
            .map(|(_, value)| value.clone());
        find_on(path.as_deref(), "rustc")?
    };
    let output = Command::new(&rustc)
        .args(["-vV"])
        .env_clear()
        .envs(environment.iter().cloned())
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    for line in text.lines() {
        if let Some(release) = line.trim().strip_prefix("release:") {
            if let Some(name) = rustup_name_from_release(release) {
                if exact_rustup_toolchain(&name) {
                    return Some(format!("rustup:{name}"));
                }
            }
            return None;
        }
    }
    None
}

/// Where a host tool can be provided from again: a rustup proxy (cargo/rustc only) or a program inside the
/// nix store (symlinks followed), else nothing. `rustup` is not a recorded tool, so only cargo and rustc are
/// ever rustup sources; a nix program is named before any rustup question (a rustup inside the store is
/// provided from the store).
fn host_provision_source(
    tool: &str,
    environment: &[(std::ffi::OsString, std::ffi::OsString)],
) -> Option<String> {
    let path = environment
        .iter()
        .find(|(name, _)| name == "PATH")
        .map(|(_, value)| value.clone());
    let found = find_on(path.as_deref(), tool)?;
    let resolved = std::fs::canonicalize(&found).ok()?;
    if let Some(source) = nix_source(&resolved, environment) {
        return Some(source);
    }
    if tool == "cargo" || tool == "rustc" {
        // The unresolved path names the proxy; the resolved one is the toolchain binary.
        return host_rustup_source(tool, &found, environment);
    }
    None
}

/// The toolchain a library build runs with, recorded beside its packages for `promote` (and compared by `release
/// spool`): each tool only when present, and ccid's version when the build command starts with it. When the build is
/// wrapped in `ccid runtime-run` ([`wraps_build`]) the tools are probed through the same wrapper, so the record names
/// the runtime's tools that build the packages, not the host's; ccid itself is the wrapper and is probed directly.
/// Each tool's provision source is probed the same way (the contract): the host probe resolves symlinks in
/// Rust; the runtime probe reports paths with sh builtins only and the same derivation runs on them here.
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
        let (mut found, provision) = versions_and_provision_in_runtime(repo, &environment);
        return record::Toolchain {
            cargo: found.remove("cargo"),
            rustc: found.remove("rustc"),
            npm: found.remove("npm"),
            python: found.remove("python3"),
            ccid,
            provision,
        };
    }
    let cargo = tool_version_in("cargo", "--version", &environment);
    let rustc = tool_version_in("rustc", "--version", &environment);
    let npm = tool_version_in("npm", "--version", &environment);
    let python = tool_version_in("python3", "--version", &environment);
    let mut provision = BTreeMap::new();
    for (tool, version) in [
        ("cargo", &cargo),
        ("rustc", &rustc),
        ("npm", &npm),
        ("python3", &python),
    ] {
        if version.is_some() {
            if let Some(source) = host_provision_source(tool, &environment) {
                provision.insert(tool.to_owned(), source);
            }
        }
    }
    // The record names `python`, the probe names the program `python3`.
    if let Some(source) = provision.remove("python3") {
        provision.insert("python".to_owned(), source);
    }
    record::Toolchain {
        cargo,
        rustc,
        npm,
        python,
        ccid,
        provision,
    }
}

/// The probe [`versions_and_provision_in_runtime`] runs inside `ccid runtime-run`: one
/// `<tool>\t<first line>` per tool whose `--version` succeeds, nothing for one that is absent or fails (as
/// [`tool_version_in`]), and one `provision\t<tool>\t<source>` per provision source. Only sh builtins: the
/// runtime's PATH may hold no coreutils (a NixOS runner's /usr/bin holds only env), so the first line is cut
/// by parameter expansion, not `head`.
///
/// The provision half, still with sh builtins only: `command -v` names each tool's path as found, a `case`
/// on that path names a nix store path (the first component below the store), `rustup which` and
/// `rustup show active-toolchain` run only when rustup is on PATH, and a `rustc -vV` release line names a
/// stable compiler. A dated `nightly-YYYY-MM-DD` or `beta-YYYY-MM-DD` active toolchain is named as it
/// stands; a bare `nightly`/`beta` names nothing. The name as reported is validated here, against the same
/// exact forms a ccid accepts, before it is recorded.
const RUNTIME_PROBE: &str = r#"for tool in cargo rustc npm python3; do
  if version=$("$tool" --version 2>/dev/null); then
    printf '%s\t%s\n' "$tool" "${version%%
*}"
  fi
done
store=${NIX_STORE_DIR:-/nix/store}
for tool in cargo rustc npm python3; do
  found=$(command -v "$tool" 2>/dev/null) || continue
  case "$found" in
    "$store"/*)
      rest=${found#"$store"/}
      first=${rest%%/*}
      if [ -n "$first" ]; then
        printf 'provision\t%s\t%s\n' "$tool" "nix:$store/$first"
      fi
      ;;
  esac
done
if command -v rustup >/dev/null 2>&1; then
  active=$(rustup show active-toolchain 2>/dev/null) || active=
  active=${active%%[[:space:]]*}
  rel=
  case "$active" in
    nightly-*|beta-*) rel=$active ;;
    nightly|beta) ;;
    *)
      vv=$(rustc -vV 2>/dev/null) || vv=
      while IFS= read -r line; do
        case "$line" in
          "release: "*)
            cand=${line#"release: "}
            case "$cand" in
              *-nightly*|*-beta*) ;;
              *) rel=$cand ;;
            esac
            break
            ;;
        esac
      done <<EOF
$vv
EOF
      ;;
  esac
  if [ -n "$rel" ]; then
    for tool in cargo rustc; do
      if rustup which "$tool" >/dev/null 2>&1; then
        printf 'provision\t%s\t%s\n' "$tool" "rustup:$rel"
      fi
    done
  fi
fi"#;

/// Whether `name` is an exact installable rustup toolchain, as a ccid accepts it: `X.Y.Z`, or
/// `nightly-YYYY-MM-DD` / `beta-YYYY-MM-DD` with a real calendar date. Channel names do not pin a build.
fn exact_rustup_toolchain(name: &str) -> bool {
    let plain_number = |part: &str| {
        !part.is_empty()
            && part.bytes().all(|b| b.is_ascii_digit())
            && (part.len() == 1 || !part.starts_with('0'))
    };
    if let Some((channel, date)) = name.split_once('-') {
        if channel != "nightly" && channel != "beta" {
            return false;
        }
        let mut fields = date.split('-');
        let (Some(year), Some(month), Some(day), None) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            return false;
        };
        if year.len() != 4 || month.len() != 2 || day.len() != 2 {
            return false;
        }
        let (Ok(year), Ok(month), Ok(day)) = (
            year.parse::<u32>(),
            month.parse::<u32>(),
            day.parse::<u32>(),
        ) else {
            return false;
        };
        if !(1..=12).contains(&month) {
            return false;
        }
        let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        let days = [
            31,
            if leap { 29 } else { 28 },
            31,
            30,
            31,
            30,
            31,
            31,
            30,
            31,
            30,
            31,
        ];
        return (1..=days[(month - 1) as usize]).contains(&day);
    }
    let mut fields = name.split('.');
    matches!(
        (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next()
        ),
        (Some(major), Some(minor), Some(patch), None)
            if plain_number(major) && plain_number(minor) && plain_number(patch)
    )
}

/// The provision sources the wrapped build sees, parsed from the one probe run. A nix path is reported as
/// found by `command -v` (sh cannot follow symlinks) and the store path derivation runs on it here; a
/// rustup name is recorded only when it is an exact installable toolchain.
fn parse_runtime_provision(
    text: &str,
    environment: &[(std::ffi::OsString, std::ffi::OsString)],
) -> BTreeMap<String, String> {
    let mut out: BTreeMap<String, String> = BTreeMap::new();
    for line in text.lines() {
        let mut fields = line.split('\t');
        if fields.next() != Some("provision") {
            continue;
        }
        let Some(tool) = fields.next() else { continue };
        let Some(source) = fields.next() else {
            continue;
        };
        let source = source.trim();
        if tool.is_empty() || source.is_empty() {
            continue;
        }
        let name = if tool == "python3" { "python" } else { tool };
        if let Some(path) = source.strip_prefix("nix:") {
            let derived =
                nix_source(Path::new(path), environment).unwrap_or_else(|| source.to_owned());
            out.insert(name.to_owned(), derived);
            continue;
        }
        if let Some(toolchain) = source.strip_prefix("rustup:") {
            if exact_rustup_toolchain(toolchain) {
                out.insert(name.to_owned(), source.to_owned());
            }
            continue;
        }
        out.insert(name.to_owned(), source.to_owned());
    }
    out
}

/// `cargo`, `rustc`, `npm` and `python3` versions and their provision sources as the wrapped build sees
/// them: one `ccid runtime-run` of [`RUNTIME_PROBE`] in the repository (a single extra runtime
/// preparation). A failed run names no tool and no source.
fn versions_and_provision_in_runtime(
    repo: &Path,
    environment: &[(std::ffi::OsString, std::ffi::OsString)],
) -> (
    std::collections::BTreeMap<String, String>,
    BTreeMap<String, String>,
) {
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
    let text = String::from_utf8_lossy(&output.stdout);
    let versions: BTreeMap<String, String> = text
        .lines()
        .filter_map(|line| {
            if line.starts_with("provision\t") {
                return None;
            }
            let (tool, version) = line.split_once('\t')?;
            let version = version.trim();
            (!version.is_empty()).then(|| (tool.to_owned(), version.to_owned()))
        })
        .collect();
    let provision = parse_runtime_provision(&text, environment);
    // A provision is recorded only for a tool whose version was recorded.
    let provision: BTreeMap<String, String> = provision
        .into_iter()
        .filter(|(tool, _)| {
            versions.contains_key(tool.as_str())
                || ((*tool == "python") && versions.contains_key("python3"))
        })
        .collect();
    (versions, provision)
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

/// The files a release holds when its program names them all: a library's packages (and cidr's draft-only toolchain
/// file), an image's three. `None` for a binary, whose build may leave more than its artifacts.
fn exact_files(job: &Job) -> Result<Option<Vec<String>>> {
    Ok(if job.config.library {
        Some(library_files(job)?)
    } else if job.config.image.is_some() {
        Some(
            crate::image::ASSETS
                .iter()
                .map(|n| (*n).to_owned())
                .collect(),
        )
    } else {
        None
    })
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
    if job.config.image.is_some() {
        let held: Vec<&str> = files.keys().map(String::as_str).collect();
        if held != crate::image::ASSETS {
            return Err(refused(format!(
                "an image release holds exactly {}, the build left {}",
                crate::image::ASSETS.join(", "),
                held.join(", ")
            )));
        }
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
    // The dry run validates the whole table as preflight does, before anything is built: a bad program
    // other than the one named refuses here with preflight's message, and nothing reaches `--out`.
    load_release_table(repo)?;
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
    let argv = build_argv(&job)?;
    let toolchain = job
        .config
        .library
        .then(|| toolchain_of(&job.repo, &argv, &job.runtime));
    let mut image_later = false;
    match &job.config.image {
        // An image is put together by cidr itself: no command of the repository runs.
        Some(image) => {
            let http = crate::net::transport(crate::net::PAUSE);
            if let crate::image::Built::NeedsLogin(url) =
                crate::image::build(image, http, None, &files_dir)?
            {
                eprintln!("cidr release: {url} is not there without a login: `upload` puts the image together");
                image_later = true;
            }
        }
        None if !job.run_build_command(&argv, &extra)? => return Ok(false),
        None => {}
    }
    if let Some(toolchain) = &toolchain {
        write_toolchain(&files_dir, toolchain)?;
    }
    let files = if image_later {
        BTreeMap::new()
    } else {
        let files = collect(&files_dir)?;
        require_built_assets(&job, &files)?;
        files
    };
    // An image's files were built and checked by their own releases, elsewhere; a path there that looks like one of this
    // machine would be a false alarm, and cidr writes no path of this machine into the image.
    if job.config.image.is_none() {
        let needles = super::paths::Needles::new(&job.repo, |name| std::env::var_os(name));
        super::paths::require_no_build_paths(&files, &needles)?;
    }
    fs::write(out.join("files.sums"), sums_text(&snapshot(&files_dir)?))?;
    write_json(
        &out.join("build.json"),
        &BuildInfo {
            program: job.config.name.clone(),
            version: job.plan.version.to_string(),
            commit: job.sha.clone(),
            image_later,
        },
    )?;
    eprintln!(
        "cidr release: {} files built into {}",
        files.len(),
        out.display()
    );
    Ok(true)
}

/// The argv of the program's build: the declared command, or this cidr with the built-in's arguments.
fn build_argv(job: &Job) -> Result<Vec<String>> {
    let config = &job.config;
    if config.image.is_some() {
        return Ok(Vec::new());
    }
    if let crate::decl::Build::Command(argv) = &config.build {
        return Ok(argv.clone());
    }
    let cargo = config.cargo.clone().unwrap_or_default();
    let artifact = config
        .artifact_names(super::musl::PLATFORM, &job.plan.version.to_string())
        .and_then(|names| names.into_iter().next())
        .ok_or_else(|| refused("cargo-musl: artifacts names no linux-x86_64 file"))?;
    let exe = std::env::current_exe()?.display().to_string();
    let mut argv = vec![
        exe,
        "release".into(),
        "builtin-cargo-musl".into(),
        "--manifest".into(),
        config.version.clone(),
        "--program".into(),
        config.name.clone(),
        "--package".into(),
        cargo.package.unwrap_or_else(|| config.name.clone()),
        "--artifact".into(),
        artifact,
    ];
    for feature in cargo.features {
        argv.extend(["--feature".into(), feature]);
    }
    if let Some(probe) = cargo.probe {
        let words = serde_json::to_string(&probe)
            .map_err(|error| failed(format!("cannot write the probe: {error}")))?;
        argv.push(format!("--probe={words}"));
    }
    Ok(argv)
}

/// The files of a build directory, after checking that they are what `build` left: the commit, the program and the
/// version it was built for, and exactly the files and sums it recorded; `None` for an image left to `upload`.
fn checked_build(job: &Job, from: &Path) -> Result<Option<BTreeMap<String, PathBuf>>> {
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
    // Whatever lies there is of an `upload` that stopped while it put the image together: it starts from nothing again.
    if info.image_later {
        return Ok(None);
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
    Ok(Some(files))
}

/// Put together the image [`build_files_with`] left to this step, because a file of it is private: with the read
/// credential of the runner, given to this forge alone. No code of the repository runs here. What is left in `from` is
/// what a build that could read everything would have left, so that the step can be started again.
fn build_image_later(job: &Job, from: &Path, forge: &Forge) -> Result<()> {
    let image = job
        .config
        .image
        .as_ref()
        .ok_or_else(|| refused(format!("{} is not an image program", job.config.name)))?;
    let login = forge.file_login()?.ok_or_else(|| {
        refused(
            "a file of the image cannot be read without a login, and this step has no read credential \
             (CIDR_FORGE_READ_TOKEN_FILE, or forgejo-ci-read of the credentials directory)",
        )
    })?;
    let files_dir = from.join("files");
    // The folder may be missing: it was empty when the build was handed over, and an artifact store keeps files only.
    if let Err(error) = fs::remove_dir_all(&files_dir) {
        if error.kind() != std::io::ErrorKind::NotFound {
            return Err(error.into());
        }
    }
    fs::create_dir(&files_dir)?;
    // With a login every answer but the file itself is an error, so an image is what comes back.
    crate::image::build(image, forge.transport(), Some(&login), &files_dir)?;
    fs::write(from.join("files.sums"), sums_text(&snapshot(&files_dir)?))?;
    let record = from.join("build.json");
    let mut info: BuildInfo = read_json(&record)?;
    info.image_later = false;
    // The record last and in one move: until it says so, the next start puts the image together again.
    let next = from.join("build.json.new");
    write_json(&next, &info)?;
    fs::rename(&next, &record)?;
    Ok(())
}

/// `cidr release upload --from DIR`: preflight, then the draft with every file of a build, size-checked and resumable.
/// The only code that runs here is cidr's own, on files whose sums it has checked.
pub fn upload(repo: &Path, program: Option<&str>, from: &Path, forge: &Forge) -> Result<ExitCode> {
    let job = Job::load(repo, program, None)?;
    // The files are judged before the forge is asked anything. An image left to this step has none yet: the forge is
    // asked first whether the release may be made at all.
    let built = checked_build(&job, from)?;
    eprintln!("cidr release: {}", describe(&job));
    preflight(&job, forge)?;
    let files = match built {
        Some(files) => files,
        None => {
            build_image_later(&job, from, forge)?;
            checked_build(&job, from)?.ok_or_else(|| failed("the image was not put together"))?
        }
    };
    let mut draft = forge.ensure_draft(
        &job.config.draft_prefix(),
        &job.sha,
        &job.title(),
        &job.notes(forge)?,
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
    // A Windows leg hands `vm-win` the share of its offline machine. This one name, on this one leg, and no `VM_WIN_`
    // prefix: `VM_WIN_UNIT` chooses the systemd unit and is not the repository's to choose.
    if os == "windows" {
        if let Ok(share) = std::env::var("VM_WIN_SHARE") {
            extra.push(("VM_WIN_SHARE".into(), share));
        }
    }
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
    if let Some(wanted) = exact_files(job)? {
        // A repeat must still hold exactly the release's files.
        let names: Vec<String> = release.files.iter().map(|f| f.name.clone()).collect();
        for name in &wanted {
            if name != TOOLCHAIN_FILE && !names.contains(name) {
                return Err(refused(format!(
                    "the public release {public} does not hold {name}, a file of this release"
                )));
            }
        }
        for name in &names {
            if name != SUMS && name != RECORD && !wanted.contains(name) {
                return Err(refused(format!(
                    "the public release {public} holds {name}, which this release does not"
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
    if let Some(wanted) = exact_files(&job)? {
        // The draft must hold exactly the release's files, nothing else.
        let held: Vec<&str> = draft
            .release()
            .files
            .iter()
            .map(|file| file.name.as_str())
            .collect();
        for name in &wanted {
            if !held.contains(&name.as_str()) {
                return Err(refused(format!(
                    "the draft does not hold {name}, a file of this release: nothing is promoted"
                )));
            }
        }
        for name in &held {
            if !wanted.iter().any(|expected| expected == *name) {
                return Err(refused(format!(
                    "the draft holds {name}, which this release does not: the assets are exactly the declared files"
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
    draft.publish(
        &public,
        &job.plan.version.to_string(),
        &with_checksums(&job.notes(forge)?, &sums),
    )?;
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
/// The body of the public release: the notes, then the lines of `SHA256SUMS`. A reader of the release list alone
/// (the dependency bot: the forge's list carries no checksum per asset) gets a version and its checksums together.
fn with_checksums(notes: &str, sums: &str) -> String {
    format!(
        "{}\n\n## Checksums\n\n```text\n{sums}```\n",
        notes.trim_end()
    )
}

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
    if !job.config.has_platforms() {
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

    /// Write an executable shell script at `path` for the probes to run (see
    /// `crate::fixture::write_executable`: a child writes it, never this process, so no fork of a sibling
    /// test thread can inherit a descriptor open for writing on it and make exec answer `ETXTBSY`).
    #[cfg(unix)]
    fn script(path: &Path, body: &str) {
        crate::fixture::write_executable(path, &format!("#!/bin/sh\n{body}\n"));
    }

    #[test]
    fn the_public_body_ends_with_the_checksum_lines() {
        assert_eq!(
            with_checksums("notes\n\n", "aa  one\nbb  two\n"),
            "notes\n\n## Checksums\n\n```text\naa  one\nbb  two\n```\n"
        );
    }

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
        let fake = |name: &str, body: &str| {
            let bin = dir.path().join(name);
            crate::fixture::write_executable(&bin.join("ccid"), &format!("#!/bin/sh\n{body}\n"));
            ccid_capabilities(Some(bin.as_os_str()))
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
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        let runtime_tools = dir.path().join("runtime-tools");
        let repo = dir.path().join("repo");
        for d in [&bin, &runtime_tools, &repo] {
            std::fs::create_dir_all(d).unwrap();
        }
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
        assert!(failed.provision.is_empty(), "a failed run names no source");
    }

    #[cfg(unix)]
    #[test]
    fn a_host_toolchain_probes_where_each_tool_can_be_provided_from() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        let store = dir.path().join("store");
        let node_bin = store.join("abc-nodejs-24.20.0/bin");
        let python_bin = store.join("def-python3-3.14.7/bin");
        let repo = dir.path().join("repo");
        for d in [&bin, &node_bin, &python_bin, &repo] {
            std::fs::create_dir_all(d).unwrap();
        }
        // A fake rustup proxy: cargo and rustc reach it, it dispatches on argv[0] for --version/-vV and
        // answers `which` and `show active-toolchain`; the active toolchain is a stable release.
        let rustup_body = "case \"$1\" in\n  which) echo \"$HOME/toolchains/1.98.0/bin/$2\" ;;\n  show) echo \"1.98.0-x86_64-unknown-linux-gnu\" ;;\n  -vV) printf 'rustc 1.98.0 (abc 2026-01-01)\\nbinary: rustc\\nhost: x86_64-unknown-linux-gnu\\nrelease: 1.98.0\\n' ;;\n  --version) echo \"rustc 1.98.0 (abc 2026-01-01)\" ;;\n  *) echo \"cargo 1.98.0 (abc 2026-01-01)\" ;;\nesac";
        script(&bin.join("rustup"), rustup_body);
        script(
            &bin.join("cargo"),
            "case \"$1\" in --version) echo \"cargo 1.98.0 (abc 2026-01-01)\" ;; -vV) printf 'rustc 1.98.0 (abc 2026-01-01)\\nrelease: 1.98.0\\n' ;; *) echo \"cargo 1.98.0 (abc 2026-01-01)\" ;; esac",
        );
        script(
            &bin.join("rustc"),
            "case \"$1\" in --version) echo \"rustc 1.98.0 (abc 2026-01-01)\" ;; -vV) printf 'rustc 1.98.0 (abc 2026-01-01)\\nrelease: 1.98.0\\n' ;; *) echo \"rustc 1.98.0 (abc 2026-01-01)\" ;; esac",
        );
        // A nix-store-like npm and python3, reached through a symlink on PATH (followed by the probe).
        script(&node_bin.join("npm"), "echo 11.0.0");
        script(&python_bin.join("python3"), "echo \"Python 3.14.7\"");
        let profile = dir.path().join("profile-bin");
        std::fs::create_dir_all(&profile).unwrap();
        std::os::unix::fs::symlink(node_bin.join("npm"), profile.join("npm")).unwrap();
        std::os::unix::fs::symlink(python_bin.join("python3"), profile.join("python3")).unwrap();
        let environment = vec![
            (
                std::ffi::OsString::from("PATH"),
                std::ffi::OsString::from(format!("{}:{}", bin.display(), profile.display())),
            ),
            (
                std::ffi::OsString::from("NIX_STORE_DIR"),
                std::ffi::OsString::from(store.as_os_str()),
            ),
            (
                std::ffi::OsString::from("HOME"),
                std::ffi::OsString::from(dir.path().as_os_str()),
            ),
        ];
        let build = vec!["sh".to_owned(), "build.sh".into()];
        let host = toolchain_with(&repo, &build, false, environment);
        assert_eq!(host.cargo.as_deref(), Some("cargo 1.98.0 (abc 2026-01-01)"));
        assert_eq!(
            host.provision.get("cargo").map(String::as_str),
            Some("rustup:1.98.0"),
            "cargo from the rustup proxy"
        );
        assert_eq!(
            host.provision.get("rustc").map(String::as_str),
            Some("rustup:1.98.0"),
            "rustc from the rustup proxy"
        );
        assert_eq!(
            host.provision.get("npm").map(String::as_str),
            Some(format!("nix:{}/abc-nodejs-24.20.0", store.display()).as_str()),
            "npm inside the store"
        );
        assert_eq!(
            host.provision.get("python").map(String::as_str),
            Some(format!("nix:{}/def-python3-3.14.7", store.display()).as_str()),
            "python inside the store"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_host_program_records_no_provision_source() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        let repo = dir.path().join("repo");
        for d in [&bin, &repo] {
            std::fs::create_dir_all(d).unwrap();
        }
        script(&bin.join("cargo"), "echo \"cargo 1.0.0 (host)\"");
        script(&bin.join("rustc"), "echo \"rustc 1.0.0 (host)\"");
        script(&bin.join("npm"), "echo \"1.0.0\"");
        script(&bin.join("python3"), "echo \"Python 3.14.7\"");
        let environment = vec![(
            std::ffi::OsString::from("PATH"),
            std::ffi::OsString::from(bin.as_os_str()),
        )];
        let build = vec!["sh".to_owned(), "build.sh".into()];
        let host = toolchain_with(&repo, &build, false, environment);
        assert!(host.cargo.is_some() && host.rustc.is_some());
        assert!(
            host.provision.is_empty(),
            "a host program cannot be provided again: {:?}",
            host.provision
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_wrapped_toolchain_probes_provision_inside_the_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        let runtime_tools = dir.path().join("runtime-tools");
        let store = dir.path().join("store");
        let node_bin = store.join("abc-nodejs-24.20.0/bin");
        let repo = dir.path().join("repo");
        for d in [&bin, &runtime_tools, &node_bin, &repo] {
            std::fs::create_dir_all(d).unwrap();
        }
        // The runtime's rustup (a stable toolchain) and a store npm; the fake ccid puts both on PATH.
        let rustup_body = "case \"$1\" in\n  which) echo \"/toolchains/stable/bin/$2\" ;;\n  show) echo \"1.98.0-x86_64-unknown-linux-gnu\" ;;\n  -vV) printf 'rustc 1.98.0 (abc 2026-01-01)\\nrelease: 1.98.0\\n' ;;\n  --version) echo \"rustc 1.98.0\" ;;\n  *) echo \"cargo 1.98.0\" ;;\nesac";
        script(&runtime_tools.join("rustup"), rustup_body);
        script(
            &runtime_tools.join("cargo"),
            "case \"$1\" in --version) echo \"cargo 1.98.0\" ;; -vV) printf 'rustc 1.98.0\\nrelease: 1.98.0\\n' ;; *) echo \"cargo 1.98.0\" ;; esac",
        );
        script(
            &runtime_tools.join("rustc"),
            "case \"$1\" in --version) echo \"rustc 1.98.0\" ;; -vV) printf 'rustc 1.98.0\\nrelease: 1.98.0\\n' ;; *) echo \"rustc 1.98.0\" ;; esac",
        );
        script(&node_bin.join("npm"), "echo 11.0.0-store");
        let log = dir.path().join("ccid.log");
        script(
            &bin.join("ccid"),
            &format!(
                "printf '%s\\n' \"$1 $2 $3 $4\" >> {log}\n[ \"$1\" = runtime-run ] || exit 9\nshift 4\nPATH={tools}:{store_bin}:$PATH exec \"$@\"",
                log = log.display(),
                tools = runtime_tools.display(),
                store_bin = node_bin.display()
            ),
        );
        let sh_only = dir.path().join("sh-only");
        std::fs::create_dir_all(&sh_only).unwrap();
        std::os::unix::fs::symlink("/bin/sh", sh_only.join("sh")).unwrap();
        let environment = vec![
            (
                std::ffi::OsString::from("PATH"),
                std::ffi::OsString::from(format!("{}:{}", bin.display(), sh_only.display())),
            ),
            (
                std::ffi::OsString::from("NIX_STORE_DIR"),
                std::ffi::OsString::from(store.as_os_str()),
            ),
        ];
        let build = vec!["sh".to_owned(), "build.sh".into()];
        let wrapped = toolchain_with(&repo, &build, true, environment);
        assert_eq!(
            wrapped.provision.get("cargo").map(String::as_str),
            Some("rustup:1.98.0"),
            "the runtime's cargo provision"
        );
        assert_eq!(
            wrapped.provision.get("rustc").map(String::as_str),
            Some("rustup:1.98.0")
        );
        assert_eq!(
            wrapped.provision.get("npm").map(String::as_str),
            Some(format!("nix:{}/abc-nodejs-24.20.0", store.display()).as_str()),
            "the runtime's store npm"
        );
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "runtime-run --repo . --\n",
            "one runtime-run for versions and provision"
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
