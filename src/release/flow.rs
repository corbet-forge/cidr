//! The steps of the release flow: `build` (the release job), `leg` (one platform leg) and `promote`, and the commands a
//! leg's script uses (`put`, `fetch`, `discard`, `sums`, `preflight`, `version`, `platforms`).
//!
//! Each runs in the checkout of the exact commit the runner staged, with the forge's job token in the environment.
//! Nothing here polls the forge: the workflow's `needs` order the jobs.

use super::forge::{Forge, CREDENTIALS};
use super::settle::settle_existing;
use super::{security, version, Config, Plan, SUMS};
use crate::{Error, Result};
use cidf::draft::{self, snapshot, sums_text, valid_sha};
use cidf::StatusState;
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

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

    /// What a command of this release sees besides the process environment.
    pub fn environment(&self, dir: &Path) -> Vec<(String, String)> {
        let exe = std::env::current_exe()
            .map(|path| path.display().to_string())
            .unwrap_or_default();
        vec![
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
        ]
    }

    /// Run a declared command (argv, no shell) in the repository with the release environment. `true` when it passed.
    fn run_command(&self, argv: &[String], dir: &Path, credentials: bool) -> Result<bool> {
        let deadline = std::env::var("CIDR_RELEASE_DEADLINE")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(COMMAND_DEADLINE);
        let (program, arguments) = argv
            .split_first()
            .ok_or_else(|| refused("a release command is empty"))?;
        let mut command = Command::new(program);
        command
            .current_dir(&self.repo)
            .args(arguments)
            .envs(self.environment(dir))
            .stdin(Stdio::null());
        if !credentials {
            for name in CREDENTIALS {
                command.env_remove(name);
            }
        }
        let mut child = command
            .spawn()
            .map_err(|error| failed(format!("cannot run {program}: {error}")))?;
        let limit = Instant::now() + Duration::from_secs(deadline);
        loop {
            if let Some(status) = child
                .try_wait()
                .map_err(|error| failed(format!("cannot wait for {program}: {error}")))?
            {
                return Ok(status.success());
            }
            if Instant::now() >= limit {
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

// ---- build -----------------------------------------------------------------------------------------------------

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
    Ok(names
        .into_keys()
        .map(|name| {
            let path = dir.join(&name);
            (name, path)
        })
        .collect())
}

/// `cidr release build`: the release job.
pub fn build(repo: &Path, program: Option<&str>, forge: &Forge) -> Result<ExitCode> {
    let job = Job::load(repo, program, None)?;
    eprintln!("cidr release: {}", describe(&job));
    preflight(&job, forge)?;
    let dir = tempfile::Builder::new().prefix("cidr-release-").tempdir()?;
    if !job.run_command(&job.config.build, dir.path(), false)? {
        return Ok(ExitCode::from(1));
    }
    let files = collect(dir.path())?;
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
        ("class", job.plan.class.to_string()),
    ]);
    Ok(ExitCode::SUCCESS)
}

// ---- legs ------------------------------------------------------------------------------------------------------

/// `cidr release leg <os>`: the declared leg command, run on its label against the draft.
pub fn leg(repo: &Path, program: Option<&str>, os: &str, forge: &Forge) -> Result<ExitCode> {
    let job = Job::load(repo, program, None)?;
    let argv = job
        .config
        .legs
        .get(os)
        .ok_or_else(|| refused(format!("the program declares no {os} leg")))?
        .clone();
    if !job.plan.legs.contains(&os) {
        eprintln!(
            "cidr release: {} is a {} release: it has no {os} leg",
            job.plan.version, job.plan.class
        );
        return Ok(ExitCode::SUCCESS);
    }
    let Some(draft) = forge.draft(&job.config.draft_prefix(), &job.sha)? else {
        return Err(refused(format!(
            "there is no draft {}: the release run has not left one",
            job.draft_tag()
        )));
    };
    if !draft.is_draft() {
        eprintln!(
            "cidr release: {} is public already: nothing is left to run",
            job.draft_tag()
        );
        return Ok(ExitCode::SUCCESS);
    }
    require_current(forge, &job)?;
    let dir = tempfile::Builder::new()
        .prefix("cidr-release-leg-")
        .tempdir()?;
    Ok(if job.run_command(&argv, dir.path(), true)? {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    })
}

// ---- promote ---------------------------------------------------------------------------------------------------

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

/// `cidr release promote`: the draft of this commit becomes the public release `v<version>`.
pub fn promote(repo: &Path, program: Option<&str>, forge: &Forge) -> Result<ExitCode> {
    let job = Job::load(repo, program, None)?;
    let public = job.public_tag();
    eprintln!("cidr release: promoting {}", describe(&job));
    require_current(forge, &job)?;
    if let Some(release) = forge.release(&public)? {
        // A repeat: it must be this commit's, public and complete.
        if release.draft {
            return Err(refused(format!(
                "release {public} is a draft of another run; nothing is promoted"
            )));
        }
        check_public(forge, &job, &public)?;
        let work = tempfile::tempdir()?;
        for file in &release.files {
            fs::write(work.path().join(&file.name), forge.download(file)?)?;
        }
        let held = snapshot(work.path())?;
        let expected = sums_text(&held);
        let sums = fs::read_to_string(work.path().join(SUMS)).unwrap_or_default();
        if sums != expected {
            return Err(refused(format!(
                "the {SUMS} of {public} does not cover its files"
            )));
        }
        eprintln!("cidr release: {public} is public already");
        return Ok(ExitCode::SUCCESS);
    }
    let mut draft = forge
        .draft(&job.config.draft_prefix(), &job.sha)?
        .ok_or_else(|| {
            refused(format!(
                "there is no release {} to promote",
                job.draft_tag()
            ))
        })?;
    draft.require_draft()?;
    let work = tempfile::Builder::new()
        .prefix("cidr-release-seal-")
        .tempdir()?;
    draft.fetch_all(work.path())?;
    // Scratch files served the legs only: they leave the draft before the seal and the sums see it.
    let scratch: Vec<String> = draft
        .release()
        .files
        .iter()
        .map(|file| file.name.clone())
        .filter(|name| job.config.is_scratch(name))
        .collect();
    for name in &scratch {
        eprintln!("cidr release: removing the scratch file {name} from the draft");
        draft.delete_file(name)?;
        fs::remove_file(work.path().join(name))?;
    }
    let before = snapshot(work.path())?;
    if let Some(seal) = &job.config.seal {
        if !job.run_command(seal, work.path(), false)? {
            eprintln!("cidr release: the seal refused the draft; nothing is promoted");
            return Ok(ExitCode::from(1));
        }
    }
    let after = snapshot(work.path())?;
    verify_seal(&before, &after, &job.config.manifests)?;
    for name in &job.config.manifests {
        if after.contains_key(name) && before.get(name) != after.get(name) {
            eprintln!(
                "cidr release: the draft's {name} is not what its evidence says; replacing it"
            );
            draft.put(&work.path().join(name))?;
        }
    }
    // The checksum file covers every file as it is now, so it comes last.
    let sums = sums_text(&after);
    let sums_path = work.path().join(SUMS);
    fs::write(&sums_path, &sums)?;
    let current = draft::sha256_file(&sums_path)?;
    if before.get(SUMS) != Some(&current) {
        eprintln!("cidr release: writing {SUMS}");
        draft.put(&sums_path)?;
    }
    draft.reload()?;
    let mut expected: BTreeMap<String, u64> = BTreeMap::new();
    for name in after.keys().chain([&SUMS.to_owned()]) {
        expected.insert(name.clone(), fs::metadata(work.path().join(name))?.len());
    }
    let held: BTreeMap<String, u64> = draft
        .release()
        .files
        .iter()
        .map(|file| (file.name.clone(), file.size))
        .collect();
    if held != expected {
        return Err(refused(
            "the draft does not hold exactly the sealed files; nothing is promoted",
        ));
    }
    version_is_free(forge, &public)?;
    require_current(forge, &job)?;
    draft.publish(&public, &job.plan.version.to_string(), &job.notes()?)?;
    check_public(forge, &job, &public)?;
    eprintln!("cidr release: promoted {} as {public}", job.draft_tag());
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
    println!(
        "{} may proceed. Platforms: {}.",
        describe(&job),
        job.plan.platforms.join(" ")
    );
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

/// `cidr release version` and `cidr release platforms`.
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
            "name = \"p\"\nkind = \"binary\"\nversion = \"Cargo.toml\"\nbuild = [\"b\"]\nscratch = [\"macos-tests-*\"]\n",
        )
        .unwrap();
        let mut held = map(&[("a.bin", "1"), ("macos-tests-x86_64.tar.gz", "2")]);
        held.retain(|name, _| !config.is_scratch(name));
        let sums = sums_text(&held);
        assert!(sums.contains("a.bin") && !sums.contains("macos-tests"));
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
